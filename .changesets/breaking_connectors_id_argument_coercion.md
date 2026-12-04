### Connectors coerce `ID` arguments to strings

A connector field with an `ID` argument failed with "Failed to parse int" when the query passed an unquoted integer above 2,147,483,647 (for example `f(id: 3000217077)`). Integer arguments were converted to 32-bit integers, a limit that only applies to `Int`. The same failure affected custom scalars given large integers.

Connectors now coerce `$args` to the declared argument types, the way a GraphQL server coerces arguments before running a resolver. An integer given for an `ID`, inline or through a variable and including inside input objects and lists, now reaches the connector as a string. Custom scalars accept integers of any size and keep them as numbers.

If a connector sends an `ID` argument in a JSON request body (for example `body: "id: $args.id"`) and receives it as an integer, the body now contains `"id": "123"` instead of `"id": 123`. URL templates render the same value either way. To keep sending a number, convert it in the mapping, for example `body: "id: $args.id->parseInt"`.

By [@dariuszkuc](https://github.com/dariuszkuc)
