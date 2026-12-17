### Stop rejecting subgraph requests when an internal queue fills ([PR #10975](https://github.com/apollographql/router/pull/10975))

With `traffic_shaping` configured for a subgraph or connector source, the router queued that target's requests in a buffer of 50,000. When the buffer filled, the router answered with a 503 and `REQUEST_RATE_LIMITED`, even if no rate limit was configured or reached. The buffer reported no metrics, so these rejections looked like rate limiting.

The router no longer rejects requests because an internal queue is full. Each subgraph's request handling now sits in a pool of instances instead of behind a queue, so concurrent requests don't wait on one another to start.

Other changes operators may notice:

- New metrics: `apollo.service_pool.instance.count`, `apollo.service_pool.acquire.duration` and `apollo.service_pool.instance.dropped` report each subgraph's pool. See [standard instruments](https://www.apollographql.com/docs/graphos/routing/observability/router-telemetry-otel/enabling-telemetry/standard-instruments).
- A plugin's `subgraph_service` hook still runs once for each subgraph, but the router now copies the service it returns, once for each concurrent request. If your plugin's service keeps state across requests, such as a counter or a limiter, keep it behind an `Arc` so that every copy shares it.

No configuration change is needed.

By [@BrynCooke](https://github.com/BrynCooke) in https://github.com/apollographql/router/pull/10975
