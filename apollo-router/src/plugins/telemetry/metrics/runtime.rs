//! Tokio runtime for OpenTelemetry SDK background tasks.
//!
//! The SDK's `force_flush` and `shutdown` on `PeriodicReader` (metrics) and `BatchSpanProcessor`
//! (tracing) wait for the background task with `futures_executor::block_on`, a real synchronous
//! block. If every worker thread is blocked in one of those calls, none is left to run the
//! background task they wait on, and the runtime deadlocks.
//!
//! [`BlockingSafeTokioRuntime`] runs the metrics readers' background tasks on
//! `tokio::task::spawn_blocking`'s thread pool, so a flush on a worker thread cannot starve them.
//! The span processors' background tasks run on the worker threads with `tokio::spawn`, because
//! they wake for every finished span. [`NonBlockingBatchSpanProcessor`] keeps their `force_flush`
//! and `shutdown` off the worker threads.
use std::fmt::Debug;
use std::future::Future;
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::Duration;

use opentelemetry_sdk::Resource;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::runtime::Runtime;
use opentelemetry_sdk::runtime::RuntimeChannel;
use opentelemetry_sdk::runtime::TrySend;
use opentelemetry_sdk::runtime::TrySendError;
use opentelemetry_sdk::trace::BatchConfig;
use opentelemetry_sdk::trace::Span;
use opentelemetry_sdk::trace::SpanData;
use opentelemetry_sdk::trace::SpanExporter;
use opentelemetry_sdk::trace::SpanProcessor;
use opentelemetry_sdk::trace::span_processor_with_async_runtime::BatchSpanProcessor;
use parking_lot::Mutex;

/// Tokio runtime for OpenTelemetry SDK background tasks.
///
/// In the SDK only `force_flush` and `shutdown` block; the background tasks themselves only await.
///
/// Use [`new_for_tracing`][Self::new_for_tracing] for `BatchSpanProcessor`. Its background task
/// runs on the worker threads, and the processor's channel emits
/// `apollo.router.telemetry.batch_processor.errors` metrics when spans are dropped. Build span
/// processors with [`batch_span_processor`], which never flushes or shuts down on a worker thread.
///
/// Use [`new_for_metrics`][Self::new_for_metrics] for `PeriodicReader`. Its background task runs
/// on `spawn_blocking`'s thread pool, so `force_flush` is safe from a worker thread. No channel
/// name is needed, as `PeriodicReader` does not use the `RuntimeChannel` interface.
#[derive(Debug, Clone)]
pub(crate) struct BlockingSafeTokioRuntime {
    /// Exporter name used in error metrics; `None` for the metrics-reader variant.
    name: Option<&'static str>,
}

impl BlockingSafeTokioRuntime {
    /// Creates a runtime for a `BatchSpanProcessor`.
    ///
    /// `name` is attached to `apollo.router.telemetry.batch_processor.errors` metrics
    /// when spans are dropped because the channel is full or closed.
    pub(crate) fn new_for_tracing(name: &'static str) -> Self {
        Self { name: Some(name) }
    }

    /// Creates a runtime for a `PeriodicReader`.
    ///
    /// No name is required: `PeriodicReader` only calls [`Runtime::spawn`] and
    /// [`Runtime::delay`] — it never calls [`RuntimeChannel::batch_message_channel`].
    pub(crate) fn new_for_metrics() -> Self {
        Self { name: None }
    }
}

impl Runtime for BlockingSafeTokioRuntime {
    fn spawn<F>(&self, future: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        if self.name.is_some() {
            // The span processor's loop wakes for every finished span. On a blocking-pool thread
            // under `block_on`, each wake costs a futex wake and two context switches.
            tokio::spawn(future);
        } else {
            let handle = tokio::runtime::Handle::current();
            tokio::task::spawn_blocking(move || {
                handle.block_on(future);
            });
        }
    }

    fn delay(&self, duration: Duration) -> impl Future<Output = ()> + Send + 'static {
        tokio::time::sleep(duration)
    }
}

impl RuntimeChannel for BlockingSafeTokioRuntime {
    type Receiver<T: Debug + Send> = tokio_stream::wrappers::ReceiverStream<T>;
    type Sender<T: Debug + Send> = BatchSender<T>;

    fn batch_message_channel<T: Debug + Send>(
        &self,
        capacity: usize,
    ) -> (Self::Sender<T>, Self::Receiver<T>) {
        let (sender, receiver) = tokio::sync::mpsc::channel(capacity);
        (
            BatchSender::new(self.name, sender),
            tokio_stream::wrappers::ReceiverStream::new(receiver),
        )
    }
}

/// Sender for the batch processor channel that optionally emits metrics on send failures.
///
/// When `name` is `Some` (i.e. created via [`BlockingSafeTokioRuntime::new_for_tracing`]),
/// records `apollo.router.telemetry.batch_processor.errors` labelled with the exporter name
/// when the channel is full or closed.  Metrics are skipped for the nameless metrics-reader
/// variant.
#[derive(Debug)]
pub(crate) struct BatchSender<T> {
    name: Option<&'static str>,
    sender: tokio::sync::mpsc::Sender<T>,
}

impl<T: Send> BatchSender<T> {
    fn new(name: Option<&'static str>, sender: tokio::sync::mpsc::Sender<T>) -> Self {
        Self { name, sender }
    }
}

impl<T: Send> TrySend for BatchSender<T> {
    type Message = T;

    fn try_send(&self, item: Self::Message) -> Result<(), TrySendError> {
        self.sender.try_send(item).map_err(|err| {
            let error = match &err {
                tokio::sync::mpsc::error::TrySendError::Full(_) => "channel full",
                tokio::sync::mpsc::error::TrySendError::Closed(_) => "channel closed",
            };

            if let Some(name) = self.name {
                u64_counter!(
                    "apollo.router.telemetry.batch_processor.errors",
                    "Errors when sending to a batch processor",
                    1,
                    "name" = name,
                    "error" = error
                );
                TrySendError::Other(
                    format!(
                        "cannot send message to batch processor '{name}' as the channel is {error}"
                    )
                    .into(),
                )
            } else {
                TrySendError::Other(format!("batch processor channel {error}").into())
            }
        })
    }
}

/// Shutdowns started by [`NonBlockingBatchSpanProcessor`] that process exit must wait for.
static PENDING_SPAN_SHUTDOWNS: LazyLock<Mutex<Vec<tokio::task::JoinHandle<()>>>> =
    LazyLock::new(Default::default);

/// Builds the batch span processor for a tracing exporter.
///
/// `name` labels `apollo.router.telemetry.batch_processor.errors` when spans are dropped.
pub(crate) fn batch_span_processor<E>(
    exporter: E,
    name: &'static str,
    config: BatchConfig,
) -> NonBlockingBatchSpanProcessor
where
    E: SpanExporter + 'static,
{
    NonBlockingBatchSpanProcessor {
        inner: Arc::new(
            BatchSpanProcessor::builder(exporter, BlockingSafeTokioRuntime::new_for_tracing(name))
                .with_batch_config(config)
                .build(),
        ),
    }
}

/// A batch span processor whose `force_flush` and `shutdown` never block an async worker thread.
///
/// The SDK's processor answers both by blocking until its export loop replies, and that loop runs
/// on the worker threads. Inside a Tokio runtime this processor hands the blocking call to
/// `spawn_blocking` and returns `Ok(())` straight away, so the result only reports that the flush
/// or shutdown was started. Outside a runtime it calls the SDK directly.
///
/// [`wait_for_span_shutdowns`] waits for every shutdown started this way; process exit calls it
/// so that the last batch is exported.
#[derive(Debug)]
pub(crate) struct NonBlockingBatchSpanProcessor {
    inner: Arc<BatchSpanProcessor<BlockingSafeTokioRuntime>>,
}

impl NonBlockingBatchSpanProcessor {
    fn detach<F>(&self, call: F) -> Option<tokio::task::JoinHandle<()>>
    where
        F: FnOnce(&BatchSpanProcessor<BlockingSafeTokioRuntime>) -> OTelSdkResult + Send + 'static,
    {
        tokio::runtime::Handle::try_current().ok()?;
        let inner = self.inner.clone();
        Some(tokio::task::spawn_blocking(move || {
            if let Err(error) = call(&inner) {
                tracing::error!(%error, "Failed to flush or shut down a span processor");
            }
        }))
    }
}

impl SpanProcessor for NonBlockingBatchSpanProcessor {
    fn on_start(&self, span: &mut Span, cx: &opentelemetry::Context) {
        self.inner.on_start(span, cx);
    }

    fn on_end(&self, span: SpanData) {
        self.inner.on_end(span);
    }

    fn force_flush(&self) -> OTelSdkResult {
        match self.detach(|inner| inner.force_flush()) {
            Some(_) => Ok(()),
            None => self.inner.force_flush(),
        }
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        match self.detach(move |inner| inner.shutdown_with_timeout(timeout)) {
            Some(handle) => {
                let mut pending = PENDING_SPAN_SHUTDOWNS.lock();
                pending.retain(|handle| !handle.is_finished());
                pending.push(handle);
                Ok(())
            }
            None => self.inner.shutdown_with_timeout(timeout),
        }
    }

    fn set_resource(&mut self, resource: &Resource) {
        // The provider builder sets the resource before anything else holds the processor.
        match Arc::get_mut(&mut self.inner) {
            Some(inner) => inner.set_resource(resource),
            None => tracing::warn!("span processor resource not set: a flush is in progress"),
        }
    }
}

/// Blocks until every span processor shutdown started so far has finished exporting.
///
/// Call it from a blocking thread while the Tokio runtime is still alive.
pub(crate) fn wait_for_span_shutdowns() {
    let pending = std::mem::take(&mut *PENDING_SPAN_SHUTDOWNS.lock());
    for handle in pending {
        if let Err(error) = futures::executor::block_on(handle) {
            tracing::error!(%error, "span processor shutdown task failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use opentelemetry_sdk::runtime::Tokio;

    use super::*;
    use crate::metrics::FutureMetricsExt;

    /// How long the `blocking_safe_*` tests allow for every flush to complete.
    const FLUSH_COMPLETION_BOUND: Duration = Duration::from_secs(2);

    /// How long the `regular_tokio_runtime_deadlocks_*` tests wait before concluding the
    /// flush has deadlocked. Timeout is a deadlock heuristic; worker scheduling and runtime
    /// startup must not consume the probe budget, so it only starts once the flushes have
    /// reached `force_flush` (see [`flushes_complete_within`]).
    const DEADLOCK_PROBE_BOUND: Duration = Duration::from_millis(500);

    /// How long to wait for the flushes to reach `force_flush` before failing the test. It's
    /// not part of any verdict, so it can be generous.
    const FLUSH_STARTUP_BOUND: Duration = Duration::from_secs(30);

    /// Runs `flushes` on a fresh runtime capped to `worker_threads` threads, on its own OS
    /// thread, and reports whether it completes within `bound`.
    ///
    /// Each flush must signal on the given sender right before calling `force_flush`. `bound`
    /// only starts once `min(worker_threads, flush_count)` flushes have signalled, so a slow
    /// thread or runtime start can't be mistaken for a deadlock. That many always signal,
    /// even when they deadlock: the flushes are spawned from outside the runtime's workers,
    /// so every worker not yet blocked in `force_flush` keeps picking them up.
    ///
    /// `startup_delay` is slept before the runtime is built, to check that it's excluded.
    fn flushes_complete_within<F, Fut>(
        worker_threads: usize,
        flush_count: usize,
        startup_delay: Duration,
        bound: Duration,
        flushes: F,
    ) -> bool
    where
        F: FnOnce(std::sync::mpsc::Sender<()>) -> Fut + Send + 'static,
        Fut: Future<Output = ()>,
    {
        let (reached_tx, reached_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            std::thread::sleep(startup_delay);
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(worker_threads)
                .enable_all()
                .build()
                .expect("failed to build tokio runtime");
            rt.block_on(flushes(reached_tx));
            let _ = done_tx.send(());
        });

        for _ in 0..worker_threads.min(flush_count) {
            reached_rx
                .recv_timeout(FLUSH_STARTUP_BOUND)
                .expect("flushes did not reach force_flush");
        }
        done_rx.recv_timeout(bound).is_ok()
    }

    // ── PeriodicReader tests (Runtime only) ─────────────────────────────────

    /// Use a single worker thread to prove that `new_for_metrics` doesn't prevent other
    /// work from going through.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn spawn_does_not_block_other_tasks_on_the_same_worker() {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();

        BlockingSafeTokioRuntime::new_for_metrics().spawn(async {
            // Mirrors `PeriodicReader`'s real, synchronous block inside its background
            // loop - not just an await.
            std::thread::sleep(Duration::from_millis(300));
        });

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let _ = tx.send(());
        });

        tokio::time::timeout(Duration::from_millis(100), rx)
            .await
            .expect(
                "lightweight task did not complete within 100 ms: \
                 the blocking spawn may have starved the worker thread",
            )
            .expect("oneshot sender dropped before sending");
    }

    /// Shared helper: spawns `concurrent_readers` `PeriodicReader`s all calling
    /// `force_flush` concurrently on a runtime capped to `worker_threads` threads, then
    /// checks whether they all complete within `bound`.
    fn metrics_force_flush_completes_within<RT>(
        runtime: RT,
        worker_threads: usize,
        concurrent_readers: usize,
        startup_delay: Duration,
        bound: Duration,
    ) -> bool
    where
        RT: Runtime + Clone,
    {
        use opentelemetry_sdk::metrics::InMemoryMetricExporter;
        use opentelemetry_sdk::metrics::SdkMeterProvider;
        use opentelemetry_sdk::metrics::periodic_reader_with_async_runtime::PeriodicReader;
        use opentelemetry_sdk::metrics::reader::MetricReader;

        flushes_complete_within(
            worker_threads,
            concurrent_readers,
            startup_delay,
            bound,
            move |reached| async move {
                // Keep every provider alive for the duration - dropping one would tear
                // down its reader early, rather than leaving it competing for threads.
                let mut providers = Vec::with_capacity(concurrent_readers);
                let mut flushes = Vec::with_capacity(concurrent_readers);
                for _ in 0..concurrent_readers {
                    let exporter = InMemoryMetricExporter::default();
                    let reader = PeriodicReader::builder(exporter, runtime.clone())
                        .with_interval(Duration::from_secs(3600))
                        .build();
                    providers.push(
                        SdkMeterProvider::builder()
                            .with_reader(reader.clone())
                            .build(),
                    );
                    let reached = reached.clone();
                    flushes.push(tokio::spawn(async move {
                        let _ = reached.send(());
                        reader.force_flush()
                    }));
                }
                for flush in flushes {
                    let _ = flush.await;
                }
            },
        )
    }

    #[test]
    fn regular_tokio_runtime_deadlocks_metrics_force_flush_on_a_single_worker_thread() {
        assert!(
            !metrics_force_flush_completes_within(
                Tokio,
                1,
                1,
                Duration::ZERO,
                DEADLOCK_PROBE_BOUND
            ),
            "expected the plain opentelemetry_sdk::runtime::Tokio to deadlock force_flush \
             on a single-worker-thread runtime - if this fails, either the upstream SDK \
             changed its blocking behavior, or this test is unreliable"
        );
    }

    #[test]
    fn blocking_safe_tokio_runtime_does_not_deadlock_metrics_force_flush_on_a_single_worker_thread()
    {
        assert!(
            metrics_force_flush_completes_within(
                BlockingSafeTokioRuntime::new_for_metrics(),
                1,
                1,
                Duration::ZERO,
                FLUSH_COMPLETION_BOUND
            ),
            "BlockingSafeTokioRuntime should not deadlock PeriodicReader::force_flush \
             on a single-worker-thread runtime"
        );
    }

    #[test]
    fn regular_tokio_runtime_deadlocks_metrics_force_flush_when_demand_exceeds_a_larger_pool() {
        assert!(
            !metrics_force_flush_completes_within(
                Tokio,
                4,
                8,
                Duration::ZERO,
                DEADLOCK_PROBE_BOUND
            ),
            "expected the plain opentelemetry_sdk::runtime::Tokio to deadlock force_flush \
             when 8 readers concurrently flush on a 4-worker-thread runtime - if this fails, \
             either the upstream SDK changed, or this test itself is unreliable"
        );
    }

    #[test]
    fn blocking_safe_tokio_runtime_does_not_deadlock_metrics_force_flush_when_demand_exceeds_a_larger_pool()
     {
        assert!(
            metrics_force_flush_completes_within(
                BlockingSafeTokioRuntime::new_for_metrics(),
                4,
                8,
                Duration::ZERO,
                FLUSH_COMPLETION_BOUND
            ),
            "BlockingSafeTokioRuntime should not deadlock PeriodicReader::force_flush \
             even when 8 readers concurrently flush on a 4-worker-thread runtime"
        );
    }

    /// Negative control for the `regular_tokio_runtime_deadlocks_metrics_*` verdicts: a flush
    /// that completes must pass the deadlock probe even when its thread starts later than the
    /// probe budget.
    #[test]
    fn deadlock_probe_budget_excludes_a_slow_start_for_metrics_force_flush() {
        assert!(
            metrics_force_flush_completes_within(
                BlockingSafeTokioRuntime::new_for_metrics(),
                4,
                8,
                DEADLOCK_PROBE_BOUND + Duration::from_millis(100),
                DEADLOCK_PROBE_BOUND
            ),
            "a completing PeriodicReader::force_flush should pass the deadlock probe \
             despite a startup delay longer than the probe budget"
        );
    }

    // ── BatchSpanProcessor tests (RuntimeChannel) ────────────────────────────

    /// Where a tracing test calls `BatchSpanProcessor::force_flush` from.
    #[derive(Clone, Copy)]
    enum FlushFrom {
        /// An async worker thread, via `tokio::spawn`.
        Worker,
        /// A blocking-pool thread, via `spawn_blocking`, as the router does.
        Blocking,
    }

    /// Shared helper: spawns `concurrent_processors` `BatchSpanProcessor`s all calling
    /// `force_flush` concurrently from `flush_from` on a runtime capped to `worker_threads`
    /// threads, then checks whether they all complete within `bound`.
    fn tracing_force_flush_completes_within<R>(
        runtime: R,
        flush_from: FlushFrom,
        worker_threads: usize,
        concurrent_processors: usize,
        startup_delay: Duration,
        bound: Duration,
    ) -> bool
    where
        R: RuntimeChannel + Clone,
    {
        use opentelemetry_sdk::trace::InMemorySpanExporterBuilder;
        use opentelemetry_sdk::trace::SpanProcessor;
        use opentelemetry_sdk::trace::span_processor_with_async_runtime::BatchSpanProcessor;

        flushes_complete_within(
            worker_threads,
            concurrent_processors,
            startup_delay,
            bound,
            move |reached| async move {
                let mut flushes = Vec::with_capacity(concurrent_processors);
                for _ in 0..concurrent_processors {
                    let exporter = InMemorySpanExporterBuilder::new().build();
                    let processor = BatchSpanProcessor::builder(exporter, runtime.clone()).build();
                    let reached = reached.clone();
                    let flush = move || {
                        let _ = reached.send(());
                        processor.force_flush()
                    };
                    flushes.push(match flush_from {
                        FlushFrom::Worker => tokio::spawn(async move { flush() }),
                        FlushFrom::Blocking => tokio::task::spawn_blocking(flush),
                    });
                }
                for flush in flushes {
                    let _ = flush.await;
                }
            },
        )
    }

    #[test]
    fn regular_tokio_runtime_deadlocks_tracing_force_flush_on_a_single_worker_thread() {
        assert!(
            !tracing_force_flush_completes_within(
                Tokio,
                FlushFrom::Worker,
                1,
                1,
                Duration::ZERO,
                DEADLOCK_PROBE_BOUND
            ),
            "expected the plain opentelemetry_sdk::runtime::Tokio to deadlock force_flush \
             on a single-worker-thread runtime - if this fails, either the upstream SDK \
             changed its blocking behavior, or this test is unreliable"
        );
    }

    #[test]
    fn blocking_safe_tokio_runtime_does_not_deadlock_tracing_force_flush_on_a_single_worker_thread()
    {
        assert!(
            tracing_force_flush_completes_within(
                BlockingSafeTokioRuntime::new_for_tracing("test"),
                FlushFrom::Blocking,
                1,
                1,
                Duration::ZERO,
                FLUSH_COMPLETION_BOUND
            ),
            "BlockingSafeTokioRuntime should not deadlock BatchSpanProcessor::force_flush \
             called from a blocking thread on a single-worker-thread runtime"
        );
    }

    #[test]
    fn regular_tokio_runtime_deadlocks_tracing_force_flush_when_demand_exceeds_a_larger_pool() {
        assert!(
            !tracing_force_flush_completes_within(
                Tokio,
                FlushFrom::Worker,
                4,
                8,
                Duration::ZERO,
                DEADLOCK_PROBE_BOUND
            ),
            "expected the plain opentelemetry_sdk::runtime::Tokio to deadlock force_flush \
             when 8 processors concurrently flush on a 4-worker-thread runtime - if this \
             fails, either the upstream SDK changed, or this test itself is unreliable"
        );
    }

    #[test]
    fn blocking_safe_tokio_runtime_does_not_deadlock_tracing_force_flush_when_demand_exceeds_a_larger_pool()
     {
        assert!(
            tracing_force_flush_completes_within(
                BlockingSafeTokioRuntime::new_for_tracing("test"),
                FlushFrom::Blocking,
                4,
                8,
                Duration::ZERO,
                FLUSH_COMPLETION_BOUND
            ),
            "BlockingSafeTokioRuntime should not deadlock BatchSpanProcessor::force_flush \
             even when 8 processors concurrently flush from blocking threads on a \
             4-worker-thread runtime"
        );
    }

    /// Negative control for the `regular_tokio_runtime_deadlocks_tracing_*` verdicts: a flush
    /// that completes must pass the deadlock probe even when its thread starts later than the
    /// probe budget.
    #[test]
    fn deadlock_probe_budget_excludes_a_slow_start_for_tracing_force_flush() {
        assert!(
            tracing_force_flush_completes_within(
                BlockingSafeTokioRuntime::new_for_tracing("test"),
                FlushFrom::Blocking,
                4,
                8,
                DEADLOCK_PROBE_BOUND + Duration::from_millis(100),
                DEADLOCK_PROBE_BOUND
            ),
            "a completing BatchSpanProcessor::force_flush should pass the deadlock probe \
             despite a startup delay longer than the probe budget"
        );
    }

    // ── NonBlockingBatchSpanProcessor ────────────────────────────────────────

    /// Runs `concurrent_processors` processors built by `make`, each calling `force_flush` from a
    /// worker task, and reports whether they all complete within `bound`.
    fn worker_force_flush_completes_within<P>(
        make: fn() -> P,
        worker_threads: usize,
        concurrent_processors: usize,
        bound: Duration,
    ) -> bool
    where
        P: SpanProcessor + 'static,
    {
        flushes_complete_within(
            worker_threads,
            concurrent_processors,
            Duration::ZERO,
            bound,
            move |reached| async move {
                let mut flushes = Vec::with_capacity(concurrent_processors);
                for _ in 0..concurrent_processors {
                    let processor = make();
                    let reached = reached.clone();
                    flushes.push(tokio::spawn(async move {
                        let _ = reached.send(());
                        processor.force_flush()
                    }));
                }
                for flush in flushes {
                    let _ = flush.await;
                }
            },
        )
    }

    fn unwrapped_processor() -> BatchSpanProcessor<BlockingSafeTokioRuntime> {
        let exporter = opentelemetry_sdk::trace::InMemorySpanExporterBuilder::new().build();
        BatchSpanProcessor::builder(exporter, BlockingSafeTokioRuntime::new_for_tracing("test"))
            .build()
    }

    fn wrapped_processor() -> NonBlockingBatchSpanProcessor {
        let exporter = opentelemetry_sdk::trace::InMemorySpanExporterBuilder::new().build();
        batch_span_processor(exporter, "test", BatchConfig::default())
    }

    /// With its export loop on the worker threads, the SDK's processor hangs a single flush on a
    /// single worker, which is the hazard [`NonBlockingBatchSpanProcessor`] removes.
    #[test]
    fn worker_loop_deadlocks_unwrapped_force_flush_on_a_single_worker_thread() {
        assert!(
            !worker_force_flush_completes_within(unwrapped_processor, 1, 1, DEADLOCK_PROBE_BOUND),
            "expected the unwrapped BatchSpanProcessor to deadlock force_flush called from the \
             only worker thread"
        );
    }

    #[test]
    fn non_blocking_processor_force_flush_completes_on_a_single_worker_thread() {
        assert!(
            worker_force_flush_completes_within(wrapped_processor, 1, 1, FLUSH_COMPLETION_BOUND),
            "force_flush from a worker thread should not wait on the export loop"
        );
    }

    #[test]
    fn non_blocking_processor_force_flush_completes_when_demand_exceeds_a_larger_pool() {
        assert!(
            worker_force_flush_completes_within(wrapped_processor, 4, 8, FLUSH_COMPLETION_BOUND),
            "8 concurrent force_flush calls from worker threads should not wait on the export loop"
        );
    }

    /// Process exit shuts the installed provider down and must still export the last batch, even
    /// though the processor's shutdown runs in the background.
    #[test]
    fn shutdown_installed_tracer_provider_exports_the_last_span() {
        use opentelemetry::trace::Span as _;
        use opentelemetry::trace::Tracer as _;
        use opentelemetry::trace::TracerProvider as _;

        use crate::plugins::telemetry::reload::otel::set_installed_tracer_provider;
        use crate::plugins::telemetry::reload::otel::shutdown_installed_tracer_provider;

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("failed to build tokio runtime");
        // The in-memory exporter clears its spans on shutdown, so record names here instead.
        #[derive(Debug, Clone, Default)]
        struct Recording(Arc<Mutex<Vec<String>>>);
        impl SpanExporter for Recording {
            async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
                let names = batch.into_iter().map(|span| span.name.into_owned());
                self.0.lock().extend(names);
                Ok(())
            }
        }
        let exporter = Recording::default();
        let exported = exporter.clone();

        rt.block_on(async move {
            let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder()
                .with_span_processor(batch_span_processor(
                    exporter,
                    "test",
                    BatchConfig::default(),
                ))
                .build();
            provider.tracer("test").start("last").end();
            let _ = set_installed_tracer_provider(provider);

            tokio::task::spawn_blocking(shutdown_installed_tracer_provider)
                .await
                .expect("shutdown task panicked");
        });

        assert_eq!(
            *exported.0.lock(),
            ["last"],
            "the span that ended just before exit must be exported"
        );
    }

    // ── BatchSender channel error metrics ────────────────────────────────────

    #[tokio::test]
    async fn batch_sender_channel_full_emits_metric() {
        async {
            let runtime = BlockingSafeTokioRuntime::new_for_tracing("test_processor");
            let (sender, _receiver) = runtime.batch_message_channel::<&str>(1);

            sender.try_send("first").expect("should send first message");
            let result = sender.try_send("second");
            assert!(result.is_err());

            assert_counter!(
                "apollo.router.telemetry.batch_processor.errors",
                1,
                "name" = "test_processor",
                "error" = "channel full"
            );
        }
        .with_metrics()
        .await;
    }

    #[tokio::test]
    async fn batch_sender_channel_closed_emits_metric() {
        async {
            let runtime = BlockingSafeTokioRuntime::new_for_tracing("test_processor");
            let (sender, receiver) = runtime.batch_message_channel::<&str>(1);

            drop(receiver);
            let result = sender.try_send("message");
            assert!(result.is_err());

            assert_counter!(
                "apollo.router.telemetry.batch_processor.errors",
                1,
                "name" = "test_processor",
                "error" = "channel closed"
            );
        }
        .with_metrics()
        .await;
    }

    #[tokio::test]
    async fn batch_sender_successful_send_emits_no_metric() {
        async {
            let runtime = BlockingSafeTokioRuntime::new_for_tracing("test_processor");
            let (sender, _receiver) = runtime.batch_message_channel::<&str>(1);

            assert!(sender.try_send("message").is_ok());

            let metrics = crate::metrics::collect_metrics();
            assert!(
                metrics
                    .find("apollo.router.telemetry.batch_processor.errors")
                    .is_none()
            );
        }
        .with_metrics()
        .await;
    }

    #[tokio::test]
    async fn batch_sender_for_metrics_variant_emits_no_metric_on_failure() {
        async {
            let runtime = BlockingSafeTokioRuntime::new_for_metrics();
            let (sender, receiver) = runtime.batch_message_channel::<&str>(1);

            drop(receiver);
            let result = sender.try_send("message");
            assert!(result.is_err());

            // No metrics for the nameless metrics-reader variant.
            let metrics = crate::metrics::collect_metrics();
            assert!(
                metrics
                    .find("apollo.router.telemetry.batch_processor.errors")
                    .is_none()
            );
        }
        .with_metrics()
        .await;
    }
}
