### The incremental query planner batches fetches that start together

With the incremental query planner, fetches to the same subgraph that can start at the same point in the plan now go out as one subgraph request. The plan lists them as members of one `Flatten` node, each with the paths its response merges at. Fetches gated by `@skip` or `@include` keep their condition nodes: fetches under the same conditions share one `Flatten` inside them, and fetches under different conditions go out as separate requests. A fetch that a deferred block waits on goes out on its own. The router sends the members as one operation, aliasing each member's `_entities` field and root fields so they never collide, and merges each member's part of the response where that fetch's response would have gone. Entity fetches with the same selection share one member that lists all of their paths, so an entity reached at several paths is fetched once. Root fields stay separate members, so each is resolved on its own.

Response data and errors are the same as without batching. Response caching doesn't yet cache a request that carries more than one member. Those requests go to the subgraph uncached.

By [@tninesling](https://github.com/tninesling)
