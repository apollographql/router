### Connector source header rules build on `connector.all` instead of the subgraph-wide `all` rules ([PR #10939](https://github.com/apollographql/router/pull/10939))

When a connector source had its own entry under `headers.connector.sources`, the router combined that entry with the subgraph-wide `headers.all` rules instead of the `headers.connector.all` rules. As a result, that source dropped every `connector.all` rule and received headers configured for subgraphs instead.

Source entries now extend `headers.connector.all`, the same rules that sources without their own entry already use. If you relied on `headers.all` rules reaching a connector source that has its own entry, add those rules to `headers.connector.all` or to the source entry.

By [@dariuszkuc](https://github.com/dariuszkuc) in https://github.com/apollographql/router/pull/10939
