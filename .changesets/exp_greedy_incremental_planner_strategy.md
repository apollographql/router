### Add a greedy strategy to the incremental query planner

The incremental query planner has a new `strategy` option. With `strategy: greedy`, it plans each operation in a single pass with no search: every field stays in the subgraph that fetched its parent object when it can, and otherwise goes to the subgraph that can have it ready in the fewest fetch steps, preferring one the plan already fetches from at that place in the response. Options are ranked without being tried, so planning is fast and does not depend on the fuel budget. An operation the pass cannot plan is planned by the existing beam search instead.

```yaml
supergraph:
  query_planning:
    incremental_planner:
      enabled: true
      strategy: greedy
```

With the greedy strategy, entity fetches to the same subgraph that run at the same time are sent as one request: an `EntityBatch` query plan node, whose operation has one aliased `_entities` field per fetch. Each fetch's entities and errors are merged into the response exactly as if it had been sent on its own. The response cache does not cache these requests.

The default, `strategy: bulb`, keeps the existing behavior.
