### APQ stores a registered query only after a 2xx response ([PR #11102](https://github.com/apollographql/router/pull/11102))

When a client registered an automatic persisted query whose text was not valid GraphQL, the router returned a parse error but still stored the text in the APQ cache, including Redis when configured. Later requests that sent only that hash received the same error instead of `PERSISTED_QUERY_NOT_FOUND`.

The router now stores a registered query only when the request that registers it gets a successful (2xx) response. A registration that gets any other status, such as one with a parse or validation error, returns the same response as before and stores nothing. A later request with only its hash gets `PERSISTED_QUERY_NOT_FOUND`, so the client sends the full query again. A 200 response that contains errors still stores the query. This includes operations rejected by demand control or by `authorization.directives.reject_unauthorized`.

The router now sets the `apollo::apq::registered` context key only when it stores the query, after the supergraph stage has responded. Coprocessors and Rhai scripts can read it in the router response stage. The supergraph, execution and subgraph stages no longer see it, so move any logic that reads it there to the router response stage.

By [@rohan-b99](https://github.com/rohan-b99)
