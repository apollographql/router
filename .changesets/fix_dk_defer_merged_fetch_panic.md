### Don't panic when planning `@skip`/`@include` inside `@defer`

Some operations with `@skip` or `@include` inside a `@defer` made query planning panic with "Root nodes should have no remaining nodes unhandled", for example:

```graphql
query($s: Boolean!) { ...D @defer }
fragment D on Query { ...Q @skip(if: $s) }
fragment Q on Query { t { e { a c } } }
```

This happened when the planner merged two deferred fetches to the same subgraph and the merged fetch depended on fetches both inside and outside the deferred part. These operations now plan normally.

By [@dariuszkuc](https://github.com/dariuszkuc)
