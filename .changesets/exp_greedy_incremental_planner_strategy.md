### Add a greedy strategy to the incremental query planner

The incremental query planner has a new `strategy` option. With `strategy: greedy`, it plans each operation in a single pass with no search: every field stays in the subgraph that fetched its parent object when it can, and otherwise goes to the subgraph that can have it ready in the fewest fetch steps, preferring one the plan already fetches from at that place in the response. Options are ranked without being tried, so planning is fast and does not depend on the fuel budget. An operation the pass cannot plan is planned by the existing beam search instead. When the router cancels planning, the pass stops promptly, including in long stretches of the operation that leave it no choice to make.

```yaml
supergraph:
  query_planning:
    incremental_planner:
      enabled: true
      strategy: greedy
```

With the greedy strategy, the plan runs in steps, and entity fetches to the same subgraph that run at the same step are sent as one request: an `EntityBatch` query plan node, whose operation has one aliased `_entities` field per distinct ask. Fetches that ask the same of the same kind of entity, at the same place or at different ones, share one field, so an entity that is at several places is looked up once. A fetch that runs under an `@skip` or `@include` condition is batched too, and sends nothing when its condition does not hold. Fetches that use fragments from `generate_query_fragments` are batched too, with clashing fragment names renamed. Each fetch's entities and errors are merged into the response exactly as if it had been sent on its own. The response cache does not cache these requests.

A fetch can run at any step between the fetches it depends on and the fetches that depend on it. The `merge` option picks one: `slack` (the default) moves entity fetches to the same subgraph onto the same step where it can, so more of them are batched, without adding steps to the plan; `asap` runs every fetch at the first step it can.

The default, `strategy: bulb`, keeps the existing behavior.
