### Rate limits refill gradually instead of resetting each interval ([PR #10988](https://github.com/apollographql/router/pull/10988))

Every `global_rate_limit` (under `traffic_shaping.router`, `traffic_shaping.all`, `traffic_shaping.subgraphs.<name>` and `traffic_shaping.connector`) now lets through a burst of up to `capacity` requests, then gives back one request every `interval / capacity`. The full allowance used to come back at once when each interval ended. The average rate you configured doesn't change. What changes is how rejections are spread out: with `capacity: 10` and `interval: 5s`, a client that sends 10 requests at once can send an 11th after 500 ms. Before, it got `REQUEST_RATE_LIMITED` until the 5 seconds were up.

If you want smaller bursts at the same rate, divide both values by the same factor. For example, `capacity: 2` with `interval: 1s` has the same rate as `10` per `5s` but allows bursts of only 2.

A `capacity` or `interval` too large or too small for the rate limiter now fails configuration validation, and the error names the key to change.

Each rate-limit check is now counted in the `apollo.platform.qos.limits.requests` metric and recorded as an `apollo.qos.rate_limit` span. The `limit.name` attribute shows which limit was checked: `router`, `subgraph:<name>` or `connector:<subgraph>.<source>`.

By [@te-agql](https://github.com/te-agql) in https://github.com/apollographql/router/pull/10988
