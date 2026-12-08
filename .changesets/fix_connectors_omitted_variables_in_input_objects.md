### Connectors leave out input object fields for omitted variables ([PR #10779](https://github.com/apollographql/router/pull/10779))

When an input object literal in an operation used a variable that the client omitted and the operation declares without a default, connectors set that field to `null` in `$args`. For example, `filters: { inSpace: true, search: $query }` with no value for `$query` became `{"inSpace": true, "search": null}` instead of `{"inSpace": true}`, which matters when `$args.filters` is sent as a request body.

Connectors now leave the field out, following GraphQL input object coercion. An omitted variable inside a list literal still becomes `null`, and an explicit `null` from the client is still passed through.

By [@benjamn](https://github.com/benjamn) in https://github.com/apollographql/router/pull/10779
