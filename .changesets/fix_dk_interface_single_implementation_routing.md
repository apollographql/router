### Avoid redundant routing options for interfaces with one implementation in a subgraph

When an operation selects a field through an interface that has a single implementation in a subgraph, the incremental query planner now goes directly to that implementation. Previously it also considered going back to the interface field it had just expanded, which added redundant work to query planning.

By [@dariuszkuc](https://github.com/dariuszkuc)
