### Connectors accept integer arguments above Int32 max for `ID` and custom scalars

A connector field with an `ID` argument failed with "Failed to parse int" when the query passed an unquoted integer above 2,147,483,647 (for example `f(id: 3000217077)`). Integer literals were converted to 32-bit integers, a limit that only applies to `Int`. The same failure affected custom scalars given large integers.

Integer literals now accept any value that fits in a 64-bit signed or unsigned integer, so these values reach the connector as numbers, the same as when they are passed through a variable. Larger literals still fail with "Failed to parse int" instead of losing precision.

By [@dariuszkuc](https://github.com/dariuszkuc) in https://github.com/apollographql/router/pull/10982
