### `ID` fields are serialized as strings in responses ([PR #10985](https://github.com/apollographql/router/pull/10985))

The router passed `ID` field values through to the client response unchanged, so a subgraph or connector that returned an integer for an `ID` produced a number in the response, and invalid values such as booleans or objects were passed through as well.

`ID` values are now serialized as strings, as the GraphQL specification requires: an integer `1` (or `1.0`) becomes `"1"`. Any other value is replaced with `null`, the same way the router already handles invalid `Int`, `Float`, `String` and `Boolean` values. This includes numbers written as floats at or above 2^53, because their digits may have been rounded when the router parsed the response. On a non-null field the null propagates to the nearest nullable parent, and a `RESPONSE_VALIDATION_FAILED` error is added to the response only when `supergraph.enable_result_coercion_errors` is enabled. We recommend enabling it while upgrading, so that replaced values are visible.

Clients that read numeric `ID` values, for example ones returned by a connector that maps a numeric REST field to an `ID`, now receive strings. So do Rust plugins, Rhai scripts and coprocessors at the execution, supergraph and router response stages, and the supergraph `response_data` telemetry selector.

A custom scalar named `Id` used to be validated like an `ID`. It is now passed through unchanged, like any other custom scalar.

By [@dariuszkuc](https://github.com/dariuszkuc) in https://github.com/apollographql/router/pull/10985
