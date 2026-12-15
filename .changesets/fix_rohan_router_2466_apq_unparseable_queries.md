### APQ no longer stores queries that fail to parse ([PR #11102](https://github.com/apollographql/router/pull/11102))

When a client registered an automatic persisted query whose text was not valid GraphQL, the router returned a parse error but still stored the text in the APQ cache, including Redis when configured. Later requests that sent only that hash received the same parse error instead of `PERSISTED_QUERY_NOT_FOUND`.

The router now stores a registered query only if it parses within the configured `limits.router.parser_max_recursion` and `limits.router.parser_max_tokens`. The registering request still returns the parse error, and a later request with only the hash gets `PERSISTED_QUERY_NOT_FOUND`.

By [@rohan-b99](https://github.com/rohan-b99)
