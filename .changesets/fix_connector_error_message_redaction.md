### Redact connector error messages in the traces sent to GraphOS

When a connector request failed, the router sent the error's message to GraphOS as the `exception.message` attribute of an event on the trace. That message can be text the upstream API returned, for example when a connector's `errors.message` mapping takes it from the response body, and none of the `telemetry.apollo.errors` settings applied to it: it was sent even with `redact: true` (the default) or `send: false`. The same was true of subgraph errors when `preview_extended_error_metrics` was enabled.

The router now applies a subgraph's `telemetry.apollo.errors` settings to these events before sending them to GraphOS, in the same way it already does for errors reported through federated tracing:

- `send: false` sends nothing about the error.
- `redact: true` sends `<redacted>` in place of the message and leaves out the error's code, unless `redaction_policy` is `extended`, in which case the code is kept.
- `redact: false` sends the message and the code unchanged.

Because `redact` is enabled by default, connector error messages and codes no longer appear in GraphOS unless you opt in:

```yaml title="router.yaml"
telemetry:
  apollo:
    errors:
      subgraph:
        subgraphs:
          my_connector_subgraph:
            redact: false
```

Traces that you export to your own observability tools are unaffected and still carry the full error message.

By [@benjamn](https://github.com/benjamn) in https://github.com/apollographql/router/pull/PULL_NUMBER
