### Count HTTP/2 connections the router closes with an error

The router now records `apollo.router.server.connection.errors`, a counter of client HTTP/2 connections it closed with an HTTP/2 error code, including during a graceful shutdown. The `error.type` attribute holds the error code, such as `ENHANCE_YOUR_CALM` or `PROTOCOL_ERROR`. `network.protocol.name` and `network.protocol.version` (`http` and `2`) identify the protocol, and `server.address` and `server.port` identify the listener. Requests still in progress on a closed connection may get no response, or only part of one. Not counted: connections the client closes, connections where the client sent its own error code before the router closed them, network errors, and connections closed cleanly by a graceful shutdown.

When a request's header list is far over `limits.router.http2_max_headers_list_bytes`, the router closes the connection without an HTTP response, so the request never appears in `http.server.request.duration` or traces. These closes are now counted with `error.type` set to `ENHANCE_YOUR_CALM`. See [Standard instruments](https://www.apollographql.com/docs/graphos/routing/observability/router-telemetry-otel/enabling-telemetry/standard-instruments#server) for the counter's attributes.

By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/10480
