### The incremental query planner batches fetches to one subgraph

With the incremental query planner, fetches to one subgraph that can run at the same point go out as one request: a `Flatten` node with a member per fetch. A fetch can also wait for a later batch to its subgraph when that doesn't delay anything that depends on it. Fetches under different `@skip`/`@include` conditions, or that a deferred block waits on, still go out separately. Mutation root fields and connectors never batch. Entity fetches with the same selection share one member across their paths.

Responses are unchanged. Response caching doesn't cache requests with more than one member yet.

By [@tninesling](https://github.com/tninesling)
