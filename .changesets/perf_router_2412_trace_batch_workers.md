### Reduce CPU overhead for sampled trace requests ([PR #10964](https://github.com/apollographql/router/pull/10964))

The Router avoids a separate thread wakeup each time a sampled span finishes when using OTLP, Datadog, or Apollo trace export. This reduces CPU work on sampled requests and takes effect automatically.

When the Router shuts down, it now waits up to 5 seconds for each trace exporter to send its last spans. If your collector takes longer than that, spans still buffered at shutdown aren't exported, and the Router logs `OTel span processor shutdown timed out; buffered spans may not be exported`.

By [@te-agql](https://github.com/te-agql) in https://github.com/apollographql/router/pull/10964
