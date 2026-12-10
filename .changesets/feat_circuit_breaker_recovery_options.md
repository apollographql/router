### Circuit breakers can test recovery with several requests, ramp traffic back up and run in measure mode ([PR #10988](https://github.com/apollographql/router/pull/10988))

The `circuit_breaker` options gain the settings that apollo-qos 0.11.0 added. Each one can be set in `all`, in a named subgraph's block, in `connector.all` or in a named connector source's block, and each defaults to the behavior the circuit breaker already had:

- `mode: measure` forwards every request and only counts the ones an enforcing circuit would have turned away, so you can try thresholds on live traffic before the circuit sheds any of it.
- `recovery.trials` lets several trial requests through after `open_duration` instead of one, and `recovery.failure_rate_threshold` sets how many of them must fail to open the circuit again.
- `recovery.ramp` lets traffic back in a step at a time, for example `steps: [0.05, 0.25, 1.0]` with `step_duration: 30s`.
- `max_sample_age` stops counting outcomes older than the duration you set, which suits a target the router calls only a few times an hour.

The `apollo.qos.circuit_breaker.requests`, `apollo.qos.circuit_breaker.state` and `apollo.qos.circuit_breaker.transitions` metrics and the `apollo.qos.circuit_breaker` span now carry `apollo.qos.circuit_breaker.mode`, `enforce` or `measure`. A request that a ramp holds back is counted with the new `throttled` status. It gets the same `REQUEST_CIRCUIT_BREAKER_OPEN` error as a request turned away by an open circuit, as does a request that arrives while every trial slot is in use.

The `apollo.router.config.circuit_breaker` gauge reports whether any block sets `mode: measure`, `max_sample_age`, `recovery.trials`, `recovery.failure_rate_threshold` or `recovery.ramp`.

By [@te-agql](https://github.com/te-agql) in https://github.com/apollographql/router/pull/10988
