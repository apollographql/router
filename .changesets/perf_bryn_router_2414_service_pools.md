### Improve the performance of subgraph and connector requests ([PR #10975](https://github.com/apollographql/router/pull/10975))

The router now sends requests to subgraphs and connectors with less overhead, which improves its performance under load. No configuration change is needed.

If you write Rust plugins, the router may now make copies of the service that your `subgraph_service`, `connector_request_service` or `connector_service` hook returns. If that service keeps state across requests, such as a counter, keep it behind an `Arc` so that every copy shares it.

By [@BrynCooke](https://github.com/BrynCooke) in https://github.com/apollographql/router/pull/10975
