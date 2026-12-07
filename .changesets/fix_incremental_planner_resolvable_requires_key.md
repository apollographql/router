### Use only resolvable keys when a `@requires` fetch re-enters a subgraph

When a field with `@requires` is fetched after the fields it requires, the incremental query planner re-enters the subgraph with one of the entity's `@key`s. It could pick a key declared with `resolvable: false`, which the subgraph cannot resolve entities from, so the fetch returned no entity. It now only considers resolvable keys.
