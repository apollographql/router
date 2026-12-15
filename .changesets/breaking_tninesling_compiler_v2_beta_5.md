### Update apollo-compiler to 2.0.0-beta.5 ([PR #11089](https://github.com/apollographql/router/pull/11089))

This picks up [apollo-compiler 2.0.0-beta.4](https://github.com/apollographql/apollo-rs/releases/tag/apollo-compiler%402.0.0-beta.4) and [2.0.0-beta.5](https://github.com/apollographql/apollo-rs/releases/tag/apollo-compiler%402.0.0-beta.5).

Supergraph and subgraph schemas whose input object default values form a cycle are now rejected. This implements the spec's [`InputObjectDefaultValueHasCycle()`](https://spec.graphql.org/September2026/#InputObjectDefaultValueHasCycle()) rule. For example, `input A { a: A = {} }` is invalid, because applying the default for `a` requires the default for `a` again. Schemas that provide the same input object field more than once in a default value, such as `input D { a: In = { x: 1, x: 2 } }`, are also rejected. Setting `supergraph.validate_default_values: false` disables both checks. Supergraphs that provide the same input object field more than once in a directive argument are rejected regardless of that setting.

Several validation rules that were not checked before are now enforced, so some operations that the router accepted, including already registered persisted queries, are rejected with `GRAPHQL_VALIDATION_FAILED`:

- An input object value that provides the same field more than once, such as `{ f(o: { a: 1, a: 2 }) }`.
- Fields with the same response name whose list arguments have different lengths, such as `{ f(a: [1]) f(a: [1, 2]) }`.
- A nullable variable with a `null` default used where a non-null value is required, such as `query ($v: Int = null) { g(x: $v) }` with `x: Int!`.
- A nullable variable inside a list or input object where a non-null value is required, such as `list(x: [$v])` with `$v: Int` and `x: [Int!]`.
- An undefined variable inside an object value passed to a custom scalar, such as `{ s(a: { x: $u }) }`.

Subscriptions that select the same root field more than once under one response name are now accepted.

For introspection and connector requests, variable coercion returns an error for input values nested more than 128 levels deep. Variable usage errors now point at the variable (`$v`) instead of the whole argument (`x: $v`).

By [@tninesling](https://github.com/tninesling) in https://github.com/apollographql/router/pull/11089
