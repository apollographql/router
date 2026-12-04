### Entity connectors coerce `$args` from representations to the argument types

A connector with `entity: true` takes its `$args` from the entity representations, which hold key values as the fetch that produced them returned them. When another connector returned a numeric `id` for an `ID` field, the entity connector received `$args.id` as a number.

These arguments are now coerced to the connector field's argument types, the same way query arguments are, so an integer `ID` reaches the connector as a string.

By [@dariuszkuc](https://github.com/dariuszkuc)
