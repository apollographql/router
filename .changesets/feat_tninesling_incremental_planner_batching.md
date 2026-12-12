### The incremental query planner batches fetches that start together

With the incremental query planner, fetches to one subgraph that can start together go out as one request: a `Flatten` node with a member per fetch. Fetches under different `@skip`/`@include` conditions, or that a deferred block waits on, still go out separately. Entity fetches with the same selection share one member across their paths.

Responses are unchanged. Response caching doesn't cache requests with more than one member yet.

By [@tninesling](https://github.com/tninesling)
