### Skip subgraph fetches whose selections all share an excluded `@skip`/`@include` condition ([PR #10989](https://github.com/apollographql/router/pull/10989))

When every selection of a subgraph fetch carried the same `@skip(if: $var)` or `@include(if: $var)` but also had other, differing conditions, the query planner did not wrap the fetch in a condition node. Each selection kept its own directive in the subgraph query instead, so the router still called the subgraph even when the shared condition excluded everything in that fetch. This is common when the same field is reached through several fragments gated by the same feature flag.

The planner now hoists the conditions common to all selections of a fetch onto the fetch itself, so the router skips the subgraph call when they exclude the whole fetch, and the redundant per-selection directives are removed from the subgraph query.

By [@theJC](https://github.com/theJC) in https://github.com/apollographql/router/pull/10989
