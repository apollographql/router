//! Measures how long the router waits on a client to finish sending a request body.
//!
//! The router span and `apollo.router.overhead` start as soon as the request headers arrive, but
//! the body is streamed and only read when a stage needs it (the RouterRequest coprocessor stage,
//! a Rhai script, `translate_request`, a native plugin...). Whichever stage reads first waits on
//! the client, and that wait was reported as router overhead with nothing attributing it to the
//! client.
//!
//! [`ReceiveTimedBody`] wraps the incoming body once, before any of those readers, so the wait is
//! measured regardless of which stage reads first.
//!
//! What this can and cannot separate: from inside the body we only see polls. "Data was not there
//! yet" (the client, the network, or hyper's connection task) and "data was there but the reading
//! task had not been polled yet" (the async runtime) both look like time spent reading. We split
//! out the second part by recording when the body's waker fires and when the next poll happens;
//! the difference is reported as the scheduling delay. Scheduling delay of hyper's own connection
//! task is still counted as waiting on data, as it happens before our waker is woken.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;
use std::time::Instant;

use bytes::Buf;
use futures::task::ArcWake;
use futures::task::AtomicWaker;
use futures::task::waker_ref;
use http_body::Body;
use http_body::Frame;
use http_body::SizeHint;
use pin_project_lite::pin_project;
use tracing::Span;

use crate::plugins::telemetry::consts::OTEL_STATUS_CODE;
use crate::plugins::telemetry::consts::OTEL_STATUS_CODE_ERROR;
use crate::services::router;

pub(crate) const RECEIVE_BODY_SPAN_NAME: &str = "receive_body";
pub(crate) const RECEIVE_BODY_SIZE_ATTRIBUTE: &str = "http.request.body.size";
pub(crate) const RECEIVE_BODY_SCHEDULING_DELAY_ATTRIBUTE: &str =
    "apollo.router.request.body.scheduling_delay_ns";

/// Measurement of a fully received request body.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct RequestBodyReceive {
    /// Time from the first read of the body until its last frame was received.
    pub(crate) duration: Duration,
    /// Part of `duration` where body data was ready but the reading task was waiting to be polled
    /// by the async runtime.
    pub(crate) scheduling_delay: Duration,
    /// Number of body bytes received.
    pub(crate) bytes: u64,
}

/// Shared between the body wrapper, which writes it once the body is fully received, and
/// telemetry, which reads it from the context extensions when the response is produced.
///
/// The body is consumed by whichever stage reads it first, so the measurement has to live outside
/// of it to still be available once that stage replaced the body (e.g. the coprocessor rebuilds
/// the request with a new body).
#[derive(Clone, Debug, Default)]
pub(crate) struct RequestBodyReceiveTiming(Arc<OnceLock<RequestBodyReceive>>);

impl RequestBodyReceiveTiming {
    /// Returns the measurement, or `None` if the body was not read until its end (no stage read
    /// it, the client went away, or reading failed).
    pub(crate) fn get(&self) -> Option<RequestBodyReceive> {
        self.0.get().copied()
    }

    fn complete(&self, receive: RequestBodyReceive) {
        // The first completion wins.
        let _ = self.0.set(receive);
    }
}

/// Wraps `body` so the time spent receiving it is recorded in `timing`.
///
/// When `span_parent` is set and enabled, a `receive_body` span is created as its child on the
/// first read of the body and closed when the last frame is received.
pub(crate) fn wrap(
    body: router::Body,
    timing: RequestBodyReceiveTiming,
    span_parent: Option<Span>,
) -> router::Body {
    router::Body::new(ReceiveTimedBody::new(body, timing, span_parent))
}

/// Records when the body's waker fires, so the next poll can tell how long the reading task
/// waited for the async runtime after data became available.
struct WakeRecorder {
    waker: AtomicWaker,
    origin: Instant,
    /// Nanoseconds since `origin` of the first wake since the last poll, `0` when not woken.
    woken_at_ns: AtomicU64,
}

impl WakeRecorder {
    fn new() -> Self {
        Self {
            waker: AtomicWaker::new(),
            origin: Instant::now(),
            woken_at_ns: AtomicU64::new(0),
        }
    }

    fn take_wake(&self) -> Option<Instant> {
        match self.woken_at_ns.swap(0, Ordering::AcqRel) {
            0 => None,
            ns => Some(self.origin + Duration::from_nanos(ns)),
        }
    }
}

impl ArcWake for WakeRecorder {
    fn wake_by_ref(arc_self: &Arc<Self>) {
        // `max(1)` keeps `0` meaning "not woken".
        let ns = (arc_self.origin.elapsed().as_nanos() as u64).max(1);
        // Keep the earliest wake: the task has been waiting since then.
        let _ = arc_self
            .woken_at_ns
            .compare_exchange(0, ns, Ordering::AcqRel, Ordering::Acquire);
        arc_self.waker.wake();
    }
}

#[derive(Default)]
struct ReceiveState {
    first_poll: Option<Instant>,
    scheduling_delay: Duration,
    bytes: u64,
    span: Option<Span>,
    done: bool,
}

impl ReceiveState {
    fn finish(&mut self, timing: &RequestBodyReceiveTiming) {
        self.done = true;
        let Some(first_poll) = self.first_poll else {
            return;
        };
        let receive = RequestBodyReceive {
            duration: first_poll.elapsed(),
            scheduling_delay: self.scheduling_delay,
            bytes: self.bytes,
        };
        timing.complete(receive);
        if let Some(span) = self.span.take() {
            span.record(RECEIVE_BODY_SIZE_ATTRIBUTE, receive.bytes as i64);
            span.record(
                RECEIVE_BODY_SCHEDULING_DELAY_ATTRIBUTE,
                receive.scheduling_delay.as_nanos() as i64,
            );
        }
    }

    fn fail(&mut self) {
        self.done = true;
        if let Some(span) = self.span.take() {
            span.record(OTEL_STATUS_CODE, OTEL_STATUS_CODE_ERROR);
        }
    }
}

pin_project! {
    /// Request body wrapper measuring how long the router waits on the client to send it.
    pub(crate) struct ReceiveTimedBody<B> {
        #[pin]
        inner: B,
        timing: RequestBodyReceiveTiming,
        wake_recorder: Arc<WakeRecorder>,
        // Parent of the `receive_body` span; `None` when the span is disabled.
        span_parent: Option<Span>,
        state: ReceiveState,
    }
}

impl<B> ReceiveTimedBody<B> {
    pub(crate) fn new(
        inner: B,
        timing: RequestBodyReceiveTiming,
        span_parent: Option<Span>,
    ) -> Self {
        Self {
            inner,
            timing,
            wake_recorder: Arc::new(WakeRecorder::new()),
            // Without an enabled parent the span would become a root span.
            span_parent: span_parent.filter(|span| span.id().is_some()),
            state: ReceiveState::default(),
        }
    }
}

impl<B> Body for ReceiveTimedBody<B>
where
    B: Body,
    B::Data: Buf,
{
    type Data = B::Data;
    type Error = B::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let mut this = self.project();
        if this.state.done {
            return this.inner.poll_frame(cx);
        }

        let now = Instant::now();
        let first_poll = this.state.first_poll.is_none();
        if first_poll {
            this.state.first_poll = Some(now);
        }
        if let Some(woken_at) = this.wake_recorder.take_wake() {
            this.state.scheduling_delay += now.saturating_duration_since(woken_at);
        }

        // Poll with our own waker so we know when data becomes available. It forwards to the
        // reader's waker.
        this.wake_recorder.waker.register(cx.waker());
        let waker = waker_ref(this.wake_recorder);
        let mut recording_cx = Context::from_waker(&waker);
        let poll = this.inner.as_mut().poll_frame(&mut recording_cx);

        if first_poll {
            // A body that ends on its first read, such as a `GET` request's, had nothing to wait
            // for, so neither the duration nor the span is recorded. `is_end_stream` can't tell
            // this in advance: request bodies reach the pipeline wrapped in a `BodyStream`, which
            // doesn't forward it. A `RouterRequest` coprocessor stage reads every body, so without
            // this every `GET` request would record a zero-length wait.
            if matches!(poll, Poll::Ready(None)) {
                this.state.done = true;
                return poll;
            }
            // Created after the first read, so the span isn't created for such bodies. That read
            // doesn't wait, so the span still starts when the wait does.
            if let Some(parent) = this.span_parent.take() {
                this.state.span = Some(tracing::info_span!(
                    parent: &parent,
                    RECEIVE_BODY_SPAN_NAME,
                    "otel.kind" = "INTERNAL",
                    "http.request.body.size" = tracing::field::Empty,
                    "apollo.router.request.body.scheduling_delay_ns" = tracing::field::Empty,
                    "otel.status_code" = tracing::field::Empty,
                ));
            }
        }

        match &poll {
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref() {
                    this.state.bytes += data.remaining() as u64;
                }
                // Some readers stop at `is_end_stream` without polling for the end of the stream.
                if this.inner.is_end_stream() {
                    this.state.finish(this.timing);
                }
            }
            Poll::Ready(None) => this.state.finish(this.timing),
            Poll::Ready(Some(Err(_))) => this.state.fail(),
            Poll::Pending => {}
        }
        poll
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use bytes::Bytes;
    use futures::SinkExt;
    use futures::channel::mpsc;
    use http_body_util::BodyExt;
    use http_body_util::StreamBody;

    use super::*;

    fn streaming_body() -> (
        mpsc::Sender<Result<Frame<Bytes>, axum::Error>>,
        router::Body,
    ) {
        let (tx, rx) = mpsc::channel(4);
        (tx, router::Body::new(StreamBody::new(rx)))
    }

    #[tokio::test]
    async fn measures_wait_for_a_slow_body() {
        let (mut tx, body) = streaming_body();
        let timing = RequestBodyReceiveTiming::default();
        let body = wrap(body, timing.clone(), None);

        let sender = tokio::spawn(async move {
            tx.send(Ok(Frame::data(Bytes::from_static(b"hello "))))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            tx.send(Ok(Frame::data(Bytes::from_static(b"world"))))
                .await
                .unwrap();
        });

        let bytes = router::body::into_bytes(body).await.unwrap();
        sender.await.unwrap();

        assert_eq!(bytes, Bytes::from_static(b"hello world"));
        let receive = timing.get().expect("body was fully received");
        assert_eq!(receive.bytes, 11);
        assert!(
            receive.duration >= Duration::from_millis(100),
            "duration was {:?}",
            receive.duration
        );
        assert!(receive.scheduling_delay <= receive.duration);
    }

    #[tokio::test]
    async fn already_buffered_body_takes_no_time() {
        let timing = RequestBodyReceiveTiming::default();
        let body = wrap(router::body::from_bytes("hello"), timing.clone(), None);

        let bytes = router::body::into_bytes(body).await.unwrap();

        assert_eq!(bytes, Bytes::from_static(b"hello"));
        let receive = timing.get().expect("body was fully received");
        assert_eq!(receive.bytes, 5);
        assert!(receive.duration < Duration::from_millis(100));
    }

    #[tokio::test]
    async fn no_measurement_for_an_empty_body() {
        let timing = RequestBodyReceiveTiming::default();
        let body = wrap(router::body::empty(), timing.clone(), None);

        let bytes = router::body::into_bytes(body).await.unwrap();

        assert!(bytes.is_empty());
        assert!(
            timing.get().is_none(),
            "an empty body, such as a GET request's, has nothing to wait for"
        );
    }

    #[tokio::test]
    async fn no_measurement_for_an_empty_body_that_does_not_report_its_end() {
        // Request bodies reach the pipeline wrapped in a `BodyStream`, which doesn't forward
        // `is_end_stream`, so an empty body is only known to be empty once it is read.
        let inner = router::Body::new(http_body_util::BodyStream::new(router::body::empty()));
        assert!(!inner.is_end_stream());
        let timing = RequestBodyReceiveTiming::default();
        let body = wrap(inner, timing.clone(), None);

        let bytes = router::body::into_bytes(body).await.unwrap();

        assert!(bytes.is_empty());
        assert!(timing.get().is_none());
    }

    #[tokio::test]
    async fn no_measurement_until_the_body_is_read() {
        let timing = RequestBodyReceiveTiming::default();
        let body = wrap(router::body::from_bytes("hello"), timing.clone(), None);

        assert!(timing.get().is_none());
        drop(body);
        assert!(timing.get().is_none());
    }

    #[tokio::test]
    async fn no_measurement_when_the_body_is_incomplete() {
        let (mut tx, body) = streaming_body();
        let timing = RequestBodyReceiveTiming::default();
        let mut body = wrap(body, timing.clone(), None);

        tx.send(Ok(Frame::data(Bytes::from_static(b"partial"))))
            .await
            .unwrap();
        tx.send(Err(axum::Error::new("client went away")))
            .await
            .unwrap();

        assert!(body.frame().await.unwrap().is_ok());
        assert!(body.frame().await.unwrap().is_err());
        assert!(timing.get().is_none());
    }

    #[tokio::test]
    async fn forwards_size_hint_and_end_of_stream() {
        let timing = RequestBodyReceiveTiming::default();
        let inner = router::body::from_bytes("hello");
        let inner_hint = inner.size_hint().exact();
        let body = wrap(inner, timing, None);

        assert_eq!(body.size_hint().exact(), inner_hint);
        assert!(!body.is_end_stream());

        let empty = wrap(
            router::body::empty(),
            RequestBodyReceiveTiming::default(),
            None,
        );
        assert!(empty.is_end_stream());
    }

    #[test]
    fn scheduling_delay_counts_from_the_wake() {
        let recorder = Arc::new(WakeRecorder::new());
        assert!(recorder.take_wake().is_none());

        recorder.wake_by_ref_for_test();
        std::thread::sleep(Duration::from_millis(20));
        let woken_at = recorder.take_wake().expect("woken");
        assert!(woken_at.elapsed() >= Duration::from_millis(20));
        // Taking the wake resets it.
        assert!(recorder.take_wake().is_none());
    }

    impl WakeRecorder {
        fn wake_by_ref_for_test(self: &Arc<Self>) {
            ArcWake::wake_by_ref(self);
        }
    }
}
