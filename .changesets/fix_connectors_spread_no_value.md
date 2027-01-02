### Connector spreads of a path with no value no longer report an error

A `...` spread whose path produces no value, without an error of its own, now
contributes nothing to the result instead of reporting `Inlined path produced
no value`. This applies in every `connect` spec version, to any path that can
legitimately produce no value:

```graphql
id ... items->first
id ... items->find(@.primary)
id ... isFeatured->ifThen({ badge: "featured" })
```

With an empty `items`, no primary item, or `isFeatured: false`, each of these
now produces just `{ id }`. Before this change, the first two produced the same
value but also reported the error.

A spread whose path itself reports an error, like a missing property
(`... missing.field`) or `->get` with an index out of bounds, still reports
`Inlined path produced no value` after that error.

By [@benjamn](https://github.com/benjamn) in https://github.com/apollographql/router/pull/9970
