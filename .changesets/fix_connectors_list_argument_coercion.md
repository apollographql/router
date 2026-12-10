### Connectors coerce variables and argument values before building `$args`

Connectors read variable values as the client sent them, without GraphQL input coercion. A single value passed for a list type was not wrapped in a list, so `$ids: [ID]` given `1` reached `$args.ids` as `1` instead of `[1]`. Default values on operation variables were not applied, so `query($id: ID = 1)` without a value for `$id` reached `$args.id` as `null`. An omitted variable used inside an input object literal became `null`, so `filters: { inSpace: true, search: $query }` with no value for `$query` became `{"inSpace": true, "search": null}` instead of `{"inSpace": true}`. Input field defaults were not applied to input object literals, and argument defaults such as `ids: [ID] = 4` were not wrapped in a list.

Connectors now coerce variables against the operation's variable definitions, and argument values and defaults against their types, before building `$args`. Single values are wrapped in a list for each list level, including inside input objects, and variable defaults are applied. An omitted variable with no default leaves the argument unset, so the field's default applies instead of `null`. In an input object literal it leaves the field out, so the input field's default applies if it has one. An omitted variable inside a list literal still becomes `null`, and an explicit `null` from the client is still passed through.

With `strict_variable_validation: measure`, unknown input object fields are dropped from variables before they reach connectors, instead of being forwarded in `$args`.

Coercion rejects two kinds of variable values that router validation accepts. Connector fields given them now return an error instead of calling the connector:

- An integer above 2^53 for a `Float`, such as `9007199254740993`.
- An explicit `null` for a non-null input object field that has a default, such as `{"first": null}` for `input UserInput { first: String! = "F" }`.

By [@dariuszkuc](https://github.com/dariuszkuc) in https://github.com/apollographql/router/pull/10984 and [@benjamn](https://github.com/benjamn) in https://github.com/apollographql/router/pull/10779
