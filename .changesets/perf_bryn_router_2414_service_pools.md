### Handle subgraph and connector requests in a pool instead of a queue ([PR #10975](https://github.com/apollographql/router/pull/10975))

Requests to each subgraph, connector source and connector used to go through a buffer: a queue served by one worker task, which started them one at a time. Now each one's request handling is kept in a pool of instances. A request takes an idle instance, or makes a new one if none is idle, and returns it once the request is sent, so concurrent requests no longer line up behind a single worker task.

With `traffic_shaping` configured for a subgraph or connector source, requests to it also waited in another queue, which held up to 50,000 requests. When that queue filled, the router answered with a 503 and `REQUEST_RATE_LIMITED` (or a rate limited connector error), even if no rate limit was configured or reached. The queue had no metrics, so these rejections looked like rate limiting. That queue is gone, and so are those 503s.

Removing it also changes what happens to a request when a plugin's `subgraph_service` or `connector_request_service` isn't ready for it (its `poll_ready` returns `Pending`). For a subgraph or source with `traffic_shaping` configured, the request used to wait in that queue with the subgraph's or source's `timeout` already running, so it failed with a `GATEWAY_TIMEOUT` error for that subgraph or connector while the rest of the response still came back. Now that `timeout` starts only once the service is ready. Until then only the router `timeout` (30 seconds by default) limits the wait, and when it fires the client gets a 504 for the whole request, with no data.

Each pool reports three new metrics, `apollo.service_pool.instance.count`, `apollo.service_pool.acquire.duration` and `apollo.service_pool.instance.dropped`, with `apollo.service_pool.name` naming the pool. See [standard instruments](https://www.apollographql.com/docs/graphos/routing/observability/router-telemetry-otel/enabling-telemetry/standard-instruments).

For Rust plugins, each instance in a pool is a copy of the service your `subgraph_service`, `connector_request_service` or `connector_service` hook returned, and the router makes a new copy whenever every existing one is in use. If that service keeps state across requests, such as a counter or a limiter, keep it behind an `Arc` so every copy shares it.

No configuration change is needed.

By [@BrynCooke](https://github.com/BrynCooke) in https://github.com/apollographql/router/pull/10975
