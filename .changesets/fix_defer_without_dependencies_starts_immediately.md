### Start deferred fetches that do not depend on the primary response right away ([PR #PR_NUMBER](https://github.com/apollographql/router/pull/PR_NUMBER))

A deferred block whose fetches do not use the data of any primary fetch (`Deferred(depends: [])` in the query plan, such as a `@defer` on root fields served by another subgraph) waited for the whole primary response before sending its subgraph requests. With a slow primary fetch, the deferred data then arrived later than it would have without `@defer`.

These deferred fetches now start as soon as the request is executed, in parallel with the primary fetches. Nothing else changes for the client: the deferred data is still sent as its own incremental payload, with its path and label, after the primary payload.

By [@TylerBloom](https://github.com/TylerBloom) in https://github.com/apollographql/router/pull/PR_NUMBER
