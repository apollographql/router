### APQ stores a registered query only if it parses and validates ([PR #11102](https://github.com/apollographql/router/pull/11102))

When a client registered an automatic persisted query whose text was not valid GraphQL, the router returned a parse error but still stored the text in the APQ cache, including Redis when configured. Later requests that sent only that hash received the same error instead of `PERSISTED_QUERY_NOT_FOUND`.

The router now stores a registered query only after it parses and passes validation against the supergraph schema. A registration that fails either check returns the same error as before, and a later request with only its hash gets `PERSISTED_QUERY_NOT_FOUND`, so the client sends the full query again. The `apollo::apq::registered` context key, which coprocessors and Rhai scripts can read, is now set only when the query was stored.

By [@rohan-b99](https://github.com/rohan-b99)
