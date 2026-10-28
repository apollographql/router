//! Retires pooled connections once they reach a maximum age.
//!
//! The pool only evicts *idle* connections, so a busy connection (and an HTTP/2 connection is
//! almost always busy) lives until the peer closes it. DNS is only consulted when a connection is
//! opened, so without a maximum age a DNS change never reaches established connections.
//!
//! [`MaxAgeConnector`] stamps every new connection with a deadline. [`ConnectionMaxAgeService`]
//! captures which connection serves each request and poisons it if it is past that deadline when
//! the request gets it, and again when its response arrives (or it fails or is cancelled). A
//! poisoned connection is never checked out again: in-flight requests on it finish, and the next
//! request opens a fresh connection (and does a fresh DNS lookup). Like idle eviction, this is
//! lazy: there is no background timer.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;

use futures::future::BoxFuture;
use futures::future::Either;
use hyper_util::client::legacy::connect::CaptureConnection;
use hyper_util::client::legacy::connect::Connected;
use hyper_util::client::legacy::connect::Connection;
use hyper_util::client::legacy::connect::capture_connection;
use tokio::time::Instant;
use tower::Layer;
use tower::Service;

/// Spreads deadlines out so that connections opened together aren't all retired together.
/// Deadlines land between 80% and 100% of the configured maximum age, so the configured value
/// stays a hard upper bound.
const JITTER_FACTOR: f64 = 0.2;

/// When a connection should stop being reused. Carried as `Connected::extra`.
#[derive(Clone, Copy, Debug)]
struct ConnectionDeadline(Instant);

/// The deadline for a connection opened at `connected_at`. `sample` is uniform in `[0, 1)` and
/// picks where in the jitter window the deadline lands. `None` if the deadline can't be
/// represented, which means the connection never expires.
fn deadline(connected_at: Instant, max_age: Duration, sample: f64) -> Option<Instant> {
    let jittered =
        Duration::try_from_secs_f64(max_age.as_secs_f64() * (1.0 - sample * JITTER_FACTOR)).ok()?;
    connected_at.checked_add(jittered)
}

/// Wraps a connector so that the connections it opens carry a [`ConnectionDeadline`].
#[derive(Clone)]
pub(crate) struct MaxAgeConnector<C> {
    inner: C,
    max_age: Option<Duration>,
}

impl<C> MaxAgeConnector<C> {
    pub(crate) fn new(inner: C, max_age: Option<Duration>) -> Self {
        Self { inner, max_age }
    }
}

impl<C, T> Service<T> for MaxAgeConnector<C>
where
    C: Service<T>,
    C::Future: Send + 'static,
{
    type Response = MaxAgeStream<C::Response>;
    type Error = C::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, target: T) -> Self::Future {
        let max_age = self.max_age;
        let fut = self.inner.call(target);
        Box::pin(async move {
            let inner = fut.await?;
            let deadline = max_age
                .and_then(|max_age| deadline(Instant::now(), max_age, rand::random::<f64>()))
                .map(ConnectionDeadline);
            Ok(MaxAgeStream { inner, deadline })
        })
    }
}

/// A transport stream that reports its [`ConnectionDeadline`] to hyper.
pub(crate) struct MaxAgeStream<S> {
    inner: S,
    deadline: Option<ConnectionDeadline>,
}

impl<S: Connection> Connection for MaxAgeStream<S> {
    fn connected(&self) -> Connected {
        let connected = self.inner.connected();
        match self.deadline {
            Some(deadline) => connected.extra(deadline),
            None => connected,
        }
    }
}

impl<S: hyper::rt::Read + Unpin> hyper::rt::Read for MaxAgeStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: hyper::rt::ReadBufCursor<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: hyper::rt::Write + Unpin> hyper::rt::Write for MaxAgeStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
    }
}

/// Poisons the captured connection if it is past its deadline. [`ConnectionMaxAgeService`] checks
/// as soon as the request has its connection, and again when the request's future completes (its
/// response headers arrive, or it fails) or is dropped (a timeout above us, a client hang-up), so a
/// deadline that passes mid-request still counts.
struct RetireIfExpired(CaptureConnection);

impl RetireIfExpired {
    fn retire_if_expired(&self) {
        let metadata = self.0.connection_metadata();
        let Some(connected) = metadata.as_ref() else {
            return;
        };
        let mut extras = http::Extensions::new();
        connected.get_extras(&mut extras);
        if extras
            .get::<ConnectionDeadline>()
            .is_some_and(|ConnectionDeadline(deadline)| Instant::now() >= *deadline)
        {
            connected.poison();
        }
    }
}

impl Drop for RetireIfExpired {
    fn drop(&mut self) {
        self.retire_if_expired();
    }
}

/// Retires the connections that [`MaxAgeConnector`] stamped once they are past their deadline.
///
/// Must wrap the hyper client directly, so that it sees the connection each request is sent on.
#[derive(Clone, Copy)]
pub(crate) struct ConnectionMaxAgeLayer {
    enabled: bool,
}

impl ConnectionMaxAgeLayer {
    pub(crate) fn new(max_age: Option<Duration>) -> Self {
        Self {
            enabled: max_age.is_some(),
        }
    }
}

impl<S> Layer<S> for ConnectionMaxAgeLayer {
    type Service = ConnectionMaxAgeService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        ConnectionMaxAgeService {
            inner,
            enabled: self.enabled,
        }
    }
}

#[derive(Clone)]
pub(crate) struct ConnectionMaxAgeService<S> {
    inner: S,
    enabled: bool,
}

impl<S, ReqBody, ResBody> Service<http::Request<ReqBody>> for ConnectionMaxAgeService<S>
where
    S: Service<http::Request<ReqBody>, Response = http::Response<ResBody>>,
    S::Future: Send + 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = Either<S::Future, BoxFuture<'static, Result<Self::Response, Self::Error>>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut request: http::Request<ReqBody>) -> Self::Future {
        if !self.enabled {
            return Either::Left(self.inner.call(request));
        }

        let mut guard = RetireIfExpired(capture_connection(&mut request));
        let fut = self.inner.call(request);
        Either::Right(Box::pin(async move {
            let mut fut = std::pin::pin!(fut);
            // Don't wait for the response to retire an expired connection: until it's poisoned,
            // h2 keeps multiplexing new requests onto it, and when the old peer blackholes traffic
            // every one of them hangs until it times out.
            tokio::select! {
                biased;
                result = &mut fut => return result,
                // The watch borrow this yields is dropped here, before we await the response: a
                // retry on a new connection needs to write to it.
                _ = guard.0.wait_for_connection_metadata() => {}
            }
            guard.retire_if_expired();
            fut.await
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn deadlines_are_jittered_down_by_at_most_twenty_percent() {
        let now = Instant::now();
        let max_age = Duration::from_secs(60);

        assert_eq!(deadline(now, max_age, 0.0), Some(now + max_age));
        let earliest = deadline(now, max_age, 0.999_999).unwrap();
        assert!(earliest > now + Duration::from_secs(48));
        assert!(earliest < now + Duration::from_secs(49));
    }

    #[test]
    fn an_unrepresentable_deadline_never_expires() {
        assert_eq!(deadline(Instant::now(), Duration::MAX, 0.0), None);
    }
}
