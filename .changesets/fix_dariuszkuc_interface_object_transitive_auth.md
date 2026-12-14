### Verify transitive access control on each implementation of an `@interfaceObject` field

Composition now correctly enforces transitive access control requirements on `@interfaceObject` fields that use `@requires` or `@fromContext`.

Composition checked these fields only against the access control requirements of the interface, which can come from some of its implementations. When an implementation exposed the field with fewer requirements than the data the field depends on, composition still succeeded, which could result in unauthorized access to protected data.

Composition now also checks the field on each implementation and reports `MISSING_TRANSITIVE_AUTH_REQUIREMENTS` for each implementation that fails, naming the `@interfaceObject` field and the implementation, such as `Field "Node.leaked" (via implementation "PublicUser")`. To fix the error, add the required `@authenticated`, `@requiresScopes`, or `@policy` directives to the `@interfaceObject` field or to the implementation types.

**Schemas that composed before may now fail with this error. The check runs only during composition, so recompose your supergraph to get the fix. Upgrading the router alone doesn't fix a supergraph that's already composed.**

Composition also no longer rejects some valid schemas whose `@requires` selection uses a type condition on an interface that the type implements, such as `... on I { x }` where `I`'s access control comes from another implementation. Composition now checks the fields that the condition selects on the type itself.

By [@dariuszkuc](https://github.com/dariuszkuc)
