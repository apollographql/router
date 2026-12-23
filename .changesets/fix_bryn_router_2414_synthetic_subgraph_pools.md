### The router no longer creates idle subgraph pools for connectors

For each connector in a supergraph, the router also created an HTTP client and a subgraph pool that it never used, alongside the connector source pools that actually send the connector's requests. Those idle pools appeared in the service-pool metrics under names such as `subgraph:users_Query_users_0`. The router no longer creates them, so the `apollo.service_pool.*` metrics report only `subgraph:` pools for GraphQL subgraphs, and `connector_source:` and `connector:` pools for connectors.

Rust plugins and Rhai scripts no longer get a `subgraph_service` call for these connector names. The router never sent a request through these services, so the only thing that changes is code that runs when the hook is called, like a script that logs each subgraph name at startup. Request callbacks are unaffected. Rust plugins that implement `PluginUnstable` still see connector requests in `connector_request_service`.

By [@BrynCooke](https://github.com/BrynCooke) in https://github.com/apollographql/router/pull/11128
