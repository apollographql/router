### Replace public connector transport fields with accessors ([PR #10414](https://github.com/apollographql/router/pull/10414))

The connector request and response types that `PluginUnstable::connector_request_service` passes to a plugin no longer expose their transport state as public fields. Their types came from `apollo-federation`, which does not follow semver, so a plugin had to depend on that crate at the router's exact version. The same reads and rewrites are now available through accessors in `apollo_router::services::connector::request_service`:

| Removed | Released in | Use instead |
|---|---|---|
| `Request.transport_request` | 2.19.0, `v3.0.0-preview.1` | `Request::http_request()` / `http_request_mut()` |
| `Response.transport_outcome` and `pub enum TransportOutcome` | 2.19.0 | `Response::transport_status()` / `set_transport_status()`, `transport_headers()` / `transport_headers_mut()`, `transport_error()` |
| `Response.transport_result` | `v3.0.0-preview.1` | The same `Response` accessors |

`http_request()` and `http_request_mut()` return `None` for a mapping-only connector, which makes no HTTP request. The `Response` readers return `None`, and `set_transport_status()` returns `false`, when there is no HTTP response: a mapping-only connector, or a call that failed at the transport level. `transport_error()` returns the error in that second case.

The `Error` and `RuntimeError` types these accessors return are re-exported from `request_service`, so a plugin no longer needs to depend on `apollo-federation`.

By [@benjamn](https://github.com/benjamn) in https://github.com/apollographql/router/pull/10414
