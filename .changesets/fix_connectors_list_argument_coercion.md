### Connectors coerce variables before building `$args`

Connectors read variable values as the client sent them, without GraphQL input coercion. A single value passed for a list type was not wrapped in a list, so `$ids: [ID]` given `1` reached `$args.ids` as `1` instead of `[1]`. Default values on operation variables were not applied, so `query($id: ID = 1)` without a value for `$id` reached `$args.id` as `null`. An omitted variable used inside an input object literal became `null`, so `filters: { inSpace: true, search: $query }` with no value for `$query` became `{"inSpace": true, "search": null}` instead of `{"inSpace": true}`.

Connectors now coerce variables against the operation's variable definitions before building `$args`. Single values are wrapped in a list for each list level of the variable type, including inside input objects, and variable defaults are applied. An omitted variable with no default leaves the argument unset, so the field's default applies instead of `null`, and leaves its field out of an input object literal. An omitted variable inside a list literal still becomes `null`, and an explicit `null` from the client is still passed through. Inline values were already coerced.

With `strict_variable_validation: measure`, unknown input object fields are dropped from variables before they reach connectors, instead of being forwarded in `$args`.

By [@dariuszkuc](https://github.com/dariuszkuc) in https://github.com/apollographql/router/pull/10984 and [@benjamn](https://github.com/benjamn) in https://github.com/apollographql/router/pull/10779
