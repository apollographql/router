### Enforce `@requiresScopes` and `@policy` requirements that aren't lists of lists of strings

The router and composition now correctly handle `@requiresScopes` and `@policy` requirements whose `scopes` or `policies` value isn't written as a list of lists of strings.

GraphQL list input coercion lets a single value stand in for a list, so `scopes: "a"` and `scopes: ["a", "b"]` are valid values for an argument of type `[[Scope!]!]!`. `Scope` and `Policy` are also custom scalars, so values that aren't strings, such as an unquoted `admin`, can be valid too. Composition could write such values to the supergraph schema, mishandle them when merging requirements, or skip them when checking transitive access control. The router ignored any value that wasn't a list of lists, and any scope or policy that wasn't a string. Each of these could result in unauthorized access to protected data.

The router now:

- Applies list input coercion when it reads these arguments. `"a"` is enforced as `[["a"]]`, and `["a", "b"]` as `[["a"], ["b"]]`, which requires `a` **OR** `b`. To require both, write `[["a", "b"]]`. **Before, the router ignored values that weren't already nested under two lists, so a requirement with no inner lists was met by every request.**
- Denies access through any inner list that contains something other than a string, such as `[[admin]]`, `[[1]]`, or `[[["admin"]]]`, unless another inner list of the requirement is met. **Before, the router ignored values that weren't strings, so an inner list with no strings was met by every request.**

Composition now:

- Coerces the values of `scopes` and `policies` before using them, and reports an `IMPLICITLY_COERCED_ACCESS_CONTROL_ARGUMENT` hint for each value it coerces.
- Reports a `NON_STRING_AUTH_REQUIREMENT` error for a scope or policy that isn't a string.

**Schemas that composed before may now fail to compose.** Composition can fail with that error, and can now report `MISSING_TRANSITIVE_AUTH_REQUIREMENTS` where it previously missed a requirement.

**Upgrading the router alone doesn't fix every supergraph that's already composed.** Recompose your supergraph if a `scopes` or `policies` value that isn't a list of lists is applied to any of the following:

- A type or field that has the same directive with a different value in another subgraph.
- An object type that implements an interface, or a field of such a type, where another implementation of that interface has the same directive with a different value.
- A field of an `@interfaceObject` type, where an implementing type has the same field with the same directive and a different value.
- A field that another field reads through `@requires` or `@fromContext`.

Also recompose, after correcting the values, if any scope or policy isn't a quoted string. The router denies access through such values until you do.

See the composition changelog for details.

By [@sachindshinde](https://github.com/sachindshinde)
