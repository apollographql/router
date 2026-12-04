### Connectors accept integer arguments above Int32 max for `ID` and custom scalars

A connector field with an `ID` argument failed with "Failed to parse int" when the query passed an unquoted integer above 2,147,483,647 (for example `f(id: 3000217077)`). Integer literals were converted to 32-bit integers, a limit that only applies to `Int`. The same failure affected custom scalars given large integers.

Integer literals are no longer limited to 32 bits, so these values reach the connector as numbers, the same as when they are passed through a variable.

By [@dariuszkuc](https://github.com/dariuszkuc) in https://github.com/apollographql/router/pull/10982
