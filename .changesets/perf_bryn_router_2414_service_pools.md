### Stop rejecting subgraph and connector requests when an internal queue fills ([PR #10975](https://github.com/apollographql/router/pull/10975))

With `traffic_shaping` configured for a subgraph or connector source, the router queued that target's requests in a buffer of 50,000. When the buffer filled, the router answered with a 503 and `REQUEST_RATE_LIMITED` (or a rate limited connector error), even if no rate limit was configured or reached. The buffer reported no metrics, so these rejections looked like rate limiting.

The router no longer rejects requests because an internal queue is full. A subgraph or connector request is only rejected with `REQUEST_RATE_LIMITED` when it goes over a configured `global_rate_limit`. Each subgraph's, connector source's and connector's request handling now sits in a pool of instances instead of behind a queue, so concurrent requests don't wait on one another to start.

Other changes operators may notice:

- A subgraph or connector source `global_rate_limit` is now a token bucket. It accepts a burst of `capacity` requests, then one more every `interval` divided by `capacity`. Before, it accepted `capacity` requests in each `interval`, starting a new count when the interval ended.
- New metrics: `apollo.platform.qos.limits.requests` counts requests accepted and rejected by each rate limit, and `apollo.service_pool.instance.count`, `apollo.service_pool.acquire.duration` and `apollo.service_pool.instance.dropped` report each pool. See [standard instruments](https://www.apollographql.com/docs/graphos/routing/observability/router-telemetry-otel/enabling-telemetry/standard-instruments). Every request through a subgraph or connector source `global_rate_limit` also opens an `apollo.qos.rate_limit` span, described in [traffic shaping](https://www.apollographql.com/docs/graphos/routing/performance/traffic-shaping#rate-limiting).
- A plugin's `subgraph_service`, `connector_request_service` and `connector_service` hooks still run once for each subgraph, source or connector, but the pool clones the service each returns to make each instance. The same goes for the service behind each plugin web endpoint. Before, every request shared one copy. A plugin whose service isn't ready now makes requests wait rather than fail.

No configuration change is needed.

By [@BrynCooke](https://github.com/BrynCooke) in https://github.com/apollographql/router/pull/10975
