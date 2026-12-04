### `ID` fields are serialized as strings in responses

The router passed `ID` field values through to the client response unchanged, so a subgraph or connector that returned an integer for an `ID` produced a number in the response, and invalid values such as booleans or objects were passed through as well.

`ID` values are now serialized as strings, as the GraphQL specification requires: an integer `1` (or `1.0`) becomes `"1"`. Any other value is replaced with `null` and reported with a `RESPONSE_VALIDATION_FAILED` error, the same way the router already handles invalid `Int`, `Float`, `String` and `Boolean` values.

Clients that read numeric `ID` values, for example ones returned by a connector that maps a numeric REST field to an `ID`, now receive strings.

By [@dariuszkuc](https://github.com/dariuszkuc)
