### Send an entity fetch that reads `@fromContext` once per context value

An entity fetch whose entities read different `@fromContext` values no longer has its operation parsed and rewritten per entity on every request. Its entities are grouped by the context values they read, and each group is one `_entities` selection in the subgraph request, aliased `_entities{i}g{g}` and reading its own `$representations{i}g{g}` and context variables. The member's operation is parsed once with the query plan. Each request still tags a copy of it per group and joins the groups into one operation. Entities that read the same values share a group, so each entity is sent once per distinct value rather than once per position in the response.

When every entity reads the same values, the subgraph receives the fetch's own operation, as before.

By [@tninesling](https://github.com/tninesling)
