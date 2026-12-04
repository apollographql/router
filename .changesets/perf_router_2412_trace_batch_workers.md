### Reduce CPU overhead for sampled trace requests ([PR #10964](https://github.com/apollographql/router/pull/10964))

The Router avoids a separate thread wakeup each time a sampled span finishes when using OTLP, Datadog, or Apollo trace export. This reduces CPU work on sampled requests and takes effect automatically.

By [@te-agql](https://github.com/te-agql) in https://github.com/apollographql/router/pull/10964
