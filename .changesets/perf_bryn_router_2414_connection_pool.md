### Stop rejecting client requests when the router's connection queue fills ([PR #10975](https://github.com/apollographql/router/pull/10975))

Every client request queued in a buffer of 50,000 before reaching the router's request pipeline. When the buffer filled, the router answered with a 503 and `REQUEST_CONCURRENCY_LIMITED`, even if no `concurrency_limit` was configured. The buffer reported no metrics.

The router no longer rejects client requests because this queue is full. Each request now takes its own instance of the request pipeline from a pool, and waits if that instance isn't ready yet. A configured `traffic_shaping.router` `concurrency_limit` or `global_rate_limit` still rejects requests over it as before.

A plugin's `router_service` hook still runs once, but the pool copies the service it returns to make each instance. Before, every request shared one copy.

The pool reports `apollo.service_pool.instance.count`, `apollo.service_pool.acquire.duration` and `apollo.service_pool.instance.dropped` with `apollo.service_pool.name` set to `connection`. See [standard instruments](https://www.apollographql.com/docs/graphos/routing/observability/router-telemetry-otel/enabling-telemetry/standard-instruments).

No configuration change is needed.

By [@BrynCooke](https://github.com/BrynCooke) in https://github.com/apollographql/router/pull/10975
