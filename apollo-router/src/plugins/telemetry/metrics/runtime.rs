//! Tokio scheduling for OpenTelemetry span processors and periodic metrics readers.
use std::fmt::Debug;
use std::future::Future;
use std::time::Duration;

use opentelemetry_sdk::runtime::Runtime;
use opentelemetry_sdk::runtime::RuntimeChannel;
use opentelemetry_sdk::runtime::TrySend;
use opentelemetry_sdk::runtime::TrySendError;

/// Schedules OpenTelemetry SDK export loops according to their role.
///
/// The [`tracing`][Self::new_for_tracing] loop runs on async workers so enqueuing a span wakes
/// a Tokio task directly. [`TracingBuilder`][crate::plugins::telemetry::reload::tracing::TracingBuilder]
/// lets the runtime poll that loop during synchronous tracer provider flush and shutdown.
///
/// The [`metrics`][Self::new_for_metrics] loop uses the blocking pool to keep synchronous collection off
/// async workers and to make progress while its caller waits for a flush.
#[derive(Debug, Clone)]
pub(crate) enum TelemetryRuntime {
    Tracing(&'static str),
    Metrics,
}

impl TelemetryRuntime {
    /// Creates a runtime for a `BatchSpanProcessor`.
    ///
    /// `name` is attached to `apollo.router.telemetry.batch_processor.errors` metrics
    /// when spans are dropped because the channel is full or closed.
    pub(crate) fn new_for_tracing(name: &'static str) -> Self {
        Self::Tracing(name)
    }

    /// Creates a runtime for a `PeriodicReader`.
    ///
    /// No name is required: `PeriodicReader` only calls [`Runtime::spawn`] and
    /// [`Runtime::delay`] — it never calls [`RuntimeChannel::batch_message_channel`].
    pub(crate) fn new_for_metrics() -> Self {
        Self::Metrics
    }
}

impl Runtime for TelemetryRuntime {
    fn spawn<F>(&self, future: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        match self {
            Self::Tracing(_) => {
                tokio::spawn(future);
            }
            Self::Metrics => {
                let handle = tokio::runtime::Handle::current();
                tokio::task::spawn_blocking(move || {
                    handle.block_on(future);
                });
            }
        }
    }

    fn delay(&self, duration: Duration) -> impl Future<Output = ()> + Send + 'static {
        tokio::time::sleep(duration)
    }
}

impl RuntimeChannel for TelemetryRuntime {
    type Receiver<T: Debug + Send> = tokio_stream::wrappers::ReceiverStream<T>;
    type Sender<T: Debug + Send> = BatchSender<T>;

    fn batch_message_channel<T: Debug + Send>(
        &self,
        capacity: usize,
    ) -> (Self::Sender<T>, Self::Receiver<T>) {
        let (sender, receiver) = tokio::sync::mpsc::channel(capacity);
        let name = match self {
            Self::Tracing(name) => Some(*name),
            Self::Metrics => None,
        };
        (
            BatchSender::new(name, sender),
            tokio_stream::wrappers::ReceiverStream::new(receiver),
        )
    }
}

/// Sender for the batch processor channel that optionally emits metrics on send failures.
///
/// When `name` is `Some` (i.e. created via [`TelemetryRuntime::new_for_tracing`]),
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

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread::ThreadId;
    use std::time::Duration;

    use opentelemetry::trace::Span as _;
    use opentelemetry::trace::Tracer as _;
    use opentelemetry::trace::TracerProvider as _;
    use opentelemetry_sdk::error::OTelSdkError;
    use opentelemetry_sdk::error::OTelSdkResult;
    use opentelemetry_sdk::runtime::Tokio;
    use opentelemetry_sdk::trace::BatchConfigBuilder;
    use opentelemetry_sdk::trace::SdkTracerProvider;
    use opentelemetry_sdk::trace::SpanData;
    use opentelemetry_sdk::trace::SpanExporter;
    use opentelemetry_sdk::trace::span_processor_with_async_runtime::BatchSpanProcessor;
    use tower::BoxError;

    use super::*;
    use crate::metrics::FutureMetricsExt;
    use crate::plugins::telemetry::config::Conf;
    use crate::plugins::telemetry::config::Sampler;
    use crate::plugins::telemetry::config::SamplerOption;
    use crate::plugins::telemetry::reload::tracing::TracingBuilder;

    /// How long the positive tests allow for a flush to complete.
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
        let completion = done_rx.recv_timeout(bound);
        assert_ne!(
            completion,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected),
            "flush harness exited before reporting completion"
        );
        completion.is_ok()
    }

    // ── PeriodicReader tests (Runtime only) ─────────────────────────────────

    /// Use a single worker thread to prove that `new_for_metrics` doesn't prevent other
    /// work from going through.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn spawn_does_not_block_other_tasks_on_the_same_worker()
    -> Result<(), Box<dyn std::error::Error>> {
        let (started, start) = tokio::sync::oneshot::channel();
        let (resume, wait) = std::sync::mpsc::channel();
        let (completed, completion) = tokio::sync::oneshot::channel();

        TelemetryRuntime::new_for_metrics().spawn(async move {
            let _ = started.send(());
            // Simulate a synchronous collection that needs work from the async worker.
            let _ = completed.send(wait.recv_timeout(FLUSH_COMPLETION_BOUND));
        });

        tokio::time::timeout(FLUSH_STARTUP_BOUND, start).await??;
        tokio::spawn(async move { resume.send(()) }).await??;
        completion.await??;
        Ok(())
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
                    let result = flush.await;
                    assert!(
                        matches!(result, Ok(Ok(()))),
                        "metrics reader flush failed: {result:?}"
                    );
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
    fn telemetry_runtime_does_not_deadlock_metrics_force_flush_on_a_single_worker_thread() {
        assert!(
            metrics_force_flush_completes_within(
                TelemetryRuntime::new_for_metrics(),
                1,
                1,
                Duration::ZERO,
                FLUSH_COMPLETION_BOUND
            ),
            "TelemetryRuntime should not deadlock PeriodicReader::force_flush \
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
    fn telemetry_runtime_does_not_deadlock_metrics_force_flush_when_demand_exceeds_a_larger_pool() {
        assert!(
            metrics_force_flush_completes_within(
                TelemetryRuntime::new_for_metrics(),
                4,
                8,
                Duration::ZERO,
                FLUSH_COMPLETION_BOUND
            ),
            "TelemetryRuntime should not deadlock PeriodicReader::force_flush \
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
                TelemetryRuntime::new_for_metrics(),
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

    /// Shared helper: spawns `concurrent_processors` `BatchSpanProcessor`s all calling
    /// `force_flush` concurrently on a runtime capped to `worker_threads` threads, then
    /// checks whether they all complete within `bound`.
    fn tracing_force_flush_completes_within(
        worker_threads: usize,
        concurrent_processors: usize,
    ) -> bool {
        use opentelemetry_sdk::trace::InMemorySpanExporterBuilder;
        use opentelemetry_sdk::trace::SpanProcessor;

        flushes_complete_within(
            worker_threads,
            concurrent_processors,
            Duration::ZERO,
            DEADLOCK_PROBE_BOUND,
            move |reached| async move {
                let mut flushes = Vec::with_capacity(concurrent_processors);
                for _ in 0..concurrent_processors {
                    let exporter = InMemorySpanExporterBuilder::new().build();
                    let processor = BatchSpanProcessor::builder(exporter, Tokio).build();
                    let reached = reached.clone();
                    flushes.push(tokio::spawn(async move {
                        let _ = reached.send(());
                        processor.force_flush()
                    }));
                }
                for flush in flushes {
                    let result = flush.await;
                    assert!(
                        matches!(result, Ok(Ok(()))),
                        "span processor flush failed: {result:?}"
                    );
                }
            },
        )
    }

    #[test]
    fn regular_tokio_runtime_deadlocks_tracing_force_flush_on_a_single_worker_thread() {
        assert!(
            !tracing_force_flush_completes_within(1, 1),
            "expected the plain opentelemetry_sdk::runtime::Tokio to deadlock force_flush \
             on a single-worker-thread runtime - if this fails, either the upstream SDK \
             changed its blocking behavior, or this test is unreliable"
        );
    }

    #[test]
    fn regular_tokio_runtime_deadlocks_tracing_force_flush_when_demand_exceeds_a_larger_pool() {
        assert!(
            !tracing_force_flush_completes_within(4, 8),
            "expected the plain opentelemetry_sdk::runtime::Tokio to deadlock force_flush \
             when 8 processors concurrently flush on a 4-worker-thread runtime - if this \
             fails, either the upstream SDK changed, or this test itself is unreliable"
        );
    }

    type ExportedBatch = (ThreadId, Vec<SpanData>);
    const TRACING_TEST_QUEUE_SIZE: usize = 4;

    #[derive(Debug)]
    struct ObservedSpanExporter(mpsc::Sender<ExportedBatch>);

    impl SpanExporter for ObservedSpanExporter {
        async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
            self.0
                .send((std::thread::current().id(), batch))
                .map_err(|error| OTelSdkError::InternalFailure(error.to_string()))
        }
    }

    fn tracing_test_provider() -> (SdkTracerProvider, mpsc::Receiver<ExportedBatch>) {
        let (observed, exports) = mpsc::channel();
        let processor = BatchSpanProcessor::builder(
            ObservedSpanExporter(observed),
            TelemetryRuntime::new_for_tracing("test"),
        )
        .with_batch_config(
            BatchConfigBuilder::default()
                .with_scheduled_delay(Duration::from_secs(3600))
                .with_max_queue_size(TRACING_TEST_QUEUE_SIZE)
                .with_max_export_batch_size(2)
                .build(),
        )
        .build();
        let mut config = Conf::default();
        config.exporters.tracing.common.sampler = SamplerOption::Always(Sampler::AlwaysOn);
        let mut builder = TracingBuilder::new(&config);
        builder.with_span_processor(processor);
        (builder.build(), exports)
    }

    fn finish_pending_span(
        provider: &SdkTracerProvider,
        exports: &mpsc::Receiver<ExportedBatch>,
        name: &'static str,
    ) {
        let mut span = provider.tracer("test").start(name);
        assert!(span.span_context().is_sampled());
        span.end();
        assert!(matches!(exports.try_recv(), Err(mpsc::TryRecvError::Empty)));
    }

    fn expect_export(
        exports: &mpsc::Receiver<ExportedBatch>,
        name: &str,
    ) -> Result<ThreadId, BoxError> {
        let (worker, batch) = exports.try_recv()?;
        assert_eq!(
            batch
                .iter()
                .map(|span| span.name.as_ref())
                .collect::<Vec<_>>(),
            [name]
        );
        Ok(worker)
    }

    fn tracing_test_runtime() -> std::io::Result<tokio::runtime::Runtime> {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
    }

    #[test]
    fn tracing_provider_flush_and_shutdown_complete_from_blocking_context() -> Result<(), BoxError>
    {
        let runtime = tracing_test_runtime()?;
        let result = runtime.block_on(async {
            let worker = tokio::spawn(async { std::thread::current().id() }).await?;
            let (started, start) = tokio::sync::oneshot::channel();
            let lifecycle = tokio::task::spawn_blocking(move || {
                let (provider, exports) = tracing_test_provider();
                finish_pending_span(&provider, &exports, "pending flush");
                let _ = started.send(());
                provider.force_flush()?;
                let flush_worker = expect_export(&exports, "pending flush")?;

                finish_pending_span(&provider, &exports, "pending shutdown");
                provider.shutdown()?;
                let shutdown_worker = expect_export(&exports, "pending shutdown")?;

                assert_eq!(
                    flush_worker, worker,
                    "trace export ran outside the async worker"
                );
                assert_eq!(shutdown_worker, worker);
                assert!(matches!(
                    provider.shutdown(),
                    Err(OTelSdkError::AlreadyShutdown)
                ));
                assert!(matches!(
                    exports.recv_timeout(FLUSH_COMPLETION_BOUND),
                    Err(mpsc::RecvTimeoutError::Disconnected)
                ));
                assert!(matches!(
                    provider.force_flush(),
                    Err(OTelSdkError::InternalFailure(_))
                ));
                Ok::<(), BoxError>(())
            });
            tokio::time::timeout(FLUSH_STARTUP_BOUND, start).await??;
            tokio::time::timeout(FLUSH_COMPLETION_BOUND, lifecycle).await??
        });
        runtime.shutdown_background();
        result
    }

    fn check_tracing_lifecycle_on_worker(
        check: impl FnOnce(mpsc::Sender<()>) -> Result<(), BoxError> + Send + 'static,
    ) -> Result<(), BoxError> {
        let runtime = tracing_test_runtime()?;
        let (reached, start) = mpsc::channel();
        let (completed, completion) = mpsc::channel();
        runtime.spawn(async move {
            let _ = completed.send(check(reached));
        });

        // The deadline has to run even if the only async worker is blocked.
        let result = start
            .recv_timeout(FLUSH_STARTUP_BOUND)
            .map_err(|error| format!("lifecycle call was not reached: {error}"))
            .and_then(|()| {
                completion
                    .recv_timeout(FLUSH_COMPLETION_BOUND)
                    .map_err(|error| format!("lifecycle did not complete: {error}"))
            });
        runtime.shutdown_background();
        result?
    }

    #[test]
    fn tracing_builder_flush_and_shutdown_on_async_worker() -> Result<(), BoxError> {
        check_tracing_lifecycle_on_worker(|reached| {
            let (provider, exports) = tracing_test_provider();
            finish_pending_span(&provider, &exports, "worker flush");
            reached.send(())?;
            provider.force_flush()?;
            expect_export(&exports, "worker flush")?;

            finish_pending_span(&provider, &exports, "worker shutdown");
            provider.shutdown()?;
            expect_export(&exports, "worker shutdown")?;
            Ok(())
        })
    }

    #[test]
    fn tracing_builder_shutdown_on_async_worker() -> Result<(), BoxError> {
        // A preceding flush can hand off the export task to a replacement worker.
        check_tracing_lifecycle_on_worker(|reached| {
            let (provider, exports) = tracing_test_provider();
            finish_pending_span(&provider, &exports, "standalone worker shutdown");
            reached.send(())?;
            provider.shutdown()?;
            expect_export(&exports, "standalone worker shutdown")?;
            Ok(())
        })
    }

    #[test]
    fn tracing_builder_last_drop_on_async_worker() -> Result<(), BoxError> {
        check_tracing_lifecycle_on_worker(|reached| {
            let (provider, exports) = tracing_test_provider();
            finish_pending_span(&provider, &exports, "worker last drop");
            drop(provider.clone());
            assert!(matches!(exports.try_recv(), Err(mpsc::TryRecvError::Empty)));

            reached.send(())?;
            drop(provider);
            expect_export(&exports, "worker last drop")?;
            Ok(())
        })
    }

    fn panic_message(call: impl FnOnce()) -> Option<String> {
        let payload = std::panic::catch_unwind(std::panic::AssertUnwindSafe(call)).err()?;
        payload.downcast::<String>().ok().map(|message| *message)
    }

    #[test]
    fn tracing_builder_lifecycle_from_other_contexts() -> Result<(), BoxError> {
        let owner = tracing_test_runtime()?;
        let (provider, _) = owner.block_on(async { tracing_test_provider() });
        let caller = tokio::runtime::Builder::new_current_thread().build()?;
        // `block_in_place` panics on any current-thread runtime, though `owner` runs the export
        // loop here.
        let flush = panic_message(|| {
            let _ = caller.block_on(async { provider.force_flush() });
        });
        let last_drop = panic_message(|| caller.block_on(async move { drop(provider) }));
        for message in [flush, last_drop] {
            assert!(
                message
                    .as_deref()
                    .is_some_and(|text| text.contains("multi-threaded runtime")),
                "expected the block_in_place panic, got {message:?}"
            );
        }

        let (provider, exports) = owner.block_on(async { tracing_test_provider() });
        finish_pending_span(&provider, &exports, "plain flush");
        provider.force_flush()?;
        expect_export(&exports, "plain flush")?;

        finish_pending_span(&provider, &exports, "plain shutdown");
        provider.shutdown()?;
        expect_export(&exports, "plain shutdown")?;
        Ok(())
    }

    #[test]
    fn tracing_builder_lifecycle_after_runtime_stops() -> Result<(), BoxError> {
        let owner = tracing_test_runtime()?;
        let (provider, exports) = owner.block_on(async { tracing_test_provider() });
        drop(owner);
        assert!(matches!(
            exports.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
        assert!(matches!(
            provider.force_flush(),
            Err(OTelSdkError::InternalFailure(_))
        ));
        assert!(matches!(
            provider.shutdown(),
            Err(OTelSdkError::InternalFailure(_))
        ));
        assert!(matches!(
            provider.shutdown(),
            Err(OTelSdkError::AlreadyShutdown)
        ));
        drop(provider);
        Ok(())
    }

    /// A runtime that is shutting down drops its tasks in a random order, so the last provider
    /// clone can be dropped after the export loop stops being polled but before that loop is
    /// dropped. A runtime that nobody drives reaches the same state every time.
    #[test]
    fn tracing_builder_shutdown_gives_up_when_export_never_runs() -> Result<(), BoxError> {
        let idle = tokio::runtime::Builder::new_current_thread().build()?;
        let caller = tracing_test_runtime()?;
        let timeout = Duration::from_millis(100);
        let mut outcomes = Vec::new();
        for on_worker in [false, true] {
            let (provider, exports) = idle.block_on(async { tracing_test_provider() });
            finish_pending_span(&provider, &exports, "never exported");
            let (completed, completion) = mpsc::channel();
            let shutdown = move || {
                let _ = completed.send(provider.shutdown_with_timeout(timeout));
            };
            if on_worker {
                caller.spawn(async move { shutdown() });
            } else {
                std::thread::spawn(shutdown);
            }
            outcomes.push((
                on_worker,
                completion
                    .recv_timeout(FLUSH_COMPLETION_BOUND)
                    .map_err(|_| "shutdown did not return"),
                exports.try_recv(),
            ));
        }
        // A worker stuck in shutdown would keep an ordinary runtime drop waiting.
        caller.shutdown_background();

        let gave_up = format!("{:?}", OTelSdkError::Timeout(timeout));
        for (on_worker, result, export) in outcomes {
            assert!(
                matches!(
                    &result,
                    Ok(Err(OTelSdkError::InternalFailure(reason))) if reason.contains(&gave_up)
                ),
                "shutdown with on_worker = {on_worker} returned {result:?}"
            );
            assert!(matches!(export, Err(mpsc::TryRecvError::Empty)));
        }
        Ok(())
    }

    #[test]
    fn tracing_builder_rejects_lifecycle_calls_when_queue_is_full() -> Result<(), BoxError> {
        check_tracing_lifecycle_on_worker(|reached| {
            let (provider, exports) = tracing_test_provider();
            for _ in 0..TRACING_TEST_QUEUE_SIZE {
                finish_pending_span(&provider, &exports, "fills queue");
            }

            // Keep the sole worker occupied so the plain-thread calls see a full queue.
            std::thread::Builder::new()
                .spawn(move || -> Result<(), BoxError> {
                    reached.send(())?;
                    for (operation, result) in [
                        ("flush", provider.force_flush()),
                        ("shutdown", provider.shutdown()),
                    ] {
                        assert!(
                            matches!(
                                &result,
                                Err(OTelSdkError::InternalFailure(reason)) if reason.contains("channel full")
                            ),
                            "{operation} returned {result:?}"
                        );
                    }
                    assert!(matches!(
                        provider.shutdown(),
                        Err(OTelSdkError::AlreadyShutdown)
                    ));
                    Ok(())
                })?
                .join()
                .map_err(|_| "full-queue lifecycle caller panicked")?
        })
    }

    // ── BatchSender channel error metrics ────────────────────────────────────

    #[tokio::test]
    async fn batch_sender_channel_full_emits_metric() {
        async {
            let runtime = TelemetryRuntime::new_for_tracing("otlp-tracing");
            let (sender, _receiver) = runtime.batch_message_channel(1);

            assert!(sender.try_send("first").is_ok());
            let result = sender.try_send("discarded");
            assert!(matches!(result, Err(TrySendError::Other(_))));

            assert_counter!(
                "apollo.router.telemetry.batch_processor.errors",
                1,
                "name" = "otlp-tracing",
                "error" = "channel full"
            );
        }
        .with_metrics()
        .await;
    }

    #[tokio::test]
    async fn batch_sender_channel_closed_emits_metric() {
        async {
            let runtime = TelemetryRuntime::new_for_tracing("datadog-tracing");
            let (sender, receiver) = runtime.batch_message_channel::<&str>(1);

            drop(receiver);
            let result = sender.try_send("message");
            assert!(matches!(result, Err(TrySendError::Other(_))));

            assert_counter!(
                "apollo.router.telemetry.batch_processor.errors",
                1,
                "name" = "datadog-tracing",
                "error" = "channel closed"
            );
        }
        .with_metrics()
        .await;
    }

    #[tokio::test]
    async fn batch_sender_successful_send_emits_no_metric() {
        async {
            let runtime = TelemetryRuntime::new_for_tracing("test_processor");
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
            let runtime = TelemetryRuntime::new_for_metrics();
            let (sender, receiver) = runtime.batch_message_channel::<&str>(1);

            drop(receiver);
            let result = sender.try_send("message");
            assert!(matches!(result, Err(TrySendError::Other(_))));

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
