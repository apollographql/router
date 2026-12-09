use opentelemetry::KeyValue;
use opentelemetry::metrics::Counter;
use opentelemetry::metrics::Histogram;
use opentelemetry::metrics::MeterProvider as _;

use crate::plugins::batching::config::BatchingMode;

/// Instruments emitted by the split and join layers.
pub(super) struct BatchMetrics {
    /// `apollo.router.operations.batching.size`
    size: Histogram<u64>,
    /// `apollo.router.operations.batching`
    requests: Counter<u64>,
}

impl BatchMetrics {
    /// Create the batching instruments.
    pub(super) fn new() -> Self {
        let meter = crate::metrics::meter_provider().meter("apollo/router");
        Self {
            size: meter
                .u64_histogram("apollo.router.operations.batching.size")
                .with_description("Number of queries contained within each query batch")
                .build(),
            requests: meter
                .u64_counter("apollo.router.operations.batching")
                .with_description("Total requests with batched operations")
                .build(),
        }
    }

    /// Record a batch of `batch_size` operations received by the router.
    pub(super) fn record_received(&self, mode: &BatchingMode, batch_size: usize) {
        self.record(batch_size, &[KeyValue::new("mode", mode.to_string())]);
    }

    /// Record a batch of `batch_size` requests sent to `subgraph`.
    pub(super) fn record_sent(
        &self,
        mode: &BatchingMode,
        batch_size: usize,
        subgraph: &str,
        source: BatchSource,
    ) {
        self.record(
            batch_size,
            &[
                KeyValue::new("mode", mode.to_string()),
                KeyValue::new("subgraph", subgraph.to_string()),
                KeyValue::new("source", source.as_str()),
            ],
        );
    }

    fn record(&self, batch_size: usize, attributes: &[KeyValue]) {
        self.size.record(batch_size as u64, attributes);
        self.requests.add(1, attributes);
    }
}

/// What made a batch of subgraph requests, so a client's batches can be told apart from the
/// query plan's.
#[derive(Clone, Copy, Debug)]
pub(super) enum BatchSource {
    Client,
    QueryPlan,
}

impl BatchSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::Client => "client",
            Self::QueryPlan => "query_plan",
        }
    }
}
