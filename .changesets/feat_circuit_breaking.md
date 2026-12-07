### Add native circuit breaking for subgraphs and connectors ([PR #10300](https://github.com/apollographql/router/pull/10300))

The router can now stop sending requests to a subgraph or connector source that is failing, and start again once it recovers. Add a `circuit_breaker` section to turn it on:

```yaml title="router.yaml"
circuit_breaker:
  all: # every subgraph
    failure_rate_threshold: 0.5 # open once half of the window fails
    window_size: 100 # over the last 100 requests
    min_requests: 10 # once at least 10 have been seen
    open_duration: 30s # then let trial requests through
    consecutive_failures: 5 # or after 5 failures in a row
  subgraphs: # replaces `all` for these subgraphs
    products:
      consecutive_failures: 2
  connector:
    all: # every connector source
      open_duration: 10s
    sources: # keyed by `<subgraph name>.<source name>`
      products.api:
        window_size: 500
```

`circuit_breaker: {}` protects every subgraph and connector source with the defaults in the [options table](https://www.apollographql.com/docs/graphos/routing/performance/circuit-breaking#options). A block under `subgraphs` or `connector.sources` replaces `all` for its target: options it leaves out take their defaults, not the values in `all`. `enabled: false` turns off the whole section or a single block. Invalid options stop the router from starting and name the key at fault.

`5xx` and `429` responses, errors and timeouts count as failures. Set `max_sample_age` so a rarely called target doesn't open on old failures. While a circuit is open, fetches to its target fail at once with `REQUEST_CIRCUIT_BREAKER_OPEN`. After `open_duration`, the circuit lets `recovery.trials` requests through and closes or opens again depending on how they do. An optional `recovery.ramp`, starting at the same time, lets traffic back gradually, in steps. Batched subgraph fetches and mapping-only connectors bypass the circuit.

With `mode: measure`, a circuit sends every request on and counts the ones it would have turned away, so you can try settings on live traffic.

Circuits keep their state when the router reloads its schema, configuration or license. A reload that changes a target's options, other than `mode`, closes its circuit and logs `circuit breaker reset because its settings changed`. During an incident, switch to `mode: measure` instead of changing thresholds.

Each circuit reports its state through `apollo.qos.circuit_breaker.state`, and its traffic through the `apollo.qos.circuit_breaker.requests` and `apollo.qos.circuit_breaker.transitions` counters, by circuit name and `apollo.qos.circuit_breaker.mode`. Requests a ramp holds back have the status `throttled`.

[Circuit breaking](https://www.apollographql.com/docs/graphos/routing/performance/circuit-breaking) covers what counts as a failure, how circuits interact with traffic shaping, coprocessors and the response cache, and every option.

By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/10300
