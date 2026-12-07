### Traffic-shaping rate limits refill gradually ([PR #10988](https://github.com/apollographql/router/pull/10988))

Router, subgraph, and connector-source `global_rate_limit` settings now use token buckets. Each bucket starts with `capacity` slots and refills one slot every `interval / capacity`, rounded up to a whole nanosecond. For example, a burst of 10 requests on a `10 / 5s` limit can be followed by one more request after 500 ms. Each subgraph and connector source has its own allowance, and a successful configuration or schema reload starts fresh buckets.

Existing settings keep their YAML shape and rate-limit error codes. Capacity must fit in a positive 32-bit unsigned integer, and the interval must allow at least 1 ns per slot. The rounded full-bucket duration must be at most 9,223,372,036,854,775,807 ns. If a setting falls outside these bounds, update the value identified by configuration validation.

Rate checks emit the `apollo.platform.qos.limits.requests` counter and `apollo.qos.rate_limit` span with labels for the router, subgraph, or connector source.

By [@te-agql](https://github.com/te-agql) in https://github.com/apollographql/router/pull/10988
