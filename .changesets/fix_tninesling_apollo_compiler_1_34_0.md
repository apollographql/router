### Update apollo-compiler to 1.34.0 ([PR #PULL_NUMBER](https://github.com/apollographql/router/pull/PULL_NUMBER))

This picks up [apollo-compiler 1.33.3](https://github.com/apollographql/apollo-rs/releases/tag/apollo-compiler%401.33.3) and [1.34.0](https://github.com/apollographql/apollo-rs/releases/tag/apollo-compiler%401.34.0). 1.34.0 enforces several validation rules from the GraphQL spec that were not checked before, so some operations that the router accepted are now rejected with `GRAPHQL_VALIDATION_FAILED`:

- An input object value that provides the same field more than once, such as `{ f(o: { a: 1, a: 2 }) }`.
- Fields with the same response name whose list arguments have different lengths, such as `{ f(a: [1]) f(a: [1, 2]) }`.
- A nullable variable with a `null` default used where a non-null value is required, such as `query ($v: Int = null) { g(x: $v) }` with `x: Int!`.
- A nullable variable inside a list or input object where a non-null value is required, such as `list(x: [$v])` with `$v: Int` and `x: [Int!]`.

Supergraph schemas that provide the same input object field more than once in a directive argument are also rejected.

Variable usage errors now point at the variable (`$v`) instead of the whole argument (`x: $v`). Variable coercion copies nested input objects once instead of once per nesting level.

By [@tninesling](https://github.com/tninesling) in https://github.com/apollographql/router/pull/PULL_NUMBER
