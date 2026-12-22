### Report unreachable fields of interfaces without implementations during composition

Composition now reports a `SATISFIABILITY_ERROR` when a field of an interface that no type implements can't be resolved from everywhere the interface is returned. Previously such a supergraph composed, and the router failed to plan any operation that selected the field.

This happens when an `@interfaceObject` returns the interface, and the field is defined only in another subgraph that can't resolve the interface as an entity. Interfaces without implementations are still valid, and compose as long as their fields are reachable.

By [@dariuszkuc](https://github.com/dariuszkuc)
