### The router no longer creates idle subgraph pools for connectors

For each connector in a supergraph, the router also created an HTTP client and a subgraph pool that it never used, alongside the connector source pools that actually send the connector's requests. Those idle pools appeared in the service-pool metrics under names such as `subgraph:users_Query_users_0`. The router no longer creates them, so the `apollo.service_pool.*` metrics report only `subgraph:` pools for GraphQL subgraphs, and `connector_source:` and `connector:` pools for connectors.

If you write Rust plugins, your `subgraph_service` hook is no longer called for these connector names. Connector requests still go through your `connector_request_service` hook.

By [@BrynCooke](https://github.com/BrynCooke) in https://github.com/apollographql/router/pull/11128
