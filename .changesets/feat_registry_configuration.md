### Declare the router's artifacts in `router.yaml` with the `registry` section

The graph artifact and the persisted-queries artifact can now be declared in one place in `router.yaml` instead of one environment variable per artifact:

```yaml
registry:
  host: artifact.api.apollographql.com
  artifacts:
    graph:
      reference: my-graph:production
    persisted_queries:
      reference: persistedqueries/my-graph:production
```

Every slot is a repository under one registry host and path prefix, so a pull-through cache or mirror of Apollo's registry is declared once (`host` and `prefix`) and applies to every fetch, including the entitlement that licenses the router, which is never declared: the router reads its identifier off the graph artifact's manifest and fetches `entitlements/<id>` next to the graph repository under the same prefix. `auth` picks how the router authenticates (`auto`, `apollo_key`, `docker_credentials`, `anonymous`), and `poll_interval` and `insecure` apply to every slot.

The section is resolved from `router.yaml` alone, plus `APOLLO_KEY` for the auth modes that send it. A tag reference is followed and a digest reference is pinned, for every slot, with no `--hot-reload` coupling. The section follows configuration reloads: editing a reference while the router runs restarts only the poller it changes, so pointing `artifacts.graph` at another registry fetches that schema without a restart, and slots that did not change keep their pollers and cached state.

`APOLLO_GRAPH_ARTIFACT_REFERENCE` is deprecated: it keeps working while the configuration has no `registry` section, with a startup warning, and will be removed in a future release. Writing the `registry` section (any field of it) alongside the variable is a configuration error; declare the reference as `registry.artifacts.graph` instead, with a `${env.…}` expansion if the value must come from the environment. The persisted-queries artifact has no environment variable and is declared here only.

By [@samaanghani](https://github.com/samaanghani) in https://github.com/apollographql/router/pull/10772
