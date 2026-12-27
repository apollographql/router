### Requests to unknown paths are no longer counted as GraphQL operations

A request to a path that matches neither `supergraph.path` nor a plugin endpoint gets a plain 404 and is no longer counted in `apollo.router.operations`. These requests also no longer create a router request span, and their responses no longer carry CORS headers. Before, these requests were counted with `http.response.status_code` 404, traced and given CORS headers, but only when no plugin endpoint, such as the health check, listened on the same address as the GraphQL endpoint.

By [@goto-bus-stop](https://github.com/goto-bus-stop)
