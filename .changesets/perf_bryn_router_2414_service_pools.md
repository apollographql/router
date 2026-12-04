### Stop rejecting subgraph requests when an internal queue fills ([PR #10975](https://github.com/apollographql/router/pull/10975))

With `traffic_shaping` configured for a subgraph or connector source, the router queued that target's requests in a buffer of 50,000. When the buffer filled, the router answered with a 503 and `REQUEST_RATE_LIMITED`, even if no rate limit was configured or reached. The buffer reported no metrics, so these rejections looked like rate limiting.

The router no longer rejects requests because an internal queue is full. A subgraph or connector request is only rejected with `REQUEST_RATE_LIMITED` when it goes over a configured `global_rate_limit`. Each subgraph's request handling now sits in a pool of instances instead of behind a queue, so concurrent requests don't wait on one another to start.

Other changes operators may notice:

- A subgraph or connector source `global_rate_limit` is now a token bucket. It accepts a burst of `capacity` requests, then one more every `interval` divided by `capacity`. Before, it accepted `capacity` requests in each `interval`, starting a new count when the interval ended.
- New metrics: `apollo.platform.qos.limits.requests` counts requests accepted and rejected by each rate limit, and `apollo.service_pool.instance.count`, `apollo.service_pool.acquire.duration` and `apollo.service_pool.instance.dropped` report each subgraph's pool. See [standard instruments](https://www.apollographql.com/docs/graphos/routing/observability/router-telemetry-otel/enabling-telemetry/standard-instruments).
- A plugin's `subgraph_service` hook still runs once for each subgraph, but the pool clones the service it returns to make each instance. Before, every request shared one copy. A plugin whose service isn't ready now makes requests to that subgraph wait rather than fail.

No configuration change is needed.

By [@BrynCooke](https://github.com/BrynCooke) in https://github.com/apollographql/router/pull/10975
