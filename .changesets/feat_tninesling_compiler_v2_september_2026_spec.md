### Support the GraphQL September 2026 specification ([PR #10981](https://github.com/apollographql/router/pull/10981))

The router now uses `apollo-compiler` 2.0.0-beta.2, which implements the GraphQL September 2026 specification:

- Operations may contain empty selection sets, such as `product {}`. The field resolves to `{}` when present and `null` otherwise. Subgraphs never receive an empty selection set.
- Directive definitions accept directives, including `@deprecated`. Introspection adds `__Schema.directives(includeDeprecated:)`, `__Directive.isDeprecated`, `__Directive.deprecationReason`, and the `DIRECTIVE_DEFINITION` location.

By [@tninesling](https://github.com/tninesling) in https://github.com/apollographql/router/pull/10981
