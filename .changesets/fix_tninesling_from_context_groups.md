### Send an entity fetch that reads `@fromContext` once per context value

An entity fetch whose entities read different `@fromContext` values no longer gets its operation rewritten on every request. Its entities are grouped by the context values they read, and each group is one `_entities` selection in the subgraph request, aliased `_entities{i}g{g}` and reading its own `$representations{i}g{g}` and context variables. The member's part of the operation is prepared with the query plan, and each request makes a copy of it per group. Entities that read the same values share a group, so each entity is sent once per distinct value rather than once per position in the response.

When every entity reads the same values, the subgraph receives the fetch's own operation, as before.

Response caching now caches these fetches instead of passing them through. Each group is looked up and stored as the fetch it would be on its own, with its context values in the cache key, so an entity cached under one context value is never served for another.

By [@tninesling](https://github.com/tninesling)
