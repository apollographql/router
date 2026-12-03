# Changelog

This project adheres to [Semantic Versioning v2.0.0](https://semver.org/spec/v2.0.0.html).

# [2.19.2] - 2026-12-03

## 🔒 Security

> [!NOTE]
> For more information on the impact of the fixes in this release and how your deployment might be affected or remediated, see the corresponding GitHub Security Advisories (GHSAs) linked below.  Updating to a patched Router version will resolve these vulnerabilities.  The `@interfaceObject` and `@requiresScopes`/`@policy` fixes also require recomposing your supergraph (see their entries).

### Enforce `max_root_fields` on root fields selected through fragments ([GHSA-f2gm-xj4w-cvcv](https://github.com/apollographql/router/security/advisories/GHSA-f2gm-xj4w-cvcv))

The `limits.max_root_fields` operation limit now counts root fields selected through inline and named fragments, as documented.

Previously, only root fields selected directly in the operation were counted. Root fields wrapped in an inline fragment (`... { a b c }`) or a named fragment spread (`...RootFields`) were ignored, so an operation could select any number of root fields without exceeding the limit. Such operations are now rejected with `MAX_ROOT_FIELDS_LIMIT` like any other operation over the limit.

Root fields are counted by response name: each alias counts separately, while a field selected more than once under the same name, for example directly and again through a fragment, counts once. The `max_depth`, `max_height`, and `max_aliases` limits are unchanged.

For example, the operation `{ a ...F } fragment F on Query { a b c }` used to report a `root_fields` count of `1`. It now reports `3`, because `a` is counted once.

By [@TylerBloom](https://github.com/TylerBloom) and [@inanna-apollo](https://github.com/inanna-apollo) in [GHSA-f2gm-xj4w-cvcv](https://github.com/apollographql/router/security/advisories/GHSA-f2gm-xj4w-cvcv)

### Verify transitive access control on each implementation of an `@interfaceObject` field ([GHSA-fwm7-w7w6-x4wm](https://github.com/apollographql/router/security/advisories/GHSA-fwm7-w7w6-x4wm))

Composition now correctly enforces transitive access control requirements on `@interfaceObject` fields that use `@requires` or `@fromContext`.

Composition checked these fields only against the access control requirements of the interface, which can come from some of its implementations. When an implementation exposed the field with fewer requirements than the data the field depends on, composition still succeeded, which could result in unauthorized access to protected data.

Composition now also checks the field on each implementation and reports `MISSING_TRANSITIVE_AUTH_REQUIREMENTS` for each implementation that fails, naming the `@interfaceObject` field and the implementation, such as `Field "Node.leaked" (via implementation "PublicUser")`. To fix the error, add the required `@authenticated`, `@requiresScopes`, or `@policy` directives to the `@interfaceObject` field or to the implementation types.

**Schemas that composed before may now fail with this error. The check runs only during composition, so recompose your supergraph to get the fix. Upgrading the router alone doesn't fix a supergraph that's already composed.**

Composition also no longer rejects some valid schemas whose `@requires` selection uses a type condition on an interface that the type implements, such as `... on I { x }` where `I`'s access control comes from another implementation. Composition now checks the fields that the condition selects on the type itself.

By [@dariuszkuc](https://github.com/dariuszkuc) in [GHSA-fwm7-w7w6-x4wm](https://github.com/apollographql/router/security/advisories/GHSA-fwm7-w7w6-x4wm)

### Connector string methods count characters instead of bytes ([GHSA-j3fq-jx5v-cfv3](https://github.com/apollographql/router/security/advisories/GHSA-j3fq-jx5v-cfv3))

`->slice`, `->size`, `->get` and `->has` now count characters rather than bytes on strings, matching `->first` and `->last`. Results change for non-ASCII strings: `"é"->size` is now `1` (it was `2`). A `->slice` whose start is after its end now returns an empty string or array.

By [@inanna-apollo](https://github.com/inanna-apollo), [@dariuszkuc](https://github.com/dariuszkuc) and [@benjamn](https://github.com/benjamn) in [GHSA-j3fq-jx5v-cfv3](https://github.com/apollographql/router/security/advisories/GHSA-j3fq-jx5v-cfv3)

### Deduplicate subgraph requests after plugin hooks run ([GHSA-2f9q-v356-mm6g](https://github.com/apollographql/router/security/advisories/GHSA-2f9q-v356-mm6g))

When `traffic_shaping` query deduplication was enabled, the router decided whether two subgraph requests were the same before Rhai scripts, coprocessors, and native plugins had a chance to modify them. Changes those hooks made to the subgraph request's headers or body weren't considered, so requests that the hooks made different could be treated as identical and share a single subgraph response.

Deduplication now runs after subgraph request hooks, so it compares the request that the subgraph actually receives. Load shedding, rate limiting, and the rest of traffic shaping still run before any plugin hooks.

**If you use query deduplication together with Rhai scripts, coprocessors, or native plugins that modify subgraph requests, Apollo encourages you to upgrade.**

This changes how deduplicated requests behave for subgraphs that have deduplication enabled:

- **Plugin hooks:** Subgraph request and response hooks now run for every request instead of once per shared fetch. Coprocessors receive more calls.
- **Timeout:** Each joined request has its own timeout instead of sharing one.

By [@inanna-apollo](https://github.com/inanna-apollo) and [@tninesling](https://github.com/tninesling) in [GHSA-2f9q-v356-mm6g](https://github.com/apollographql/router/security/advisories/GHSA-2f9q-v356-mm6g)

### Enforce `@requiresScopes` and `@policy` requirements that aren't lists of lists of strings ([GHSA-273f-mp67-f4rw](https://github.com/apollographql/router/security/advisories/GHSA-273f-mp67-f4rw))

The router and composition now correctly handle `@requiresScopes` and `@policy` requirements whose `scopes` or `policies` value isn't written as a list of lists of strings.

GraphQL list input coercion lets a single value stand in for a list, so `scopes: "a"` and `scopes: ["a", "b"]` are valid values for an argument of type `[[Scope!]!]!`. `Scope` and `Policy` are also custom scalars, so values that aren't strings, such as an unquoted `admin`, can be valid too. Composition could write such values to the supergraph schema, mishandle them when merging requirements, or skip them when checking transitive access control. The router ignored any value that wasn't a list of lists, and any scope or policy that wasn't a string. Each of these could result in unauthorized access to protected data.

The router now:

- Applies list input coercion when it reads these arguments. `"a"` is enforced as `[["a"]]`, and `["a", "b"]` as `[["a"], ["b"]]`, which requires `a` **OR** `b`. To require both, write `[["a", "b"]]`. **Before, the router ignored values that weren't already nested under two lists, so a requirement with no inner lists was met by every request.**
- Denies access through any inner list that contains something other than a string, such as `[[admin]]`, `[[1]]`, or `[[["admin"]]]`, unless another inner list of the requirement is met. **Before, the router ignored values that weren't strings, so an inner list with no strings was met by every request.**

Composition now:

- Coerces the values of `scopes` and `policies` before using them, and reports an `IMPLICITLY_COERCED_ACCESS_CONTROL_ARGUMENT` hint for each value it coerces.
- Reports a `NON_STRING_AUTH_REQUIREMENT` error for a scope or policy that isn't a string.

**Schemas that composed before may now fail to compose.** Composition can fail with that error, and can now report `MISSING_TRANSITIVE_AUTH_REQUIREMENTS` where it previously missed a requirement.

**Upgrading the router alone doesn't fix every supergraph that's already composed.** Recompose your supergraph if a `scopes` or `policies` value that isn't a list of lists is applied to any of the following:

- A type or field that has the same directive with a different value in another subgraph.
- An object type that implements an interface, or a field of such a type, where another implementation of that interface has the same directive with a different value.
- A field of an `@interfaceObject` type, where an implementing type has the same field with the same directive and a different value.
- A field that another field reads through `@requires` or `@fromContext`.

Also recompose, after correcting the values, if any scope or policy isn't a quoted string. The router denies access through such values until you do.

See the composition changelog for details.

By [@sachindshinde](https://github.com/sachindshinde) in [GHSA-273f-mp67-f4rw](https://github.com/apollographql/router/security/advisories/GHSA-273f-mp67-f4rw)

### Don't panic when planning `@skip`/`@include` inside `@defer` ([GHSA-h49w-hrj5-v553](https://github.com/apollographql/router/security/advisories/GHSA-h49w-hrj5-v553))

Some operations with `@skip` or `@include` inside a `@defer` made query planning panic with "Root nodes should have no remaining nodes unhandled", for example:

```graphql
query($s: Boolean!) { ...D @defer }
fragment D on Query { ...Q @skip(if: $s) }
fragment Q on Query { t { e { a c } } }
```

This happened when the planner merged two deferred fetches to the same subgraph and the merged fetch depended on fetches both inside and outside the deferred part. These operations now plan normally.

By [@dariuszkuc](https://github.com/dariuszkuc) in [GHSA-h49w-hrj5-v553](https://github.com/apollographql/router/security/advisories/GHSA-h49w-hrj5-v553)

### Fix authorization plugin handling of named fragments on union members ([GHSA-jgwr-x8v6-6q65](https://github.com/apollographql/router/security/advisories/GHSA-jgwr-x8v6-6q65))

Updates the auth plugin to correctly enforce access control requirements on union members selected through named fragments.

When a union member was protected by `@authenticated`, `@requiresScopes`, or `@policy`, the auth plugin correctly filtered it when selected through an inline fragment, but not when selected through a named fragment. In that case the original, unfiltered query was planned and executed, which could result in unauthorized access to protected data.

The auth plugin now filters these selections the same way as the equivalent inline fragments. Unauthorized selections are removed from the query, and the response contains an `UNAUTHORIZED_FIELD_OR_TYPE` error (or the request is rejected when `reject_unauthorized` is enabled).

By [@tninesling](https://github.com/tninesling) and [@inanna-malick](https://github.com/inanna-malick) in [GHSA-jgwr-x8v6-6q65](https://github.com/apollographql/router/security/advisories/GHSA-jgwr-x8v6-6q65)



# [2.19.1] - 2026-11-13

## 🚀 Features

### Add a metric to track non-local selection sets observed during query planning

`apollo.router.query_planning.plan.non_local_selections` is a histogram of the
number of non-local selections estimated during query planning traversal. An
investigation into the complexity of operations is warranted should this metric
return values close to the internal non-local selections limit of 100000. The
histogram uses fixed bucket boundaries of 100, 1000, 25000, 50000, 100000, and
150000.

By [@lrlna](https://github.com/lrlna) in https://github.com/apollographql/router/pull/10349

## 🐛 Fixes

### Unresponsive replicas no longer break non-cluster Redis caching

Since router 2.15.1, a non-cluster Redis deployment with replicas (for example, a primary with read replicas, or a managed high-availability instance with a standby) could lose its Redis cache entirely while the primary was healthy. This happened when a replica accepted connections but never answered, such as a paused replica or a standby that doesn't accept clients. The router repeatedly logged `redis client aborted; marking for recreation` and `client pool being recreated after connection interrupt`, and cache reads and writes to the primary failed.

Redis Cluster deployments are unchanged. Other Redis deployments no longer open connections to replicas, which the router doesn't read from outside cluster mode, so an unresponsive replica no longer affects caching on the primary. This restores the behavior from before 2.15.1.

By [@BrynCooke](https://github.com/BrynCooke) in https://github.com/apollographql/router/pull/10630

### Fix quadratic API schema generation for contracts that hide most of a supergraph

Generating an API schema removed `@inaccessible` elements one at a time, and each removal updated
referencer sets spanning the whole schema. Contract variants that hide most of a large supergraph
took quadratic time, reaching tens of seconds. API schema generation now removes `@inaccessible`
and `@link`-imported elements in a single pass over the schema, producing the same API schema.

By [@tninesling](https://github.com/tninesling) in https://github.com/apollographql/router/pull/10715

### Keep literal `@skip`/`@include` in subgraph fetches under a variable condition ([PR #10708](https://github.com/apollographql/router/pull/10708))

When a field had a variable `@skip` or `@include`, the query planner dropped `@include(if: false)` and `@skip(if: true)` from nested fields in the same subgraph fetch. Subgraphs then resolved fields the client excluded. The router still removed them from the response, so the cost was extra subgraph work. These directives are now sent to the subgraph.

By [@tninesling](https://github.com/tninesling) in https://github.com/apollographql/router/pull/10708

### Return a 400 with `QUERY_PLAN_COMPLEXITY_EXCEEDED` when query planning complexity limits are exceeded

When a query plan was rejected for exceeding a planner complexity limit — the non-local selections limit, the `supergraph.query_planning.experimental_paths_limit` option, or the cap on path combinations — the router returned an HTTP 500 with a generic `INTERNAL_SERVER_ERROR` code, making it indistinguishable from a genuine internal failure. These rejections are now returned as an HTTP 400 response with the `QUERY_PLAN_COMPLEXITY_EXCEEDED` extension code, so clients and monitoring can correctly attribute them to the operation rather than to the router.

By [@apollo-mateuswgoettems](https://github.com/apollo-mateuswgoettems) in https://github.com/apollographql/router/pull/10197



# [2.19.0] - 2026-10-21

## 🚀 Features

### Response caching for Apollo Connectors

Response caching now applies to Apollo Connectors, not just GraphQL subgraph fetches. Connector (REST/HTTP) responses can be cached in Redis and reused across requests, driven by the same `Cache-Control` semantics as the existing subgraph feature. Configure it under a new `response_cache.connector` block, keyed by connector source (`subgraph_name.source_name`):

```yaml title="router.yaml"
response_cache:
  enabled: true
  connector:
    all:
      enabled: true
      ttl: 60s
      redis:
        urls: ["redis://..."]
    sources:
      products.ecom_api:
        ttl: 5m
```

Behavior mirrors subgraph response caching:

- **TTL** comes from the upstream `Cache-Control` header (`max-age`/`s-maxage`, adjusted for `Age`), falling back to the configured `ttl` when the REST API sends no `Cache-Control` header. That fallback governs the router's own storage only: a response with no `Cache-Control` header contributes `no-store` to the client-facing `Cache-Control` header, so the router never advertises a lifetime to clients or CDNs that the API did not ask for. `ttl` is therefore required configuration wherever connector caching is enabled with Redis.
- **Cache-key request headers** are explicit and required. Because a connector calls your REST API directly, the router cannot infer which request headers change the API's response, so you declare them with `cache_key_headers` (on `connector.all`, per source, or both). Only listed headers partition cache entries; an empty list is a valid "no header partitions the cache" choice; and the router refuses to start if a storage-backed, enabled source has no resolved value. Omitting a header your API varies on shares one caller's cached response with another (a data-disclosure risk); listing a header that doesn't affect the response needlessly fragments the cache — so list exactly the headers whose values change the response. See [Connector cache-key headers](https://www.apollographql.com/docs/graphos/routing/performance/caching/response-caching/customization#connector-cache-key-headers).
- **Per-user caching** via `private_id` when a response is `Cache-Control: private`.
- **Invalidation** through the existing `/invalidation` endpoint. Connector entries are addressed with `sources` (for `cache_tag` requests) or the `connector`/`type`-with-`source` kinds, and are authorized by the connector source's own shared key — separately from subgraph invalidation.
- **Not cached:** mutations and client-batched GraphQL requests.

**Customization on a cache hit.** Connector root fields are cached at the connector HTTP request level, so a coprocessor's `ConnectorRequest`/`ConnectorResponse` stages still run when a root field is served from cache. A cached response is replayed as an ordinary connector response, carrying the status the API returned when the entry was stored along with its cache-control headers, so a coprocessor does not need to distinguish a cache hit from a live call; response headers other than cache-control are not stored and so are absent on a hit. Connector *entity* fetches are cached above the point where one GraphQL fetch fans out into HTTP requests, so a fully cached entity fetch runs no connector coprocessor stages at all, and no connector-level telemetry, header propagation, traffic shaping or request limits. Rhai has no connector hook in either case. See [Response Cache Customization](https://www.apollographql.com/docs/graphos/routing/performance/caching/response-caching/customization).

Connector and subgraph caching can share a Redis instance without collision: connector cache keys and their invalidation indexes are namespaced separately from subgraph entries.

Off by default; existing deployments see no behavior change. In particular, a config that sets only `response_cache.connector` (a connectors-only deployment) does not implicitly enable subgraph-side caching.

By [@andrewmcgivery](https://github.com/andrewmcgivery), [@TylerBloom](https://github.com/TylerBloom), [@briannafugate408](https://github.com/briannafugate408) and [@benjamn](https://github.com/benjamn) in https://github.com/apollographql/router/pull/9171

### Add the `->withWarning` and `->withError` mapping methods for connectors

Connector mappings can now flag a suspect value without failing the field. Both methods pass their input through unchanged:

- `->withWarning("...")` records a diagnostic for the mapping author, visible in the connectors debugger and the `connector_response_mapping_problems` telemetry selector. It never reaches clients.
- `->withError("...")` (or `->withError({ message, extensions })`) reports an error to the client in the response's `extensions.connectorErrors` array, alongside the data. It is counted by the `apollo.router.graphql_error` metric.

```graphql
availability: stock_code->match(
  ["A", "IN_STOCK"],
  [@, @->withError("Unrecognized stock code")]
)
```

Declared errors follow the [`include_subgraph_errors`](https://www.apollographql.com/docs/graphos/routing/observability/subgraph-error-inclusion) setting for the connector's subgraph, so they are redacted by default. See [Connectors error handling](https://www.apollographql.com/docs/graphos/connectors/responses/error-handling#report-errors-without-failing-a-field) for details.

By [@benjamn](https://github.com/benjamn) in https://github.com/apollographql/router/pull/10050 and [@dariuszkuc](https://github.com/dariuszkuc) in https://github.com/apollographql/router/pull/10160

### Report how often subgraph query deduplication shares a response ([PR #10391](https://github.com/apollographql/router/pull/10391))

Subgraphs with `traffic_shaping` `deduplicate_query` enabled now report `apollo.router.subgraph_deduplication.requests`. It counts each subgraph request that reaches query deduplication once. Its `apollo.router.subgraph_deduplication.outcome` attribute says what happened to the request:

- `leader`: the request was sent, and any identical requests in flight at the same time reused its response.
- `follower`: the request reused the response of an identical in-flight request.
- `bypassed_batch`: the request is a query that is part of a batch, so it wasn't eligible.
- `bypassed_operation`: the request is a mutation or subscription, so it wasn't eligible, whether or not it is batched.

Each count also has a `subgraph.name` attribute.

Use the counter to see how much of your subgraph traffic deduplication actually saves. The metric is reported to your configured metrics exporters and to GraphOS. Subgraphs without query deduplication don't report it.

By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/10391

### Promote `connector_request_service` to the public plugin interface ([PR #10049](https://github.com/apollographql/router/pull/10049))

`connector_request_service` is now available on the public `PluginUnstable` trait, so a custom Rust plugin can wrap the service that makes individual connector HTTP requests. It receives the boxed service and the `@source` name, matching the shape of `subgraph_service`:

```rust
fn connector_request_service(
    &self,
    service: connector::request_service::BoxService,
    source_name: String,
) -> connector::request_service::BoxService {
    // wrap `service` to inspect or rewrite the outgoing request
    service
}
```

`apollo_router::services::connector::request_service` is public along with what a plugin needs to read and change. One GraphQL operation can produce many connector requests, so this service runs once per outbound HTTP request rather than once per operation.

On the request:

- `Request.transport_request` carries the underlying `http::Request`, so a plugin can read and rewrite the URI, method, headers and body.
- `Request.supergraph_request()` returns the router request that produced this connector call, for reading.
- `Request.context` is readable and writable for request-scoped state.
- `Request::into_error_response(message, code, extensions)` fails a connector request without making it, for cases like circuit breaking on an upstream the plugin knows to be unhealthy.

On the response:

- `Response.context` is readable and writable.
- `Response.transport_outcome` exposes the raw transport outcome, naming each state it can be in: `Response` (the call was made over HTTP and the upstream responded — the only state carrying a status and headers), `MappingOnly` (a mapping-only connector, which has no transport at all), or `Error` (the call was attempted and failed at the transport level).
- `Response::data()` / `set_data()` and `Response::error()` / `set_error_message()` / `set_error_code()` read and change what is returned to the client.

Two things are worth knowing when moving a customization between a coprocessor and a plugin:

- The coprocessor `ConnectorRequest` stage cannot change the HTTP method; a plugin can.
- Changing `Response.transport_outcome` does not recompute the mapped response, so telemetry will report the transport outcome you set while the client receives the unchanged mapped data. Change both, or neither.

The coprocessor `ConnectorRequest` and `ConnectorResponse` stages already covered this, and still do. The difference is that this runs in process, without a round trip per connector request.

By [@andrewmcgivery](https://github.com/andrewmcgivery) in https://github.com/apollographql/router/pull/10049

## 🐛 Fixes

### Fix Helm `Service` rendering a duplicate port when the health check listener shares the main port ([PR #10020](https://github.com/apollographql/router/pull/10020))

When `router.configuration.health_check.listen` is configured on the same port as `service.port`, the chart rendered two `Service` port entries with the same `(port, protocol)` pair. Kubernetes rejects that on a fresh apply:

```
Service "apollo-router" is invalid: spec.ports[1]: Duplicate value:
{"Name":"","Protocol":"TCP","AppProtocol":null,"Port":22216,"TargetPort":0,"NodePort":0}
```

The `health` port entry is now only rendered when it differs from `service.port`. In the co-located case the health endpoint stays reachable through the main `http` port; the default split setup (health check on `8088`) renders exactly as before.

By [@iksinski](https://github.com/iksinski) in https://github.com/apollographql/router/pull/10020

### Connector validation no longer rejects some `->` method calls that work at runtime

Composition could reject connector expressions that succeed at runtime, such as `$args.ids->map(@)->joinNotNull(",")`, because the shape checks for several `->` methods were stricter than the methods themselves. Validation now only rejects a method call when no possible value could make it succeed.

The same applies to `isSuccess`, which counts a missing or non-boolean value as failure at runtime. Expressions like `$args.s?->eq("a")` or a `->match` without a boolean fallback no longer fail composition. Only an `isSuccess` expression that can never be a boolean, like `$.items->size`, is rejected.

Thanks to [@fernando-apollo](https://github.com/fernando-apollo) for reporting the `->joinNotNull` case.

By [@benjamn](https://github.com/benjamn) in https://github.com/apollographql/router/pull/10286

### Cache debugger and private queries gauge report what the response cache did ([PR #10436](https://github.com/apollographql/router/pull/10436))

The cache debugger now reports `shouldStore: false` when the response cache did not store the data:

- requests for a query the router has marked as private when no `private_id` is configured, because those requests skip the cache;
- responses and entities with GraphQL errors, root-field responses with no data, and connector entities that came back null.

`shouldStore` is the cache's decision to store an entry. It does not confirm that the write to Redis succeeded.

The `apollo.router.response_cache.private_queries.lru.size` gauge now also counts queries marked as private by entity fetches, so its value can rise after upgrading.

By [@BrynCooke](https://github.com/BrynCooke) in https://github.com/apollographql/router/pull/10436

### Keep `@deprecated` on fields an interface does not declare ([PR #10460](https://github.com/apollographql/router/pull/10460))

The federation 3 compatibility upgrade strips `@deprecated` from an implementing field when the matching interface field is not deprecated, because the GraphQL September 2025 spec disallows it. It applied that check to every field on the implementing type, so fields the interface does not declare also lost their `@deprecated`, and composition emitted a spurious `DEPRECATED_IMPLEMENTING_FIELD_WITHOUT_INTERFACE` hint.

Only fields the interface declares without `@deprecated` are now stripped.

```graphql
interface Node { id: ID! }
type User implements Node {
  id: ID!
  # previously lost its @deprecated during composition
  name: String @deprecated(reason: "use displayName")
}
```

By [@tninesling](https://github.com/tninesling) in https://github.com/apollographql/router/pull/10460

### Error responses no longer turn off response caching for a query

With response caching enabled, the router keeps a list of subgraph queries that return private data. Without `private_id`, requests for a query on that list skip the cache. Before this fix, any response with `Cache-Control: private` put its query on the list, including error responses. Many frameworks send `private` on errors, so one failed request could turn off caching for that query, for every variable value, until the entry was evicted or the router restarted.

Now a response marks its query as private only if it succeeded and its `Cache-Control` header allows storing (no `no-store`, and a TTL above zero). A subgraph response succeeds when it has a 2xx status and no GraphQL errors. A connector response succeeds when the connector treats it as a success (by default a 2xx status, or whatever its `isSuccess` setting accepts) and its mapping declares no errors. This applies to root fields and entities.

If a connector's mapping declares an error with `->withError` in an entity response, the router now caches none of the entities in that response, whether or not `include_subgraph_errors` shows the error to the client. Before, it could cache the entity that had the error, or skip a different one.

By [@BrynCooke](https://github.com/BrynCooke) in https://github.com/apollographql/router/pull/10437

### Correct the `MAX_HEIGHT_LIMIT` error code in the `max_height` config description ([PR #10209](https://github.com/apollographql/router/pull/10209))

The `limits.router.max_height` documentation now correctly names `MAX_HEIGHT_LIMIT` as the error code returned when a query exceeds the height limit. This corrects the config doc comment and its generated schema description.

By [@bryncooke](https://github.com/bryncooke) in https://github.com/apollographql/router/pull/10209

### Connector validation reports errors in `->` method arguments and accepts `null` array elements

Composition now rejects expressions with an error inside most `->` method arguments, like `$(true)->and($(1)->gt("x"))`, which always fail at runtime. `->in`, `->contains` and `->joinNotNull` no longer reject array elements that are `null` or have no value, which the runtime skips.

Thanks to [@fernando-apollo](https://github.com/fernando-apollo), [@briannafugate408](https://github.com/briannafugate408) and [@TylerBloom](https://github.com/TylerBloom) for the reviews.

By [@benjamn](https://github.com/benjamn) in https://github.com/apollographql/router/pull/10316

### Fix `CONNECTORS_CANNOT_RESOLVE_KEY` and router startup failure when a connector reads `$this` through `->first`

A field-level `@connect` on an entity that read a `$this` value through `->first` (for example `queryParams: "id: $this.tagIds->first"`) failed composition with `CONNECTORS_CANNOT_RESOLVE_KEY`. With a supergraph composed by an older version, the router refused to start with `An internal error has occurred, please report this bug to Apollo. Details: error creating resolvable key`.

The cause was in how connectors work out which `$this` fields an entity key needs. `->first` was recorded as a read of list index `0`, so the synthesized key came out as `tagIds { "0" }`, which is not a valid field set. List indexes are no longer recorded, so the key is now `tagIds`, the same as for `->last` or a plain `$this.tagIds`. Schemas like this now compose and the router starts.

Reading fields from the first element of a list of objects, such as `$this.items->first.id` or `$this.items->first { id }`, also composes now, with the key `items { id }`. This never composed in earlier versions. A bare `$this.items->first` on a list of objects is still rejected with `CONNECTORS_CANNOT_RESOLVE_KEY`, the same as a bare `$this.items`, because the key needs to select fields from the objects.

When a connector's key still can't be built, the error now names the connector and includes the field set errors, instead of only saying `error creating resolvable key`.

By [@benjamn](https://github.com/benjamn) in https://github.com/apollographql/router/pull/10403

### Store response-cached entities under their own TTL on partial `_entities` hits ([PR #10422](https://github.com/apollographql/router/pull/10422))

When an `_entities` fetch mixed cache hits with misses, the response cache stored the entities it fetched from the subgraph with the `Cache-Control` merged across the whole fetch. That merge takes the shortest remaining lifetime, so a freshly fetched entity was stored with whatever time its oldest cached sibling had left instead of the lifetime the subgraph advertised. Because the shortened lifetime was stored, the next partial hit shortened it again. Over time, related entities converged on one shared expiry and were refetched from the subgraph all at once.

Fetched entities are now stored under the `Cache-Control` of the subgraph response they came from. The client-facing `Cache-Control` header is unchanged: it still never advertises more time than the oldest cached entity in the response has left.

By [@jeffutter](https://github.com/jeffutter) and [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/10422

### Stop disclosing Rhai internals in client-facing error responses ([PR #10004](https://github.com/apollographql/router/pull/10004))

When a Rhai script failed, the router wrapped the failure in its own error text before returning it to the client. That revealed that the router runs Rhai, the names of the script's callbacks, and the line and position of the failure:

```json
{
  "errors": [
    {
      "message": "rhai execution error: 'Runtime error: Invalid request (line 25, position 39)\nin call to function 'process_router_request' @ 'process_router_request' (line 6, position 29)'"
    }
  ]
}
```

Clients now receive only the message the script author chose. A thrown string is returned as written, with the Rhai wrapper stripped:

```rhai
throw "Invalid request";                          // client sees: Invalid request
throw #{ status: 403, message: "Forbidden" };     // client sees: Forbidden
throw #{ status: 403, body: #{ errors: [...] } }; // client sees the custom body
```

Anything the script did *not* choose is replaced with the status code's reason phrase, and the underlying error is logged at `ERROR` level instead. This covers:

- Failures raised by the Rhai engine itself, such as calling an undefined function or a type mismatch.
- A `throw` carrying only a status: `throw #{ status: 400 }` now reads `Bad Request` rather than dumping the thrown object.
- A `throw` the router cannot read as a message: a value that is not a string or an object map, such as `throw 42`, or a map with an unreadable field, such as `throw #{ status: "four hundred", message: "Invalid request" }`. The whole map is discarded, so the `message` beside the bad status goes with it.

Errors raised by the router's own Rhai functions, such as `env::get()` on an unset variable or `base64::decode()` and `json::decode()` on malformed input, are no longer sent to clients. Clients see the status code's reason phrase, and the full error is logged.

Two things to be aware of when upgrading:

- Client-facing messages for a thrown string no longer include the `rhai execution error: 'Runtime error: ... (line N, position M)'` wrapper. Only the string you threw is returned. The full error is still in the logs.
- A `catch` block that catches an error from one of the router's Rhai functions now receives an error object instead of a string. `${err}` still gives the message, but `type_of(err)` and comparisons such as `err == "..."` change.

By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/10004

### Fix `connect/v0.4` routing entity resolution through a non-entity `Query` connector

Under `connect/v0.4`, when a `@key` entity had **both** a type-level reference-resolver `@connect` (mapping from `$this`) **and** a separate `Query` field `@connect` returning that same type (mapping from `$args`, with `entity` unset), connector expansion copied the entity's declared `@key` onto the `Query`-field connector's generated subgraph as **resolvable**. That gave the query planner a second, spurious entity path, so it could resolve entity references through the `Query`-field connector — where `$args` is empty during entity resolution — sending a request with the query parameters stripped and surfacing an upstream error (e.g. a `400` reported as `CONNECTOR_FETCH`).

`connect/v0.3` was never affected, so bumping only the `@link` from `v0.3` to `v0.4` could break a previously working schema. Expansion now only copies keys for `@interfaceObject` types, and always as `resolvable: false`, matching the `v0.3` behavior.

By [@benjamn](https://github.com/benjamn) in https://github.com/apollographql/router/pull/9853

### Reduce memory use and repeated work during query graph construction ([PR #10358](https://github.com/apollographql/router/pull/10358))

Dense federated query graphs, including connector-expanded schemas, could reserve excessive memory and repeatedly filter identical outgoing edges during graph construction. This increased the cost of schema composition and query planner initialization.

Root-resolution and subgraph-entry transitions now reuse the final filtered followups for each destination. Filtered key followup vectors grow with the surviving edges instead of reserving space for every candidate. Transitions that retain all candidates keep exact-size preallocation, avoiding excess capacity on wide graphs.

Followup edge membership and ordering are preserved, and no configuration changes are required.

By [@cgati](https://github.com/cgati) in https://github.com/apollographql/router/pull/10358

### Accept `@defer` labels reused via fragment spreads ([PR #10178](https://github.com/apollographql/router/pull/10178))

The duplicate `@defer(label:)` check from the [GHSA-gr6h-4wpf-xp52](https://github.com/apollographql/router/security/advisories/GHSA-gr6h-4wpf-xp52) fix ran after fragment expansion, rejecting valid operations where a fragment containing a labeled `@defer` is spread more than once. The incremental delivery specification defines label uniqueness over the document as written, where such a label occurs only once; clients like Relay derive defer labels from fragment names and rely on this.

Label uniqueness is now validated on the document, before fragment expansion, still rejecting the operations behind the original security advisory. Operations that reuse a labeled `@defer` via fragment spreads plan and execute correctly: one incremental response per spread position, each carrying the user-provided label and distinguished by its `path`.

Example query that was rejected but now is correctly processed

```graphql
{
    currentUser { ...UserFragment }
    otherUser { ...UserFragment }
}
fragment UserFragment on User {
    id
    ... @defer(label: "UserFragmentLabel") {
        name
    }
}
```

By [@tninesling](https://github.com/tninesling) in https://github.com/apollographql/router/pull/10178/

### Allow nested object literals in requestless connectors ([PR #10394](https://github.com/apollographql/router/pull/10394))

A `@connect` directive with no `http:` (a virtual connector) failed composition with `REQUESTLESS_SELECTION_USES_REQUEST_DATA` when its selection contained a nested object literal, such as `price: { amount: 1395, currencyCode: "USD" }`, even though it reads nothing from a response. These selections now compose as expected. Selections that do read the response body, like `price { amount }` or a bare `$`, are still rejected.

By [@benjamn](https://github.com/benjamn) in https://github.com/apollographql/router/pull/10394

### Restore structured JSON for `valuable` event fields in JSON logs ([PR #10195](https://github.com/apollographql/router/pull/10195))

Event fields recorded with `tracing::field::valuable` are written as nested JSON objects again by the JSON log formatter, instead of flat `Debug` strings.

A router built with `--cfg tracing_unstable` — for example alongside a native Rust plugin that logs a `#[derive(Valuable)]` struct — used to render such a field as structured JSON:

```json
"log": { "client_id": "abc", "entitlements": { "bypass": true } }
```

Since the JSON formatter's event visitor was replaced to deduplicate the empty `message` emitted by OpenTelemetry macros, the same field rendered as an opaque string, which log tooling can no longer query:

```json
"log": "AccessLog { client_id: \"abc\", entitlements: Entitlements { bypass: true } }"
```

The replacement visitor did not override `record_value`, so it inherited the trait's default implementation, which forwards to the `Debug` rendering. It now converts `valuable` values directly, and the deduplication behavior is unchanged. A value that has no JSON representation, such as a map with non-string keys, still falls back to its `Debug` string, and the reason is recorded under a single `serialization_errors` object keyed by field name (omitted if the event already has its own `serialization_errors` field). The rest of the log line is unaffected.

This applies only to event fields in JSON logs. Span attributes (including the `span` and `spans` entries in JSON logs), the text formatter and exported OpenTelemetry span events still render `valuable` values as `Debug` strings, as they did in 2.15.

Builds that do not set `--cfg tracing_unstable` are unaffected: the supporting crates are declared under that cfg and are neither resolved nor compiled without it.

By [@OriginLeon](https://github.com/OriginLeon) in https://github.com/apollographql/router/pull/10195

### Report `apollo.router.telemetry.metrics.cardinality_overflow` on Prometheus

Each router metric has a cardinality limit: the most distinct attribute combinations it keeps. When a metric goes over its limit, the router reports it on the `apollo.router.telemetry.metrics.cardinality_overflow` counter. Since v2.13.0, routers that export metrics only through Prometheus never showed this counter. Prometheus now reports it, the same way as the other exporters.

The counter goes up by one when a metric first goes over its limit, and not again while that metric stays over it. If the metric later drops back under its limit and goes over it again, the counter goes up again.

The counter's `metric.name` attribute (shown as `metric_name` in Prometheus) is the OpenTelemetry name of the metric that went over its limit, for example `http.server.request.duration`, whichever exporters you use. In v2.12.0 and earlier the counter had no `metric.name` attribute and went up once for each overflow warning, so dashboards and alerts built on v2.12.0 may need adjusting.

By [@bryncooke](https://github.com/bryncooke) in https://github.com/apollographql/router/pull/10309

### Fix connector mappings silently misreading names that begin with a keyword or a number ([PR #10260](https://github.com/apollographql/router/pull/10260))

`JSONSelection` could stop reading a name partway through and treat the rest as a separate selection:

- **Names beginning with `null`, `true`, or `false`.** `displayName: nullableName` parsed as `displayName: null ableName`, assigning `null` to `displayName` and adding a selection for `ableName`. In other positions, such as `$(nullField ?? "fallback")`, it failed with an opaque `nom::error::ErrorKind::Eof`.
- **Paths rooted at a number.** `alias: 1.foo` parsed as `alias: 1.0 foo`, and `$(1.foo)` failed to parse.

If a connector mapping aliases a field name starting with `null`, `true`, or `false`, or a path rooted at a number, its output changes from `null` to the intended value. Bare keys like `nullableName` or `outer { nullableName }` were never affected.

A selection list also now rejects two items that abut with an identifier character on each side and nothing between them, so input like `alias: 1b: 2` is an error rather than two selections. Minified input like `{a{x}b}` still parses.

By [@benjamn](https://github.com/benjamn) in https://github.com/apollographql/router/pull/10260

### Apply the documented `pool_idle_timeout` default and inherit it from `traffic_shaping.all`

`pool_idle_timeout` now resolves as documented:

- A `subgraphs.<name>` or `connector.sources.<name>` block that omits it uses the value from `all` (or `connector.all`). Previously it got 15s.
- Subgraphs and connector sources with no matching block and no `all` block, and coprocessors with no `client` block, get the 15s default. Previously their idle connections never expired.
- `null` in a per-subgraph or per-source block disables idle eviction for it. Previously the `all` value was used.

```yaml
traffic_shaping:
  all:
    pool_idle_timeout: 5s
  subgraphs:
    products:
      experimental_http2: disable # now uses 5s from `all`, instead of 15s
```

By [@bryncooke](https://github.com/bryncooke) in https://github.com/apollographql/router/pull/10315

### Shut down the replaced tracer provider off async worker threads during reload ([PR #10276](https://github.com/apollographql/router/pull/10276))

When a schema or configuration reload replaced the tracing configuration, the previous OpenTelemetry tracer provider was shut down by whichever thread released its last reference. Spans hold a reference to their provider, so a span being exported at the exact moment of the swap could run that shutdown on an async worker thread. The batch span processor's shutdown blocks that thread while waiting for a background task that only the same thread could run, so the worker could stall permanently. Everything that worker was holding, including the retired request pipeline with its caches and Redis connections, then stayed in memory until the router was restarted, while the remaining workers kept serving traffic.

The router now shuts down the replaced tracer provider explicitly on a blocking thread straight after the swap. A span that still holds the old provider no longer triggers shutdown when it is dropped. Spans that finish on the old provider after the swap are discarded rather than exported.

By [@bryncooke](https://github.com/bryncooke) in https://github.com/apollographql/router/pull/10276

### Query deduplication ignores the subgraph operation name

With `traffic_shaping` `deduplicate_query` enabled, subgraph requests that are identical except for their operation name now share one in-flight request. The query planner gives every fetch its own operation name, so fetches within a single client request that sent the same query and variables to the same subgraph were never deduplicated, even though their responses are identical. This happens, for example, when the same entity is reached through several paths in the response.

Subgraph request hooks in coprocessors, Rhai scripts, and plugins run once for each shared request and see the operation name of the first request that started it.

By [@dariuszkuc](https://github.com/dariuszkuc) in https://github.com/apollographql/router/pull/10465

### `cardinality_overflow` counts once per overflow with OTLP

With OTLP, `apollo.router.telemetry.metrics.cardinality_overflow` now goes up once when a metric starts overflowing, not on every export while it stays over its limit. Alerts based on `rate()` or `increase()`, or on a fixed value, may need adjusting. GraphOS usage reporting is unchanged.

By [@bryncooke](https://github.com/bryncooke) in https://github.com/apollographql/router/pull/10309

### Query plan warm-up no longer logs a false "Authorization error" ([PR #10222](https://github.com/apollographql/router/pull/10222))

When query plan warm-up loads persisted operations, it plans them without auth context. Authorization filtering can remove every field from a `@policy`-protected operation, causing warm-up to log an ERROR-level "Authorization error" during startup or reload.

Warm-up now suppresses this log event. Client requests still log the event when authorization filtering rejects the entire operation on a query plan cache miss and authorization error logging is enabled. Cache hits, including cached rejections populated by warm-up, bypass this log.

By [@bryncooke](https://github.com/bryncooke) in https://github.com/apollographql/router/pull/10222

### Stop leaking internal error details in supergraph `INTERNAL_SERVER_ERROR` responses

When an unhandled internal failure occurs while processing a request, the router puts the raw error string into the client-facing GraphQL response. These errors describe the router's internal state, such as supergraph and subgraph schema details, that the caller shouldn't have visibility into. Beyond being a security risk, these errors are not generally actionable by clients, so exposing them can often lead to confusion.

The router now returns a generic `internal server error` message for these responses while keeping the `INTERNAL_SERVER_ERROR` extension code and `500` status unchanged. The full error detail is logged server-side at `ERROR` level with `code = "INTERNAL_SERVER_ERROR"`, so operators retain the information for debugging. This matches the existing behavior of the router's transport-level internal-error handler.

By [@TylerBloom](https://github.com/TylerBloom) in https://github.com/apollographql/router/pull/9999

### Metric view names support glob patterns again ([PR #9809](https://github.com/apollographql/router/pull/9809))

Glob patterns (`*`, `?`, `[...]`) and catch-all (`*` or an empty string) patterns in `telemetry.exporters.metrics.common.views[].name` match instruments again.

Since v2.13.0 only exact names matched, so a view targeting several instruments at once no longer worked. For example, custom histogram buckets on a `cost.*` view were not applied, and a catch-all drop rule stopped suppressing anything:

```yaml
telemetry:
  exporters:
    metrics:
      common:
        views:
          - name: cost.*            # custom buckets now apply to cost.estimated, cost.actual, ...
            aggregation:
              histogram:
                buckets: [0, 10, 100, 1000]
          - name: "*"               # this catch-all now drops everything not matched above
            aggregation: drop
```

Views are evaluated in declaration order and the first matching view wins, so you can place more-specific views before wildcards to control precedence.

By [@apollo-mateuswgoettems](https://github.com/apollo-mateuswgoettems) in https://github.com/apollographql/router/pull/9809

## 🛠 Maintenance

### Fix flaky `license_expander` unit tests

License expiry unit tests use longer deadlines and paused Tokio time to reduce failures caused by scheduler delays. Production licensing behavior is unchanged.

By [@BrynCooke](https://github.com/BrynCooke) in https://github.com/apollographql/router/pull/10387



# [2.18.0] - 2026-09-29

## 🚀 Features

### Add `max_reconnect_attempts` and `reconnect_delay` configuration for subscription WebSocket reconnection

Adds two new fields to the `subscription` configuration block that allow the router to automatically reconnect a dropped WebSocket subscription to a subgraph.

- `max_reconnect_attempts` — how many times to retry a dropped connection (default: `0`, no reconnection)
- `reconnect_delay` — how long to wait before each reconnection attempt (default: `1s`)

```yaml
subscription:
  enabled: true
  mode:
    passthrough:
      all:
        path: /subscriptions
        max_reconnect_attempts: 5      # retry up to 5 times on connection drop
        reconnect_delay: 2s            # wait 2 seconds between each attempt
```

When the WebSocket connection to a subgraph drops and reconnection is configured, the router re-establishes the connection transparently — client subscriptions remain open during the reconnect window and resume receiving events once the connection is restored. After all retry attempts are exhausted the router forwards the final transport error to the client and terminates the subscription.

Reconnection only applies to WebSocket passthrough mode. Callback-mode subscriptions are unaffected.

Independently of whether reconnection is enabled, a subgraph WebSocket that ends without a protocol-level `complete` now always surfaces a transport error to subscribed clients. Previously this was inconsistent — an abnormal close or read failure forwarded an error, but a connection that ended with no close frame terminated the client subscription silently.

Two behaviors worth noting when enabling reconnection:

- `max_reconnect_attempts` is a per-disconnect budget, not a lifetime total: the budget refreshes after a connection stays stable and then drops, so a long-lived subscription may reconnect more than `max_reconnect_attempts` times overall. Use `max_lifetime` for a hard ceiling.
- Reconnection reuses the `connectionParams` (including any propagated `Authorization` token) captured when the subscription started. Subgraphs requiring short-lived per-connection credentials may reject a reconnect after the original token expires. AWS SigV4 request signing is re-applied per attempt with freshly resolved credentials.

By [@BobaFetters](https://github.com/BobaFetters) in https://github.com/apollographql/router/pull/9302

### Reuse condition planning cache during query planning and satisfiability validation ([PR #9740](https://github.com/apollographql/router/pull/9740))

Router query planning and composition satisfiability validation have optimizations that cache the results of planning a "condition" (e.g. the fields of an `@key` or `@requires`). However, when this condition planning happened recursively, this resulted in new caches being constructed instead of reusing the existing cache. This behavior inhibited the reuse of previous condition planning work, increasing planning/validation time significantly in some circumstances. This code has now been changed to reuse the existing cache.

By [@sachindshinde](https://github.com/sachindshinde) in https://github.com/apollographql/router/pull/9740

### `response_cache` can now emit a `Cache-Tag` header for CDN-side purging ([Issue #9481](https://github.com/apollographql/router/issues/9481))

If you cache router responses at a CDN or reverse proxy in front of the router, the CDN previously had no way to know *what* to purge when your underlying data changed — `Cache-Control` only governs freshness (TTL), not invalidation. A new opt-in `response_cache.cdn_invalidation` block closes that gap: the router emits a response header carrying the same invalidation labels it already uses for active invalidation against its own Redis cache, so you can purge your CDN's edge cache using the CDN's own tag-based purge API.

```yaml title="router.yaml"
response_cache:
  enabled: true
  cdn_invalidation:
    enabled: true
  subgraph:
    all:
      enabled: true
      redis:
        urls: ["redis://..."]
```

The header's value is a delimited list of labels drawn from the same sources already used for Redis invalidation (`@cacheTag` directives and the `apolloCacheTags`/`apolloEntityCacheTags` response extensions) — no schema changes required if you've already set those up. Each label is one of three tiers, coarsest to finest:

- `subgraph-{name}` — every subgraph touched by the response.
- `type-{subgraph}-{type}` — every distinct `(subgraph, GraphQL type)` pair touched.
- the exact tag value from `@cacheTag`/the extensions, unchanged.

All three tiers are always sent together (subject to the size limit below), so you can escalate from purging a single fine-grained tag up to an entire subgraph's cached data if you're not confident a narrower purge fully propagated across every CDN edge location.

This is independent of the router's Redis-backed invalidation indexes: you don't need Redis response caching enabled, and you don't need the `cache_tag` invalidation index on, for the header to work correctly — including on a cache hit, since the labels needed to rebuild the header are persisted alongside the cached entry.

Configuration:

```yaml title="router.yaml"
response_cache:
  cdn_invalidation:
    enabled: true
    header_name: "Cache-Tag"          # e.g. "Surrogate-Key" for Fastly
    header_delimiter: ","             # e.g. " " for Fastly
    max_bytes: 16384                  # matches Cloudflare's default Cache-Tag limit
    experimental_on_overflow: truncate # "truncate" | "drop"
```

When a response's full label set would exceed `max_bytes`, the router packs the header coarsest-first and drops whatever doesn't fit, finest-grained first — so an oversized response still gets a usable header rather than none at all. That default (`truncate`) favors availability over precision: the response still gets cached at the CDN, just with a coarser invalidation surface than it ideally would have.

For cases where that tradeoff isn't acceptable — where caching data you can't fully invalidate by its intended fine-grained tag is worse than not caching it at all — set `experimental_on_overflow: drop`. This omits the header entirely whenever truncation would otherwise occur, so you can pair it with a CDN-side rule that forces cache bypass on a missing header, guaranteeing you never end up with cached data whose purge surface is narrower than what your invalidation logic expects. It's marked experimental because it's a deliberate, opt-in safety valve rather than the router's default posture, and its shape may still change.

With `response_cache.debug: true`, the cache debugger now also shows the labels behind each cache entry and, per response, the `Cache-Tag` header's outcome, value, untruncated size, and whether it was actually emitted. Three new metrics (`cdn_tag_header.outcome`, `cdn_tag_header.untruncated_size`, `cdn_tag_header.error`) track header emission, truncation, and errors.

Off by default; existing deployments see no behavior change.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/9811

### `connect/v0.4` is no longer a preview spec version

`connect/v0.4` (and the `->` method shape checking, `?` optional chaining, and unified object/selection literal syntax it enables) is no longer treated as a preview version of the Connect spec. Subgraphs can `@link` to `connect/v0.4` without any opt-in, and composition now uses `connect/v0.4` as the default version stamped into the supergraph when a subgraph doesn't explicitly declare a connect spec version.

`connect/v0.5` is added as a new preview spec version, gated behind the `connectors.preview_connect_v0_5` opt-in in `router.yaml` (see the accompanying changeset).

By [@briannafugate408](https://github.com/briannafugate408) in https://github.com/apollographql/router/pull/9839

### Update `rhai` scripting engine to v1.25.x ([PR #9527](https://github.com/apollographql/router/pull/9527))

The bundled [Rhai](https://rhai.rs) scripting engine has been updated from `~1.23.6` to `~1.25.0` (including the patch `1.25.1`).

Notable changes in this range that may affect router scripts:

- **`stdweb` support removed (1.24.0):** The `stdweb` feature flag is gone; WASM targets now use [`web-time`](https://crates.io/crates/web-time) instead of the unmaintained [`instant`](https://crates.io/crates/instant) crate. This is unlikely to affect typical router Rhai scripts.
- **String methods `split` / `split_rev` are now `pure`:** They can be called on `const` strings without error.
- **`\${...}` escape in multi-line literal strings:** You can now write `\${...}` in a multi-line literal string to produce the literal text `${...}` instead of triggering interpolation.
- **`index_of` fallback for string arguments:** When no matching script function is registered, `index_of` now falls back to value comparison for string arguments.

No changes to the router's Rhai API surface are expected. If your scripts relied on the old `stdweb` feature or specific `sort` behavior on non-totally-ordered arrays (which previously could panic), review your scripts before upgrading.

By [@renovate](https://github.com/apps/renovate) in https://github.com/apollographql/router/pull/9527

### Add `is_deferred` subgraph telemetry selector ([PR #9262](https://github.com/apollographql/router/pull/9262))

A new `is_deferred: true` selector is now available on the `subgraph` service of the telemetry instrumentation config. It returns `true` when the current subgraph fetch is part of the deferred portion of an `@defer` query plan, and `false` for primary (non-deferred) fetches.

This lets you split subgraph metrics like `http.client.request.duration` between primary and deferred fetches — useful for seeing whether deferred fetches contribute disproportionately to tail latency on `@defer`-adopting operations:

```yaml
telemetry:
  instrumentation:
    instruments:
      subgraph:
        http.client.request.duration:
          attributes:
            phase:
              is_deferred: true
```

Produces two series: `http_client_request_duration_seconds{phase="true"}` (deferred fetches) and `http_client_request_duration_seconds{phase="false"}` (primary fetches).

By [@ebylund](https://github.com/ebylund) in https://github.com/apollographql/router/pull/9262

### Add a `RedactedError` mode for JWT authentication errors

By default, when JWT authentication fails, the router returns a detailed error message describing the validation failure. Those messages can disclose details of your authentication setup to unauthenticated callers, including which signing algorithms the router accepts, the byte offsets at which token decoding failed, and the issuers and audiences the router is configured to trust.

Setting `authentication.router.jwt.on_error` to `RedactedError` rejects failed requests with the same status codes as `Error`, but replaces every message with a generic `Authentication failed`:

```yaml title="router.yaml"
authentication:
  router:
    jwt:
      jwks:
        - url: https://auth.example.com/.well-known/jwks.json
      on_error: RedactedError
```

The details of the failure are still available to you: the `apollo::authentication::jwt_status` context value carries the full message, code, and reason, and failures on the `apollo.router.operations.authentication.jwt` metric now carry an `authentication.jwt.failure_code` attribute (for example `CANNOT_DECODE_JWT` or `INVALID_AUDIENCE`) that you can use to break down why authentications fail.

The default remains `Error`, so this change doesn't affect existing deployments.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/9928

### Add observability metrics for query planner warm-up ([PR #9749](https://github.com/apollographql/router/pull/9749))

Query planner warm-up previously emitted only `apollo.router.query_planning.warmup.duration`, so operators firing prewarm requests had no way to confirm warm-up completed or diagnose silent failures. Warm-up now emits three additional metrics:

- `apollo.router.query_planning.warmup.operations` - operations processed during warm-up, attributed by `outcome` and `source` (`persisted_query`, `cache`).
- `apollo.router.query_planning.warmup.operations.expected` - operations warm-up intended to plan, attributed by `source`. Together with `warmup.operations`, this lets you compute warm-up coverage (planned / expected).
- `apollo.router.query_planning.warmup.backpressure` - times warm-up retried after a temporary compute-backpressure error, attributed by `source` and `phase` (`parse`, `plan`).

The `outcome` attribute shares its vocabulary with `apollo.router.query_planning.plan.duration` (`success`, `timeout`, `cancelled`, `error`), plus `memory_limit` for memory-limit cancellations and `reused` for operations whose plan was carried over from the previous cache instead of planned fresh. Reused operations count toward coverage, so `planned / expected` reaches 1.0 when warm-up fully succeeds via plan reuse on reload.

Additionally, `apollo.router.query_planning.plan.duration` gains a `job.type` attribute (`query_planning` or `query_planning_warmup`, matching `apollo.router.compute_jobs.duration`) so its existing outcome and duration breakdown can be filtered to warm-up vs. regular planning.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/9749

## 🐛 Fixes

### Fix connector composition failures for chained `->filter`/`->find` selections

A `connect/v0.4` connector selection that places one of the iterative array methods after another array-producing method — for example `$.items->filter(@.a->eq("x"))->filter(@.b->gt(0)) { id name }` or `$.items->filter(@.a->eq("x"))->find(@.b->gt(0)) { id name }` — could fail to compose with a `SATISFIABILITY_ERROR`.

`->filter` and `->find` shaped their condition against the whole input array instead of its element. A single method applied to an `Unknown` input happened to pass a lenient boolean check, but once a prior method handed it a concrete `List<…>`, the condition `@.field->…` was evaluated against the list, produced a spurious "condition must return a boolean value" error, and connector expansion collapsed the output object to a type with no fields — an invalid subgraph that surfaced downstream as a composition error.

Both methods now shape their condition against the array element (`any_item`), matching the per-element runtime semantics, so chained selections expand and compose correctly. (`->map` already shaped its callback per element and was unaffected.)

By [@benjamn](https://github.com/benjamn) in https://github.com/apollographql/router/pull/9643

### Stop retrying schema, configuration, and license reloads that can never succeed ([PR #10000](https://github.com/apollographql/router/pull/10000))

When the router hot reloads — because a new schema or license arrived from GraphOS, or because its configuration file changed — it now distinguishes failures that a retry might fix from ones it cannot. A schema that fails to parse, a configuration that violates license enforcement, or a schema using preview features that configuration hasn't enabled will fail in exactly the same way on every attempt, so the router no longer retries them on a timer — it keeps serving the last good state and waits for new inputs instead. Failures that could plausibly clear on their own, such as a plugin failing to reach a dependency while pipelines are being built, are retried as before.

This only changes what happens on the retry timer. Whatever the failure, the router keeps serving the previously committed schema, configuration and license, and the next publish always gets an immediate attempt with a fresh retry budget.

A new metric, `apollo.router.state.reload.attempt`, counts reload attempts. Its `is_success` attribute records whether the attempt built, and `error_kind` records why it didn't: `transient`, `permanent`, or `fatal`.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/10000

### Fix demand control cost calculation ([PR #9852](https://github.com/apollographql/router/pull/9852))

Implemented following fixes to demand control cost calculation

- **Split `cost_directive_from_field`** into `cost_directive_from_field` (field-only) and `cost_directive_from_return_type` (type-only). The field cost is counted once per resolution; the type cost is multiplied per instance.
- **Clamp negative field cost to zero**: Negative `@cost` weights on arguments can cause overall field cost to go negative, which violates the cost spec. Added `.max(0.0)` clamping in both the static estimated cost calculator (`score_field`) and the response actual cost calculator (`visit_field`).
- **Interface/union type cost resolution**: For interfaces, the max `@cost` across all implementing object types is used. For unions, the max `@cost` across all member types is used. This provides a worst-case estimate for static analysis since the concrete type isn't known at planning time.
- **Updated `score_response_field`** (actual cost) to match the same split: field `@cost` + arguments counted once per field resolution, type `@cost` counted per returned instance.
- **`FieldDefinition` struct** now stores `field_cost_directive` and `return_type_cost_directive` separately instead of a single merged value.

By [@dariuszkuc](https://github.com/dariuszkuc) in https://github.com/apollographql/router/pull/9852

### Fix a panic building connector request URIs with an empty or slash-less relative path ([PR #9790](https://github.com/apollographql/router/pull/9790))

Connector request URIs with an empty path and query (no `sourcePath`, `connectPath`, or query params) or with a `connectPath` template lacking a leading `/` could panic the router when built against `http` crate versions 1.4.2 and later, which tightened `PathAndQuery` validation to reject an empty string and require a leading `/` on relative paths.

Connector URI construction now explicitly normalizes these cases (empty becomes `/`, a slash-less relative path gets a leading `/` added) instead of relying on validation behavior that newer `http` versions no longer provide.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/9790

### Fix custom attributes on the `apollo.router.operations.subscriptions.terminated.client` subscription metric ([PR #9605](https://github.com/apollographql/router/pull/9605))

The telemetry for configuration `apollo.router.operations.subscriptions.terminated.client` accepts the same router selector syntax as other router instruments, but selector-based attributes were not actually applied at runtime.

You can now configure the default attributes (`reason`, `subgraph.name`, and `client.name`) and add custom attributes using any `RouterSelector`. For example, to include the operation name on every termination event:

```yaml
telemetry:
  instrumentation:
    instruments:
      router:
        apollo.router.operations.subscriptions.terminated.client:
          attributes:
            reason: true
            subgraph.name: true
            client.name: true
            graphql.operation.name:
              operation_name: string
```

By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/9605

### Include 431/414 responses in router metrics ([PR #9606](https://github.com/apollographql/router/pull/9606))

HTTP 431 (*Request Header Fields Too Large*) and 414 (*URI Too Long*) responses are generated by hyper's HTTP parser before a request reaches the the router's telemetry plugin. Those rejections were therefore invisible to `apollo.router.operations`, the `http.server.request.duration` histogram, and APM traces - making it hard to spot clients sending oversized headers or URIs.

The router now emits the same metrics as a normal router operation (counter and duration histogram, both tagged with `http.response.status_code`) plus a router trace span. The span records `apollo_private.duration_ns` for Apollo Studio, and declares `http.response.status_code` so APM exporters surface the status.

By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/9606

### Fix excess CPU and latency from extended metrics reference mode on fragment-heavy operations

`extract_enums_from_selection_set` (used when `telemetry.apollo.metrics_reference_mode` is `extended`, the default) deduplicated fragment spreads with a `HashSet` keyed on `&Object`. Because `&T` hashes and compares by value, every fragment spread deep-hashed the entire response subtree, so extraction cost grew with response size and fragment count. Operations with many nested fragments over large responses saw significant added CPU and tail latency.

The set now keys on the response object's address via a small `ByAddress` wrapper, which is `O(1)` and sufficient for the deduplication and cycle protection this function needs. Reported reference data is unchanged.

By [@ebylund](https://github.com/ebylund) in https://github.com/apollographql/router/pull/9840

### Query planner: fetch merging now produces deterministic plan shapes ([PR #9842](https://github.com/apollographql/router/pull/9842))

Planning the same operation repeatedly on one router could produce different (individually valid) plan shapes across calls: fetch-node merge groups were held in a HashMap-backed multimap and merged in random across-key order per planning call, which downstream construction turned into differing `_entities` type-condition batching. Merge groups are now processed in deterministic topological order, so identical inputs yield byte-identical plans.

By [@martijnwalraven](https://github.com/martijnwalraven) in https://github.com/apollographql/router/pull/9842

### Coprocessor spans are now correctly parented under the outbound HTTP client span ([PR #9724](https://github.com/apollographql/router/pull/9724))

When a coprocessor is configured, the router's outbound HTTP span was being
reported as a sibling of the coprocessor's server span rather than its parent,
breaking distributed trace hierarchy for OTel-instrumented coprocessors.

Fixed by ensuring the correct span (`http_request`) is active when trace context
is injected into the outgoing request.

By [@OriginLeon](https://github.com/OriginLeon) in https://github.com/apollographql/router/pull/9724

### Fix query planner silently dropping a field's own `@requires` when merged into a same-subgraph ancestor

When a field with its own `@requires` was reached from an ancestor fetch node in the same subgraph, the planner's merge optimization could fold that field directly into the ancestor without checking whether it still had other pending dependencies -- such as a fetch created specifically to satisfy its `@requires`. The dependency was silently discarded: the ancestor's fetch would request the field without first fetching the data it required, producing incomplete or incorrect results with no error or warning.

The query planner's node-merging logic now rejects merging a node into an ancestor unless every other dependency of that node is already satisfied by (i.e., is an ancestor of) the merge target, preserving the correct fetch ordering.

By [@briannafugate408](https://github.com/briannafugate408) in https://github.com/apollographql/router/pull/9967

### Fix subgraph errors being silently dropped on Flatten fetches crossing a type-conditioned field

A subgraph-level error with no `_entities`-indexed path (for example, the error produced by a `traffic_shaping` timeout) could be silently dropped instead of surfacing to the client, when the erroring fetch's `Flatten` path crossed an abstract-typed (interface or union) field reached through a type condition on a single-valued field rather than on an array wildcard (e.g. `...edges.@.node|[SomeConcreteType].collection`).

The router expands such an error across every entity in the batch by matching the error's declared path (which retains its type condition) against each entity's real, already-materialized path (which never carries one). That match only special-cased array `Index`/`Flatten` pairs and otherwise required exact structural equality, so a `Key` path element with a type condition never matched the same `Key` without one — the error matched none of the batch's entities and was dropped entirely, with no trace in the response's `errors` or anywhere else, while the corresponding data was simply missing.

`Path::equal_if_flattened` now also treats two `Key` path elements as equal whenever their names match, regardless of any type condition attached to either side, so these errors correctly surface once per affected entity instead of vanishing silently.

By [@BobaFetters](https://github.com/BobaFetters) in https://github.com/apollographql/router/pull/9925

### Fix missing `Content-Type` header on 413 responses when `http_max_request_bytes` limit is exceeded ([PR #9801](https://github.com/apollographql/router/pull/9801))

When a request exceeded the `limits.router.http_max_request_bytes` threshold, the Router correctly returned a `413 Payload Too Large` response with a JSON error body, but omitted the `Content-Type: application/json` response header — in violation of the HTTP spec.

This was caused by the request being rejected at the HTTP layer before reaching the normal GraphQL response pipeline, which is where `Content-Type` is normally set for other error types. The fix adds the header explicitly in the `BodyLimitError::into_response` path, matching the pattern already used for other error responses.

By [@marcelomartins](https://github.com/marcelomartins) in https://github.com/apollographql/router/pull/9801

### Preserve valid W3C trace context when the custom trace ID header is absent ([PR #9984](https://github.com/apollographql/router/pull/9984))

When `telemetry.exporters.tracing.propagation.request.header_name` is
configured, the router registers `CustomTraceIdPropagator` as the last
propagator in the chain so it can override earlier ones when its own header
is present. Previously, when that header was absent on a given request, it
unconditionally reset the trace context to an empty one, discarding a valid
context an earlier propagator (e.g. W3C `trace_context`) had already
extracted from an incoming `traceparent` header — forcing a new root trace
on every such request.

The propagator now leaves the context untouched when its header is missing,
so a context extracted by an earlier propagator is preserved.

By [@OriginLeon](https://github.com/OriginLeon) in https://github.com/apollographql/router/pull/9984

### Fix a subscription cleanup race that could leave stale subgraph connections and background tasks running

When every client of a router-side subscription disconnected, a race condition could occasionally prevent the router from noticing, so it never tore down the corresponding subgraph connection. The subgraph-facing task would keep running in the background — retrying its reconnect delay or handshake — even though no client was left to receive events, until some other event eventually cleaned it up.

By [@BobaFetters](https://github.com/BobaFetters) in https://github.com/apollographql/router/pull/10075

### JSONPath slice selectors no longer return nothing when the array is shorter than the slice bound

Telemetry selectors that take a JSONPath (`response_errors`, `response_errors_count`, `response_data`, and the `headers` plugin's `from_body` path) evaluate that path against a `serde_json_bytes::Value`. Slice expressions such as `$[:10]`, `$[0:10]`, or `$[-10:]` silently matched **zero** elements whenever the array was shorter than the bound, instead of clamping the bound to the array length as standard JSONPath slice semantics require. A selector like `$[:10]` over `response_errors` therefore only produced an attribute once a response happened to carry at least 10 errors, and reported nothing — not even a count of zero's worth of real errors — for every smaller response.

Out-of-range slice bounds are now clamped to the array length, so `$[:10]` over a two-element array yields both elements.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/9999

### Bound multipart framing in file upload requests ([PR #9959](https://github.com/apollographql/router/pull/9959))

The file uploads plugin bounded the *content* of a `multipart/form-data` request — per-file bytes via `max_file_size`, the GraphQL operation via `http_max_request_bytes`, and the `map` field via an internal cap — but not the framing around it. A `multipart/form-data` body may also carry a preamble before the first boundary, a header block per part, boundary delimiters, and transport padding, and the parser has to buffer the preamble and each header block in full before it can act on them. Neither was subject to any limit, so a single request with an endless preamble, or one part carrying an enormous `Content-Disposition`, could grow router memory until the process was terminated.

A new limit, `preview_file_uploads.protocols.multipart.limits.max_overhead_size`, bounds how much framing a single upload request may contain. It defaults to `2mb`:

```yaml
preview_file_uploads:
  enabled: true
  protocols:
    multipart:
      limits:
        max_overhead_size: 2mb
```

Because the multipart parser cannot distinguish a framing byte from a content byte, the router adds this allowance to the content the other limits already permit and enforces the sum as a limit on the total request; exceeding it returns `413 Payload Too Large`. The total therefore scales with `max_file_size` and `max_files`, as you would expect, and a request that fits within the configured file and operation limits cannot trip it.

One behavior change to note: parts that the `map` field never references were previously skipped without any size limit at all. They now count toward the total, so a request cannot use unreferenced parts to stream unbounded data through the router.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/9959

### `connect/v0.5` validates that connector responses match the schema's declared shape

When a connector field declares a list return type (e.g. `posts: [Post]`) but the HTTP response is a single object, the router previously nullified the field with no error — making the bug nearly impossible to diagnose. The same was true in reverse (a single-object field receiving an array), and for a non-nullable field (`posts: [Post]!`) whose connector response resolves to `null`, which the router's default configuration only surfaces via the `extensions.valueCompletion` side channel rather than a top-level GraphQL error.

Connectors on `connect/v0.5` now emit an actionable, `CONNECTORS_RESPONSE_SHAPE`-coded error when the response shape doesn't match what the schema declares:
- Schema expects a list, connector returns an object → error
- Schema expects an object, connector returns a list → error
- Schema declares a non-nullable field, connector response resolves to `null` → error

This check is gated to `connect/v0.5` because it changes visible behavior (a case that previously returned `null` now returns an error); `connect/v0.4` and earlier connectors are unaffected when they upgrade the router.

By [@briannafugate408](https://github.com/briannafugate408) in https://github.com/apollographql/router/pull/9714

### Keep Redis replica connections alive to prevent a connection-churn loop ([PR #9913](https://github.com/apollographql/router/pull/9913))

On Redis **cluster** deployments using `response_cache` or entity caching, the router opens a connection to every replica eagerly. Those replica connections received no keep-alive traffic (the built-in heartbeat only pings the primary), so a server-side idle-connection timeout — for example AWS ElastiCache, or an NLB that reaps idle sockets — could close them. Each idle close triggered an eager replica re-sync that reopened all replica connections at once, which then went idle together and were reaped again: a self-sustaining reconnect loop that could run even with no request traffic, collapsing the cache hit ratio to near zero.

The router now sends periodic keep-alive `PING`s to replica connections on the same interval as the primary heartbeat, so idle replica sockets are no longer reaped and the loop can't start.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/9913

### Fix query planner error on `@requires` when the key's conditions are fetched below the entity ([PR #9926](https://github.com/apollographql/router/pull/9926))

Planning a query could fail with the internal error `Union types don't have field "<field>", only "__typename"` when an entity's `@requires` had to be resolved through a nested `@key` whose own fields came from another subgraph. Concretely, this happens when the entity's key is nested (for example `@key(fields: "subEntity { id2 }")`) and `id2` is only resolvable elsewhere, so the key-resolution *conditions* get fetched at a path *deeper* in the response (`unionField.subEntity`) than the entity that needs them (`unionField`).

In that situation the condition fetch sits below the key fetch, so there is no downward path from the former to the latter. Three places mishandled that:

- `compute_nodes_for_key_resolution()` subtracted the two paths in the wrong direction, producing a path describing the *reverse* relation. That invalid path was then resolved against the entity fetch's `_Entity` union root, which raised the error above.
- `handle_conditions_tree()` skipped its entire "merge into the grand parent" block when there was no path into the parent, silently dropping the condition fetch nodes it had just created instead of reporting them as created.
- `create_post_requires_node()` assumed a path into the parent existed whenever there was a single parent, and aborted with `Missing path_in_parent for @require` otherwise.

The first defect masked the other two, which are just as damaging on their own: with only the second unfixed, planning succeeds but the resulting plan *silently omits* the fetch that resolves the field carrying the `@requires`, so that field comes back unresolved and no error is reported; with only the third unfixed, planning aborts outright. All three are fixed, and such queries now plan correctly, fetching the required field before the field that requires it.

By [@dariuszkuc](https://github.com/dariuszkuc) in https://github.com/apollographql/router/pull/9926

## 📃 Configuration

### Add the `preview_connect_v0_5` opt-in for Connect v0.5

Using Connect spec v0.5 in a subgraph (via `@link(url: "https://specs.apollo.dev/connect/v0.5")`) now requires setting `connectors.preview_connect_v0_5: true` in `router.yaml`. As with earlier preview versions of the Connect spec, the router rejects schemas that link an ungated preview spec at startup until the corresponding opt-in is set.

By [@briannafugate408](https://github.com/briannafugate408) in https://github.com/apollographql/router/pull/9714

## 🛠 Maintenance

### Emit startup warning when deprecated `apollo.preview_entity_cache` plugin is used ([PR #9631](https://github.com/apollographql/router/pull/9631))

The `apollo.preview_entity_cache` plugin is deprecated and will be removed in Router 3.0. A warning is now logged at startup when it is enabled.

Migrate to `apollo.response_cache`, which supersedes it. The two plugins are mutually exclusive and cannot be enabled at the same time.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/9631

### Fix flaky `test_aws_sig_v4_signing` integration test ([Issue #9728](https://github.com/apollographql/router/issues/9728))

This test drives a real network call to live AWS EC2 (STS `AssumeRole` + SigV4-signed `DescribeInstances`), and the router's default 30s connector timeout was occasionally too tight for that round trip from CI, surfacing as a `GATEWAY_TIMEOUT`. The test fixture now overrides the connector's timeout to 60s. No production code changed.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/9731

### Delete `feature_discussions.json` and all references ([PR #9893](https://github.com/apollographql/router/pull/9893))

Removes `feature_discussions.json` because all other experimentals ship without discussion URLs. This involved also removing related traits and test files as well as the startup code that logged these discussion urls.

By [@conwuegb](https://github.com/conwuegb) in https://github.com/apollographql/router/pull/9893

### Warn when deprecated `apollo_telemetry::client_name` / `apollo_telemetry::client_version` context keys are read ([Issue #ROUTER-1937](https://apollographql.atlassian.net/browse/ROUTER-1937))

The router now emits a `WARN`-level log message when the legacy 1.x context keys `apollo_telemetry::client_name` or `apollo_telemetry::client_version` are read as a fallback. Users relying on these keys (for example, via Rhai scripts or custom plugins) should migrate to the `apollo::telemetry::client_name` and `apollo::telemetry::client_version` keys. The fallback will be removed in a future 3.x release.

By [@carodewig](https://github.com/carodewig)

### Warn at startup when coprocessor uses deprecated 1.x context key mode ([PR #9632](https://github.com/apollographql/router/pull/9632))

The coprocessor plugin now emits a startup deprecation warning when `context: deprecated` is configured, in addition to the existing warning for the legacy boolean form `context: true`. Both forms opt into 1.x context key names and should be migrated to use `context: all` or selective context keys with current 2.x key names.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/9632

### Add caching to `Query::apply_selection_set` ([PR #9592](https://github.com/apollographql/router/pull/9592))

Adds fragment caching to `Query::apply_selection_set` to significantly reduce time spent formatting responses from operations with deeply nested fragments where the fragment is not spread on the root.

By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/9592

### Deprecate `apollo.router.session.count.active` metric

The `apollo.router.session.count.active` up/down counter is now marked deprecated. Its exported metric description directs operators to the OpenTelemetry-compliant replacement `http.server.active_requests`, and the router additionally logs a deprecation warning at startup. The metric continues to be emitted under its current name for backward compatibility, but may be removed in a future release.

Note: `http.server.active_requests` is enabled by default when `telemetry.instrumentation.instruments.default_requirement_level` is `required` or `recommended` (the default). Operators who have explicitly set `default_requirement_level: none` will need to enable it manually in their telemetry config.

By [@BobaFetters](https://github.com/BobaFetters) in https://github.com/apollographql/router/pull/9541

### Deprecate `Mock*Service` test helpers in favour of `tower_test::mock::pair`

The `MockRouterService`, `MockSupergraphService`, `MockExecutionService`, `MockSubgraphService`, `MockConnectorService`, and `MockHttpClientService` types exported from `apollo_router::plugin::test` are now deprecated and will be removed in Router 3.0.

In your Rust plugins, migrate tests to use [`tower_test::mock::pair`](https://docs.rs/tower-test/latest/tower_test/mock/fn.pair.html) directly:

```rust
// Before
let mut mock = MockSubgraphService::new();
mock.expect_call().returning(|req| {
    Ok(subgraph::Response::fake_builder().build())
});
let service = stage.as_service(mock.boxed(), ...);

// After
let (mock, mut handle) = tower_test::mock::pair::<subgraph::Request, subgraph::Response>();
let driver = tokio::spawn(async move {
    let (req, responder) = handle.next_request().await.unwrap();
    responder.send_response(subgraph::Response::fake_builder().build());
});
let service = stage.as_service(mock.boxed(), ...);
// ... after the test action:
driver.await.unwrap();
```

Use a timeout-guarded `driver.await` to catch assertion failures inside the spawned task and prevent silent test hangs.

By [@BrynCooke](https://github.com/BrynCooke) in https://github.com/apollographql/router/pull/9716

### Fix flaky `entity_cache_basic` integration test ([Issue #9729](https://github.com/apollographql/router/issues/9729))

The test's short cache TTLs (2s/10s) could expire mid-test under CI load, racing against the wall-clock cost of building three sequential `TestHarness` instances and causing the invalidation-count assertion to see an already-expired (rather than freshly-invalidated) entity. TTLs are widened to 60s so they're no longer load-bearing for timing. (A separate, already-fixed failure mode in this same test — non-deterministic Redis key lookup — was resolved in #9666.) No production code changed.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/9732

## 📚 Documentation

### Fix caching documentation to use environment variables for Redis credentials

The `caching.mdx` documentation contained incorrect variable expansion links and hardcoded `username`/`password` values in the Redis configuration YAML examples. This update corrects the variable expansion to reference the right links and updates the YAML snippets to use environment variable references, consistent with best practices for managing sensitive credentials.

By [@srinivas-sampath-apollo](https://github.com/srinivas-sampath-apollo) in https://github.com/apollographql/router/pull/9268

### Document network-path considerations for long-lived subscription connections ([PR #9318](https://github.com/apollographql/router/pull/9318))

A new "Network path considerations for client connections" section in the subscription configuration docs explains how proxies, CDNs, gateways, and corporate firewalls between the client and the router can produce 504 errors. It names three failure modes (response buffering, short idle/read/response timeouts, asymmetric paths between the router and the client), points readers at the `apollo.router.operations.subscriptions.terminated.client` metric for distinguishing router-side from intermediary-side failures, and gives the configuration recommendation up front.

By [@andywgarcia](https://github.com/andywgarcia) in https://github.com/apollographql/router/pull/9318



# [2.17.0] - 2026-07-24

## 🚀 Features

### `response_cache` can now emit a `Cache-Tag` header for CDN-side purging ([Issue #9481](https://github.com/apollographql/router/issues/9481))

If you cache router responses at a CDN or reverse proxy in front of the router, the CDN previously had no way to know *what* to purge when your underlying data changed — `Cache-Control` only governs freshness (TTL), not invalidation. A new opt-in `response_cache.cdn_invalidation` block closes that gap: the router emits a response header carrying the same invalidation labels it already uses for active invalidation against its own Redis cache, so you can purge your CDN's edge cache using the CDN's own tag-based purge API.

```yaml title="router.yaml"
response_cache:
  enabled: true
  cdn_invalidation:
    enabled: true
  subgraph:
    all:
      enabled: true
      redis:
        urls: ["redis://..."]
```

The header's value is a delimited list of labels drawn from the same sources already used for Redis invalidation (`@cacheTag` directives and the `apolloCacheTags`/`apolloEntityCacheTags` response extensions) — no schema changes required if you've already set those up. Each label is one of three tiers, coarsest to finest:

- `subgraph-{name}` — every subgraph touched by the response.
- `type-{subgraph}-{type}` — every distinct `(subgraph, GraphQL type)` pair touched.
- the exact tag value from `@cacheTag`/the extensions, unchanged.

All three tiers are always sent together (subject to the size limit below), so you can escalate from purging a single fine-grained tag up to an entire subgraph's cached data if you're not confident a narrower purge fully propagated across every CDN edge location.

This is independent of the router's Redis-backed invalidation indexes: you don't need Redis response caching enabled, and you don't need the `cache_tag` invalidation index on, for the header to work correctly — including on a cache hit, since the labels needed to rebuild the header are persisted alongside the cached entry.

Configuration:

```yaml title="router.yaml"
response_cache:
  cdn_invalidation:
    enabled: true
    header_name: "Cache-Tag"          # e.g. "Surrogate-Key" for Fastly
    header_delimiter: ","             # e.g. " " for Fastly
    max_bytes: 16384                  # matches Cloudflare's default Cache-Tag limit
    experimental_on_overflow: truncate # "truncate" | "drop"
```

When a response's full label set would exceed `max_bytes`, the router packs the header coarsest-first and drops whatever doesn't fit, finest-grained first — so an oversized response still gets a usable header rather than none at all. That default (`truncate`) favors availability over precision: the response still gets cached at the CDN, just with a coarser invalidation surface than it ideally would have.

For cases where that tradeoff isn't acceptable — where caching data you can't fully invalidate by its intended fine-grained tag is worse than not caching it at all — set `experimental_on_overflow: drop`. This omits the header entirely whenever truncation would otherwise occur, so you can pair it with a CDN-side rule that forces cache bypass on a missing header, guaranteeing you never end up with cached data whose purge surface is narrower than what your invalidation logic expects. It's marked experimental because it's a deliberate, opt-in safety valve rather than the router's default posture, and its shape may still change.

With `response_cache.debug: true`, the cache debugger now also shows the labels behind each cache entry and, per response, the `Cache-Tag` header's outcome, value, untruncated size, and whether it was actually emitted. Three new metrics (`cdn_tag_header.outcome`, `cdn_tag_header.untruncated_size`, `cdn_tag_header.error`) track header emission, truncation, and errors.

Off by default; existing deployments see no behavior change.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/9811

# [2.16.1] - 2026-07-20

## 🐛 Fixes

### Fix input-object and enum variable coercion to respect the API schema

When a client sent an operation with an unknown field on an input-object variable, the router's `VALIDATION_INVALID_TYPE_VARIABLE` error message embedded the full composed input type definition, including federation directives (`@join__type`, `@tag`, etc.) and internal subgraph names, regardless of the `introspection` or `redact_query_validation_errors` settings. This error now reports only the type name, matching the existing behavior for enum and scalar coercion errors.

Separately, variable coercion validated input-object fields and enum values against the internal supergraph schema rather than the client-facing API schema, so a variable could reference an `@inaccessible` field or enum value even though the same reference would be rejected in the operation document itself. Variable coercion now validates against the API schema, consistent with how operation documents are already validated.

By [@carodewig](https://github.com/carodewig)

### Fix coercion and validation of default values

Default values in schemas and operations are now coerced and validated more correctly, fixing several bugs:

- Fixed invalid default values not being reported as errors.
- Removed default value auto-expansion logic.
- Restricted non-list value coercion to operations.
- Fixed missing coercion edge cases to always reject null values applied to non-null types.
- Fixed validation of unknown fields in input object default values.
- Added missing enum value validations to ensure they are valid and are part of the enum definition.
- Added missing validation for `@deprecated` on required arguments and input fields.

By [@sachindshinde](https://github.com/sachindshinde)

### Update operation validation to enforce unique `@defer` labels

The query planner now rejects operations that reuse a `@defer` label, so labels are unique within an operation.

By [@duckki](https://github.com/duckki)

### Treat list sizes as non-negative in demand control cost estimation

Demand control now bounds the list sizes it uses when estimating operation cost. Slicing-argument values (for example `first`) provided as negative integers are clamped to zero, and configured `list_size` defaults use a saturating conversion so that very large values cannot wrap. This keeps an operation's estimated cost from being computed lower than the work it represents.

By [@abernix](https://github.com/abernix)

### Enforce `http_max_request_bytes` on GraphQL queries sent via HTTP GET

The router's `limits.http_max_request_bytes` setting previously only limited the size of the HTTP request body, so it had no effect on GraphQL-over-HTTP GET requests, which carry the query in the URL's query string instead of the body. In environments with a strict `http_max_request_bytes` configured, this allowed the limit to be bypassed by sending a GET request instead of a POST.

GET requests are now checked against the same `http_max_request_bytes` limit, measured against the byte length of the URI's query string, and rejected with a 414 (URI Too Long) response if it's exceeded.

Note that this measures the percent-encoded query string, which is larger than the same query's byte count in a compact POST JSON body (URL encoding can expand some characters to 3 bytes each). A query that fits under the limit as a POST body may need a slightly higher limit to also fit as a GET query string.

By [@carodewig](https://github.com/carodewig)

### Reject JWTs that omit the `iss` claim when a JWKS entry configures an `issuers` allowlist

When a JWKS entry is configured with an `issuers` allowlist, the router now rejects a validly-signed JWT that omits its `iss` claim (or sets it to `null`), instead of accepting it. Previously a token could sidestep the allowlist by not carrying an issuer at all, even though a token presenting a non-matching issuer was already rejected.

This matches how the router already handles the `aud` claim under an `audiences` allowlist: once an operator configures an allowlist, a token that cannot satisfy it is rejected. Behavior is unchanged when no issuers are configured — tokens with or without an `iss` claim are still accepted.

By [@carodewig](https://github.com/carodewig)

### Enforce a kid-specific JWKS entry's constraints instead of falling through to a less-specific entry

When two JWKS entries shared the same key material — one kid-specific and constrained by `issuer`/`audience`, the other algorithm-only and unconstrained — a token that should have been rejected by the constrained entry could be accepted through the unconstrained one. When searching for a key, a kid match and an algorithm match each scored equally, so a kid-specific entry (matched on kid only) and an alg-only entry (matched on algorithm only) tied and were both returned as candidates. Validation then verified the signature against the constrained entry, failed its issuer/audience check, and fell through to the unconstrained entry, which accepted the token.

When a token's key ID (`kid`) matches one or more JWKS entries, only those matching entries are now considered, and each is validated in turn. A token can no longer be accepted by falling through to an entry whose `kid` it never matched. Entries that share key material under the same `kid` but carry different constraints — for example, the same key duplicated across a multi-tenant identity provider — are all still tried, so legitimate multi-entry setups continue to work.

By [@carodewig](https://github.com/carodewig)

### Reject oversized `sha256Hash` values before hex-decoding in APQ

The Automatic Persisted Queries (APQ) layer decoded the client-supplied `sha256Hash` extension value with `hex::decode` before checking its length. A valid SHA-256 hash is always exactly 64 hex characters; a request with an arbitrarily large `sha256Hash` string (megabytes of valid hex) would still be hex-decoded in full, allocating memory and burning CPU proportional to the attacker-controlled input size before any comparison against the actual query hash occurred.

The router now rejects any `sha256Hash` whose length is not exactly 64 characters immediately, before attempting to decode it. This matches existing behavior for other malformed hashes: the request falls through to the normal `PERSISTED_QUERY_NOT_FOUND` response.

By [@carodewig](https://github.com/carodewig)

### Respect the persisted-query client-name scope in freeform safelist matching

Body-based (freeform) persisted-query safelist matching previously ignored the `clientName` scope declared in the PQ manifest, so an operation registered for one client was accepted for any client. Freeform matching now respects the manifest's client-name scope — trying the request's client name first and falling back to a client-agnostic entry — consistent with how ID-based lookup already behaves. Note that `clientName` is a self-reported, unauthenticated header and is not an authorization boundary.

By [@carodewig](https://github.com/carodewig)



# [2.16.0] - 2026-06-30

## 🚀 Features

### Add header masking for sensitive data in logs and telemetry ([PR #9155](https://github.com/apollographql/router/pull/9155))

Adds header masking configuration to automatically mask sensitive header values in router logs, telemetry events, and coprocessor communications. This prevents accidental exposure of credentials, API keys, session tokens, and other sensitive information in observability data.

**Key Features:**

- **Automatic masking** of common sensitive headers (authorization, cookie, x-api-key, etc.)
- **Fail-secure by default** — when no `masking:` block is configured, masking is enabled with a built-in sensitive-header list (authorization, cookie, set-cookie, x-api-key, etc.)
- **Independently configurable request and response masking** — different sensitive lists for headers leaving the router vs. headers coming back
- **Global and per-subgraph configuration** — set defaults under `headers.all` and override for specific subgraphs
- **Connector inheritance** — connectors inherit masking rules from their parent subgraph
- **Comprehensive coverage** across `router.request`, `router.response`, `supergraph.request`, `supergraph.response`, `connector.request`, `connector.response` telemetry events, coprocessor logging, OpenTelemetry spans, and Apollo trace-report header forwarding (`telemetry.apollo.send_headers`) — which now redacts the same sensitive headers as the rest of header masking instead of only a hardcoded `authorization`/`cookie`/`set-cookie` set
- **Case-insensitive matching** for header names

**Configuration:**

Masking is configured within the `headers` plugin, nested under `request` and/or `response` sections. By default both global and per-subgraph `sensitive_headers` lists are **additive**: any entries you provide are added to the built-in fail-secure list (authorization, cookie, set-cookie, x-api-key, …). Set `replace_defaults: true` on a global or per-subgraph block to opt out of the built-ins and treat that block's list as authoritative. A subgraph that enables masking always inherits the built-in defaults even when global masking is disabled.

```yaml
headers:
  # Global defaults applied to all subgraphs
  all:
    request:
      masking:
        enabled: true  # default
        # Additional headers to mask on top of the built-in fail-secure list.
        sensitive_headers:
          - x-custom-secret
    response:
      masking:
        enabled: true
        sensitive_headers:
          - x-internal-trace-id

  # Per-subgraph extensions (added to global + built-ins).
  subgraphs:
    products:
      request:
        masking:
          enabled: true
          sensitive_headers:
            - x-products-api-key

  # Example: replace the built-in list entirely (advanced).
  # all:
  #   request:
  #     masking:
  #       replace_defaults: true
  #       sensitive_headers:
  #         - x-only-this
```

**Per-selector override (telemetry):**

Telemetry header selectors — custom span/event/instrument attributes that read a request or response header — accept an optional `redact` field to override the masking rules for that single attribute:

- `redact: mask` — always mask this header's value, regardless of the masking config.
- `redact: allow` — always emit the raw value, ignoring the masking rules.
- omitted (default) — defer to the configured global/per-subgraph masking rules.

```yaml
telemetry:
  instrumentation:
    spans:
      router:
        attributes:
          my.auth.header:
            request_header: authorization
            redact: mask
```

> **Note:** Telemetry emitted at the shared `http_client` transport layer uses the global masking rules, because that layer has no subgraph identity. Per-subgraph overrides still apply at the subgraph and connector telemetry layers, and the global rules include the fail-secure defaults.
>
> **Note:** Masking applies to header *values*. In coprocessor debug logs, only the headers are masked — a request `body` or `context` that a coprocessor copies a sensitive header into is logged verbatim, so avoid placing secrets there if debug logging is enabled.

When enabled, sensitive header values are replaced with `***MASKED***` in debug logs and telemetry output while preserving header names for debugging purposes.

By [@zachfettersmoore](https://github.com/zachfettersmoore) in https://github.com/apollographql/router/pull/9155

### Add router telemetry selectors to count and extract fields from GraphQL response errors ([PR #9448](https://github.com/apollographql/router/pull/9448))

The telemetry `RouterSelector` surface gains two optional selectors for working with the GraphQL `errors` list on the router response:

- **`response_errors_count`** — evaluates a JSONPath against the `errors` payload and exposes the match count as an integer OpenTelemetry value. Use a path like `$[*]` to count every error, or a filter expression to count only errors that match specific extension codes, messages, or other fields.
- **`response_errors_field`** — runs a JSONPath per error object and collects the matched values into an OpenTelemetry string array attribute, so you can attach structured error detail (for example `$.message` or `$.extensions.code`) to custom metrics or log pipelines.

These selectors follow the same response-body wiring as the existing `response_errors` selector, so they are available once the serialized router response body is available for inspection.

By [@smyrick](https://github.com/smyrick) and [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/9448

### Allow configuring maximum cardinality for user-facing metrics ([PR #9220](https://github.com/apollographql/router/pull/9220))

Users can now set a `cardinality_limit` in their router config to override the OpenTelemetry SDK's default limit of 2000 distinct attribute combinations per metric. Once the limit is reached, additional attribute combinations are dropped and replaced with a single overflow series tagged `otel_metric_overflow="true"`, losing their per-attribute breakdown.

Note that raising the cardinality limit increases memory usage proportionally, since each allowed attribute combination consumes memory. Monitor `apollo.router.telemetry.metrics.cardinality_overflow` to detect when a metric is hitting its limit.

The limit can be set globally under `telemetry.exporters.metrics.common.cardinality_limit` and per-metric under individual `views[].cardinality_limit`. The per-metric setting takes precedence over the global one.

```yaml
telemetry:
  exporters:
    metrics:
      common:
        cardinality_limit: 5000
        views:
          - name: http.server.request.duration
            cardinality_limit: 20000
```

**Behavior change for existing `views[]` entries on non-histogram instruments.** Previously, any `views[]` entry without an explicit `aggregation` silently converted counters and gauges to histograms. A counter named `my.counter` with a per-view entry would emit `my_counter_bucket`/`my_counter_sum`/`my_counter_count` instead of `my_counter_total`. Per-view configuration (`cardinality_limit`, `rename`, `description`, `unit`, `allowed_attribute_keys`) now preserves the instrument's native aggregation.

If you were relying on this conversion (e.g., you have dashboards or alerts built on `_bucket`/`_sum`/`_count` series for a counter), add an explicit `aggregation: histogram` to the affected view to keep the previous behavior:

```yaml
views:
  - name: my.counter
    aggregation:
      histogram:
        buckets: [0.1, 0.5, 1.0]
```

By [@rregitsky](https://github.com/rossregitsky) in https://github.com/apollographql/router/pull/9220

### Configure independent sampling rates per tracing exporter ([PR #9582](https://github.com/apollographql/router/pull/9582))

You can now set a `sampler` on individual tracing exporters so that each exporter receives a different fraction of traces. Previously, `telemetry.exporters.tracing.common.sampler` applied globally and all exporters received the same set of spans.

The per-exporter `sampler` field is available on:

- `telemetry.exporters.tracing.otlp.sampler`
- `telemetry.exporters.tracing.zipkin.sampler`
- `telemetry.exporters.tracing.datadog.sampler`
- `telemetry.apollo.sampler`

The value uses the same trace-ID-based algorithm as `telemetry.exporters.tracing.common.sampler`, so it represents an absolute fraction of all requests — not a fraction of already-sampled spans. For example, to send 10% of traces to Apollo Studio but only 2% to an external OTLP endpoint:

```yaml
telemetry:
  exporters:
    tracing:
      common:
        sampler: 0.1
      otlp:
        enabled: true
        endpoint: ${env.DISTRIBUTED_TRACING_ENDPOINT}
        sampler: 0.02
```

The per-exporter `sampler` must not exceed `telemetry.exporters.tracing.common.sampler`; Router returns an error at startup if it does.

The `sampler` field is ignored on the Datadog exporter when `preview_datadog_agent_sampling` is enabled, because in that mode the Datadog agent controls sampling decisions and all spans must be forwarded unfiltered. The OTLP sampler is still respected in that mode (since OTLP typically targets a different backend), but a warning is emitted at startup — if the OTLP endpoint is also the Datadog agent, it may receive incomplete traces.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/9582

### Make `max_recursive_selections` configurable ([PR #9445](https://github.com/apollographql/router/pull/9445))

The router protects against deeply recursive or explosively large operations by counting the total number of selections encountered when recursively expanding fragment spreads. Previously this limit was hardcoded at 10,000,000. It can now be tuned via `limits.router.max_recursive_selections`:

```yaml
limits:
  router:
    max_recursive_selections: 10000000  # default
```

Reducing this value further restricts the complexity of operations the router will accept. The existing escape hatch (`APOLLO_ROUTER_DISABLE_SECURITY_RECURSIVE_SELECTIONS_CHECK`) still applies when the limit is exceeded.

Previously, setting `limits.router.warn_only` would not affect the max recursive selections check, this has now been changed to only emit a warning log if `warn_only` is set to true.

By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/9445

### Add per-subgraph `indexes` configuration to `response_cache` invalidation ([Issue #9521](https://github.com/apollographql/router/issues/9521))

Adds a new `indexes` block under each subgraph's `response_cache.subgraph.<name>.invalidation` configuration, letting operators choose which invalidation indexes Apollo Router maintains in Redis for that subgraph. All three indexes are enabled by default, so existing deployments are unchanged.

```yaml
response_cache:
  enabled: true
  invalidation:
    listen: "127.0.0.1:3000"
    path: "/invalidation"
  subgraph:
    all:
      enabled: true
      invalidation:
        enabled: true
        shared_key: "${env.INVALIDATION_SHARED_KEY}"
        indexes:                # all three default to true; omit fields you want kept on
          subgraph: false       # disable `By subgraph` invalidation for this subgraph
          type: false           # disable `By type` invalidation for this subgraph
          # cache_tag inherits its default (true) and continues to be honored
    subgraphs:
      networkapi_subgraph:
        invalidation:
          enabled: true
          indexes:
            type: false         # mix per subgraph; other fields inherit their defaults
```

When a subgraph's `indexes` block disables a mode, the corresponding ZSET writes are skipped on cache inserts and the `/invalidation` endpoint returns HTTP 400 with a structured error for requests of that kind. Operators with workloads that only ever invalidate by a subset of modes can use this to tailor `response_cache`'s indexing to their access pattern.

**Index changes are additive only.** Enabling a previously-disabled index does not retroactively populate it for entries that were written under the prior configuration. If a deployment changes `indexes.subgraph` from `false` to `true`, the `subgraph-{name}` ZSET will only see entries written after the change; pre-change entries are invisible to `By subgraph` invalidation requests until they age out via TTL. To bring a newly-enabled index online over the full cache set, flush Redis (or the affected namespace) before turning the index on.

By [@ebylund](https://github.com/ebylund) in [PR #9531](https://github.com/apollographql/router/pull/9531)

## 🐛 Fixes

### Fix `Cache-Control` parsing and serialization in the response cache ([PR #9562](https://github.com/apollographql/router/pull/9562))

The response cache's `Cache-Control` handling has been refactored and several bugs fixed:

- **`stale-if-error=N` parse error fixed**: Subgraph responses containing `stale-if-error=600` previously caused a `SUBREQUEST_HTTP_ERROR`. The directive is now stored as `Option<u64>` and parsed correctly.
- **Rolling-upgrade serde compatibility**: Old Redis entries that stored `stale-if-error` or `stale-while-revalidate` as a boolean are now transparently deserialized instead of failing.
- **Extension-only `Cache-Control` headers**: A header containing only unrecognized extension directives (e.g. `cdn-cache-control=300`) is now treated as `no-store` rather than being cached indefinitely with no TTL.
- **`s-maxage` preserved separately from `max-age`** throughout parsing, merging, and serialization.
- **Extension directive values**: Directives whose values contain `=` (e.g. `cdn-cache-control=rev=abc`) are now correctly passed through to the `_ => {}` wildcard instead of returning a parse error, per RFC 9111 §5.2.
- **`no-cache` field-specific form**: `no-cache="Authorization"` (RFC 9111 §5.2.2.4) now correctly permits caching rather than being treated as a blanket revalidation directive.
- **Clock skew**: Cache entries whose `created` timestamp is in the future are now treated as expired.
- **`public`/`private` mutual exclusion**: The response serializer now correctly suppresses `public` when `private` is also set.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/9562

### Fix Redis replica routing failure caused by lazy connections with even replica counts ([Issue/PR #9589](https://github.com/apollographql/router/pull/9589))

When a Redis cluster had an even number of replicas, the router's use of `lazy_connections = true` could trigger a bug in fred's round-robin replica selection logic. Fred increments its round-robin counter when searching for a routable replica, and increments it again when it can't find one before requeuing the command. With an even replica count this causes fred to consistently target replicas that have no established connection, leading to GET failures falling through to backends and Redis CPU spikes.

Switched to `lazy_connections = false` (eager connections) so all replica connections are established upfront. The `RouteableReplicaFilter` that was the original motivation for lazy connections — preventing unroutable replicas from entering the routing table — continues to handle that responsibility, making the blast-radius isolation that lazy connections provided redundant.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/9589

### Emit `graphql.error.extensions.code` on span events for all counted GraphQL errors ([PR #9207](https://github.com/apollographql/router/pull/9207))

The `apollo.router.operations.error` metric carries `graphql.error.extensions.code` for every counted GraphQL error, but the matching span event only fired for errors raised by the `demand_control` and `connectors` plugins. Subgraph-returned, supergraph, execution, and router parse/validation errors reached OTLP traces without the code attribute, so trace-based consumers could not attribute errors to specific codes the way metric-based consumers already could.

The router now also emits the span event from `count_operation_errors` as a catch-all, gated on the same flag as the metric (`telemetry.apollo.errors.preview_extended_error_metrics: enabled`). The `connectors` and `demand_control` plugins continue to emit on their own spans so the event keeps the source-site attributes (connector coordinate, demand control context, etc.); to avoid double-emission, `graphql::Error` carries a non-serialized `span_event_emitted` flag that the catch-all checks and respects. The metric still increments either way, and the flag is never serialized into the user-facing error response.

By [@david-castaneda](https://github.com/david-castaneda) in https://github.com/apollographql/router/pull/9207

### Reduce Redis maintenance worker backpressure with batch-drain and deduplication ([PR #9642](https://github.com/apollographql/router/pull/9642))

The response cache uses Redis ZSETs as invalidation indexes — each cache entry is a member scored by its expiry timestamp. A background maintenance worker periodically calls `ZREMRANGEBYSCORE` to purge expired members. Under heavy write load, the worker's channel could accumulate thousands of identical keys, causing it to issue redundant Redis commands and fall behind.

This fix changes the worker to batch-drain up to 1,000 pending keys per cycle and deduplicate them into a `HashSet` before issuing any Redis commands, ensuring at most one `ZREMRANGEBYSCORE` call per unique key per cycle regardless of how many duplicates were queued.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/9642

### Clamp license timers to a safe limit ([PR #9561](https://github.com/apollographql/router/pull/9561))

A router started with a license whose expiry date falls more than roughly two years in the future crashed on startup with invalid deadline; err=Invalid. It now starts and serves traffic normally with such licenses.

By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/9561

### Report missing fields as coercion errors and suppress redundant errors ([PR #9549](https://github.com/apollographql/router/pull/9549))

When a requested field is missing from the merged subgraph response, emit a
`RESPONSE_VALIDATION_FAILED` error in `response.errors` — turned on by
`enable_result_coercion_errors`. Previously, missing fields were only reported in
`extensions.valueCompletion` (and only for non-nullable fields), not in `response.errors`.

Additionally, redundant coercion and `valueCompletion` errors along null-bubble paths are now
suppressed. Previously, a single bad value inside nested non-null types could produce multiple
duplicate entries — one per non-null wrapper in the bubble chain. Now each coercion failure produces
exactly one originating error in `response.errors` and one `valueCompletion` entry at the source,
with no nesting-level duplicates.

By [@duckki](https://github.com/duckki) in https://github.com/apollographql/router/pull/9549

### Ensure `client.name` and `client.version` attributes on router metrics can use selectors ([PR #9502](https://github.com/apollographql/router/pull/9502))

A recent change added `client.name` and `client.version` as standard attributes on `RouterAttributes` to support aliasing. This inadvertently caused the JSON schema to reject selector-based overrides e.g.

```yaml
client.name: 
  request_header: x-my-header
```

for those fields. We now support both the boolean/alias form, as well as the custom selector syntax.

By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/9502

### Prevent recursive input types from hanging composition or crashing expression validation ([PR #9524](https://github.com/apollographql/router/pull/9524))

A self-referential connector input type (e.g. `input Node { child: Node }`) previously caused two problems:

- During schema expansion, the input visitor's iterative `walk` would re-enter the same group indefinitely, consuming memory until composition was killed (previously reported as `Type "X" has already been pre-inserted`).
- During `@connect` expression validation, `resolve_shape` would recurse through the type's `Object` fields without a cycle guard, causing a stack overflow.

Recursive inputs now expand correctly and validate without unbounded recursion. When the validator re-enters a schema-defined named shape that is already on the resolution stack, it short-circuits to `Unknown` rather than walking the cycle.

By [@briannafugate](https://github.com/briannafugate) in https://github.com/apollographql/router/pull/9524

### Ensure errors-as-data extensions deep-merge with connector error defaults ([PR #9575](https://github.com/apollographql/router/pull/9575))

When a connector's `isSuccess` evaluates to false and the user has configured `errors.extensions`, the resulting top-level error now correctly deep-merges the user-supplied extensions into the default extensions object. Previously, a mapping like `errors.extensions: "http: { myField: ... }"` would wipe out the default `http: { status }` field; now both appear side-by-side, matching the [public docs](https://www.apollographql.com/docs/graphos/connectors/responses/error-handling) contract that defaults are retained alongside user fields.

This PR also adds `Connector::output_shape()` as foundation API for downstream validators (entity-key checker, type walker) to reason about both the success and error branches of an errors-as-data connector via `Shape::one([selection.shape(), errors_shape()], [])`. No existing validator behavior changes in this PR.

By [@briannafugate](https://github.com/briannafugate) in https://github.com/apollographql/router/pull/9575

### Restore defer dependencies that were lost by query plan reduction ([PR #9443](https://github.com/apollographql/router/pull/9443))

This fixes a query planner bug where the deferred block of an `@defer` query could be missing field values that should have been forwarded from the primary block, resulting in `null` fields or absent data in the deferred chunk at runtime.

When the query planner builds the fetch dependency graph, it runs a reduction step that prunes redundant "must run before" edges. That step could drop edges whose source fetch was the only producer of fields the deferred block needed (typically `__typename` or entity keys). The planner now detects those dropped edges and restores them as deferred dependencies so the deferred block receives the values it needs.

By [@duckki](https://github.com/duckki) in https://github.com/apollographql/router/pull/9443

### Fix cross-section hash collision in subgraph `Request::to_sha256` ([Issue/PR #9497](https://github.com/apollographql/router/pull/9497))

The subgraph dedup hash concatenated its sections (headers, claim, operation_name, query, variables, extensions) with no domain separator. An empty section followed by a populated one fed the hasher the same bytes as the populated section followed by an empty one, so a request with `variables: {"k": "1"}, extensions: {}` produced the same SHA-256 as a request with `variables: {}, extensions: {"k": "1"}`. Because this hash drives the subgraph dedup cache and subscription dedup keying, the cache could serve one request's response back to a semantically distinct request.

Tag each section with a two-byte sentinel (`\0H`, `\0C`, `\0O`, `\0Q`, `\0V`, `\0E`) before its bytes, so cross-section collisions are no longer possible. Added two regression tests covering the `variables` ↔ `extensions` swap and the `operation_name` ↔ `query` concatenation collision.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/9497

### Resolve fields selected beneath list-shaped arrow methods like `->entries` in connect v0.4 ([PR #9619](https://github.com/apollographql/router/pull/9619))

Composition with connect v0.4 reported spurious `CONNECTORS_UNRESOLVED_FIELD` errors for fields selected
beneath an `->entries` sub-selection — e.g. `attributes: attributes->entries { key value }` against
`attributes: [AttributesEntry]` left `AttributesEntry.key` and `AttributesEntry.value` "unresolved", even
though the selection plainly resolves them. The identical schema composed cleanly under connect v0.3.

Cause: v0.4's shape-based selection validator only collected seen fields for object-shaped selections;
list-valued shapes — produced by methods with statically known list outputs, like `->entries` — fell
through a catch-all and contributed no seen fields. The validator now walks `Array` shapes by validating
each item shape against the field's (already list-unwrapped) inner named type.

By [@fernando-apollo](https://github.com/fernando-apollo) in [PR #9619](https://github.com/apollographql/router/pull/9619)

### Only delete coprocessor context keys from those that were sent in a given stage ([PR #9519](https://github.com/apollographql/router/pull/9519))

Addresses a race condition where context keys added by concurrent parallel subgraph stages could unintentionally be deleted.


By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/9519

### Stabilize subgraph dedup hash against HeaderMap iteration order ([PR #9497](https://github.com/apollographql/router/pull/9497))

The `SubgraphRequest::to_sha256` helper, used as the key for subscription dedup
and the dedup-cache fast path, iterated `http::HeaderMap` directly. `HeaderMap`
does not guarantee a stable iteration order across requests, so two logically
identical requests could produce different SHA-256 hashes and miss the dedup
cache. The previous implementation acknowledged this with a `// this assumes
headers are in the same order` comment but did not enforce it. Header pairs are
now sorted before being fed to the hasher, making the hash deterministic for a
given set of (name, value) entries regardless of insertion order.

This also fixes a macOS-only flake in
`integration::subscriptions::ws_passthrough::test_subscription_ws_passthrough_dedup`,
where header bucket ordering differed often enough to defeat dedup in practice.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/9497

### Prevent scalar-list selections from being flagged as group selections in connect v0.4 ([PR #9636](https://github.com/apollographql/router/pull/9636))

Composition with connect v0.4 reported a spurious `GROUP_SELECTION_IS_NOT_OBJECT` error for a renamed
arrow-method projection over a nested-list scalar field — e.g. `data: data->map(@->map(@->toString))`
against `data: [[String]]` produced "selects a group `data {}`, but `ReportData.data` is of type `String`
which is not an object." The selection is a scalar projection, not a group selection, and the field is
`[[String]]`. The identical schema composed cleanly under connect v0.3.

Cause: the shape-based group-selection check treated every `Array`-shaped selection as a group selection,
then required the field's type to be an object. A list is now treated as a group selection only when its
element shape is itself a group (a list of objects), so a list of scalars validates cleanly. This is a
sibling fix to [PR #9619](https://github.com/apollographql/router/pull/9619), in the group-selection
detector rather than the seen-fields walker.

By [@benjamn](https://github.com/benjamn) in [PR #9636](https://github.com/apollographql/router/pull/9636)

## 📃 Configuration

### Deprecate `traffic_shaping.deduplicate_variables` field ([PR #9586](https://github.com/apollographql/router/pull/9586))

The router config field `traffic_shaping.deduplicate_variables` is now deprecated. Since variable deduplication is unconditionally enabled, the field is silently ignored and will be removed. A warning will now be issued at startup when this field is set to alert operators to remove the field from their config.

By [@conwuegb](https://github.com/conwuegb) in https://github.com/apollographql/router/pull/9586

### Remove the `preview_connect_v0_4` opt-in for Connect v0.4 ([PR #9644](https://github.com/apollographql/router/pull/9644))

Using Connect spec v0.4 in a subgraph (via `@link(url: "https://specs.apollo.dev/connect/v0.4")`) no longer requires setting `connectors.preview_connect_v0_4: true` in `router.yaml`. Linking the v0.4 spec is itself a sufficient opt-in, so the router no longer rejects these schemas at startup. The `preview_connect_v0_4` configuration key is now a deprecated no-op; it continues to be accepted so existing configurations keep working, and can be safely removed.

By [@benjamn](https://github.com/benjamn) in https://github.com/apollographql/router/pull/9644

## 🛠 Maintenance

### Fix Linux flake in response_cache::integration_test_basic (Redis readiness) ([PR #9497](https://github.com/apollographql/router/pull/9497))

`integration::response_cache::integration_test_basic` was flaking on Linux CI with `Redis error … kind: Timeout` during the second `TestHarness` request. The router's response cache uses fred's default `default_command_timeout` of 500ms; under CI load the second harness's freshly-built fred pool was being asked to issue its first per-client lookup before Redis (or the host) had stabilised after teardown of the first harness's pool, exceeding the 500ms budget.

This is a test-only change. Before each `TestHarness::builder()` invocation in this test, we now prove Redis can complete a full PING round-trip from a brand-new fred client within a tight per-attempt budget, retrying against a deadline. If Redis can serve a cold-start command quickly, the router pool's first command will not race the 500ms timeout. No sleeps, no widened timeouts, no retries added to nextest, no `#[ignore]`.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/9497

### Deprecate `apollo_router::otel_compat` ([PR #9573](https://github.com/apollographql/router/pull/9573))

`otel_compat::HeaderExtractor` and `otel_compat::HeaderInjector` are now deprecated. The `opentelemetry_http` crate (v0.31+) already ships identical types that work with `http` 1.x.

Use `opentelemetry_http::HeaderExtractor` and `opentelemetry_http::HeaderInjector` directly. These types will be removed in a future major version.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/9573

### Retry `mise install` in CircleCI to absorb transient GitHub release fetch failures ([PR #9497](https://github.com/apollographql/router/pull/9497))

The `install_mise` step in `.circleci/config.yml` ran `mise install` exactly once, so any transient 404 from GitHub releases (mise's aqua backend pulls each pinned tool from `github.com/.../releases/download/...`) failed an otherwise-healthy job. We've seen this surface as three different jobs failing in the same workflow, each on a different tool (kubeconform, protoc, gh) — the signature of intermittent CDN/rate-limit flakes rather than a config bug.

Wrap both invocations (Linux/macOS and Windows) in a 3-attempt loop with linear 5s/10s backoff. On the third failure the step still exits non-zero so genuine configuration errors are not masked.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/9497

### Fix Linux flake in samples::/enterprise/connectors-defer ([PR #9497](https://github.com/apollographql/router/pull/9497))

The `/enterprise/connectors-defer` samples test was intermittently failing on Linux CI with:

```
expected: [{"data":{"m":{"f":"1"}},"hasNext":true},{"hasNext":false,"incremental":[...],"path":["m"]}]
received: [{"data":{"m":{"f":"1"}},"hasNext":true},{"hasNext":true,"incremental":[...],"path":["m"]},{"data":null,"hasNext":false}]
```

This is the well-known two-shape framing of deferred multipart responses (see `filter_stream` race in `execution/service.rs`): both forms are spec-compliant, and which one the router emits depends on whether the channel disconnects before or after the final `try_recv`. PR #9263 introduced a `deferred_responses_equivalent` helper to bridge the two shapes, but its index-based fast-path comparison was fragile enough that this exact case still slipped through in CI (3 occurrences in the last 14 days, most recent CircleCI job 377016 on 2026-05-21).

The fix replaces the indexing logic with a small `collapse_terminator` normalizer that, when an array ends in `{ data: null, hasNext: false }` preceded by a chunk with `hasNext: true`, drops the terminator and flips the preceding chunk's `hasNext` to `false`. The equivalence check then becomes plain equality of the two normalized forms — symmetric, free of off-by-one risk, and trivially correct for fast-path inputs (which pass through unchanged). No router behaviour changes; this is a test-harness fix only.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/9497

### Emit startup warning when deprecated `Static(String)` telemetry selector is used ([Issue #1766](https://github.com/apollographql/router/issues/1766))

The string shorthand form for static telemetry attribute selectors (e.g. `my_attribute: "value"`) is now deprecated and will log a warning at startup. Use the object form instead:

```yaml
my_attribute:
  static: "value"
```

The object form additionally supports typed values (bool, int, float, array), making it strictly more capable than the string shorthand.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/issues/1766

### Fix Linux flake in `apollo_otel_traces::test_send_variable_value` (accounts subgraph ECONNRESET) ([PR #9497](https://github.com/apollographql/router/pull/9497))

`apollo_otel_traces::test_send_variable_value` flaked on CircleCI's Linux executor whenever the public Apollo demo subgraphs (`https://*.demo.starstuff.dev/`) reset the TLS connection mid-request. The router surfaced the failure as `SubrequestHttpError { service: "accounts", reason: "Connection reset by peer (os error 104)" }`, which then turned the `apollo.subgraph.name=accounts` `http_request` span's status from `code: 0` (OK) to `code: 2` (ERROR) and dropped the `apollo_private.ftv1` attribute — both of which the snapshot expects to be present and OK. See the original CircleCI job 377214 for the captured trace log.

**Root cause**

`tests/fixtures/supergraph.graphql` hardcodes the live demo subgraph URLs (e.g. `@join__graph(name: "accounts", url: "https://accounts.demo.starstuff.dev/")`), and the existing `get_router_service` helper opts into real network egress via `with_subgraph_network_requests()`. The test therefore made real HTTPS calls to a third-party host every run; an `ECONNRESET` from that host was indistinguishable (to the snapshot) from a router bug.

**What changed**

Introduced a localhost wiremock (`start_demo_subgraphs_mock_server`) that serves canned federation responses for the three demo subgraphs — `accounts`, `products`, `reviews` — at distinct paths, each returning a valid FTV1 trace blob captured from the live demo deployment. A companion helper, `get_router_service_with_subgraph_mock`, wires `override_subgraph_url` config into the harness so the router rewrites the hardcoded `https://*.demo.starstuff.dev/` URIs to the wiremock. The FTV1 bytes are redacted by `assert_report!`, so the existing snapshot still matches.

Scope is intentionally narrow to ROUTER-1814: only `test_send_variable_value` is migrated to the mock-backed path. The same flake mode applies to other tests in this file that go through `get_trace_report` (e.g. `non_defer`, `test_client_name`, `test_send_header`); those will be addressed in follow-up tickets.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/9497

### Bound `dump_stack_traces()` with a timeout so a wedged child can't eat the panic output ([PR #9497](https://github.com/apollographql/router/pull/9497))

`IntegrationTest::dump_stack_traces` in `apollo-router/tests/common.rs` (Linux-only) is the synchronous diagnostic invoked immediately before a panic in three deadline-expiry sites (`wait_for_log_message`, `assert_log_not_contains`, `assert_shutdown_with_deadline`). It calls `rstack::TraceOptions::trace(pid)`, which has no internal timeout and is backed by `PTRACE_ATTACH`. If the target router child is in `TASK_UNINTERRUPTIBLE` or has wedged signal handling, the attach blocks indefinitely, outliving the panic and letting nextest's slow-timeout kill the whole process without ever surfacing the deadline message.

Wrap the `rstack` call in `tokio::task::spawn_blocking` + `tokio::time::timeout(10s)`. The function becomes `async`; the three callers are already in `async fn` so the migration is mechanical. On timeout, a clear message is logged so the operator knows the diagnostic was skipped — not that nothing happened. Happy-path `rstack::trace` on a responsive process completes in ~100 ms, well under the 10 s ceiling.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/9497

### Add the `connect-migrate` CLI for migrating Connectors schemas to `connect/v0.4` ([PR #9574](https://github.com/apollographql/router/pull/9574))

Adds `connect-migrate`, a command-line tool for migrating Apollo Connectors schemas to `connect/v0.4`, built behind the non-default `connect-migrate` cargo feature of `apollo-federation`. It is not part of the router runtime — the binary is built and distributed separately (via [`apollographql/connect-migrate`](https://github.com/apollographql/connect-migrate)).

`connect-migrate analyze` dual-parses every `@connect(selection: …)` at a schema's currently-linked `connect/v0.n` against the `v0.4` target and emits an agent-facing manifest sorting each divergent site into deterministic `$.` rewrites, output-identical no-ops, and genuine questions for the developer. It is the supported upgrade path for the `connect/v0.4` selection behavior change (where a primitive in value position is now read as a literal rather than a property access).

By [@benjamn](https://github.com/benjamn) in https://github.com/apollographql/router/pull/9574

### Migrate `test_metrics_with_client_name_http_header` to subgraph mock ([Issue/PR #9497](https://github.com/apollographql/router/pull/9497))

Scope-miss fix on ROUTER-1827 / commit `1f50ccc51`. The PR description claimed "all 6 `apollo_reports::test_metrics_with_*` tests now sandboxed" but `test_metrics_with_client_name_http_header` was missed — it still called the live-network `get_metrics_report`. Same `ECONNRESET`-from-public-demo flake mode (ROUTER-1814 / ROUTER-1823 / ROUTER-1827) applied. One-line swap to `get_metrics_report_with_subgraph_mock`, matching the other five siblings.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/9497

### Restore `cargo-llvm-cov` to mise so nightly macOS coverage stops failing ([PR #9497](https://github.com/apollographql/router/pull/9497))

The `cargo:cargo-llvm-cov` pin was dropped from `.config/mise/config.toml` during the May 2025 mise migration. The `do_coverage` CircleCI step still invokes `cargo llvm-cov nextest`, with no installer anywhere else in the repo. Nightly `coverage-macos_test` has been red on `dev` since 2026-04-09 (~30 consecutive runs) once the macOS executor stopped providing the binary out of band. Re-pin the latest stable (`0.8.7`).

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/9497

### Close apollo_reports family flake — finish migrating remaining live-network callers ([Issue/PR #9497](https://github.com/apollographql/router/pull/9497))

Three follow-ups to ROUTER-1823 / ROUTER-1827 / ROUTER-1829 that surfaced in the 2026-05-28 last-24h CI sweep:

**B.** Migrated `test_persisted_query_by_id_stats` (`apollo_reports.rs:1199`) — the actual test that flaked with `Connection reset by peer` from `products.demo.starstuff.dev` on CircleCI build [379461](https://circleci.com/gh/apollographql/router/379461) — from `get_metrics_report` to `get_metrics_report_with_subgraph_mock`. Snapshot re-blessed against the wiremock's canonical FTV1 shape (gains per-field stats for `upc`).

**C.** Added `get_batch_router_service_with_subgraph_mock` + `get_batch_trace_report_with_subgraph_mock` helpers (mirrors the existing `*_with_subgraph_mock` pair). Migrated all 3 callers of `get_batch_trace_report` (`apollo_reports.rs:894`, `1088`, `1236`), including the actual test that flaked with `502 Bad Gateway` from `reviews.demo.starstuff.dev` on CircleCI build [379415](https://circleci.com/gh/apollographql/router/379415) — `test_demand_control_trace_batched`. Deleted the now-dead `get_batch_trace_report` helper.

**D.** Migrated the last `get_trace_report` caller (`test_condition_if` at line 819) from `get_trace_report` to `get_trace_report_with_subgraph_mock`, re-blessing `apollo_reports__condition_if(-2).snap` to reflect the wiremock's canonical field-ordering + type-info shape. Deleted the now-dead `get_trace_report` helper.

After this lands, **only `get_metrics_report` and `get_batch_metrics_report` callers remain on the live demo subgraphs** — those are tracked as a follow-up in POST-CLOSEOUT-CI-WATCH.md.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/9497

### Fix Linux flake in connectors::tests::test_operation_counter ([PR #9497](https://github.com/apollographql/router/pull/9497))

`plugins::connectors::tests::test_operation_counter` was intermittently failing on Linux CI with:

```
[Request 1]: Expected path /users/1, got /users/2
```

The test issues `query { users { id name username } }` against a mocked subgraph. Connectors resolves this as a root `/users` fetch followed by two entity fetches — `/users/1` and `/users/2` — that run in parallel. Wiremock records requests in the order they actually arrive at the mock server, which is non-deterministic for concurrent in-flight requests. The test was using `req_asserts::matches`, which compares the recorded sequence positionally to the matcher list, so any time `/users/2` won the race it failed the assertion.

The fix swaps the positional matcher list for the existing `Plan::Sequence(Plan::Fetch, Plan::Parallel(...))` helper — the same pattern already used by `test_root_field_plus_entity_plus_requires` and `test_entity_references` for exactly this scenario. The parallel branch matches by set membership rather than position, so request ordering between the two entity fetches no longer affects the result. The counter assertion is unchanged.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/9497

### Fix Linux flake in `apollo_reports::test_metrics_with_library_name_http_header` (products subgraph ECONNRESET) ([PR #9497](https://github.com/apollographql/router/pull/9497))

`apollo_reports::test_metrics_with_library_name_http_header` flaked on CircleCI's ARM Linux executor whenever the public Apollo demo subgraphs (`https://*.demo.starstuff.dev/`) reset the TLS connection mid-request. The router surfaced the failure as `SubrequestHttpError { service: "products", reason: "Connection reset by peer (os error 104)" }`, which then turned the recorded metrics shape (no subgraph errors, full `Product`/`Review`/`User` field counts) into a `topProducts: null` error payload, drifting the snapshot. See CircleCI job 378550 for the captured log.

**Root cause**

`tests/fixtures/supergraph.graphql` hardcodes the live demo subgraph URLs (e.g. `@join__graph(name: "products", url: "https://products.demo.starstuff.dev/")`), and the existing `get_metrics_report` helper opts into real network egress via `with_subgraph_network_requests()`. The test therefore made real HTTPS calls to a third-party host every run; an `ECONNRESET` from that host was indistinguishable (to the snapshot) from a router bug. Same flake mode as ROUTER-1814 in the sibling `apollo_otel_traces` binary.

**What changed**

Ported the wiremock pattern from `apollo_otel_traces` (`start_demo_subgraphs_mock_server` + `get_router_service_with_subgraph_mock`) into `apollo_reports.rs`, adapted for the `Report` collector and the `get_router_service` signature. Added a companion `get_metrics_report_with_subgraph_mock` and switched `test_metrics_with_library_name_http_header` over to it. The mock serves canned federation responses for `accounts`, `products`, and `reviews` at distinct paths and the router rewrites the hardcoded `https://*.demo.starstuff.dev/` URIs via `override_subgraph_url`. The FTV1 bytes are redacted by `assert_report!`, so the existing snapshot still matches.

Scope is intentionally narrow: only `test_metrics_with_library_name_http_header` is migrated. The same flake mode applies to the five sibling `test_metrics_with_*_http_header` / `test_metrics_with_*_request_extension` tests and other `get_metrics_report` / `get_trace_report` callers in this file; those will be addressed in follow-up tickets.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/9497

### Deprecate `persisted_queries.experimental_local_manifests` ([PR #9523](https://github.com/apollographql/router/pull/9523))

The `persisted_queries.experimental_local_manifests` configuration key is now deprecated. Operators using this key will see a deprecation warning at router startup directing them to the GA `persisted_queries.local_manifests` key, which has the same behavior. The deprecated key continues to work in 2.x via the existing config migration, but will be removed in 3.x.

```yaml
# Before
persisted_queries:
  enabled: true
  experimental_local_manifests:
    - ./manifest.json

# After
persisted_queries:
  enabled: true
  local_manifests:
    - ./manifest.json
```

By [@BobaFetters](https://github.com/BobaFetters) in https://github.com/apollographql/router/pull/9523

### Warn at startup when coprocessor uses deprecated 1.x context key mode ([PR #9632](https://github.com/apollographql/router/pull/9632))

The coprocessor plugin now emits a startup deprecation warning when `context: deprecated` is configured, in addition to the existing warning for the legacy boolean form `context: true`. Both forms opt into 1.x context key names and should be migrated to use `context: all` or selective context keys with current 2.x key names.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/9632

### Give `wait_for_log_message` extra headroom on Windows to stop Windows-only integration test flakes ([PR #9477](https://github.com/apollographql/router/pull/9477))

`IntegrationTest::wait_for_log_message` (used by `assert_started`, `assert_reloaded`, `assert_not_started`, and friends) had a fixed 30 s deadline. Windows CircleCI runners spawn subprocesses and dispatch filesystem-watch events noticeably slower than Unix, so reload-driven waits frequently ran right up against the ceiling — most visibly causing intermittent Windows failures of `integration::telemetry::metrics::test_prom_reset_on_reload` and `integration::rhai::all_rhai_callbacks_are_invoked` on `dev`. Bump the deadline to 60 s on Windows only; Unix runs are unchanged.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/9477

### Fix Linux flake in file_upload::body_limits::rejects_oversized_operations_field ([PR #9497](https://github.com/apollographql/router/pull/9497))

The `chunk_size_1_None` variant of `file_upload::body_limits::rejects_oversized_operations_field` flaked on Linux CI by panicking at the harness's 10 s `assert_shutdown` deadline with "unable to shutdown router".

The test built a single-shot streaming body and posted it through the default `reqwest::Client`, whose connection pool keeps the inbound TCP connection idle after the response. When the body arrives in one frame, the router fully drains it before multer trips the operations-field `SizeLimit` and returns 413, so the connection is pool-eligible from hyper's perspective. After the test calls `router.graceful_shutdown()`, the per-connection task in `handle_connection!` (`src/axum_factory/listeners.rs`) waits the full `connection_shutdown_timeout` (5 s default injected by the harness) for the idle client connection to close. On a loaded 2xlarge Linux runner that 5 s plus CI scheduling slack pushes total shutdown past the 10 s budget. The 100-byte chunked sibling variants escape because the body is aborted mid-upload, forcing the connection closed immediately.

The fix builds the request with `reqwest::Client::builder().pool_max_idle_per_host(0)`, matching the existing `no_keepalive_reqwest_client` pattern already used in `tests/integration/subgraph_response.rs` and `tests/integration/coprocessor.rs` for the same race. The test now closes its TCP connection as soon as the response is consumed, so the router exits within its normal shutdown window.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/9497

### Emit startup warning when deprecated `apollo.preview_entity_cache` plugin is used ([PR #9631](https://github.com/apollographql/router/pull/9631))

The `apollo.preview_entity_cache` plugin is deprecated and will be removed in Router 3.0. A warning is now logged at startup when it is enabled.

Migrate to `apollo.response_cache`, which supersedes it. The two plugins are mutually exclusive and cannot be enabled at the same time.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/9631

### Fix macOS flake in unix_tests::test_unix_socket_max_header_list_size::case_1 ([PR #9491](https://github.com/apollographql/router/pull/9491))

`integration::http_server::unix_tests::test_unix_socket_max_header_list_size::case_1_header_within_limits_of_config` had a residual flake on macOS arm64 CI even after the `drop(sender) + graceful_shutdown_with_deadline(20s)` pattern from PR #9418 was applied to its shared `#[rstest]` function body.

The companion `case_2_header_bigger_than_config` (server rejects with 431 before reading the body) was fully closed by that prior fix. `case_1` (server accepts the 10 MiB header and returns a successful GraphQL response) has one extra shoulder of the same drain race: the response body was never consumed before drop. In HTTP/2, dropping an unread `Incoming` body sends `RST_STREAM` on the response stream, which forces the server-side response-writer task through an error-path teardown instead of the END_STREAM happy path. On a busy macOS arm64 runner this extra cleanup — stacked on top of the 10 MiB request-header parse the server is still finishing — was enough to push the post-SIGTERM drain past `assert_shutdown`'s budget. `case_2` does not exhibit this shoulder because the 431 response carries no body to leave unread.

Fix: drain the response body to its natural END_STREAM with `body.collect().await` before dropping the sender. Applied unconditionally (it's a no-op on the 431 path's empty body) to keep the test linear and avoid a status-conditional split. The `drop(sender) + graceful_shutdown_with_deadline(20s)` pattern from #9418 stays in place — this is additive, not a replacement.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/9491

### Fix Windows wall-clock race in `uplink::license_stream::test_to_instant` ([Issue/PR #9497](https://github.com/apollographql/router/pull/9497))

`test_to_instant` asserted `past_instant < Instant::now()` after computing `past_instant` via `to_positive_instant`. On Windows the monotonic clock advances at ~16 ms ticks, so the two `Instant::now()` reads inside the same tick return the same value and the strict `<` fails. Loosen to `<=` (the function's actual contract is "≥ now at call time, ≤ now after"). Same T9 wall-clock class as ROUTER-1825's `router_overhead::tracker::test_no_subgraph_requests` fix.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/9497

### Add Redis readiness probe before 3rd `TestHarness::builder()` in `response_cache::integration_test_basic` ([Issue/PR #9497](https://github.com/apollographql/router/pull/9497))

ROUTER-1813 / PR #9495 added `wait_for_redis_responsive` probes before the first two `TestHarness::builder()` calls in `integration_test_basic` to defeat fred's 500 ms `default_command_timeout` racing the first command on a freshly-built pool. The preamble comment promises *"Before each `TestHarness::builder()` invocation in this test"* — but the third harness at line 1488 was missed. Add the same one-line probe to close the bug class the original PR set out to close. Surfaced by ultrareview on PR #9497.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/9497

### De-flake `router_overhead::tracker::test_no_subgraph_requests` ([Issue/PR #9497](https://github.com/apollographql/router/pull/9497))

Widen the wall-clock upper bound on `test_no_subgraph_requests` from 250 ms to 500 ms to match its three sibling tests in `apollo-router/src/plugins/telemetry/config_new/router_overhead/tracker.rs`. The lone outlier at 250 ms was flaking on macOS CircleCI executors under contention; the sibling tests document the rationale for the wider bound (see `test_sequential_subgraph_requests`).

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/9497

### Add fragment caching to `Query::apply_root_selection_set` ([PR #9469](https://github.com/apollographql/router/pull/9469))

Adds fragment caching to `Query::apply_root_selection_set` to significantly reduce time spent formatting responses from operations with deeply nested fragments.

By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/9469

### Optimize enum processing used for apollo studio metrics ([PR #9473](https://github.com/apollographql/router/pull/9473))

Performance in `apollo_studio_interop::extract_enums_from_selection_set` is improved for operations with deeply nested fragments.

By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/9473

### Fix macOS flake in `samples::/core/query2` (accounts subgraph ECONNRESET) ([PR #9497](https://github.com/apollographql/router/pull/9497))

`samples::/core/query2` flaked on CircleCI's macOS executor when the public Apollo demo subgraph `https://accounts.demo.starstuff.dev/` reset the TCP connection mid-request. The router surfaced it as `SubrequestHttpError { service: "accounts", reason: "Connection reset by peer (os error 54)" }`, and the assertion diff between the canned `{"me":{"name":"Ada Lovelace"}}` and the resulting error payload failed the test. See CircleCI job 376290 (macOS, `prep-2.14.1`, 2026-05-20).

**Root cause**

`tests/samples/core/query2/plan.json` declared `"subgraphs": {}`. The samples test driver (`apollo-router/tests/samples_tests.rs::load_subgraph_mocks`) only registers a wiremock subgraph override per entry in that map, so with an empty map the router fell through to the hardcoded supergraph URL `https://accounts.demo.starstuff.dev/` for the `me { name }` query. The expected response `Ada Lovelace` is in fact the live response from that public demo subgraph, so the test was relying on real public-internet egress for its happy path. That made every `ECONNRESET` from the demo host an indistinguishable flake. Same shape as ROUTER-1823 in `apollo_reports`.

**What changed**

Added a single `accounts` mock entry to `tests/samples/core/query2/plan.json` that returns the same `{"me":{"name":"Ada Lovelace"}}` body the test already asserts on. This is the same pattern the sibling `samples::/core/query1` already uses for its `accounts` mock. With the mock present, `load_subgraph_mocks` inserts an `override_subgraph_url` entry that points `accounts` at the local wiremock server, so the test no longer egresses to `*.demo.starstuff.dev`.

Scope is intentionally narrow: only `core/query2` had the empty-subgraphs leak. All other samples (`core/query1`, `core/defer`, `basic/interface-object`, the `enterprise/*` suites) already provide the necessary subgraph mocks, so no framework-level change is needed.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/9497

### Fix Linux flake in four `apollo_reports::test_metrics_with_*` siblings (products subgraph ECONNRESET) ([PR #9497](https://github.com/apollographql/router/pull/9497))

Four sibling `test_metrics_with_*` tests in `apollo-router/tests/apollo_reports.rs` flaked on CircleCI's AMD Linux executor (build 376289, prep-2.14.1, 2026-05-20) whenever the public Apollo demo subgraphs (`https://*.demo.starstuff.dev/`) reset the TLS connection mid-request. The router surfaced the failure as `SubrequestHttpError { service: "products", reason: "Connection reset by peer (os error 104)" }`, which then turned the recorded metrics shape into a `topProducts: null` error payload, drifting the snapshots.

**Root cause**

Identical to ROUTER-1823 (`test_metrics_with_library_name_http_header`): `tests/fixtures/supergraph.graphql` hardcodes live demo subgraph URLs, and `get_metrics_report` routes through `with_subgraph_network_requests()`, so the tests make real HTTPS calls to a third-party host every run. The four sibling tests share the same exposure.

**What changed**

Migrated the four remaining `test_metrics_with_*` siblings to the wiremock-backed `get_metrics_report_with_subgraph_mock` helper added in ROUTER-1823. Call signatures were identical — the helper was directly usable, no extension required. Tests migrated:

- `test_metrics_with_client_version_http_header`
- `test_metrics_with_library_version_http_header`
- `test_metrics_with_library_name_request_extension`
- `test_metrics_with_library_version_request_extension`

Scope is intentionally narrow: only the four `test_metrics_with_*` siblings exposed to the same flake mode are migrated. Other `get_metrics_report` / `get_trace_report` callers in this file (trace family, stats, persisted query variants) will be addressed in follow-up tickets if/when they flake.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/9497

### Close `apollo_reports` trace-report family flake (8 of 9 callers sandboxed) ([PR #9497](https://github.com/apollographql/router/pull/9497))

Two `apollo_reports` tests in the trace family flaked in the 2026-05-28 last-24h CI sweep against the public Apollo demo subgraphs:

- `test_persisted_query_by_id_stats` (CircleCI build 379461, ARM Linux): `Connection reset by peer (os error 104)` from `products.demo.starstuff.dev`
- `test_demand_control_trace_batched` (CircleCI build 379415, AMD Linux): `502: Bad Gateway` from `reviews.demo.starstuff.dev`

Same root-cause class as ROUTER-1814 / ROUTER-1823 / ROUTER-1827, deferred follow-up on those tickets: `apollo_reports::get_trace_report` still routed through `with_subgraph_network_requests()` against the live `https://*.demo.starstuff.dev/` hosts hardcoded in `tests/fixtures/supergraph.graphql`.

**What changed**

Added `get_trace_report_with_subgraph_mock` as a sibling of the existing `get_metrics_report_with_subgraph_mock` helper, using the same wiremock-backed `get_router_service_with_subgraph_mock` and the same canned subgraph responses (`start_demo_subgraphs_mock_server`). Migrated 8 of 9 `get_trace_report` call sites:

- `non_defer`, `test_condition_else`, `test_trace_id`, `test_trace_with_client_name_http_header`, `test_trace_with_client_version_http_header`, `test_send_header`, `test_send_variable_value`, `test_demand_control_trace`

**Why one site (`test_condition_if`) was left on the live helper**

The wiremock's canned FTV1 blob for the products subgraph emits the `Product` selection set in the order `upc`, `name`, which matches every other trace-family snapshot in this file (`non_defer`, `trace_id`, `condition_else`, etc.). The committed `apollo_reports__condition_if.snap` records the opposite order (`name`, `upc`) — a pre-existing inconsistency from the live demo subgraph's flaky field ordering at the time the snapshot was last captured. Migrating `test_condition_if` would have required re-blessing the snapshot, which is out of scope for a flake fix; flagged inline for a follow-up.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/9497

### Deprecate `apollo.router.session.count.active` metric ([PR #9541](https://github.com/apollographql/router/pull/9541))

The `apollo.router.session.count.active` up/down counter is now marked deprecated. Its exported metric description directs operators to the OpenTelemetry-compliant replacement `http.server.active_requests`, and the router additionally logs a deprecation warning at startup. The metric continues to be emitted under its current name for backward compatibility, but may be removed in a future release.

Note: `http.server.active_requests` is enabled by default when `telemetry.instrumentation.instruments.default_requirement_level` is `required` or `recommended` (the default). Operators who have explicitly set `default_requirement_level: none` will need to enable it manually in their telemetry config.

By [@BobaFetters](https://github.com/BobaFetters) in https://github.com/apollographql/router/pull/9541

### Fix Linux flake in otlp::tracing::test_plugin_overridden_client_name_is_included_in_telemetry ([PR #9497](https://github.com/apollographql/router/pull/9497))

`integration::telemetry::otlp::tracing::test_plugin_overridden_client_name_is_included_in_telemetry` flaked on CircleCI's Linux executor with `unable to send successful request to router, error sending request for url (http://127.0.0.1:<port>/)` from `IntegrationTest::execute_query`. The first two iterations of the test loop completed (visible as two successful trace verifications in the captured stdout); the third iteration's outbound HTTP request to the spawned router never reached the router. See CircleCI job 378759.

**Root cause**

The test runs four sequential `validate_otlp_trace` iterations against the same long-lived router. Between iterations, `Verifier::validate_trace` polls `find_valid_trace` at 50 ms intervals for up to 10 s while the harness's default `reqwest::Client` keeps an idle inbound TCP connection pooled to the router. Under CI load the pooled HTTP/1 keep-alive connection can be reset (by the router-side connection task or by the host network stack) before the next iteration reuses it; `reqwest` surfaces the reset as a connection-level `error sending request`. The router itself is still running fine — the failure is purely on the stale pooled connection.

**Fix**

Wire a `reqwest::Client::builder().pool_max_idle_per_host(0)` client into the test via `IntegrationTest::builder().reqwest_client(...)`. Each iteration now opens its own TCP connection to the router, eliminating the stale-pooled-connection race. This matches the established `no_keepalive_reqwest_client` pattern already used in `tests/integration/coprocessor.rs`, `tests/integration/subgraph_response.rs`, and `tests/integration/file_upload.rs` for the same class of flake (T17 sibling). No deadline widening; no test-level retries.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/9497

### Remove stale "NOT migrated" comment above `test_condition_if` ([Issue/PR #9497](https://github.com/apollographql/router/pull/9497))

Earlier in PR #9497, commit `ea97375ea` left a block comment above `test_condition_if` explaining that the test was deferred from the `get_trace_report` migration because of a snapshot ordering inconsistency. Commit `eb84b6642` then completed the migration *and* re-blessed both `apollo_reports__condition_if.snap` and `apollo_reports__condition_if-2.snap` — but missed deleting the now-stale comment. Surfaced by ultrareview on PR #9497.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/9497

### Fix Linux flakes in subscriptions::callback startup race pair ([PR #9497](https://github.com/apollographql/router/pull/9497))

Two sibling tests in `integration::subscriptions::callback` flaked on Linux CI on `test-amd_linux_test` with the same `assert_started`-vs-accept-loop race:

- `test_subscription_callback_pure_error_payload` (CircleCI build 378842, 2026-05-26) panicked at `tests/integration/../common.rs:1412:25` with `unable to send successful request to router, error sending request for url (...)`. Test elapsed 1.8 s — the router log line `GraphQL endpoint exposed` had fired but the axum server task had not yet been polled when the first `execute_query` POST arrived, so the kernel RST'd the connection.
- `test_subscription_callback_error_payload` (CircleCI build 377898, 2026-05-22) panicked at `tests/integration/subscriptions/callback.rs:169:5` with `router at http://127.0.0.1:40031/ did not accept HTTP requests within 30s`. This test already had the `wait_for_router_ready` HEAD probe added in a prior bundle commit, but its 30 s deadline was exhausted under heavy CI contention — the accept loop took longer than 30 s to be polled.

Same root cause as the earlier `_error_payload` fix: `router.assert_started()` only waits for the `GraphQL endpoint exposed` log emitted in `axum_factory::axum_http_server_factory::create` immediately after `TcpListener::bind` resolves, BEFORE the spawned axum server task is actually polled. Under flake-bash 10x parallel contention the gap can be either short enough to fail with a connection reset (`_pure_error_payload`) or long enough to outrun a 30 s deadline (`_error_payload`).

The fix is twofold and matches the helper added in commit 836eaf683:

- Apply the existing `wait_for_router_ready` HEAD probe to `_pure_error_payload` between `assert_started().await` and the first `execute_query`, so the test only sends its POST once the accept loop is actually serving connections.
- Widen the `_error_payload` deadline from 30 s to 60 s. The probe only burns time when something is wrong; the bundle's bounded `dump_stack_traces` (10 s) still protects against truly hung subprocesses. 60 s matches the existing slack in `wait_for_callbacks` plus the harness's `assert_shutdown` 20 s ceiling.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/9497

## 📚 Documentation

### Remove cloud router documentation ([PR #9464](https://github.com/apollographql/router/pull/9464))

The cloud router service (serverless and dedicated) has been retired.  The associated documentation has been removed.

By [@DMallare](https://github.com/DMallare) in https://github.com/apollographql/router/pull/9464

### Update links for API key and access management pages ([PR #9225](https://github.com/apollographql/router/pull/9225))

Update outdated links for API key and access management documentation pages.

By [@mabuyo](https://github.com/mabuyo) in https://github.com/apollographql/router/pull/9225



# [2.15.1] - 2026-06-10

## 🐛 Fixes

### Fix Redis replica routing failure caused by lazy connections with even replica counts ([Issue/PR #9589](https://github.com/apollographql/router/pull/9589))

When a Redis cluster had an even number of replicas, the router's use of `lazy_connections = true` could trigger a bug in fred's round-robin replica selection logic. Fred increments its round-robin counter when searching for a routable replica, and increments it again when it can't find one before requeuing the command. With an even replica count this causes fred to consistently target replicas that have no established connection, leading to GET failures falling through to backends and Redis CPU spikes.

Switched to `lazy_connections = false` (eager connections) so all replica connections are established upfront. The `RouteableReplicaFilter` that was the original motivation for lazy connections — preventing unroutable replicas from entering the routing table — continues to handle that responsibility, making the blast-radius isolation that lazy connections provided redundant.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/9589



# [2.15.0] - 2026-05-26

## 🚀 Features

### Unify object-selection and object-literal syntax in `connect/v0.4`, with a behavior change for primitive literals ([PR #9261](https://github.com/apollographql/router/pull/9261))

In schemas that `@link` `connect/v0.4`, the `JSONSelection` mapping grammar collapses the previously distinct `SubSelection` (`{ id name }`, whitespace-separated field selection) and `LitObject` (`{ id: 1, name: "x" }`, comma-separated object literal) productions into a single rule. The guiding principle, now pinned in the [mapping-language reference](https://github.com/apollographql/router/blob/dev/apollo-federation/src/connectors/json_selection/README.md):

> **Copy-and-paste any JSON value and it is already a valid `JSONSelection`.**

**What gets easier:**

- Commas between fields are now accepted at every nesting level, so a mapping written the way you'd write JSON just parses:
  ```graphql
  { id, title, address { street, city } }
  ```
  Previously a comma inside a nested subselection (`address { street, city }`) was a parse error that surfaced only as a bare end-of-input diagnostic.
- Object-property shorthand is accepted (`id` expands to `id: id`).
- Top-level object literals no longer require a `$(...)` wrapper.

**⚠️ Behavior change — primitive tokens in value position are now literals.** Because `{ … }` is now read as JSON, a bare primitive after `name:` is a *literal value* in v0.4, where v0.3 read it as a *property access* on the input data `$`:

| Selection string        | v0.3 meaning                       | v0.4 meaning              |
|-------------------------|------------------------------------|---------------------------|
| `currencyCode: "USD"`   | `$."USD"` (look up property `USD`) | literal string `"USD"`    |
| `flag: true`            | `$.true` (look up property `true`) | literal boolean `true`    |
| `x: null`               | `$.null`                           | literal `null`            |

An unchanged selection string can therefore produce different output once you bump its `@link` to v0.4. In practice this is overwhelmingly safe or beneficial — across a corpus of 25,703 selections from 7,375 supergraphs, **97.4% parse and evaluate identically**, and most of the rest are cases where the v0.3 property lookup silently resolved to `null` and v0.4 now emits the literal the developer intended. The pattern that needs attention is selecting a REST field whose name GraphQL won't accept, e.g. `gqlSafeAlias: "@odata.nextLink"` — in v0.4 that becomes the constant string instead of the data, so restore the lookup by fortifying with `$.`:

```graphql
gqlSafeAlias: $."@odata.nextLink"
```

This is gated to `connect/v0.4` — the `v0.2` and `v0.3` parse paths are unchanged, and verbose v0.3 forms still parse under v0.4, so schemas that have not upgraded their `@link` are unaffected.

By [@benjamn](https://github.com/benjamn) in https://github.com/apollographql/router/pull/9261

### Add `->split` arrow method to the connectors mapping language ([PR #9199](https://github.com/apollographql/router/pull/9199))

Connector `@connect(selection:)` mappings gain a `->split` arrow method, analogous to JavaScript's `String.prototype.split`. It splits a string into an array of substrings on a separator:

```
$('a,b,c')->split(',')      → ["a", "b", "c"]
$('hello')->split('')       → ["h", "e", "l", "l", "o"]   # empty separator splits into characters (UTF-8 aware)
$('a,b,c')->split(',', 2)   → ["a", "b"]                  # optional non-negative limit caps the element count
text->split($.sep)          → separator taken dynamically from the data
```

It is the inverse of `->joinNotNull` (`$->split(',')->joinNotNull(',')` round-trips to the original), is string-only, and errors on non-string input.

By [@benjamn](https://github.com/benjamn) in https://github.com/apollographql/router/pull/9199

### Add `->trim`, `->trimStart`, and `->trimEnd` arrow methods to the connectors mapping language ([PR #9211](https://github.com/apollographql/router/pull/9211))

Three zero-argument string-trimming arrow methods are now available in `@connect(selection:)` mappings:

- `->trim` — strip leading and trailing whitespace
- `->trimStart` — strip leading whitespace only
- `->trimEnd` — strip trailing whitespace only

```
$('  hello  ')->trim        → "hello"
$('  hello  ')->trimStart   → "hello  "
$('  hello  ')->trimEnd     → "  hello"
```

Semantics match Rust's `str::trim` / `str::trim_start` / `str::trim_end`: locale-independent and Unicode `White_Space`–aware (NBSP, EM SPACE, etc.). All three are `String -> String` and error on non-string input.

By [@benjamn](https://github.com/benjamn) in https://github.com/apollographql/router/pull/9211

### Support `@connect` directives without an `http` block ([PR #9124](https://github.com/apollographql/router/pull/9124))

A `@connect` directive can now omit its `http` property, producing a *mapping-only* (requestless) connector that resolves a field by applying its `selection` to data already available — such as field arguments and the enclosing object — without issuing an outbound HTTP request. Because no transport runs, the selection cannot reference transport-derived data (the response body, `$status`, or `$response`); doing so is rejected at composition. Requestless connectors are also supported in nested mutations.

By [@andrewmcgivery](https://github.com/andrewmcgivery) in https://github.com/apollographql/router/pull/9124

### Add `ignore_auth_context` option to subscription deduplication config ([PR #9078](https://github.com/apollographql/router/pull/9078))

When the router's JWT authentication plugin validates a token, it decodes the claims and stores them internally on the request — before any subgraph request is built.  The router then factors those stored claims into its check for whether two subscriptions are identical, separately from any HTTP headers it may forward downstream.

This means that on any router with JWT authentication enabled, every authenticated user effectively gets their own subgraph WebSocket connection — even if the subscription data is identical for all users, and even if the `Authorization` header is never forwarded to the subgraph at all.  Adding `authorization` to `ignored_headers` doesn't help here, because it only affects HTTP headers; the decoded claims live in a different layer that `ignored_headers` never touches.

Two new capabilities are added to the `deduplication` config block:

- `ignore_auth_context: bool` (default: `false`) — when `true`, the router skips stored JWT claims when checking subscription identity, allowing all authenticated users to share a single subgraph WebSocket connection when the subscription data is truly non-personalized (e.g., product price updates, stock price feeds).
- Per-subgraph deduplication control via `all:` / `subgraphs:` — deduplication settings can now be set globally with a default and overridden per subgraph by name, using the standard `SubgraphConfiguration<T>` pattern already used elsewhere in the router config.

```yaml
subscription:
  deduplication:
    all:
      enabled: true
    subgraphs:
      stocks:
        ignore_auth_context: true
```

By [@abernix](https://github.com/abernix) in https://github.com/apollographql/router/pull/9078

### Add `include_cache_control_header_on_router_response` to suppress `Cache-Control` on client responses ([PR #9002](https://github.com/apollographql/router/pull/9002))

The response cache plugin now supports a `include_cache_control_header_on_router_response` boolean config option (defaults to `true`). When set to `false`, the router omits the `Cache-Control` header from supergraph responses sent to clients, while all internal caching behavior — Redis storage, TTL enforcement, cache key computation, and the cache debugger — remains unchanged.

This is useful when the router sits behind a CDN or reverse proxy that manages its own caching headers, or when you want to prevent clients from caching responses locally while keeping server-side caching active.

```yaml
response_cache:
  enabled: true
  include_cache_control_header_on_router_response: false  # default: true
  subgraph:
    all:
      enabled: true
      redis:
        urls: ["redis://..."]
```

By [@ebylund](https://github.com/ebylund) in https://github.com/apollographql/router/pull/9002

### Add per-subgraph and per-connector HTTP response size limits ([PR #9160](https://github.com/apollographql/router/pull/9160))

The router can now cap the number of bytes it reads from subgraph and connector HTTP response bodies, protecting against out-of-memory conditions when a downstream service returns an unexpectedly large payload.

The limit is enforced as the response body streams in — the router stops reading and returns a GraphQL error as soon as the limit is exceeded, without buffering the full body first.

Configure a global default and optional per-subgraph or per-source overrides:

```yaml
limits:
  subgraph:
    all:
      http_max_response_size: 10MB # 10 MB for all subgraphs
    subgraphs:
      products:
        http_max_response_size: 20MB # 20 MB override for 'products'

  connector:
    all:
      http_max_response_size: 5MB # 5 MB for all connector sources
    sources:
      products.rest:
        http_max_response_size: 10MB # 10 MB override for 'products.rest'
```

There is no default limit; responses are unrestricted unless you configure this option.

When a response is aborted due to the limit, the router:
- Returns a GraphQL error to the client with extension code `SUBREQUEST_HTTP_ERROR`
- Increments the `apollo.router.limits.subgraph_response_size.exceeded` or `apollo.router.limits.connector_response_size.exceeded` counter
- Records `apollo.subgraph.response.aborted: "response_size_limit"` or `apollo.connector.response.aborted: "response_size_limit"` on the relevant span

**Configuration migration**: Existing `limits` fields (previously at the top level of `limits`) are now nested under `limits.router`. A configuration migration is included that updates your config file automatically.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/9160

### Add `apollo.router.connection.acquire.duration` metric for TCP/TLS connection timing ([PR #9309](https://github.com/apollographql/router/pull/9309))

Adds a new histogram metric, `apollo.router.connection.acquire.duration`, that records how long it takes to establish a new TCP or Unix socket connection to a downstream service (subgraph, connector, or coprocessor). The metric fires only when the connection pool opens a new connection — pool hits are not recorded.

This metric is useful for diagnosing connection establishment latency. For example, if a subgraph shows elevated overall response latency, a high `connection.acquire.duration` indicates the delay is in TCP/TLS setup; a near-zero value (or no data) points to post-connection causes like slow server responses.

Attributes:

- `network.transport`: `tcp` for HTTP connections, `unix` for Unix socket connections
- `subgraph.name`: name of the subgraph (for subgraph connections)
- `connector.source.name`: name of the connector source (for connector connections)
- `coprocessor`: `true` (for coprocessor connections)

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/9309

### Add `max_lifetime` configuration for subscriptions ([PR #9216](https://github.com/apollographql/router/pull/9216))

Adds a new `max_lifetime` field to the `subscription` configuration block, allowing operators to set a maximum duration for how long a subscription can remain open. After the configured duration the subscription is closed and the client receives a terminal error with extension code `SUBSCRIPTION_MAX_LIFETIME_EXCEEDED`.

```yaml
subscription:
  enabled: true
  max_lifetime: 10m  # close subscriptions after 10 minutes
  mode:
    callback:
      public_url: "https://my-router.example.com/subscription/callback"
```

By default (`max_lifetime` unset) there is no lifetime limit, preserving the existing behaviour.

By [@BobaFetters](https://github.com/BobaFetters) in https://github.com/apollographql/router/pull/9216

### Add `operation_body_timeout` for file upload requests ([PR #9243](https://github.com/apollographql/router/pull/9243))

Adds a new `operation_body_timeout` limit to the file uploads plugin, allowing operators to set a tight deadline on reading the operations field (GraphQL query + variables) from multipart request bodies, independently of the overall router `timeout`.

File uploads is the only router flow where the request body is read as a stream in the plugin layer: the multipart body must be parsed to extract the operations field before query planning can begin. This means a slow or stalled client can hold a connection open until the global router `timeout` fires. The new `operation_body_timeout` lets you set a tighter deadline specifically for that body-reading phase.

If `operation_body_timeout` is not set, no additional body-read timeout is applied — the overall router `timeout` remains the only bound.

```yaml
preview_file_uploads:
  enabled: true
  protocols:
    multipart:
      enabled: true
      limits:
        operation_body_timeout: 5s  # optional; no default
```

When the timeout fires, the router returns a `504 Gateway Timeout` response with extension code `GATEWAY_TIMEOUT`.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/9243

## 🐛 Fixes

### Fix spurious `CONNECTORS_CANNOT_RESOLVE_KEY` for `@connect` bodies that use an arrow method before a subselection ([PR #9375](https://github.com/apollographql/router/pull/9375))

Composition rejected an otherwise-valid `@connect` mapping with `CONNECTORS_CANNOT_RESOLVE_KEY` when an arrow method such as `->filter(...)` was followed by a `{ … }` subselection on a field used to resolve an entity `@key` (or `@requires`). For example:

```graphql
type Cart @key(fields: "id") {
  result: String
    @connect(
      http: { POST: "/p", body: "{ items: $this.items->filter(@.product) { id name } }" }
      …
    )
}
```

The selection parsed correctly — the key-resolution validator was the failure point, because its trie walker treated arrow methods as opaque leaves and never recursed into the post-method subselection. The fix routes key-resolution analysis through the shape system (a new `SelectionAnalysis`), which consults each method's shape relation to its input: shape-preserving methods like `->filter` / `->slice` correctly attribute consumption to the input array, while shape-transforming methods like `->size` / `->jsonStringify` terminate at the method boundary. The fix applies across `connect/v0.2`–`v0.4`.

By [@benjamn](https://github.com/benjamn) in https://github.com/apollographql/router/pull/9375

### Resolve `@connect` field values when a root query alias is combined with field-level aliases ([Issue #9347](https://github.com/apollographql/router/issues/9347))

Queries that aliased both the root query field and one or more of its subfields on a `@connect`-backed type returned null for every aliased subfield, which could cascade into null propagation for non-nullable types. Either alias in isolation worked correctly — only the combination of both triggered the bug.

Given this query:

```graphql
{
  items: search_items(query: "test") {
    results {
        id 
        link: viewUri 
    }
  }
}
```

**Before**

Aliased fields returned null, and null propagation bubbled up through non-nullable types until the entire result was nullified:

```json
{
  "data": { "items": null },
  "extensions": {
    "valueCompletion": [
      { "message": "Null value found for non-nullable type String", "path": ["items", "results", 0] },
      { "message": "Null value found for non-nullable type Item", "path": ["items", "results", 0] },
      { "message": "Null value found for non-nullable type [Item!]", "path": ["items", "results"] }
    ]
  }
}
```

**After** 

Root and field aliases now work together as expected:

```json
{
  "data": {
    "items": {
      "results": [
        { "id": "1", "link": "https://example.com/docs/001" }
      ]
    }
  }
}
```

By [@jhrldev](https://github.com/jhrldev) in https://github.com/apollographql/router/pull/9358

### Record `apollo.router.operations.coprocessor.duration` even when the coprocessor call times out ([PR #9296](https://github.com/apollographql/router/pull/9296))

`apollo.router.operations.coprocessor.duration` is now recorded even when a coprocessor call is cut short by a router timeout.  Previously, the metric was only emitted when the call completed normally, leaving timeout latencies invisible in the histogram.

By [@conwuegb](https://github.com/conwuegb) and [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/9296

### Retry reloads automatically after transient failures instead of staying on a stale schema ([PR #9391](https://github.com/apollographql/router/pull/9391))

Previously, if a schema reload failed — for example, because a persisted query manifest fetch from Uplink encountered a transient network error — the router would log "error while reloading, continuing with previous configuration" and then stop retrying. All subsequent background polls from Uplink would return `Unchanged` (because `last_id` had already advanced to the new schema ID), leaving the router permanently serving the old schema until manually restarted.

The router now enters a `Reloading` state on reload failure and schedules automatic retries. The retry delay (default 10 seconds) and maximum retry count (default 5) are configurable via the new `reload` configuration key:

```yaml
reload:
  max_retries: 5    # 0 to disable, null for unlimited
  retry_delay: 10s
```

The retry budget is reset whenever a new reload trigger arrives — a new schema or license from Uplink, a configuration or rhai script file change, or an explicit reload signal — so any new change always gets a fresh set of attempts even if previous retries were exhausted.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/9391

### Scope SigV4 signing params to a single subgraph request instead of sharing them across the operation ([PR #9385](https://github.com/apollographql/router/pull/9385))

When `authentication.subgraph.subgraphs` configured `aws_sig_v4` for a specific subgraph, the signing parameters were visible to every other subgraph in the same operation — causing unconfigured subgraphs to have their `Authorization` header overwritten with AWS credentials.

Signing parameters are now scoped to the individual subgraph HTTP request rather than the operation, so AWS credentials only travel with requests to the subgraph they were configured for.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/9385

### Identify the primary `@defer` chunk correctly in the `is_primary_response` telemetry selector ([PR #9238](https://github.com/apollographql/router/pull/9238))

The `is_primary_response: true` supergraph telemetry selector returned `false` for every chunk of a multipart `@defer` response — including the primary (first) chunk — when evaluated at `on_response` or `on_response_event` scope.  This made it impossible to distinguish primary from deferred chunks in metrics, events, and conditional telemetry.

The selector now returns `true` for the primary chunk and `false` for subsequent deferred chunks, so per-chunk filtering works as documented:

```yaml
telemetry:
  instrumentation:
    instruments:
      supergraph:
        my.defer.primary.duration:
          value: event_duration
          type: histogram
          attributes:
            is_primary:
              is_primary_response: true
```

Now produces split metric series (`is_primary="true"` for the primary chunk, `is_primary="false"` for deferred chunks) instead of a single series with `is_primary="false"` for everything.

By [@ebylund](https://github.com/ebylund) in https://github.com/apollographql/router/pull/9238

### Evaluate `on_graphql_error` per response part in coprocessors and telemetry for `@defer` responses ([PR #9365](https://github.com/apollographql/router/pull/9365))

Previously, the `on_graphql_error` condition used in coprocessor and telemetry configurations did not work correctly for deferred (`@defer`) multipart responses:

- The **supergraph coprocessor** evaluated the condition once before any stream chunks were consumed, so it never fired for errors that appeared only in incremental chunks.
- The **router coprocessor** read the sticky `CONTAINS_GRAPHQL_ERROR` context flag, which caused it to fire for every subsequent chunk once any earlier chunk had errors — and to never fire if the first chunk was clean.
- The `on_graphql_error` **telemetry selector** at the supergraph stage returned the accumulated error state rather than the current chunk's error state.

The router and supergraph coprocessors, along with telemetry selectors, now evaluate `on_graphql_error` conditions per response part, so the condition fires exactly once per part that contains GraphQL errors — no more, no less.

Additionally, `on_graphql_error: false` (fire when there are *no* errors) now works correctly in all selector contexts: router, supergraph, and subgraph.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/9365

### Drop duplicate Rhai script watcher notifications when the change channel is full ([PR #9391](https://github.com/apollographql/router/pull/9391))

When many filesystem events arrived in quick succession, the Rhai script watcher could spin an OS thread or panic — the previous retry loop kept trying to send on a full channel, and would panic if the receiver closed before the retry succeeded.

The watcher now drops duplicate notifications when the channel is already full, matching the behavior introduced for the configuration file watcher in [PR #8336](https://github.com/apollographql/router/pull/8336). Reloads always re-read the current file from disk, so a single pending notification in the channel is sufficient to guarantee the latest contents will be picked up.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/9391

### Resolve entity fields when `cache-control: no-cache` is set with `response_cache` enabled ([PR #9197](https://github.com/apollographql/router/pull/9197))

When `response_cache` (or `preview_entity_cache`) was enabled and an incoming request carried `cache-control: no-cache`, entity fields resolved via `_entities` queries returned `null`.  Root fields were unaffected.  Regression introduced in v2.13.0.

The cache plugin's `no-cache` path is now treated as all-cache-miss: the cache builds a properly sized result list so `_entities` is assembled correctly, skips the Redis round-trip, and suppresses misleading hit/miss telemetry for requests that intentionally bypass the cache.

By [@OriginLeon](https://github.com/OriginLeon) in https://github.com/apollographql/router/pull/9197

## 🛠 Maintenance

### Make `batching.mode` optional and reject unknown subgraph batching fields ([PR #9315](https://github.com/apollographql/router/pull/9315))

The `batching` configuration struct now uses a struct-level `#[serde(default)]` with an explicit `impl Default`, rather than per-field `#[serde(default)]` annotations. This aligns with the project's [YAML design guidance](https://github.com/apollographql/router/blob/dev/dev-docs/yaml-design-guidance.md#use-serdedefault-on-struct-instead-of-fields-when-possible), which requires that the serde deserialization path and the `Default` implementation use the same mechanism.

As a result of this change:

- The `mode` field now has an explicit default of `batch_http_link` (the only supported mode), so it is no longer required in YAML configuration. Existing configurations that specify `mode: batch_http_link` are unaffected.
- The `subgraph` batching configuration now rejects unknown fields, consistent with the rest of the router configuration.

By [@BobaFetters](https://github.com/BobaFetters) in https://github.com/apollographql/router/pull/9315

### Deprecate `connectors.subgraphs` configuration field ([PR #9415](https://github.com/apollographql/router/pull/9415))

The `connectors.subgraphs` configuration field is now deprecated in favor of `connectors.sources`. When `connectors.subgraphs` is set, the router will emit a deprecation warning at startup directing operators to rename the key. The field will be removed in a future 3.x release.

By [@BobaFetters](https://github.com/BobaFetters) in https://github.com/apollographql/router/pull/9415

### Improve `Query::apply_root_selection_set` performance by 5-15% ([PR #9458](https://github.com/apollographql/router/pull/9458))

`Query::apply_root_selection_set` now combines three separate map lookups into one, reducing work on every query plan application by 5-15%.

By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/9458

## 📚 Documentation

### Document how to log operations that exceed a candidate operation limit ([PR #9294](https://github.com/apollographql/router/pull/9294))

Adds a new section to the request limits docs showing how to use a custom telemetry event with a `gt` condition on the `query` selector to log operations that exceed a candidate `max_aliases`, `max_depth`, `max_height`, or `max_root_fields` value — without configuring `limits` or enabling `warn_only` mode. The example also captures the client name and version from the `apollographql-client-name` and `apollographql-client-version` headers so you can see which clients are sending the offending operations. The `warn_only` section now cross-references this approach.

By [@smyrick](https://github.com/smyrick) in https://github.com/apollographql/router/pull/9294

### Clarify authorization directive behavior on federated root operation types ([PR #9213](https://github.com/apollographql/router/pull/9213))

The authorization docs now explain what happens when you apply `@authenticated`, `@requiresScopes`, or `@policy` directly to a root operation type (`Query`, `Mutation`, or `Subscription`) in a subgraph. Because root operation types are shared merged types in a federated graph, the directive composes into the supergraph root type and applies to every field on that type, including fields contributed by other subgraphs. To scope authorization reliably, apply the directive to each field rather than to the root type.

By [@andywgarcia](https://github.com/andywgarcia) in https://github.com/apollographql/router/pull/9213

### Surface Redis TLS configuration on every Redis-using feature page ([PR #9172](https://github.com/apollographql/router/pull/9172))

Redis TLS configuration is now documented inline on every feature page that exposes a Redis configuration section — [APQ distributed caching](https://www.apollographql.com/docs/graphos/routing/operations/apq#distributed-caching-with-redis), [query plan distributed caching](https://www.apollographql.com/docs/graphos/routing/query-planning/caching), and [response cache customization](https://www.apollographql.com/docs/graphos/routing/performance/caching/response-caching/customization) — instead of being mentioned only on the central [TLS overview](https://www.apollographql.com/docs/graphos/routing/security/tls#redis-tls-configuration) page.  Operators configuring Redis for any specific feature can now find the TLS guidance directly on the page they're already reading.

By [@bignimbus](https://github.com/bignimbus) in https://github.com/apollographql/router/pull/9172

### Document `http2_max_headers_list_bytes` and correct the `limits` config example ([PR #9388](https://github.com/apollographql/router/pull/9388))

The [Request Limits](https://www.apollographql.com/docs/graphos/routing/security/request-limits) page now documents the `limits.router.http2_max_headers_list_bytes` option, including its default (`16KiB`) and what the router returns on overflow (`431 Request Header Fields Too Large`).  The combined `limits` YAML example on the same page has also been updated to match the nested `limits.router.*` / `limits.subgraph.*` / `limits.connector.*` shape that v2.15.0 introduced — so copy-pasting the example into a router config now produces a configuration the router will accept.

By [@apollo-mateuswgoettems](https://github.com/apollo-mateuswgoettems) in https://github.com/apollographql/router/pull/9388

### Document `apollo.router.cache.redis.reconnection` and `apollo.router.cache.redis.unresponsive` metrics ([PR #9306](https://github.com/apollographql/router/pull/9306))

Two Redis-health counters that the router already emits are now documented on the [standard instruments reference page](https://www.apollographql.com/docs/graphos/routing/observability/router-telemetry-otel/enabling-telemetry/standard-instruments) and the [response cache observability page](https://www.apollographql.com/docs/graphos/routing/performance/caching/response-caching/observability):

- `apollo.router.cache.redis.reconnection` — increments when a Redis server signals the client to reconnect.
- `apollo.router.cache.redis.unresponsive` — increments when a Redis server stops responding.

Both carry `kind` (which Redis-backed cache — APQ, query plan, entity cache, response cache) and `server` (the specific Redis endpoint) attributes, making it possible to track Redis health per cache and per endpoint.

By [@apollo-mateuswgoettems](https://github.com/apollo-mateuswgoettems) in https://github.com/apollographql/router/pull/9306



# [2.14.2] - 2026-05-21

## 🐛 Fixes

### Recover the Redis-backed caches after cluster events and honor `required_to_start: true` on startup

The router's Redis-backed caches (query planner, entity cache, APQ, response cache) could silently stall after a network event involving Redis replicas or the full cluster — accumulating queued commands, command timeouts, latency, and memory pressure until the router was redeployed.  The router now detects when the underlying Redis client has given up reconnecting, drains the connection pool, and rebuilds it on the next request.  In deployments where the broadcast cluster topology contains nodes that aren't routeable from the router's network position (for example, internal IPs reserved for replica promotion), a new replica filter screens those nodes out before they enter the routing table.

The `required_to_start: true` flag — available on each cache under `supergraph.query_planning.cache.redis`, `apq.router.cache.redis`, `preview_entity_cache.subgraph.all.redis`, and `experimental_response_cache.subgraph.all.redis` — now actually fails the router's startup fast when Redis is unreachable, instead of hanging indefinitely or silently returning success under broadcast overflow.

The router also now supports `required_to_start: false`, allowing the router to start when Redis is unavailable at boot and to begin caching once Redis becomes reachable.

For more technical internal details, see [PR #9023](https://github.com/apollographql/router/pull/9023) and [PR #9418](https://github.com/apollographql/router/pull/9418).  For more details on configuring the router's Redis-backed caches, see [Response Cache Customization](https://www.apollographql.com/docs/graphos/routing/performance/caching/response-caching/customization) and the related caching docs.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/9023 and https://github.com/apollographql/router/pull/9418



# [2.14.1] - 2026-05-20

## 🐛 Fixes

### Avoid spurious "meter provider after shutdown" error during router shutdown ([PR #9248](https://github.com/apollographql/router/pull/9248))

The router no longer emits the spurious `cannot use meter provider after shutdown` error during shutdown.  The metrics aggregation layer now returns a noop instrument in that path instead of panicking.

By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/9248

### Use lazy idle eviction in connection pool to avoid inter-request TCP closes ([PR #9308](https://github.com/apollographql/router/pull/9308))

When `pool_idle_timeout` was introduced in v2.13.0, the router unconditionally enabled a background timer that proactively closed idle connections exceeding the timeout. In some network environments, the TCP close sent by this background task raced with a new connection attempt and caused significant latency spikes on the next request.

The router now uses lazy eviction: connections are only closed at checkout time, when a request finds a pooled connection that has exceeded `pool_idle_timeout`. No TCP closes are sent between requests. This matches router behavior before v2.13.0.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/9308

### Include URL and failure category in JWKS fetch error logs ([PR #9258](https://github.com/apollographql/router/pull/9258))

When the JWKS server is unreachable, the router now logs a specific, actionable message including the URL and the failure category (timed out, connection failed, or generic failure) — replacing the previous vague `"could not get url"` message.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/9258

### Pick up hickory 0.26.1 to close two upstream DNS DoS advisories ([RUSTSEC-2026-0119](https://rustsec.org/advisories/RUSTSEC-2026-0119), [RUSTSEC-2026-0120](https://rustsec.org/advisories/RUSTSEC-2026-0120))

The router's DNS resolver (via `hickory-resolver`) inherits two upstream advisories in `hickory-proto` / `hickory-net` 0.26.0.  Both are fixed in 0.26.1, which is now pinned in `Cargo.lock`.

Source-built consumers were already insulated by caret-semver dependency declarations; this change picks up the fix in Apollo's pre-built binaries and Docker images.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/9321

### Return a single JSON response for unsupported defer-with-batch queries ([PR #9311](https://github.com/apollographql/router/pull/9311))

Batched queries that use `@defer` are not supported by the router.  Previously these requests produced a malformed multipart response; they now return a single JSON response with errors that explicitly indicates the lack of support.

By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/9311

### Apply `http_max_request_bytes` only to the operations field, not file streams ([PR #9226](https://github.com/apollographql/router/pull/9226), [PR #9327](https://github.com/apollographql/router/pull/9327))

Previously, `limits.http_max_request_bytes` (default 2 MB) was applied to the entire multipart body of file upload requests, causing large file uploads to be rejected even when `preview_file_uploads.protocols.multipart.limits.max_file_size` was configured to allow them.

The limit now applies only to the GraphQL operations field (the query and variables). File data is bounded separately by `max_file_size`, enforced by the multer parser.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/9226 and https://github.com/apollographql/router/pull/9327

## 🛠 Maintenance

### Instrument experimental config features with OTLP gauges ([PR #9330](https://github.com/apollographql/router/pull/9330))

Adds `apollo.router.config.experimental_*` OTLP gauge metrics for all customer-facing experimental config flags, using the existing `populate_config_instrument!` pattern in `configuration/metrics.rs`.  This enables Apollo to track adoption of experimental features so we can inform decisions about which to promote or remove in future releases.

Features now instrumented:

- `experimental_chaos`
- `experimental_type_conditioned_fetching`
- `experimental_hoist_orphan_errors`
- `experimental_log_on_broken_pipe`
- `experimental_plans_limit`
- `experimental_paths_limit`
- `experimental_reuse_query_plans`
- `experimental_cooperative_cancellation`
- `experimental_prewarm_query_plan_cache`
- `experimental_local_field_metrics`
- `experimental_response_trace_id`
- `experimental_otlp_endpoint`
- `experimental_otlp_tracing_protocol`
- `experimental_otlp_metrics_protocol`
- `experimental_http2`
- `experimental_http2_keep_alive_interval`
- `experimental_http2_keep_alive_timeout`
- `experimental_mock_subgraphs`
- `experimental.expose_query_plan` (recorded as `apollo.router.config.experimental_expose_query_plan`)

The mandatory `experimental_diagnostics` plugin is intentionally excluded because it is loaded on every router and would always report adoption as 100%.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/9330

### Avoid unnecessary clones on subgraph requests ([PR #9266](https://github.com/apollographql/router/pull/9266))

The router now avoids some unnecessary memory allocations when making subgraph requests, particularly on the APQ (Automatic Persisted Queries) path.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/9266

### Improve query plan cache throughput with an in-memory fast path ([PR #9279](https://github.com/apollographql/router/pull/9279))

Every query plan cache lookup — including cache hits — previously acquired the `wait_map` mutex before checking whether the value was in memory. On a warm cache this was pure overhead: the mutex was locked twice, a `broadcast::Sender` was allocated, and a cleanup task was spawned, all to be immediately discarded.

A fast path now checks the in-memory cache before acquiring the mutex. On a hit the value is returned immediately; the `wait_map` path is only entered on a miss, which is the only case where deduplication is needed.

By [@theJC](https://github.com/theJC) in https://github.com/apollographql/router/pull/9279



# [2.14.0] - 2026-04-28

## 🚀 Features

### Add `->jsonParse` arrow method to the connectors mapping language ([PR #9108](https://github.com/apollographql/router/pull/9108))

`->jsonParse` is the inverse of `->jsonStringify`: given a string containing valid JSON, it deserializes the string into a structured value that can be traversed with subselections.

```
$('{"key":"value"}')->jsonParse            → { "key": "value" }
$("[1,2,3]")->jsonParse                    → [1, 2, 3]
payload->jsonParse { users { name } }      → selects into the parsed result
$->jsonStringify->jsonParse                → round-trips losslessly
```

It returns an error if the input is not a string or the string is not valid JSON. (Because the parsed structure cannot be known statically, its inferred shape is currently `unknown`.)

By [@benjamn](https://github.com/benjamn) in https://github.com/apollographql/router/pull/9108

### Add `expand_json_string_values` option to JSON log formatter ([PR #9156](https://github.com/apollographql/router/pull/9156))

When `expand_json_string_values: true` is set on a stdout or file JSON log formatter, string attribute values that contain valid JSON objects or arrays are emitted as native JSON instead of quoted strings. This enables log aggregators like Splunk to index sub-fields such as `errors{}.extensions.code`.

This is useful when telemetry selectors like `response_errors: "$[*]"` produce structured data: OpenTelemetry's attribute model serializes objects to JSON strings, but log formatters can now expand those strings back to native JSON at emit time. OTLP exporters are unaffected.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/9156

### Normalize `supergraph.path` to support queries with and without trailing slashes (`/`) ([PR #8860](https://github.com/apollographql/router/pull/8860))

Normalize trailing `/` for `supergraph.path` to support `/graphql` and `/graphql/`. This works by stripping trailing `/` from both the configured path and the incoming query path to ensure they match, regardless of whether the config or query includes a trailing slash.

By [@Jephuff](https://github.com/Jephuff) in https://github.com/apollographql/router/pull/8860

### Accept JWTs without `exp` on a per-JWKS basis while still rejecting expired tokens ([Issue #8910](https://github.com/apollographql/router/issues/8910), [PR #8911](https://github.com/apollographql/router/pull/8911))

Adds a per-JWKS `allow_missing_exp` configuration option to Router JWT authentication. When enabled for a JWKS entry, tokens without an `exp` claim are accepted for that JWKS. Tokens that include an `exp` claim continue to be validated and rejected if expired.

This is useful for deployments that rely on long-lived machine-to-machine or service tokens that omit `exp`, without relaxing expiry validation globally.

By [@fernando-apollo](https://github.com/fernando-apollo) in https://github.com/apollographql/router/pull/8911

### Add selective body field filtering for coprocessor responses ([Issue #5020](https://github.com/apollographql/router/issues/5020))

Adds the ability to selectively send only specific parts of GraphQL response bodies (data, errors, or extensions) to the coprocessor, instead of the entire response body. This reduces serialization/deserialization overhead and network payload size when the coprocessor only needs to inspect certain fields.

Previously, the `body` configuration was a boolean that sent either the entire response body or nothing. Now it supports selective field filtering:

```yaml
coprocessor:
  url: http://127.0.0.1:8081

  # Supergraph responses
  supergraph:
    response:
      body:
        data: false
        errors: true        # Only send errors
        extensions: true    # and extensions

  # Execution responses
  execution:
    response:
      body:
        data: true
        errors: false
        extensions: false   # Only send data

  # Subgraph responses
  subgraph:
    all:
      response:
        body:
          data: false
          errors: true      # Only send errors
          extensions: false
```

The boolean syntax (`body: true` or `body: false`) continues to work for backward compatibility. When using selective filtering, the coprocessor can only modify the fields that were sent to it. Other fields are preserved from the original response.

This feature is available for the supergraph, execution, and subgraph response stages.

By [@zachfettersmoore](https://github.com/zachfettersmoore) in https://github.com/apollographql/router/pull/9019

### Emit `apollo.router.operations.rhai.duration` histogram metric for Rhai script callbacks ([PR #9072](https://github.com/apollographql/router/pull/9072))

A new `apollo.router.operations.rhai.duration` histogram metric (unit: `s`, value type: `f64`) is now emitted for every Rhai script callback execution across all pipeline stages. This mirrors the existing `apollo.router.operations.coprocessor.duration` metric.

Attributes on each datapoint:
- `rhai.stage` — the pipeline stage (e.g. `RouterRequest`, `SubgraphResponse`)
- `rhai.succeeded` — `true` if the callback returned without throwing an error

By [@theJC](https://github.com/theJC) in https://github.com/apollographql/router/pull/9072

### Add `intern_strings` configuration option for the Rhai plugin ([PR #9070](https://github.com/apollographql/router/pull/9070))

The Rhai plugin now exposes an `intern_strings` option that controls Rhai's internal string interning. Under high concurrency, threads encountering new strings must acquire a write lock, which can serialize Rhai execution across concurrent requests.

Setting `intern_strings: false` disables interning, eliminating the lock:

```yaml
rhai:
  scripts: ./rhai
  main: main.rhai
  intern_strings: false
```

String interning can alleviate memory allocation and make string equality checks a little faster. For deployments serving many concurrent requests, the cost likely outweighs the benefit, so we recommend experimenting with `intern_strings: false` and observing if it improves performance.

The default (`true`) preserves the existing behavior.

By [@theJC](https://github.com/theJC) in https://github.com/apollographql/router/pull/9070

### Add `request_duration` router selector ([PR #9187](https://github.com/apollographql/router/pull/9187))

Adds a new `request_duration` selector for the router service that returns the total elapsed time from when the router received the request. The unit is configurable:

- `seconds` (float)
- `milliseconds` (integer)
- `nanoseconds` (integer)

The selector can be used as a custom instrument attribute or combined with conditions to filter based on request duration. For example, to count requests that complete in under 10 seconds:

```yaml
telemetry:
  instrumentation:
    instruments:
      router:
        my.short.requests:
          type: counter
          value: unit
          unit: reqs
          description: "Requests completing in under 10 seconds"
          condition:
            lt:
              - request_duration: seconds
              - 10
```

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/9187

### Add subscription and defer observability: end reason span attributes and termination metrics ([PR #8858](https://github.com/apollographql/router/pull/8858))

Adds new span attributes and metrics to improve observability of streaming responses.

**Span attributes:**

- **`apollo.subscription.end_reason`**: Records the reason a subscription was terminated. Possible values are `server_close`, `subgraph_error`, `heartbeat_delivery_failed`, `client_disconnect`, `schema_reload`, and `config_reload`.
- **`apollo.defer.end_reason`**: Records the reason a deferred query ended. Possible values are `completed` (all deferred chunks were delivered successfully) and `client_disconnect` (the client disconnected before all deferred data was delivered).

Both attributes are added dynamically to router spans only when relevant (i.e., only on requests that actually use subscriptions or `@defer`), instead of being present on every router span.

**Metrics:**

A single counter is emitted when a subscription terminates:

- **`apollo.router.operations.subscriptions.terminated.client`** (default attributes: `reason`, `subgraph.name`): Incremented once per client connection when a subscription stream ends. The `reason` attribute indicates why (possible values: `server_close`, `subgraph_error`, `client_disconnect`, `heartbeat_delivery_failed`, `schema_reload`, `config_reload`). The `subgraph.name` attribute is populated if available. When deduplication is enabled, a single subgraph WebSocket closure produces one `terminated` event per deduplicated client sharing that connection (each with `reason=server_close`).

  Attributes for this metric are configurable. By default, `reason` and `subgraph.name` are enabled. You can also enable `client.name` via configuration:

  ```yaml
  telemetry:
    instrumentation:
      instruments:
        router:
          apollo.router.operations.subscriptions.terminated.client:
            attributes:
              reason: true
              subgraph.name: true
              client.name: true
  ```

The following counter is emitted when a subscription request is rejected:

- **`apollo.router.operations.subscriptions.rejected`** (attributes: `reason`, `subgraph.name`): A subscription request was rejected. The `reason` attribute indicates why: `max_opened_subscriptions_limit_reached` (the router has reached its `max_opened_subscriptions` limit) or `subgraph` (the subgraph WebSocket connection failed, e.g. connection refused, protocol error, or failed subscription handshake). The `subgraph.name` attribute is populated when available, and defaults to an empty string otherwise.

The following counter is emitted when a subgraph ends a subscription:

- **`apollo.router.operations.subscriptions.terminated.subgraph`** (attributes: `subgraph.name`): Incremented once per subgraph WebSocket closure. Each deduplicated client sharing that connection will also emit a corresponding `apollo.router.operations.subscriptions.terminated.client` event with `reason=server_close`.

By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/8858

## 🐛 Fixes

### Recognize 204 (No Content) responses without `Content-Length` header in connectors ([PR #9141](https://github.com/apollographql/router/pull/9141))

Connectors now correctly handle HTTP 204 (No Content) responses from spec-compliant servers that don't include a `Content-Length` header.

Previously, empty body detection relied on the presence of a `Content-Length: 0` header. Because the HTTP spec explicitly forbids including this header in 204 responses, connectors would fail to recognize empty bodies from compliant servers. The fix checks `body.is_empty()` directly, with `Content-Length: 0` kept as a fallback for non-compliant servers.

By [@apollo-mateuswgoettems](https://github.com/apollo-mateuswgoettems) in https://github.com/apollographql/router/pull/9141

### Retry JWKS candidates on issuer/audience mismatch ([PR #9214](https://github.com/apollographql/router/pull/9214))

When multiple JWKS entries share identical key material (e.g., Azure AD B2C multi-policy tenants where different policies use the same RSA key), the router now correctly retries validation against all matching candidates. Previously, issuer and audience validation happened after the candidate loop, so a token that passed signature verification against the first JWKS entry would be rejected if that entry's configured issuer or audience didn't match — with no attempt to try the remaining entries.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/9214

### Support non-ASCII (UTF-8) WebSocket header values ([Issue #1485](https://github.com/apollographql/router/issues/1485), [PR #9051](https://github.com/apollographql/router/pull/9051))

The router can now handle WebSocket connections with UTF-8 encoded header values, including non-ASCII characters like "Montréal". Previously, such connections failed because of serialization issues in the underlying `tungstenite` library.

The fix comes from updating `tokio-tungstenite` from v0.28.0 to v0.29.0.

By [@BobaFetters](https://github.com/BobaFetters) in https://github.com/apollographql/router/pull/9051

### Accept `pool_idle_timeout: null` in `traffic_shaping` configuration ([PR #9165](https://github.com/apollographql/router/pull/9165))

Setting `pool_idle_timeout: null` in `traffic_shaping` configuration caused a startup failure with a schema validation error, despite `null` being a documented valid value that disables idle connection eviction. The JSON schema incorrectly only allowed strings. It now correctly accepts both strings and `null`.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/9165

### Honor zero values for `minAvailable` and `maxUnavailable` in the Helm PDB template ([Issue #8350](https://github.com/apollographql/router/issues/8350))

Setting `minAvailable: 0` or `maxUnavailable: 0` in the `podDisruptionBudget` Helm values was silently ignored, producing a PDB with no disruption rules. This happened because Go templates treat `0` as falsy in a simple `if` check.

The template now uses `kindIs "invalid"` to correctly detect whether a value was explicitly set, and an `else if` to prevent both fields from being rendered simultaneously — which Kubernetes rejects. If both `maxUnavailable` and `minAvailable` are set, `maxUnavailable` takes precedence.

By [@apollo-mateuswgoettems](https://github.com/apollo-mateuswgoettems) in https://github.com/apollographql/router/pull/9028

### Ensure `client.name`, `client.version`, `http.route`, and `http.request.method` can be aliased on router spans ([PR #9048](https://github.com/apollographql/router/pull/9048))


`client.name` and `client.version` have now been added to `RouterAttributes`, `http.route` has been added to `HttpServerAttributes`, and `http.request.method` has been added to `HttpCommonAttributes`. The default behavior should remain the same. Example configuration using aliases:

```yaml
telemetry:
  instrumentation:
    spans:
      router:
        attributes:
          http.route:
            alias: http_route
          http.request.method:
            alias: http_request_method
```


By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/9048

### Preserve null propagation when multiple fragments select the same non-null field ([PR #9032](https://github.com/apollographql/router/pull/9032))

When a query uses multiple fragment spreads on the same parent type and a subgraph response is missing a required non-null field on a union member, the router now correctly returns `null` for the affected field instead of a partial object like `{"__typename": "A"}`.

The GraphQL specification requires that a non-null violation propagates `null` upward to the nearest nullable parent. Previously, if one fragment nullified a field, a subsequent fragment on the same parent could overwrite that `null` with a partial result — producing a spec-incorrect response.

By [@abernix](https://github.com/abernix) in https://github.com/apollographql/router/pull/9032

## 🛠 Maintenance

### Default the connectors spec to `connect/v0.3` ([PR #8932](https://github.com/apollographql/router/pull/8932))

`ConnectSpec::latest()` and the internal connectors defaults (`DEFAULT_CONNECT_SPEC`, `JSONSelection::default_connect_spec()`, and `StringTemplate` parsing) now resolve to `v0.3` instead of `v0.2`. Schemas that explicitly `@link` a specific connectors spec version are unaffected — only the "latest / default" resolution changes — and the `v0.1 → v0.2` auto-upgrade path is intentionally left in place, so schemas that explicitly declare `connect/v0.2` are never silently upgraded.

By [@benjamn](https://github.com/benjamn) in https://github.com/apollographql/router/pull/8932

### Reduce flaky CI in federation validation and Redis cache metrics tests ([PR #9102](https://github.com/apollographql/router/pull/9102))

Removes a wall-clock performance assertion from connector validation snapshot tests (timing is unreliable under CI load) and replaces a fixed sleep in Redis cache metrics tests with polling until `command_queue_length` reports zero before asserting gauges.

By [@smyrick](https://github.com/smyrick) in https://github.com/apollographql/router/pull/9102

## 📚 Documentation

### Document list-type argument support for `slicingArguments` in demand control ([PR #9196](https://github.com/apollographql/router/pull/9196))

The router supports using the length of list-type arguments as the cost multiplier in `@listSize(slicingArguments: [...])`, but this was not documented. Adds a new "List-type arguments in `slicingArguments`" subsection to the demand control docs with schema examples, query examples (both inline arrays and variables), and cost calculation breakdowns.

By [@shanemyrick](https://github.com/shanemyrick) in https://github.com/apollographql/router/pull/9196

### Document HTTP proxy support for GraphOS OTLP exporters ([PR #9055](https://github.com/apollographql/router/pull/9055))

Documents that the router's GraphOS OTLP exporters respect the standard `HTTP_PROXY`, `HTTPS_PROXY`, and `NO_PROXY` environment variables when using the HTTP transport. Includes a note that TLS-inspecting proxies also require the proxy's root certificate to be added to the router's trust store.

Also corrects the minimum version badge for `experimental_otlp_tracing_protocol` / `experimental_otlp_metrics_protocol` to Router v1.49.0, which is when HTTP transport support was first introduced.

By [@abernix](https://github.com/abernix) in https://github.com/apollographql/router/pull/9152

### Deprecate `apollo.router.session.count.active` in favor of `http.server.active_requests` ([PR #9069](https://github.com/apollographql/router/pull/9069))

The Standard Instruments reference now marks `apollo.router.session.count.active` as deprecated and directs users to [`http.server.active_requests`](https://www.apollographql.com/docs/graphos/routing/observability/router-telemetry-otel/enabling-telemetry/instruments#opentelemetry-standard-instruments) instead, which follows OpenTelemetry semantic conventions. The metric remains in the router for backward compatibility but might be removed in a future release.

By [@mabuyo](https://github.com/mabuyo) in https://github.com/apollographql/router/pull/9069

## 🧪 Experimental

### Add experimental HTTP transport for Apollo OTLP metrics and traces ([PR #9055](https://github.com/apollographql/router/pull/9055))

The router can now send Apollo OTLP metrics and traces over HTTP (experimental). Enable it with these config values:

- `telemetry.apollo.experimental_otlp_tracing_protocol`
- `telemetry.apollo.experimental_otlp_metrics_protocol`

gRPC remains the preferred transport for Apollo OTLP, but HTTP is available for deployments that can't use gRPC.

By [@bonnici](https://github.com/bonnici) in https://github.com/apollographql/router/pull/9055



# [2.13.1] - 2026-04-03

## 🐛 Fixes

### Fix spurious `REQUEST_RATE_LIMITED` errors when no rate limiting is configured ([PR #9034](https://github.com/apollographql/router/pull/9034))

Under sustained load, the router could return `REQUEST_RATE_LIMITED` (429) errors even when no rate limiting was configured. An internal queue had an implicit limit that could trigger load shedding, even if the queue was not _actually_ overloaded.

This fix removes that implicit limit, so requests are shed only when the queue is genuinely full. The queue still has explicit limits to ensure quality of service.

By [@jhrldev](https://github.com/jhrldev) in https://github.com/apollographql/router/pull/9034



# [2.13.0] - 2026-03-31

## 🚀 Features

### Add `context_id` selector for telemetry to expose unique per-request identifier ([PR #8899](https://github.com/apollographql/router/pull/8899))

A new `context_id` selector is now available for router, supergraph, subgraph, and connector telemetry instrumentation. This selector exposes the unique per-request context ID, which you can use to reliably correlate and debug requests in traces, logs, and custom events.

The context ID was previously accessible in Rhai scripts as `request.id` but had no telemetry selector. You can now include `context_id: true` in your telemetry configuration to add the context ID to spans, logs, and custom events.

Example configuration:

```yaml
telemetry:
  instrumentation:
    spans:
      router:
        attributes:
          "request.id":
            context_id: true
      supergraph:
        attributes:
          "request.id":
            context_id: true
      subgraph:
        attributes:
          "request.id":
            context_id: true
      connector:
        attributes:
          "request.id":
            context_id: true
```

By [@BobaFetters](https://github.com/BobaFetters) in https://github.com/apollographql/router/pull/8899

### Enable Unix Domain Socket paths ([PR #8894](https://github.com/apollographql/router/pull/8894))

Enables Unix Domain Socket (UDS) paths for both coprocessors and subgraphs. Paths must use `?path=` as the query param: `unix:///tmp/some.sock?path=some_path`

By [@aaronarinder](https://github.com/aaronarinder) in https://github.com/apollographql/router/pull/8894

### Add configurable `pool_idle_timeout` for HTTP client connection pools ([PR #9014](https://github.com/apollographql/router/pull/9014))

Adds a new `pool_idle_timeout` configuration option to the HTTP client used by subgraphs, connectors, and coprocessors. This controls how long idle keep-alive connections remain in the connection pool before being evicted. The default is 15 seconds (up from the previous hardcoded 5 seconds). Setting it to `null` disables the idle eviction interval entirely, meaning pooled connections are never evicted due to idleness.

The option is available at every level where HTTP client configuration applies:

```yaml
traffic_shaping:
  all:
    pool_idle_timeout: 30s      # applies to all subgraphs
  subgraphs:
    products:
      pool_idle_timeout: 60s    # per-subgraph override
  connector:
    all:
      pool_idle_timeout: 30s    # applies to all connectors
    sources:
      my_source:
        pool_idle_timeout: 60s  # per-source override

coprocessor:
  url: http://localhost:8081
  client:
    pool_idle_timeout: 30s      # coprocessor client
```

By [@aaronarinder](https://github.com/aaronarinder) in https://github.com/apollographql/router/pull/9014

### Add persisted query ID context key ([PR #8959](https://github.com/apollographql/router/pull/8959))

Adds a context key for the persisted query ID in the router. The `PersistedQueryLayer` now stores the persisted query ID in the request context, and the Rhai engine can access it via that key.

By [@faisalwaseem](https://github.com/faisalwaseem) in https://github.com/apollographql/router/pull/8959

### Add retry layer for push metrics exporters ([PR #9036](https://github.com/apollographql/router/pull/9036))

Adds a `RetryMetricExporter` layer that retries up to three times with jittered exponential backoff for the `apollo metrics` and `otlp` named exporters.

By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/9036

## 🐛 Fixes

### Support more types of nullable elements in response/entity cache keys ([PR #8923](https://github.com/apollographql/router/pull/8923))

[PR #8767](https://github.com/apollographql/router/pull/8767) (released in Router v2.11.0) changed the entity and response caching keys to support nullable elements. The implementation covered the case of a field explicitly being set to null, but didn't cover the following cases:

- Nullable field being missing
- Nullable list items

This change adds support for those cases.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/8923

### Pin transitive `h2` dependency at minimum v0.4.13 to pick up critical flow-control, deadlock, and tracing fixes ([PR #9033](https://github.com/apollographql/router/pull/9033))

`h2` 0.4.13 (released January 5, 2026) contains three fixes directly relevant to the router, which uses h2 exclusively as a client when connecting to subgraphs:

- **Capacity deadlock under concurrent streams ([#860](https://github.com/hyperium/h2/pull/860)) — high relevance:** Under concurrent load with `max_concurrent_streams` limits in effect, flow-control capacity could be assigned to streams still in `pending_open` state. Those streams could never consume the capacity, starving already-open streams and permanently freezing all outgoing traffic on the connection with no error surfaced. This is directly triggerable in the router: any subgraph behind Envoy or a gRPC backend advertises a `max_concurrent_streams` limit (Envoy defaults to 100), and under production load the router will routinely queue more concurrent requests than that limit allows.

- **OTel tracing span lifetime leak ([#868](https://github.com/hyperium/h2/pull/868)) — high relevance:** The h2 `Connection` object captured the active tracing span at connection creation time as its parent, keeping that span alive for the entire lifetime of the connection. Since the router wraps every subgraph request in an OpenTelemetry span and connections are pooled, affected spans could linger indefinitely under sustained traffic — never being exported to the tracing backend and accumulating in memory.

- **Flow-control stall on padded DATA frames ([#869](https://github.com/hyperium/h2/pull/869)) — lower relevance for typical subgraphs, higher for connectors:** Padding bytes in `DATA` frames were not being returned to the flow-control window, causing the connection window to drain to zero and permanently stalling downloads with no error. Typical GraphQL/gRPC subgraphs do not send padded frames, but router connectors calling arbitrary HTTP APIs (e.g., Google Cloud Storage or CDN-backed endpoints) can encounter this.

By [@theJC](https://github.com/theJC) in https://github.com/apollographql/router/pull/9033

### Return 503 for rate limit traffic shaping ([PR #9013](https://github.com/apollographql/router/pull/9013))

Reverts [PR #8765](https://github.com/apollographql/router/pull/8765).

When the router's rate limit or buffer capacity is exceeded, it now returns HTTP 503 (Service Unavailable) instead of HTTP 429 (Too Many Requests).

HTTP 429 implies that a specific client has sent too many requests and should back off. HTTP 503 more accurately reflects the situation: the router is temporarily unable to handle the request due to overall service load, not because of the behavior of any individual client.

This change affects both router-level and subgraph-level rate limiting. Documentation has been updated to reflect the new status code.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/9013

### Set `Cache-Control: no-store` when the response cache returns GraphQL errors ([PR #8933](https://github.com/apollographql/router/pull/8933))

When using the response cache plugin, if a query spans multiple subgraphs and one returns an error or times out, the final HTTP response was still carrying the successful subgraph's `Cache-Control` header (e.g. `max-age=1800, public`). This allowed intermediate caches (CDNs, reverse proxies) to cache and serve incomplete or stale partial responses to other clients.

If the response cache plugin is enabled and was going to set a `Cache-Control` header, but the response contains any GraphQL errors, it now sets `Cache-Control: no-store` instead of the merged subgraph cache control value.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/8933

### Apply entity-less subgraph errors to the nearest parent instead of every entity

When making an entity resolution, if entity resolution fails (for example, because the path from the subgraph was malformed), the router applied errors to every item in the list of entities expected. For example, if 2000 entities were expected but 2000 errors were returned instead, each error was applied to every entity. This causes an explosion of errors and leads to significant memory allocations that can cause OOMKills.

When the router can't determine where an error should be applied, it now applies it to the most immediate parent of the targeted entity — for a list of users, it applies to the list itself rather than to each index of that list.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/8962

### Report `http.client.response.body.size` and `http.server.response.body.size` consistently when `content-length` is absent or compression is used ([PR #8972](https://github.com/apollographql/router/pull/8972))

Reporting these metrics previously relied on either the `Content-Length` header or the `size_hint` of the body, which reports the uncompressed size. [OpenTelemetry semantic conventions](https://opentelemetry.io/docs/specs/semconv/http/http-metrics/#metric-httpclientrequestbodysize) recommend reporting the compressed size.

The router now consistently reports the compressed size when compression is used, even when `Content-Length` is absent, for:

- Router → client responses
- Subgraph → router responses
- Connector → router responses

By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/8972

### Ensure query planning allocation stats are still recorded if cooperative cancellation is not enabled ([PR #8902](https://github.com/apollographql/router/pull/8902))

The metric `apollo.router.query_planner.memory` was unintentionally only showing allocations during the `query_parsing` compute job if cooperative cancellation for query planning was not enabled. Both `query_parsing` and `query_planning` should now be available.

By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/8902

### Align `ServiceMonitor` naming with other chart resources using the `router.fullname` helper ([Issue #TSH-22160](https://github.com/apollographql/router/issues/TSH-22160))

The `ServiceMonitor` Helm resource was using `.Release.Name` directly as its `metadata.name`, while all other chart resources (e.g. `Service`, `Deployment`) already used the `router.fullname` helper. This caused a naming inconsistency: for a release named `my-release`, the `Service` would be named `my-release-router` but the `ServiceMonitor` would be named `my-release`.

This change aligns the `ServiceMonitor` name with the rest of the chart by using `{{ include "router.fullname" . }}`, ensuring consistent naming and proper support for `nameOverride` and `fullnameOverride` values.

By [@mateusgoettems](https://github.com/mateusgoettems) in https://github.com/apollographql/router/pull/8929

### Return null data and respect error location config for fully-unauthorized requests ([PR #9022](https://github.com/apollographql/router/pull/9022))

When the query planner rejected a request because all fields were unauthorized, the response always placed errors in the `errors` array and returned `data: {}`, ignoring the configured `errors.response` location (`errors`, `extensions`, or `disabled`). The router now returns `data: null` and respects `errors.response` and `errors.log`, consistent with partially-unauthorized requests.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/9022

### Handle both `deprecated` enum values when merging coprocessor context ([PR #8913](https://github.com/apollographql/router/pull/8913))

A change to coprocessor context merges in Router v2.10 caused keys to be deleted when `context: true` is used as the coprocessor context selector in the router configuration file.

The workaround was to pass `context: deprecated` instead. This change brings parity when `context: true` is provided.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/8913

### Block router startup when certain OTEL environment variables are set ([PR #8915](https://github.com/apollographql/router/pull/8915))

The router now fails to start if any of the following OpenTelemetry (OTEL) environment variables are set:

- `OTEL_EXPORTER_OTLP_ENDPOINT`
- `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`
- `OTEL_EXPORTER_OTLP_METRICS_ENDPOINT`

Using these variables isn't supported by the router because they can override or interfere with its built-in telemetry configuration, leading to unexpected behavior.

Previously, the router emitted a warning when `OTEL_EXPORTER_OTLP_ENDPOINT` was present. Startup is now blocked to prevent unintended telemetry configuration conflicts.

If your deployment defines any of these environment variables (for example, through base container images, platform defaults, or infrastructure tooling), remove them before starting the router.

By [@OriginLeon](https://github.com/OriginLeon) in https://github.com/apollographql/router/pull/8915

### Prevent the readiness ticker from resetting the sampling window clock on recovery ([PR #8966](https://github.com/apollographql/router/pull/8966))

The readiness ticker recreated its `interval_at` inside the recovery loop on every cycle, which reset the sampling window clock each time the router returned to ready. This caused inconsistent sampling behavior across recovery cycles. Additionally, the rejection counter was read and zeroed with separate atomic operations (`load` + `store(0)`), leaving a race window where rejections arriving between the two operations could be silently dropped.

The fix creates the interval once outside the loop, sets `MissedTickBehavior::Delay` to prevent catch-up ticks after the recovery sleep, and uses `swap(0, Relaxed)` to atomically read and reset the rejection counter in a single operation.

By [@OriginLeon](https://github.com/OriginLeon) in https://github.com/apollographql/router/pull/8966

### Ensure `http2only` uses h2c for cleartext connections ([PR #9018](https://github.com/apollographql/router/pull/9018))

`hyper` does not support [upgrading cleartext connections from HTTP/1.1 to HTTP/2](https://github.com/hyperium/hyper/issues/2411). To use HTTP/2 without TLS, clients must use 'prior knowledge' — connecting with the HTTP/2 preface directly. This is what `experimental_http2: http2only` is for, but previously HTTP/1 was always enabled in the connector, causing the client to fall back to HTTP/1.1 regardless. This fix applies to all outbound HTTP connections: subgraphs, connectors, and coprocessors.

| `experimental_http2` | TLS | protocol used                                 |
|----------------------|-----|-----------------------------------------------|
| `disable`            | yes | HTTP/1.1                                      |
| `disable`            | no  | HTTP/1.1                                      |
| `enable`             | yes | HTTP/2 (if server supports it), else HTTP/1.1 |
| `enable`             | no  | HTTP/1.1                                      |
| `http2only`          | yes | HTTP/2                                        |
| `http2only`          | no  | HTTP/2 (h2c — cleartext prior knowledge)      |

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/9018

### Reject invalid values for client library name and version ([PR #8934](https://github.com/apollographql/router/pull/8934))

Rejects invalid values (validated against a regex) for library name and version provided in headers or operation extensions, which are used for the Client Awareness feature and telemetry.

By [@BoD](https://github.com/BoD) in https://github.com/apollographql/router/pull/8934

### Correct `no-store` and `no-cache` behavior for response cache and entity cache plugins ([PR #8948](https://github.com/apollographql/router/pull/8948) and [PR #8952](https://github.com/apollographql/router/pull/8952))

`no-store` and `no-cache` have different meanings. Per [RFC 9111](https://datatracker.ietf.org/doc/html/rfc9111#name-cache-control):

- `no-store`: allows serving a response from cache, but prohibits storing the response in cache
- `no-cache`: prohibits serving a response from cache, but allows storing the response in cache

(Note: `no-cache` actually prohibits serving a response from cache without revalidation — but the router doesn't distinguish between lookup and revalidation.)

The response caching and entity caching plugins were incorrectly treating `no-store` as both 'no serving response from the cache' and 'no storing response in the cache.' This change corrects that behavior.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/8948 and https://github.com/apollographql/router/pull/8952

### Allow `exists` conditions with `request_header` selectors on response-stage coprocessor and event configurations ([PR #8964](https://github.com/apollographql/router/pull/8964))

Using `exists: { request_header: <name> }` as a condition on response-stage coprocessor or telemetry event configurations (e.g. `on: response`) previously caused the router to reject the configuration at startup with a validation error, even though the condition is valid and works correctly at runtime.

The validator was incorrectly rejecting request-stage selectors inside `Exists` conditions for response-stage configurations. This is safe because `evaluate_request()` pre-resolves these conditions before they are stored for response-time evaluation: if the header is present the condition becomes `True`; if absent, the event or coprocessor call is discarded and never reaches the response stage.

By [@OriginLeon](https://github.com/OriginLeon) in https://github.com/apollographql/router/pull/8964

## 📃 Configuration

### Enable the router to pull graph artifacts from insecure (non-SSL) registries

You can configure a list of safe registry hostnames to enable the router to pull graph artifacts over HTTP instead of HTTPS. Insecure registries are commonly run within a private network such as a Kubernetes cluster or as a pull-through cache, where you want to avoid the overhead of setting up and distributing SSL certificates.

By [@sirddoger](https://github.com/sirdodger) in https://github.com/apollographql/router/pull/8919

## 🛠 Maintenance

### Update to OpenTelemetry 0.31.0 ([PR #8922](https://github.com/apollographql/router/pull/8922))

The router now uses v0.31.0 of the OpenTelemetry Rust libraries. This update includes many bug fixes and performance improvements from upstream.

The router doesn't guarantee the stability of downstream pre-1.0 APIs, so users that directly interact with OpenTelemetry must update their code accordingly.

As part of this upgrade, Zipkin Native exporter is [deprecated upstream](https://opentelemetry.io/blog/2025/deprecating-zipkin-exporters/). Switch to the OTLP exporter, which Zipkin now supports natively. Note that Zipkin Native exporter no longer supports setting a service name — if you need this, switch to the OTLP exporter.

By [@BrynCooke](https://github.com/BrynCooke) [@goto-bus-stop](https://github.com/goto-bus-stop) [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/8922

### Use `cargo build --locked --release` in DIY `Dockerfile.repo` for deterministic, lockfile-respecting builds ([PR #8983](https://github.com/apollographql/router/pull/8983))

The DIY `Dockerfile.repo` previously used `cargo install --path apollo-router`, which doesn't enforce the versions in `Cargo.lock` — resulting in possible non-deterministic dependency resolution and builds that could diverge from what CI produces.

Using `cargo build --locked --release -p apollo-router` ensures the versions in the lockfile are respected and the DIY build path more closely aligns with CI.

By [@theJC](https://github.com/theJC) in https://github.com/apollographql/router/pull/8983

## 📚 Documentation

### Document AWS API Gateway support for HTTP multipart subscriptions

Updates the API gateway subscriptions documentation to reflect that Amazon API Gateway now supports response streaming for REST APIs. HTTP multipart subscriptions are supported when the router is behind AWS API Gateway. Includes a link to the AWS announcement (November 2025) and a short configuration note linking to Response transfer mode.

By [@smyrick](https://github.com/smyrick) in https://github.com/apollographql/router/pull/8907

### Add documentation for `experimental_hoist_orphan_errors` configuration

Adds the `experimental_hoist_orphan_errors` configuration option to the YAML configuration reference. The documentation covers the feature's purpose (reducing multiplicative error propagation from entity resolution), per-subgraph and global enablement examples, the spec compliance caveat, and the known limitation that error counts are reduced but not hard-capped.

By [@andywgarcia](https://github.com/andywgarcia) in https://github.com/apollographql/router/pull/8999

### Document proxy root certificate configuration for router containers ([PR #8823](https://github.com/apollographql/router/pull/8823))

Documents how to add corporate proxy root certificates to Apollo Router containers — required for enterprise environments where TLS inspection proxies intercept HTTPS traffic.

The documentation includes:
- Instructions for Docker deployments (runtime mount and custom image approaches)
- Instructions for Kubernetes deployments (init container and custom image approaches)
- Guidance for cloud deployments (AWS, Azure, GCP)
- Links added to all containerization deployment guides

By [@the-gigi-apollo](https://github.com/the-gigi-apollo) in https://github.com/apollographql/router/pull/8823

### Correct JWT authentication example hierarchy in the router authentication guide

Updates the GraphOS Router authentication guide to use the correct JWT configuration path in the YAML example. The example now shows `authentication.router.jwt.jwks` and `authentication.router.jwt.on_error`, matching the actual router configuration hierarchy.

By [@the-gigi-apollo](https://github.com/the-gigi-apollo) in https://github.com/apollographql/router/pull/8901

### Document `http_client` span attribute limitations ([PR #8967](https://github.com/apollographql/router/pull/8967))

Documents that `http_client` span attributes don't support conditions or the `static` selector, causing a router startup failure when attempted.

By [@mabuyo](https://github.com/mabuyo) in https://github.com/apollographql/router/pull/8967

## 🧪 Experimental

### Add `experimental_hoist_orphan_errors` configuration for controlling orphan error path assignment

Adds a new `experimental_hoist_orphan_errors` configuration that controls how entity-less ("orphan") errors from subgraphs are assigned paths in the response. When enabled for a subgraph, orphan errors are assigned to the nearest non-array ancestor in the response path, preventing them from being duplicated across every element in an array. This can be enabled globally via `all` or per-subgraph via the `subgraphs` map. Per-subgraph settings override `all`.

Here's an example when targeting a specific subgraph, `my_subgraph`:

```yaml
experimental_hoist_orphan_errors:
  subgraphs:
    my_subgraph:
      enabled: true
```

An example when targeting all subgraphs:

```yaml
experimental_hoist_orphan_errors:
  all:
    enabled: true
```

And an example enabling for all subgraphs except one:

```yaml
experimental_hoist_orphan_errors:
  all:
    enabled: true
  subgraphs:
    noisy_one:
      enabled: false
```

Use this feature only if you know you have subgraphs that don't respond with the correct paths when making entity calls. If you're unsure, you probably don't need this.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/8998



# [2.12.1] - 2026-03-24

## 🔒 Security

> [!NOTE]
> For more information on the impact of the fix in this release and how your deployment might be affected or remediated, see the corresponding GitHub Security Advisory (GHSA) linked below.  Updating to a patched Router version will resolve any vulnerabilities.

### Reject GET requests with a non-`application/json` Content-Type header ([GHSA-hff2-gcpx-8f4p](https://github.com/apollographql/router/security/advisories/GHSA-hff2-gcpx-8f4p))

The router now rejects GraphQL `GET` requests that include a `Content-Type` header with a value other than `application/json` (with optional parameters such as `; charset=utf-8`). Any other value is rejected with a 415 status code.

`GET` requests without a `Content-Type` header continue to be allowed (subject to the router's existing [CSRF prevention](/router/configuration/csrf) check), since `GET` requests have no body and therefore technically do not require this header.

This improvement makes the router's CSRF prevention more resistant to browsers that implement CORS in non-spec-compliant ways. Apollo is aware of one browser which as of March 2026 has a bug allowing an attacker to circumvent the router's CSRF prevention to carry out read-only XS-Search-style attacks. The browser vendor is in the process of patching this vulnerability; upgrading to this version of the router mitigates the vulnerability.

**If your graph uses cookies (or HTTP Basic Auth) for authentication, Apollo encourages you to upgrade to this version.**

This is technically a backwards-incompatible change. Apollo is not aware of any GraphQL clients that provide non-empty `Content-Type` headers on `GET` requests with types other than `application/json`. If your use case requires such requests, please contact support, and we may add more configurability in a follow-up release.


By [@glasser](https://github.com/glasser) and [@carodewig](https://github.com/carodewig) in [GHSA-hff2-gcpx-8f4p](https://github.com/apollographql/router/security/advisories/GHSA-hff2-gcpx-8f4p)



# [2.12.0] - 2026-02-24

## 🚀 Features

### Support Unix domain socket (UDS) communication for coprocessors ([Issue #5739](https://github.com/apollographql/router/issues/5739))

Many coprocessor deployments run side-by-side with the router, typically on the same host (for example, within the same Kubernetes pod).

This change brings coprocessor communication to parity with subgraphs by adding Unix domain socket (UDS) support. When the router and coprocessor are co-located, communicating over a Unix domain socket bypasses the full TCP/IP network stack and uses shared host memory instead, which can meaningfully reduce latency compared to HTTP.

By [@theJC](https://github.com/theJC) in https://github.com/apollographql/router/pull/8348

### Add `redact_query_validation_errors` supergraph config option ([PR #8888](https://github.com/apollographql/router/pull/8888))

The new `redact_query_validation_errors` option in the `supergraph` configuration section replaces all query validation errors with a single generic error:

```json
{
  "message": "invalid query",
  "extensions": {
    "code": "UNKNOWN_ERROR"
  }
}
```

By [@phryneas](https://github.com/phryneas) in https://github.com/apollographql/router/pull/8888

### Support multiple `@listSize` directives on the same field ([PR #8872](https://github.com/apollographql/router/pull/8872))

> [!WARNING]
>
> Multiple `@listSize` directives on a field only take effect after Federation supports repeatable `@listSize` in the supergraph schema. Until then, composition continues to expose at most one directive per field. This change makes the router ready for that Federation release.

The router now supports multiple `@listSize` directives on a single field, enabling more flexible cost estimation when directives from different subgraphs are combined during federation composition.

- The router processes all `@listSize` directives on a field (stored as `Vec<ListSizeDirective>` instead of `Option<ListSizeDirective>`).
- When multiple directives specify `assumedSize` values, the router uses the maximum value for cost calculation.
- Existing schemas with single directives continue to work exactly as before.

This change prepares the router for federation's upcoming support for repeatable `@listSize` directives, and maintains full compatibility with current non-repeatable directive schemas.

By [@cmorris](https://github.com/cmorris) in https://github.com/apollographql/router/pull/8872

### Add parser recursion and lexical token metrics ([PR #8845](https://github.com/apollographql/router/pull/8845))

The router now emits two new metrics: `apollo.router.operations.recursion` for the recursion level reached, and `apollo.router.operations.lexical_tokens` for the number of lexical tokens in a query.

By [@jhrldev](https://github.com/jhrldev) in https://github.com/apollographql/router/pull/8845

### Support subgraph-level demand control ([PR #8829](https://github.com/apollographql/router/pull/8829))

Subgraph-level demand control lets you enforce per-subgraph query cost limits in the router, in addition to the existing global cost limit for the whole supergraph. This helps you protect specific backend services that have different capacity or cost profiles from being overwhelmed by expensive operations.

When a subgraph-specific cost limit is exceeded, the router:

- Still runs the rest of the operation, including other subgraphs whose cost is within limits.
- Skips calls to only the over-budget subgraph, and composes the response as if that subgraph had returned null, instead of rejecting the entire query.

Per-subgraph limits apply to the total work for that subgraph in a single operation. For each request, the router tracks the aggregate estimated cost per subgraph across the entire query plan. If the same subgraph is fetched multiple times (for example, through entity lookups, nested fetches, or conditional branches), those costs are summed together and the subgraph's limit is enforced against that total.

#### Configuration

```yaml
demand_control:
  enabled: true
  mode: enforce
  strategy:
    static_estimated:
      max: 10
      list_size: 10
      actual_cost_mode: by_subgraph
      subgraphs: # everything from here down is new (all fields optional)
        all:
          max: 8
          list_size: 10
        subgraphs:
          products:
            max: 6
            # list_size omitted, 10 implied because of all.list_size
          reviews:
            list_size: 50
            # max omitted, 8 implied because of all.max
```

#### Example

Consider a `topProducts` query that fetches a list of products from a products subgraph and then performs an entity lookup for each product in a reviews subgraph. Assume the products cost is 10 and the reviews cost is 5, leading to a total estimated cost of 15 (10 + 5).

Previously, you could only restrict that query via `demand_control.static_estimated.max`:

- If you set it to 15 or higher, the query executes.
- If you set it below 15, the query is rejected.

Subgraph-level demand control enables much more granular control. In addition to `demand_control.static_estimated.max`, which operates as before, you can also set per-subgraph limits.

For example, if you set `max = 20` and `reviews.max = 2`, the query passes the aggregate check (15 < 20) and executes on the products subgraph (no limit specified), but doesn't execute against the reviews subgraph (5 > 2). The result is composed as if the reviews subgraph had returned null.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/8829

### Improve `@listSize` directive parsing and nested path support ([PR #8893](https://github.com/apollographql/router/pull/8893))

Demand control cost calculation now supports:

- Array-style parsing for `@listSize` sizing (for example, list arguments)
- Nested input paths when resolving list size from query arguments
- Nested field paths in the `sizedFields` argument on `@listSize` for more accurate cost estimation

These changes are backward compatible with existing schemas and directives.

By [@cmorris](https://github.com/cmorris) in https://github.com/apollographql/router/pull/8893

### Add coprocessor hooks for connector request and response stages ([PR #8869](https://github.com/apollographql/router/pull/8869))

You can now configure a coprocessor hook for the `ConnectorRequest` and `ConnectorResponse` stages of the router lifecycle.

```yaml
coprocessor:
  url: http://localhost:3007
  connector:
    all:
      request:
        uri: true
        headers: true
        body: true
        context: all
        service_name: true
      response:
        headers: true
        body: true
        context: all
        service_name: true
```

By [@andrewmcgivery](https://github.com/andrewmcgivery) in https://github.com/apollographql/router/pull/8869

## 🐛 Fixes

### Pass variables to introspection queries ([PR #8816](https://github.com/apollographql/router/pull/8816))

Introspection queries now receive variables, enabling `@include` and `@skip` directives during introspection.

By [@jephuff](https://github.com/jephuff) in https://github.com/apollographql/router/pull/8816

### Log warning instead of returning error for non-UTF-8 headers in `externalize_header_map` ([PR #8828](https://github.com/apollographql/router/pull/8828))

- The router now emits a warning log with the name of the header instead of returning an error.
- The remaining valid headers are returned, which is more consistent with the router's default behavior when a coprocessor isn't used.

By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/8828

### Place `http_client` span attributes on the `http_request` span ([PR #8798](https://github.com/apollographql/router/pull/8798))

Attributes configured under `telemetry.instrumentation.spans.http_client` are now added to the `http_request` span instead of `subgraph_request`.

Given this config:

```yaml
telemetry:
  instrumentation:
    spans:
      http_client:
        attributes:
          http.request.header.content-type:
            request_header: "content-type"
          http.response.header.content-type:
            response_header: "content-type"
```

Both attributes are now placed on the `http_request` span.

By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/8798

### Validate `ObjectValue` variable fields against input type definitions ([PR #8821](https://github.com/apollographql/router/pull/8821) and [PR #8884](https://github.com/apollographql/router/pull/8884))

The router now validates individual fields of input object variables against their type definitions. Previously, variable validation checked that the variable itself was present but didn't validate the fields within the object.

Example:
```graphql
## schema ##
input MessageInput {
    content: String
    author: String
}
type Receipt {
    id: ID!
}
type Query{
    send(message: MessageInput): Receipt
}

## query ##
query($msg: MessageInput) {
    send(message: $msg) {
        id
    }
}

## input variables ##
{"msg":
    {
    "content": "Hello",
    "author": "Me",
    "unknownField": "unknown",
    }
}
```
This request previously passed validation because the variable `msg` was present in the input, but the fields of `msg` weren't validated against the `MessageInput` type.

> [!WARNING]
> To opt out of this behavior, set the `supergraph.strict_variable_validation` config option to `measure`.

Enabled:
```yaml
supergraph:
  strict_variable_validation: enforce
```

Disabled:
```yaml
supergraph:
  strict_variable_validation: measure
```

By [@conwuegb](https://github.com/conwuegb) in https://github.com/apollographql/router/pull/8821 and https://github.com/apollographql/router/pull/8884

### Increase internal Redis timeout from 5s to 10s ([PR #8863](https://github.com/apollographql/router/pull/8863))

Because mTLS handshakes can be slow in some environments, the internal Redis timeout is now 10s (previously 5s). The connection "unresponsive" threshold is also increased from 5s to 10s.

By [@aaronarinder](https://github.com/aaronarinder) in https://github.com/apollographql/router/pull/8863

### Enforce and log operation limits for cached query plans ([PR #8810](https://github.com/apollographql/router/pull/8810))

The router now logs the operation-limits warning for cached query plans as well, ensuring the query text is included whenever limits are exceeded. This also fixes a case where a cached plan could bypass enforcement after changing `warn_only` from `true` to `false` during a hot reload.

By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/8810

### Prevent duplicate `content-type` headers in connectors ([PR #8867](https://github.com/apollographql/router/pull/8867))

When you override the `content-type` header in a connector `@source` directive, the router no longer appends the default value. The custom header value now properly replaces the default.

For example:

```graphql
@source(
    name: "datasetInsightsAPI"
    http: {
        headers: [
            { name: "Content-Type", value: "application/vnd.iaas.v1+json" },
        ]
    }
)
```

Previously resulted in:

```http
content-type: application/json, application/vnd.iaas.v1+json
```

Now correctly results in:

```http
content-type: application/vnd.iaas.v1+json
```

By [@andrewmcgivery](https://github.com/andrewmcgivery) in https://github.com/apollographql/router/pull/8867

### Prevent duplicate tags in router spans added by dynamic attributes ([PR #8865](https://github.com/apollographql/router/pull/8865))

When dynamic attributes are added via `SpanDynAttribute::insert`, `SpanDynAttribute::extend`, `LogAttributes::insert`, `LogAttributes::extend`, `EventAttributes::insert`, or `EventAttributes::extend` and the key already exists, the router now replaces the existing value instead of creating duplicate attributes.

By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/8865

### Compute actual demand control costs across all subgraph fetches ([PR #8827](https://github.com/apollographql/router/pull/8827))

The demand control feature estimates query costs by summing together the cost of each subgraph operation, capturing any intermediate work that must be completed to return a complete response.

Previously, the actual query cost computation only considered the final response shape and didn't include any of the intermediate work in its total.

The router now computes the actual query cost as the sum of all subgraph response costs. This more accurately reflects the work done per operation and enables a more meaningful comparison between actual and estimated costs.

To disable the new actual cost computation behavior, set the router configuration option `demand_control.strategy.static_estimated.actual_cost_mode` to `response_shape`:

```yaml
demand_control:
  enabled: true
  mode: enforce
  strategy:
    static_estimated:
      max: 10
      list_size: 10
      actual_cost_mode: by_subgraph # the default value
      # actual_cost_mode: response_shape # revert to prior actual cost computation mode
```

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/8827

## 📚 Documentation

### Correct response caching FAQ for schema updates and multi-root-field caching ([PR #8794](https://github.com/apollographql/router/pull/8794))

Updated the response caching FAQ to accurately describe caching behavior:

- Clarify that schema updates generate new cache keys, so old entries don't receive cache hits (effectively expired from your perspective) instead of implying stale data might be served.
- Correct the multi-root-field caching explanation to state that the router caches the entire subgraph response as a single unit, not separately per root field.
- Add clarification that the configured TTL is a fallback when subgraph responses don't include `Cache-Control: max-age` headers.
- Change example TTL from `300s` to `5m` for better readability.

By [@the-gigi-apollo](https://github.com/the-gigi-apollo) in https://github.com/apollographql/router/pull/8794



# [2.11.0] - 2026-01-27

## 🚀 Features

### Support client awareness metadata via HTTP headers ([PR #8503](https://github.com/apollographql/router/pull/8503))

Clients can now send library name and version metadata for client awareness and enhanced client awareness using HTTP headers. This provides a consistent transport mechanism instead of splitting values between headers and `request.extensions`.

By [@calvincestari](https://github.com/calvincestari) in https://github.com/apollographql/router/pull/8503

### Reload OCI artifacts when a tag reference changes ([PR #8805](https://github.com/apollographql/router/pull/8805))

You can now configure tag-based OCI references in the router. When you use a tag reference such as `artifacts.apollographql.com/my-org/my-graph:prod`, the router polls and reloads when that tag points to a new artifact.

This also applies to automatically generated variant tags and custom tags.

By [@graytonio](https://github.com/graytonio) in https://github.com/apollographql/router/pull/8805

### Add memory limit option for cooperative cancellation ([PR #8808](https://github.com/apollographql/router/pull/8808))

The router now supports a `memory_limit` option on `experimental_cooperative_cancellation` to cap memory allocations during query planning. When the memory limit is exceeded, the router:

- In `enforce` mode, cancels query planning and returns an error to the client.
- In `measure` mode, records the cancellation outcome in metrics and allows query planning to complete.

The memory limit works alongside the existing `timeout` option. Whichever limit is reached first triggers cancellation.

This feature is only available on Unix platforms when the `global-allocator` feature is enabled and `dhat-heap` is not enabled.

Example configuration:

```yaml
supergraph:
  query_planning:
    experimental_cooperative_cancellation:
      enabled: true
      mode: enforce  # or "measure" to only record metrics
      memory_limit: 50mb  # Supports formats like "50mb", "1gb", "1024kb", etc.
      timeout: 5s  # Optional: can be combined with memory_limit
```

By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/8808

### Add memory tracking metrics for requests ([PR #8717](https://github.com/apollographql/router/pull/8717))

The router now emits two histogram metrics to track memory allocation activity during request processing:

- `apollo.router.request.memory`: Memory activity across the full request lifecycle (including parsing, validation, query planning, and plugins)
- `apollo.router.query_planner.memory`: Memory activity for query planning work in the compute job thread pool

Each metric includes:

- `allocation.type`: `allocated`, `deallocated`, `zeroed`, or `reallocated`
- `context`: The tracking context name (for example, `router.request` or `query_planning`)

This feature is only available on Unix platforms when the `global-allocator` feature is enabled and `dhat-heap` is not enabled.

By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/8717

## 🐛 Fixes

### Support nullable `@key` fields in response caching ([PR #8767](https://github.com/apollographql/router/pull/8767))

Response caching can now use nullable `@key` fields. Previously, the response caching feature rejected nullable `@key` fields, which prevented caching in schemas that use them.

When you cache data keyed by nullable fields, keep your cache keys simple and avoid ambiguous `null` values.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/8767

### Return `429` instead of `503` when enforcing a rate limit ([PR #8765](https://github.com/apollographql/router/pull/8765))

In v2.0.0, the router changed the rate-limiting error from `429` (`TOO_MANY_REQUESTS`) to `503` (`SERVICE_UNAVAILABLE`). This change restores `429` to align with the [router error documentation](https://www.apollographql.com/docs/graphos/routing/errors#429).

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/8765

### Add status code and error type attributes to `http_request` spans ([PR #8775](https://github.com/apollographql/router/pull/8775))

The router now always adds the `http.response.status_code` attribute to `http_request` spans (for example, for `router -> subgraph` requests). The router also conditionally adds `error.type` for non-success status codes.

By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/8775

### Report response cache invalidation failures as errors ([PR #8813](https://github.com/apollographql/router/pull/8813))

The router now returns an error when response cache invalidation fails. Previously, an invalidation attempt could fail without being surfaced as an error.

After you upgrade, you might see an increase in the `apollo.router.operations.response_cache.invalidation.error` metric.

By [@bnjjj](https://github.com/bnjjj) in https://github.com/apollographql/router/pull/8813

### Reuse response cache Redis connections for identical subgraph configuration ([PR #8764](https://github.com/apollographql/router/pull/8764))

The response cache now reuses Redis connection pools when subgraph-level configuration resolves to the same Redis configuration as the global `all` setting. Previously, the router could create redundant Redis connections even when the effective configuration was identical.

Impact: If you configure response caching at both the global and subgraph levels, you should see fewer Redis connections and lower connection overhead.

By [@bnjjj](https://github.com/bnjjj) in https://github.com/apollographql/router/pull/8764

### Prevent TLS connections from hanging when a handshake stalls ([PR #8779](https://github.com/apollographql/router/pull/8779))

The router listener loop no longer blocks while waiting for a TLS handshake to complete. Use `server.http.tls_handshake_timeout` to control how long the router waits before terminating a connection (default: `10s`).

By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/8779

### Emit cardinality overflow metrics for more OpenTelemetry error formats ([PR #8740](https://github.com/apollographql/router/pull/8740))

The router now emits the `apollo.router.telemetry.metrics.cardinality_overflow` metric for additional OpenTelemetry cardinality overflow error formats.

By [@bonnici](https://github.com/bonnici) in https://github.com/apollographql/router/pull/8740

### Propagate trace context on WebSocket upgrade requests ([PR #8739](https://github.com/apollographql/router/pull/8739))

The router now injects trace propagation headers into the initial HTTP upgrade request when it opens WebSocket connections to subgraphs. This preserves distributed trace continuity between the router and subgraph services.

Trace propagation happens during the HTTP handshake only. After the WebSocket connection is established, headers cannot be added to individual messages.

By [@theJC](https://github.com/theJC) in https://github.com/apollographql/router/pull/8739

### Stop query planning compute jobs when the parent task is canceled ([PR #8741](https://github.com/apollographql/router/pull/8741))

Query planning compute jobs now stop when cooperative cancellation cancels the parent task.

By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/8741

### Reject invalidation requests with unknown fields ([PR #8752](https://github.com/apollographql/router/pull/8752))

The response cache invalidation endpoint now rejects request payloads that include unknown fields. When unknown fields are present, the router returns HTTP `400` (Bad Request).

By [@bnjjj](https://github.com/bnjjj) in https://github.com/apollographql/router/pull/8752

### Restore plugin access to `SubscriptionTaskParams` in `execution::Request` builders ([PR #8771](https://github.com/apollographql/router/pull/8771))

Plugins and other external crates can use `SubscriptionTaskParams` with `execution::Request` builders again. This restores compatibility for plugin unit tests that construct subscription requests.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/8771

### Support JWT tokens with multiple audiences ([PR #8780](https://github.com/apollographql/router/pull/8780))

When `issuers` or `audiences` is included in the router's JWK configuration, the router will check each request's JWT for `iss` or `aud` and reject requests with mismatches.

Expected behavior:
- If present, the [`iss`](https://datatracker.ietf.org/doc/html/rfc7519#section-4.1.1) claim must be specified as a string.
  - ✅  The JWK's `issuers` is empty.
  - ✅  The `iss` is a string and is present in the JWK's `issuers`.
  - ✅  The `iss` is null.
  - ❌  The `iss` is a string but is not present in the JWK's `issuers`.
  - ❌  The `iss` is not a string or null.
- If present, the [`aud`](https://datatracker.ietf.org/doc/html/rfc7519#section-4.1.3) claim can be specified as either a string or an array of strings.
  - ✅  The JWK's `audiences` is empty.
  - ✅  The `aud` is a string and is present in the JWK's `audiences`.
  - ✅  The `aud` is an array of strings and at least one of those strings is present in the JWK's `audiences`.
  - ❌  The `aud` is not a string or array of strings (i.e., null).

Behavior prior to this change:
- If the `iss` was not null or a string, it was permitted (regardless of its value).
- If the `aud` was an array, it was rejected (regardless of its value).

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/8780

### Enforce feature restrictions for warning-state licenses ([PR #8768](https://github.com/apollographql/router/pull/8768))

The router now enforces license restrictions even when a license is in a warning state. Previously, warning-state licenses could bypass enforcement for restricted features.

If your deployment uses restricted features, the router returns an error instead of continuing to run.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/8768

## 🛠 Maintenance

### Warn at startup when `OTEL_EXPORTER_OTLP_ENDPOINT` is set ([PR #8729](https://github.com/apollographql/router/pull/8729))

The router now displays a warning at startup if the `OTEL_EXPORTER_OTLP_ENDPOINT` environment variable is set. This variable takes precedence over default configurations and can override trace export to Apollo Studio, so the warning helps you identify when telemetry data might not be sent where expected.

By [@apollo-mateuswgoettems](https://github.com/apollo-mateuswgoettems) in https://github.com/apollographql/router/pull/8729

### Increase Redis 'unresponsive' check frequency ([PR #8763](https://github.com/apollographql/router/pull/8763))

Perform the 'unresponsive' check every two seconds. This aligns with the Redis client's guideline that the check interval should be less than half the timeout value.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/8763

## 📚 Documentation

### Fix subscription licensing discrepancy in documentation ([PR #8726](https://github.com/apollographql/router/pull/8726))

Corrected the subscription support documentation to reflect that subscriptions are available on all GraphOS plans (Free, Developer, Standard, and Enterprise) with self-hosted routers.

The documentation previously stated that subscription support was an Enterprise-only feature for self-hosted routers, which was incorrect. Subscriptions are a licensed feature available to all GraphOS plans when the router is connected to GraphOS with an API key and graph ref.

Updated both the configuration and overview pages to remove the misleading Enterprise-only requirement and clarify the actual requirements.

By [@the-gigi-apollo](https://github.com/the-gigi-apollo) in https://github.com/apollographql/router/pull/8726

### Clarify traffic shaping compression headers in documentation ([PR #8773](https://github.com/apollographql/router/pull/8773))

The traffic shaping documentation now clearly explains how the router handles HTTP compression headers for subgraph requests. It clarifies that `content-encoding` is set when compression is configured via `traffic_shaping`, while `accept-encoding` is automatically set on all subgraph requests to indicate the router can accept compressed responses (`gzip`, `br`, or `deflate`). The documentation also notes that these headers are added after requests are added to the debug stack, so they won't appear in the Connectors Debugger.

By [@the-gigi-apollo](https://github.com/the-gigi-apollo) in https://github.com/apollographql/router/pull/8773

### Document default histogram buckets and their relationship to timeout settings ([PR #8783](https://github.com/apollographql/router/pull/8783))

The documentation now explains how histogram bucket configuration affects timeout monitoring in Prometheus and other metrics exporters.

The documentation now includes:

- Default bucket values: The router's default histogram buckets (`0.001` to `10.0` seconds)
- Timeout behavior: Histogram metrics cap values at the highest bucket boundary, which can make timeouts appear ignored if they exceed ten seconds
- Customization guidance: Configure custom buckets via `telemetry.exporters.metrics.common.buckets` to match your timeout settings

This update helps users understand why their timeout metrics may not behave as expected and provides clear guidance on customizing buckets for applications with longer timeout configurations.

By [@the-gigi-apollo](https://github.com/the-gigi-apollo) in https://github.com/apollographql/router/pull/8783



# [2.10.0] - 2025-12-11

## 🚀 Features

### Response caching is now Generally Available 🎉 ([PR #8678](https://github.com/apollographql/router/pull/8678))

**Response caching is now Generally Available (GA)** and ready for production use!

Response caching enables the router to cache subgraph query responses using Redis, improving query latency and reducing load on your underlying services. Unlike traditional HTTP caching solutions, response caching provides GraphQL-aware caching at the entity and root field level, making cached data reusable across different users and queries.

For complete documentation, configuration options, and quickstart guide, see the [response caching documentation](https://www.apollographql.com/docs/graphos/routing/performance/caching/response-caching/overview).

#### Key benefits

- **Improved performance**: Cache origin responses and reuse them across queries to reduce latency
- **Reduced subgraph load**: Minimize redundant requests to your subgraphs by serving cached data
- **Entity-level caching**: Cache individual entity representations independently, enabling fine-grained control over data freshness
- **Flexible cache control**: Set different TTLs for different types of data based on `@cacheControl` directives or `Cache-Control` response headers
- **Privacy-aware**: Share cached data across users while maintaining privacy for personalized data
- **Active cache invalidation**: Tag cached data with `@cacheTag` and invalidate specific cache entries via HTTP endpoint when data changes

#### What's cached

The router caches two kinds of data:
- **Root query fields**: Cached as complete units (the entire response for these root fields)
- **Entity representations**: Cached independently—each origin's contribution to an entity is cached separately and can be reused across different queries

#### Additional features

- **Cache debugger**: See exactly what's being cached during development
- **Redis cluster support**: Scale your cache with Redis cluster deployments and read replicas
- **Comprehensive metrics**: Monitor cache performance with detailed Redis-specific metrics

By [@bnjjj](https://github.com/bnjjj) in https://github.com/apollographql/router/pull/8678

### Support Redis read replicas ([PR #8405](https://github.com/apollographql/router/pull/8405))

Read-only queries are now sent to replica nodes when using clustered Redis. Previously, all commands were sent to the primary nodes.

This change applies to all Redis caches, including the query plan cache and the response cache.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/8405

### Enable HTTP/2 header size limits for TCP and UDS ([PR #8673](https://github.com/apollographql/router/pull/8673))

The router's HTTP/2 header size limit configuration option now applies to requests using TCP and UDS (Unix domain sockets). Previously, this setting only worked for TLS connections.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/8673

## 🐛 Fixes

### Enable invalidation endpoint when any subgraph has invalidation enabled ([PR #8680](https://github.com/apollographql/router/pull/8680))

Previously, the response cache invalidation endpoint was only enabled when global invalidation was enabled via `response_cache.subgraph.all.invalidation.enabled`. If you enabled invalidation for only specific subgraphs without enabling it globally, the invalidation endpoint wouldn't start, preventing cache invalidation requests from being processed.

The invalidation endpoint now starts if either:
- Global invalidation is enabled (`response_cache.subgraph.all.invalidation.enabled: true`), OR
- Any individual subgraph has invalidation enabled

This enables more flexible configuration where you can enable invalidation selectively for specific subgraphs:

```yaml
response_cache:
  enabled: true
  invalidation:
    listen: 127.0.0.1:4000
    path: /invalidation
  subgraph:
    all:
      enabled: true
      # Global invalidation not enabled
    subgraphs:
      products:
        invalidation:
          enabled: true  # Endpoint now starts
          shared_key: ${env.INVALIDATION_SHARED_KEY}
```

By [@bnjjj](https://github.com/bnjjj) in https://github.com/apollographql/router/pull/8680

### Require Redis configuration only when response caching is enabled ([PR #8684](https://github.com/apollographql/router/pull/8684))

Previously, the router attempted to connect to Redis for response caching regardless of whether response caching was enabled or disabled. This caused unnecessary connection attempts and configuration errors even when the feature was explicitly disabled.

The router now ignores Redis configuration if response caching is disabled. If response caching is configured to be _enabled_, Redis configuration is required, and missing Redis configuration raises an error on startup:

> Error: you must have a redis configured either for all subgraphs or for subgraph "products"

By [@bnjjj](https://github.com/bnjjj) in https://github.com/apollographql/router/pull/8684

### Prevent deleted coprocessor context keys from reappearing in later stages ([PR #8679](https://github.com/apollographql/router/pull/8679))

Coprocessor context keys deleted in a previous stage no longer reappear in later stages.

By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/8679

### Customize response caching behavior at the subgraph level ([PR #8652](https://github.com/apollographql/router/pull/8652))

You can now customize cached responses using Rhai or coprocessors. You can also set a different [`private_id`](https://www.apollographql.com/docs/graphos/routing/performance/caching/response-caching/customization#configure-private_id) based on subgraph request headers.

**Example Rhai script customizing `private_id`:**

```rhai
fn subgraph_service(service, subgraph) {
    service.map_request(|request| {
        if "private_id" in request.headers {
            request.context["private_id"] = request.headers["private_id"];
        }
    });
}
```

By [@bnjjj](https://github.com/bnjjj) in https://github.com/apollographql/router/pull/8652

### Prevent glibc mismatch in DIY Docker images ([Issue #8450](https://github.com/apollographql/router/issues/8450))

The DIY Dockerfile now pins the Rust builder to the Bookworm variant (for example, `rust:1.91.1-slim-bookworm`) so the builder and runtime share the same Debian base. This prevents the image from failing at startup with `/lib/x86_64-linux-gnu/libc.so.6: version 'GLIBC_2.39' not found`.

This resolves a regression introduced when the `rust:1.90.0` bump used a generic Rust image without specifying a Debian variant. The upstream Rust image default advanced to a newer variant with glibc 2.39, although the DIY runtime remained on Bookworm, creating a version mismatch.

By [@theJC](https://github.com/theJC) in https://github.com/apollographql/router/pull/8629

### Correct response cache fetch error metric ([PR #8711](https://github.com/apollographql/router/pull/8711))

The `apollo.router.operations.response_cache.fetch.error` metric was out of sync with the `apollo.router.cache.redis.errors` metric because errors weren't being returned from the Redis client wrapper. The response caching plugin now increments the error metric as expected.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/8711

### Emit `http.client.request.body.size` metric correctly ([PR #8712](https://github.com/apollographql/router/pull/8712))

The histogram for `http.client.request.body.size` was using the `SubgraphRequestHeader` selector, looking for `Content-Length` before it had been set in `on_request`, so `http.client.request.body.size` wasn't recorded. The router now uses the `on_response` handler and stores the body size in the request context extensions.

By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/8712

### Record `http.server.response.body.size` metric correctly ([PR #8697](https://github.com/apollographql/router/pull/8697))

Previously, the `http.server.response.body.size` metric wasn't recorded because the router attempted to read from the `Content-Length` header before it had been set. The router now uses the `size_hint` of the body if it's exact.

By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/8697

### Treat interface objects as entities in response caching ([PR #8582](https://github.com/apollographql/router/pull/8582))

Interface objects can be entities, but response caching wasn't treating them that way. Interface objects are now respected as entities so they can be used as cache keys.

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/8582

## 🛠 Maintenance

### Warn when Datadog propagator isn't exclusively active ([PR #8677](https://github.com/apollographql/router/pull/8677))

The router now validates propagator configuration and emits a warning log if:
- The Datadog propagator is enabled and any other propagators are enabled (except baggage)
- Datadog tracing is enabled and other propagators are enabled (except baggage)

By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/8677

# [2.9.0] - 2025-11-27

## 🚀 Features

### Add CORS Private Network Access support ([PR #8279](https://github.com/apollographql/router/pull/8279))

CORS configuration now supports [private network access](https://wicg.github.io/private-network-access/) (PNA). Enable PNA for a CORS policy by specifying the `private_network_access` field, which supports two optional subfields: `access_id` and `access_name`.

**Example configuration:**

```yaml
cors:
  policies:
    - origins: ["https://studio.apollographql.com"]
      private_network_access:
        access_id:
    - match_origins: ["^https://(dev|staging|www)?\\.my-app\\.(com|fr|tn)$"]
      private_network_access:
        access_id: "01:23:45:67:89:0A"
        access_name: "mega-corp device"
```

By [@TylerBloom](https://github.com/TylerBloom) in https://github.com/apollographql/router/pull/8279

### Configure maximum HTTP/2 header list size ([PR #8636](https://github.com/apollographql/router/pull/8636))

The router now supports configuring the maximum size for HTTP/2 header lists via the `limits.http2_max_headers_list_bytes` setting. This protects against excessive resource usage from clients sending large sets of HTTP/2 headers.

The default remains 16KiB. When a client sends a request with HTTP/2 headers whose total size exceeds the configured limit, the router rejects the request with a 431 error code.

**Example configuration:**

```yaml
limits:
  http2_max_headers_list_bytes: "48KiB"
```

By [@aaronArinder](https://github.com/aaronArinder) in https://github.com/apollographql/router/pull/8636

### Customize response cache key per subgraph via context ([PR #8543](https://github.com/apollographql/router/pull/8543))

The response cache key can now be customized per subgraph using the `apollo::response_cache::key` context entry. The new `subgraphs` field enables defining separate cache keys for individual subgraphs.

Subgraph-specific data takes precedence over data in the `all` field—the router doesn't merge them. To set common data when providing subgraph-specific data, add it to the subgraph-specific section.

**Example payload:**

```json
{
  "all": 1,
  "subgraph_operation1": "key1",
  "subgraph_operation2": {
    "data": "key2"
  },
  "subgraphs": {
    "my_subgraph": {
      "locale": "be"
    }
  }
}
```

By [@bnjjj](https://github.com/bnjjj) in https://github.com/apollographql/router/pull/8543

### Add telemetry selector for Cache-Control metrics ([PR #8524](https://github.com/apollographql/router/pull/8524))

The new `response_cache_control` selector enables telemetry metrics based on the computed [`Cache-Control` header](https://developer.mozilla.org/en-US/docs/Web/HTTP/Reference/Headers/Cache-Control) from subgraph responses.

**Example configuration:**

```yaml
telemetry:
  exporters:
    metrics:
      common:
        service_name: apollo-router
        views:
          - name: subgraph.response.cache_control.max_age
            aggregation:
              histogram:
                buckets:
                - 10
                - 100
                - 1000
                - 10000
                - 100000
  instrumentation:
    instruments:
      subgraph:
        subgraph.response.cache_control.max_age:
          value:
            response_cache_control: max_age
          type: histogram
          unit: s
          description: A histogram of the computed TTL for a subgraph response
```

By [@bnjjj](https://github.com/bnjjj) in https://github.com/apollographql/router/pull/8524

## 🐛 Fixes

### Remove `_redacted` suffix from event attributes in `apollo.router.state.change.total` metric ([Issue #8464](https://github.com/apollographql/router/issues/8464))

Event names in the `apollo.router.state.change.total` metric no longer include the `_redacted` suffix. The metric now uses the `Display` trait instead of `Debug` for event names, changing values like `updateconfiguration_redacted` to `updateconfiguration` in APM platforms.

The custom behavior for `UpdateLicense` events is retained—the license state name is still appended.

By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/8464

### Preserve Content-Length header for responses with known size ([Issue #7941](https://github.com/apollographql/router/issues/7941))

The router now uses the `Content-Length` header for GraphQL responses with known content lengths instead of `transfer-encoding: chunked`. Previously, the `fleet_detector` plugin destroyed HTTP body size hints when collecting metrics.

This extends the fix from [#6538](https://github.com/apollographql/router/pull/6538), which preserved size hints for `router → subgraph` requests, to also cover `client → router` requests and responses. Size hints now flow correctly through the entire pipeline for optimal HTTP header selection.

By [@morriswchris](https://github.com/morriswchris) in https://github.com/apollographql/router/pull/7977

### Correct `apollo.router.operations.subscriptions.events` metric counting ([PR #8483](https://github.com/apollographql/router/pull/8483))

The `apollo.router.operations.subscriptions.events` metric now increments correctly for each subscription event (excluding ping/pong/close messages). The counter call has been moved into the stream to trigger on each event.

This change also removes custom pong response handling before connection acknowledgment, which previously caused duplicate pongs because the WebSocket implementation already handles pings by default.

By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/8483

### Unify timeout codes in response caching metrics ([PR #8515](https://github.com/apollographql/router/pull/8515))

Tokio- and Redis-based timeouts now use the same `timeout` code in `apollo.router.operations.response_cache.*.error` metrics. Previously, they were inadvertently given different code values.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/8515

## 📃 Configuration

### Remove unused TTL parameter from response cache Redis configuration ([PR #8513](https://github.com/apollographql/router/pull/8513))

The `ttl` parameter under `redis` configuration had no effect and is removed. Configure TTL at the `subgraph` level to control cache entry expiration:

```yaml
preview_response_cache:
  enabled: true
  subgraph:
    all:
      enabled: true
      ttl: 10m  # ✅ Configure TTL here
      redis:
        urls: [ "redis://..." ]
        # ❌ ttl was here previously (unused)
```

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/8513

## 📚 Documentation

### Document active subgraph requests selector ([PR #8530](https://github.com/apollographql/router/pull/8530))

The telemetry selectors documentation now correctly reflects the `active_subgraph_requests` attribute.

By [@faisalwaseem](https://github.com/faisalwaseem) in https://github.com/apollographql/router/pull/8530

### Add Redis cache suggestions to response cache documentation ([PR #8624](https://github.com/apollographql/router/pull/8624))

The FAQ now includes information about supported Redis versions and Redis key eviction setup.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/8624



# [2.8.2] - 2025-11-11

## 🐛 Fixes

### Support arrays in complex `@key` fields for entity caching ([PR #8367](https://github.com/apollographql/router/pull/8367))

Entity caching now supports arrays (including arrays of objects and scalars) in complex `@key` fields when resolving entities by key. This improves entity matching when using complex `@key` fields as primary cache keys.

By [@aaronArinder](https://github.com/aaronArinder), [@bnjjj](https://github.com/bnjjj), and [@duckki](https://github.com/duckki) in https://github.com/apollographql/router/pull/8367

### Parse scientific notation correctly in Rhai scripts ([PR #8528](https://github.com/apollographql/router/pull/8528))

The router now correctly parses scientific notation (like `1.5e10`) in Rhai scripts and JSON operations. Previously, the Rhai scripting engine failed to parse these numeric formats, causing runtime errors when your scripts processed data containing exponential notation.

This fix upgrades Rhai from 1.21.0 to 1.23.6, resolving the parsing issue and ensuring your scripts handle scientific notation seamlessly.

By [@BrynCooke](https://github.com/BrynCooke) in https://github.com/apollographql/router/pull/8528

### Support enum types in `@cacheTag` directive format ([PR #8496](https://github.com/apollographql/router/pull/8496))

Composition validation no longer raises an error when using enum types in the `@cacheTag` directive's `format` argument. Previously, only scalar types were accepted.

Example:

```graphql
type Query {
  testByCountry(id: ID!, country: Country!): Test
    @cacheTag(format: "test-{.id}-{.country}")
}
```

By [@bnjjj](https://github.com/bnjjj) in https://github.com/apollographql/router/pull/8496

### Improve debugging data with caching flag and enhanced warnings ([PR #8459](https://github.com/apollographql/router/pull/8459))

Debugging data now includes a flag that indicates to Apollo Sandbox whether the data should be cached, preventing unnecessary local computation. This update also includes improved warnings.

By [@bnjjj](https://github.com/bnjjj) in https://github.com/apollographql/router/pull/8459

### Display cache tags from subgraph responses in debugger ([PR #8531](https://github.com/apollographql/router/pull/8531))

The debugger now displays cache tags generated from subgraph responses (in `extensions`). For performance reasons, these generated cache tags are only displayed when the data has been cached in debug mode.

By [@bnjjj](https://github.com/bnjjj) in https://github.com/apollographql/router/pull/8531

## 📚 Documentation

### Clarify guidance for OpenTelemetry "Recommended" attributes in telemetry documentation

The router telemetry documentation now clarifies that OpenTelemetry's "Recommended" attributes from their [development-status GraphQL semantic conventions](https://opentelemetry.io/docs/specs/semconv/graphql/graphql-spans/) are experimental and still evolving. Apollo recommends using `required` attributes instead of `recommended` attributes because of high cardinality, security, and performance risks with attributes like `graphql.document`.

Learn more in [Router Telemetry](https://www.apollographql.com/docs/graphos/routing/observability/router-telemetry-otel).

By [@abernix](https://github.com/abernix)

## 🧪 Experimental

### Prevent panic when record/replay plugin encounters non-UTF-8 header values ([PR #8485](https://github.com/apollographql/router/pull/8485))

The record/replay plugin no longer panics when externalizing headers with invalid UTF-8 values. Instead, the plugin writes the header keys and errors to a `header_errors` object for both requests and responses.

By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/8485

# [2.8.1] - 2025-11-04

## 🔒 Security

> [!NOTE]
> For more information on the impact of the fixes in this release and how your deployment might be affected or remediated, see the corresponding GitHub Security Advisory (GHSA) linked on the entries below.  In both listed cases, updating to a patched Router version will resolve any vulnerabilities.

### Fix authorization plugin handling of polymorphic types

Updates the auth plugin to correctly handle access control requirements when processing polymorphic types.

When querying interface types/fields, the auth plugin was verifying only whether all implementations shared the same access control requirements. In cases where interface types/fields did not specify the same access control requirements as the implementations, this could result in unauthorized access to protected data.

The auth plugin was updated to correctly verify that all polymorphic access control requirements are satisfied by the current context.

See [GHSA-x33c-7c2v-mrj9](https://github.com/apollographql/router/security/advisories/GHSA-x33c-7c2v-mrj9) for additional details and the associated CVE number.

By @dariuszkuc

### Fixed authorization plugin handling of directive renames

The router auth plugin did not properly handle access control requirements when subgraphs renamed their access control directives through imports. When such renames occurred, the plugin’s `@link`-processing code ignored the imported directives entirely, causing access control constraints defined by the renamed directives to be ignored.

The plugin code was updated to call the appropriate functionality in the `apollo-federation` crate, which correctly handles both because spec and imports directive renames.

See [GHSA-g8jh-vg5j-4h3f](https://github.com/apollographql/router/security/advisories/GHSA-g8jh-vg5j-4h3f) for additional details and the associated CVE number.

By @sachindshinde

# [2.8.0] - 2025-10-27

## 🚀 Features

### Response caching

**Available on [all GraphOS plans](https://www.apollographql.com/pricing) including Free, Developer, Standard and Enterprise.**

Response caching enables the router to cache GraphQL subgraph origin responses using Redis, delivering performance improvements by reducing subgraph load and query latency. Unlike traditional HTTP caching or client-side caching, response caching works at the GraphQL entity level—caching reusable portions of query responses that can be shared across different operations and users.

Response caching caches two types of data:

- **Root query fields**: Responses for root field fetches
- **Entity representations**: Individual entities, offering reuse across queries

Benefits include:

- **Active cache invalidation**: Target specific cached data for immediate removal using cache tags
- **Cache debugger**: Debugging in Apollo Sandbox shows cache status, TTLs, and cache tags during development
- **GraphQL-aware**: Understands GraphQL operations to improve partial cache hit rates while respecting data visibility and authorization
- **Entity-level granularity**: Caches at the entity level rather than entire responses
- **Flexible TTL control**: Data cached using HTTP `Cache-Control` headers from subgraph origins

Response caching solves traditional GraphQL caching challenges including mixed TTL requirements across a single response, personalized versus public data mixing, and high data duplication.

Configure response caching using the `preview_response_cache` configuration option with Redis as the cache backend.  For complete setup instructions and advanced configuration, see the [Response Caching documentation](https://www.apollographql.com/docs/graphos/routing/performance/caching/response-caching/overview).

**Migration from entity caching**: For existing entity caching users, migration is as simple as renaming configuration options. For migration details see the [Response Caching FAQ](https://www.apollographql.com/docs/graphos/routing/performance/caching/response-caching/faq).

### Support per-stage coprocessor URLs ([PR #8384](https://github.com/apollographql/router/pull/8384))

You can now configure different coprocessor URLs for each stage of request/response processing (router, supergraph, execution, subgraph). Each stage can specify its own `url` field that overrides the global default URL.

Changes:
- Add optional `url` field to all stage configuration structs
- Update all stage `as_service` methods to accept and resolve URLs
- Add tests for URL validation and per-stage configuration

This change maintains full backward compatibility—existing configurations with a single global URL continue to work unchanged.

By [@cgati](https://github.com/cgati) in https://github.com/apollographql/router/pull/8384

### Add automatic unit conversion for duration instruments with non-second units

The router now automatically converts duration measurements to match the configured unit for telemetry instruments.
Previously, duration instruments always recorded values in seconds regardless of the configured `unit` field.
When you specify units like `"ms"` (milliseconds), `"us"` (microseconds), or `"ns"` (nanoseconds),
the router automatically converts the measured duration to the appropriate scale.

**Supported units:**
- `"s"` - seconds (default)
- `"ms"` - milliseconds
- `"us"` - microseconds
- `"ns"` - nanoseconds

> [!NOTE]
> Use this feature only when you need to integrate with an observability platform that doesn't properly translate from source time units to target time units (for example, seconds to milliseconds). In all other cases, follow the OTLP convention that you "SHOULD" use seconds as the unit.

**Example:**
```yaml title="router.yaml"
telemetry:
  instrumentation:
    instruments:
      subgraph:
        acme.request.duration:
          value: duration
          type: histogram
          unit: ms # Values are now automatically converted to milliseconds
          description: "Metric to get the request duration in milliseconds"
```

By [Jon Christiansen](https://github.com/theJC) in https://github.com/apollographql/router/pull/8415

### Add response reformatting and result coercion errors ([PR #8441](https://github.com/apollographql/router/pull/8441))

All subgraph responses are checked and corrected to ensure alignment with the schema and query. When a misaligned value is returned, it's nullified. When enabled, errors for this nullification are now included in the errors array in the response.

Enable this feature in your router configuration:

```yaml title="router.yaml"
supergraph:
  enable_result_coercion_errors: true
```

When enabled, the router generates validation errors with the code `RESPONSE_VALIDATION_FAILED` for any values that don't match the expected GraphQL type. These errors include the specific path and reason for the validation failure, helping you identify data inconsistencies between your subgraphs and schema.

While this feature improves GraphQL correctness, clients may encounter errors in responses where they previously did not, which may require consideration based on your specific usage patterns.

By [@TylerBloom](https://github.com/TylerBloom) in https://github.com/apollographql/router/pull/8441

### Add router overhead metric ([PR #8455](https://github.com/apollographql/router/pull/8455))

The `apollo.router.overhead` histogram provides a direct measurement of router processing overhead. This metric tracks the time the router spends on tasks other than waiting for downstream HTTP requests—including GraphQL parsing, validation, query planning, response composition, and plugin execution.

The overhead calculation excludes time spent waiting for downstream HTTP services (subgraphs and connectors), giving you visibility into the router's actual processing time versus downstream latency. This metric helps identify when the router itself is a bottleneck versus when delays are caused by downstream services.

**Note:** Coprocessor request time is currently included in the overhead calculation. In a future release, coprocessor time may be excluded similar to subgraphs and connectors.

```yaml title="router.yaml"
telemetry:
  instrumentation:
    instruments:
      router:
        apollo.router.overhead: true
```
> [!NOTE]
> Note that the use of this metric is nuanced, and there is risk of misinterpretation. See [the full docs](https://www.apollographql.com/docs/graphos/routing/observability/router-telemetry-otel/enabling-telemetry/selectors#router-overhead-selectors) for this metric to help understand how it can be used.

By [@BrynCooke](https://github.com/BrynCooke) in https://github.com/apollographql/router/pull/8455

### Include invalid Trace ID values in error logs ([PR #8149](https://github.com/apollographql/router/pull/8149))

Error messages for malformed Trace IDs now include the invalid value to help with debugging. Previously, when the router received an unparseable Trace ID in incoming requests, error logs only indicated that the Trace ID was invalid without showing the actual value.

Trace IDs can be unparseable due to invalid hexadecimal characters, incorrect length, or non-standard formats. Including the invalid value in error logs makes it easier to diagnose and resolve tracing configuration issues.

By [@juancarlosjr97](https://github.com/juancarlosjr97) in https://github.com/apollographql/router/pull/8149

### Add ability to rename metrics ([PR #8424](https://github.com/apollographql/router/pull/8424))

The router can now rename instruments via OpenTelemetry views. Details on how to use this feature can be found in [the docs](https://www.apollographql.com/docs/graphos/routing/observability/router-telemetry-otel/telemetry-pipelines/metrics-exporters/overview#renaming-metrics).

Benefits:
- **Cost optimization**: Some observability platforms only allow tag indexing controls on a per-metric name basis. Using OTLP semantic naming conventions and having the same metric name emitted by different services can prevent effective use of these controls.
- **Convention alignment**: Many customers have specific metric naming conventions across their organization—this feature allows them to align with those conventions. 

By [@theJC](https://github.com/theJC) in https://github.com/apollographql/router/pull/8412

## 🐛 Fixes

### Reload telemetry only when configuration changes ([PR #8328](https://github.com/apollographql/router/pull/8328))

Previously, schema or config reloads would always reload telemetry, dropping existing exporters and creating new ones.

Telemetry exporters are now only recreated when relevant configuration has changed.

By [@BrynCooke](https://github.com/BrynCooke) in https://github.com/apollographql/router/pull/8328

### Replace Redis connections metric with clients metric ([PR #8161](https://github.com/apollographql/router/pull/8161))

**The `apollo.router.cache.redis.connections` metric has been removed and replaced with the `apollo.router.cache.redis.clients` metric.**

The `connections` metric was implemented with an up-down counter that would sometimes not be collected properly (it could go negative). The name `connections` was also inaccurate since Redis clients each make multiple connections, one to each node in the Redis pool (if in clustered mode).

The new `clients` metric counts the number of clients across the router via an `AtomicU64` and surfaces that value in a gauge.

> [!NOTE]
> The old metric included a `kind` attribute to reflect the number of clients in each pool (for example, entity caching, query planning). The new metric doesn't include this attribute; the purpose of the metric is to ensure the number of clients isn't growing unbounded ([#7319](https://github.com/apollographql/router/pull/7319)).

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/8161

### Prevent entity caching of expired data based on Age header ([PR #8456](https://github.com/apollographql/router/pull/8456))

When the `Age` header is higher than the `max-age` directive in `Cache-Control`, the router no longer caches the data because it's already expired.

For example, with these headers:
```
Cache-Control: max-age=5
Age: 90
```
The data won't be cached since `Age` (90) exceeds `max-age` (5).

By [@bnjjj](https://github.com/bnjjj) in https://github.com/apollographql/router/pull/8456

### Reduce config and schema reload log noise ([PR #8336](https://github.com/apollographql/router/pull/8336))

File watch events during an existing hot reload no longer spam the logs. Hot reload continues as usual after the existing reload finishes.

By [@goto-bus-stop](https://github.com/goto-bus-stop) in https://github.com/apollographql/router/pull/8336

### Prevent query planning errors for `@shareable` mutation fields ([PR #8352](https://github.com/apollographql/router/pull/8352))

Query planning a mutation operation that executes a `@shareable` mutation field at the top level may unexpectedly error when attempting to generate a plan where that mutation field is called more than once across multiple subgraphs. Query planning now avoids generating such plans.

By [@sachindshinde](https://github.com/sachindshinde) in https://github.com/apollographql/router/pull/8352

### Prevent UpDownCounter drift using RAII guards ([PR #8379](https://github.com/apollographql/router/pull/8379))

UpDownCounters now use RAII guards instead of manual incrementing and decrementing, ensuring they're always decremented when dropped.

This fix resolves drift in `apollo.router.opened.subscriptions` that occurred due to manual incrementing and decrementing.

By [@BrynCooke](https://github.com/BrynCooke) in https://github.com/apollographql/router/pull/8379

### Reduce Rhai short circuit response log noise ([PR #8364](https://github.com/apollographql/router/pull/8364))

Rhai scripts that short-circuit the pipeline by throwing now only log an error if a response body isn't present. 

For example the following will NOT log:
```
    throw #{
        status: 403,
        body: #{
            errors: [#{
                message: "Custom error with body",
                extensions: #{
                    code: "FORBIDDEN"
                }
            }]
        }
    };
```

For example the following WILL log:
```
throw "An error occurred without a body";
```
By [@BrynCooke](https://github.com/BrynCooke) in https://github.com/apollographql/router/pull/8364

### Prevent query planning error where `@requires` subgraph jump fetches `@key` from wrong subgraph ([PR #8016](https://github.com/apollographql/router/pull/8016))

During query planning, a subgraph jump added due to a `@requires` field may sometimes try to collect the necessary `@key` fields from an upstream subgraph fetch as an optimization, but it wasn't properly checking whether that subgraph had those fields. This is now fixed and resolves query planning errors with messages like "Cannot add selection of field `T.id` to selection set of parent type `T`".

By [@sachindshinde](https://github.com/sachindshinde) in https://github.com/apollographql/router/pull/8016

### Reduce log level for interrupted WebSocket streams ([PR #8344](https://github.com/apollographql/router/pull/8344))

The router now logs interrupted WebSocket streams at `trace` level instead of `error` level.

Previously, WebSocket stream interruptions logged at `error` level, creating excessive noise in logs when clients disconnected normally or networks experienced transient issues. Client disconnections and network interruptions are expected operational events that don't require immediate attention.

Your logs will now be cleaner and more actionable, making genuine errors easier to spot. You can enable `trace` level logging when debugging WebSocket connection issues.

By [@bnjjj](https://github.com/bnjjj) in https://github.com/apollographql/router/pull/8344

### Respect Redis cluster slots when inserting multiple items ([PR #8185](https://github.com/apollographql/router/pull/8185))

The existing `insert` code would silently fail when trying to insert multiple values that correspond to different [Redis cluster hash slots](https://redis.io/docs/latest/operate/oss_and_stack/reference/cluster-spec/#key-distribution-model). This change corrects that behavior, raises errors when inserts fail, and adds new metrics to track Redis client health.

New metrics:
* `apollo.router.cache.redis.unresponsive`: counter for 'unresponsive' events raised by the Redis library
  * `kind`: Redis cache purpose (`APQ`, `query planner`, `entity`)
  * `server`: Redis server that became unresponsive
* `apollo.router.cache.redis.reconnection`: counter for 'reconnect' events raised by the Redis library
  * `kind`: Redis cache purpose (`APQ`, `query planner`, `entity`)
  * `server`: Redis server that required client reconnection

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/8185

### Prevent unnecessary precomputation during query planner construction ([PR #8373](https://github.com/apollographql/router/pull/8373))

A regression introduced in v2.5.0 caused query planner construction to unnecessarily precompute metadata, leading to increased CPU and memory utilization during supergraph loading. Query planner construction now correctly avoids this unnecessary precomputation.

By [@sachindshinde](https://github.com/sachindshinde) in https://github.com/apollographql/router/pull/8373

### Update cache key version for entity caching ([PR #8458](https://github.com/apollographql/router/pull/8458))

> [!IMPORTANT]
> If you have enabled Entity caching, this release contains changes that necessarily alter the hashing algorithm used for the cache keys. You should anticipate additional cache regeneration cost when updating between these versions while the new hashing algorithm comes into service.

The entity cache key version has been bumped to avoid keeping invalid cached data for too long (fixed in #8456).

By [@bnjjj](https://github.com/bnjjj) in https://github.com/apollographql/router/pull/8458

## 📃 Configuration

### Add telemetry instrumentation config for `http_client` headers ([PR #8349](https://github.com/apollographql/router/pull/8349))

A new telemetry instrumentation configuration for `http_client` spans allows request headers added by Rhai scripts to be attached to the `http_client` span. The `some_rhai_response_header` value remains available on the subgraph span as before.

```yaml
telemetry:
  instrumentation:
    spans:
      mode: spec_compliant
      subgraph:
        attributes:
          http.response.header.some_rhai_response_header:
            subgraph_response_header: "some_rhai_response_header"
      http_client:
        attributes:
          http.request.header.some_rhai_request_header:
            request_header: "some_rhai_request_header"
```

By [@bonnici](https://github.com/bonnici) in https://github.com/apollographql/router/pull/8349

### Promote Subgraph Insights metrics flag to general availability ([PR #8392](https://github.com/apollographql/router/pull/8392))

The `subgraph_metrics` config flag that powers the Studio Subgraph Insights feature is now promoted from `preview` to [general availability](https://www.apollographql.com/docs/graphos/resources/feature-launch-stages#general-availability).
The flag name has been updated from `preview_subgraph_metrics` to 
```yaml
telemetry:
  apollo:
    subgraph_metrics: true
```

By [@david_castaneda](https://github.com/david_castaneda) in https://github.com/apollographql/router/pull/8392

## 🛠 Maintenance

### Add export destination details to trace and metrics error messages ([PR #8363](https://github.com/apollographql/router/pull/8363))

Error messages raised during tracing and metric exports now indicate whether the error occurred when exporting to Apollo Studio or to your configured OTLP or Zipkin endpoint. For example, errors that occur when exporting Apollo Studio traces look like:
`OpenTelemetry trace error occurred: [apollo traces] <etc>`
while errors that occur when exporting traces to your configured OTLP endpoint look like:
`OpenTelemetry trace error occurred: [otlp traces] <etc>`

By [@bonnici](https://github.com/bonnici) in https://github.com/apollographql/router/pull/8363

## 📚 Documentation

### Change MCP default port from 5000 to 8000 ([PR #8375](https://github.com/apollographql/router/pull/8375))

MCP's default port has changed from 5000 to 8000.

### Add Render and Railway deployment guides ([PR #8242](https://github.com/apollographql/router/pull/8242))

Two new deployment guides are now available for popular hosting platforms: [Render](https://render.com) and [Railway](https://railway.app).

By [@the-gigi-apollo](https://github.com/the-gigi-apollo) in https://github.com/apollographql/router/pull/8242

### Add comprehensive context key reference ([PR #8420](https://github.com/apollographql/router/pull/8420))

The documentation now includes a comprehensive reference for all context keys the router supports.

By [@faisalwaseem](https://github.com/faisalwaseem) in https://github.com/apollographql/router/pull/8420

### Reorganize observability documentation structure ([PR #8183](https://github.com/apollographql/router/pull/8183))

Restructured the router observability and telemetry documentation to improve content discoverability and user experience. GraphOS insights documentation and router OpenTelemetry telemetry documentation are now in separate sections, with APM-specific documentation organized in dedicated folders for each APM provider (Datadog, Dynatrace, Jaeger, Prometheus, New Relic, Zipkin). This reorganization makes it easier for users to find relevant monitoring and observability configuration for their specific APM tools.

By [@Robert113289](https://github.com/robert113289) in https://github.com/apollographql/router/pull/8183

### Add comprehensive Datadog integration documentation ([PR #8319](https://github.com/apollographql/router/pull/8319))

The Datadog APM guide has been expanded to include the OpenTelemetry Collector, recommended router telemetry configuration, and out-of-the-box dashboard templates:

- **New pages**: Connection methods overview, OpenTelemetry Collector setup, router instrumentation, and dashboard template
- **Structure**: Complete configurations upfront, followed by detailed explanations and best practices

By [@Robert113289](https://github.com/robert113289) in https://github.com/apollographql/router/pull/8319

### Clarify timeout hierarchy for traffic shaping ([PR #8203](https://github.com/apollographql/router/pull/8203))

The documentation reflects more clearly that subgraph timeouts should not be higher than the router timeout or the router timeout will initiate prior to the subgraph.

By [@abernix](https://github.com/abernix) in https://github.com/apollographql/router/pull/8203



# [2.7.0] - 2025-09-22

## 🚀 Features

### Add `ResponseErrors` selector to router response ([PR #7882](https://github.com/apollographql/router/pull/7882))

The `ResponseErrors` selector in telemetry configurations captures router response errors, enabling you to log errors encountered at the router service layer. This selector enhances logging by allowing you to log only router errors instead of the entire router response body, reducing noise in your telemetry data.

```yaml
telemetry:
  instrumentation:
    events:
      router:
        router.error:
          attributes:
            "my_attribute":
              response_errors: "$.[0]"
              # Examples: "$.[0].message", "$.[0].locations", "$.[0].extensions", etc.
```

By [@Aguilarjaf](https://github.com/Aguilarjaf) in https://github.com/apollographql/router/pull/7882

## 🐛 Fixes

### `_entities` Apollo error metrics missing service attribute ([PR #8153](https://github.com/apollographql/router/pull/8153))

The error counting feature introduced in v2.5.0 caused `_entities` errors from subgraph fetches to no longer report a service (subgraph or connector) attribute. This incorrectly categorized these errors as originating from the router instead of their actual service in Apollo Studio.

The service attribute is now correctly included for `_entities` errors.

By [@rregitsky](https://github.com/rregitsky) in https://github.com/apollographql/router/pull/8153

### WebSocket connection cleanup for subscriptions ([PR #8104](https://github.com/apollographql/router/pull/8104))

A regression introduced in v2.5.0 caused WebSocket connections to subgraphs to remain open after all client subscriptions ended. This led to unnecessary resource usage and connections not being cleaned up until a new event was received.

The router now correctly closes WebSocket connections to subgraphs when clients disconnect from subscription streams.

By [@bnjjj](https://github.com/bnjjj) in https://github.com/apollographql/router/pull/8104

### OTLP metrics Up/Down counter drift ([PR #8174](https://github.com/apollographql/router/pull/8174))

When using OTLP metrics export with delta temporality configured, UpDown counters could exhibit drift issues where counter values became inaccurate over time. This occurred because UpDown counters were incorrectly exported as deltas instead of cumulative values.

UpDown counters now export as aggregate values according to the OpenTelemetry specification.

By [@BrynCooke](https://github.com/BrynCooke) in https://github.com/apollographql/router/pull/8174

### WebSocket subscription `connection_error` message handling ([Issue #6138](https://github.com/apollographql/router/issues/6138))

The router now correctly processes `connection_error` messages from subgraphs that don't include an `id` field. Previously, these messages were ignored because the router incorrectly required an `id` field. According to the `graphql-transport-ws` specification, `connection_error` messages only require a `payload` field.

The `id` field is now optional for `connection_error` messages, allowing underlying error messages to propagate to clients when connection failures occur.

By [@jeffutter](https://github.com/jeffutter) in https://github.com/apollographql/router/pull/8189

### Add Helm chart support for deployment annotations ([PR #8164](https://github.com/apollographql/router/pull/8164))

The Helm chart now supports customizing annotations on the deployment itself using the `deploymentAnnotations` value. Previously, you could only customize pod annotations with `podAnnotations`.

By [@glasser](https://github.com/glasser) in https://github.com/apollographql/router/pull/8164

### Uncommon query planning error with interface object types ([PR #8109](https://github.com/apollographql/router/pull/8109))

An uncommon query planning error has been resolved: "Cannot add selection of field `X` to selection set of parent type `Y` that is potentially an interface object type at runtime". The router now handles `__typename` selections from interface object types correctly, as these selections are benign even when unnecessary.

By [@duckki](https://github.com/duckki) in https://github.com/apollographql/router/pull/8109

### Connection shutdown race condition during hot reload ([PR #8169](https://github.com/apollographql/router/pull/8169))

A race condition during hot reload that occasionally left connections in an active state instead of terminating has been fixed. This issue could cause out-of-memory errors over time as multiple pipelines remained active.

Connections that are opening during shutdown now immediately terminate.

By [@BrynCooke](https://github.com/BrynCooke) in https://github.com/apollographql/router/pull/8169

### Persisted Query usage reporting for safelisted operation body requests ([PR #8168](https://github.com/apollographql/router/pull/8168))

Persisted Query metrics now include operations requested by safelisted operation **body**. Previously, the router only recorded metrics for operations requested by **ID**.

By [@bonnici](https://github.com/bonnici) in https://github.com/apollographql/router/pull/8168

## 📃 Configuration

### Separate Apollo telemetry batch processor configurations ([PR #8258](https://github.com/apollographql/router/pull/8258))

Apollo telemetry configuration now allows separate fine-tuning for metrics and traces batch processors. The configuration has changed from:

```yaml
telemetry:
  apollo:
    batch_processor:
      scheduled_delay: 5s
      max_export_timeout: 30s
      max_export_batch_size: 512
      max_concurrent_exports: 1
      max_queue_size: 2048
```

To:

```yaml
telemetry:
  apollo:
    tracing:
      # Config for Apollo OTLP and  Apollo usage report traces
      batch_processor:
        max_export_timeout: 130s
        scheduled_delay: 5s
        max_export_batch_size: 512
        max_concurrent_exports: 1
        max_queue_size: 2048
        
    metrics:
      # Config for Apollo OTLP metrics. 
      otlp:
        batch_processor:
          scheduled_delay: 13s # This does not apply config gauge metrics, which have a non-configurable scheduled_delay.
          max_export_timeout: 30s
      # Config for Apollo usage report metrics.
      usage_reports:
        batch_processor:
          max_export_timeout: 30s
          scheduled_delay: 5s
          max_queue_size: 2048
```

The old `telemetry.apollo.batch_processor` configuration will be used if you don't specify these new values. The router displays the configuration being used in an info-level log message at startup.

By [@bonnici](https://github.com/bonnici) in https://github.com/apollographql/router/pull/8258

### Promote Subgraph Insights metrics flag to preview ([PR #8200](https://github.com/apollographql/router/pull/8200))

The `subgraph_metrics` configuration flag that powers Apollo Studio's Subgraph Insights feature has been promoted from `experimental` to `preview`. The flag name has been updated from `experimental_subgraph_metrics` to `preview_subgraph_metrics`: 
```yaml
telemetry:
  apollo:
    preview_subgraph_metrics: true
```

By [@rregitsky](https://github.com/rregitsky) in https://github.com/apollographql/router/pull/8200



# [2.6.2] - 2025-09-08

## 🐛 Fixes

### Connection shutdown sometimes fails during hot-reload ([PR #8169](https://github.com/apollographql/router/pull/8169))

A race condition in connection shutdown during a hot reload event occasionally left some connections in an active state instead of entering terminating state. This could cause out-of-memory errors over time as multiple pipelines remained active.

Connections that open during shutdown now immediately terminate.

By [@BrynCooke](https://github.com/BrynCooke) in https://github.com/apollographql/router/pull/8169

# [2.6.1] - 2025-09-08

## 🐛 Fixes

### `_entities` Apollo Error Metrics Missing Service Attribute ([PR #8153](https://github.com/apollographql/router/pull/8153))

The error counting feature introduced in v2.5.0 ([PR #7712](https://github.com/apollographql/router/pull/7712)) caused a bug where `_entities` errors from subgraph fetches no longer included a service (subgraph or connector) attribute. This incorrectly categorized these errors as originating from the router instead of their actual service in the Apollo Studio UI.

This fix restores the missing service attribute.

By [@rregitsky](https://github.com/rregitsky) in https://github.com/apollographql/router/pull/8153

### Deduplication and WebSocket stream termination ([PR #8104](https://github.com/apollographql/router/pull/8104))

Fixed a regression introduced in v2.5.0, where WebSocket connections to subgraphs would remain open after all client subscriptions were closed. This could lead to unnecessary resource usage and connections not being properly cleaned up until a new event was received.

Previously, when clients disconnected from subscription streams, the router would correctly close client connections but would leave the underlying WebSocket connection to the subgraph open indefinitely in some cases.

By [@bnjjj](https://github.com/bnjjj) in https://github.com/apollographql/router/pull/8104

### Make the `id` field optional for WebSocket subscription `connection_error` messages ([Issue #6138](https://github.com/apollographql/router/issues/6138))

Fixed a Subscriptions over WebSocket issue where `connection_error` messages from subgraphs would be swallowed by the router because they incorrectly required an `id` field. According to the `graphql-transport-ws` specification (one of two transport specifications we provide support for), `connection_error` messages only require a `payload` field, **not** an `id` field. The `id` field in is now optional which will allow the underlying error message to propagate to clients when underlying connection failures occur.

By [@jeffutter](https://github.com/jeffutter) in https://github.com/apollographql/router/pull/8189

### Enable annotations on deployments via Helm Chart ([PR #8164](https://github.com/apollographql/router/pull/8164))

The Helm chart previously did not allow customization of annotations on the deployment itself (as opposed to the pods within it, which is done with `podAnnotations`); this can now be done with the `deploymentAnnotations` value.

By [@glasser](https://github.com/glasser) in https://github.com/apollographql/router/pull/8164



# [2.6.0] - 2025-08-25

## 🚀 Features

### [Subgraph Insights] Experimental Apollo Subgraph Fetch Histogram ([PR #8013](https://github.com/apollographql/router/pull/8013), [PR #8045](https://github.com/apollographql/router/pull/8045))

This change adds a new, experimental histogram to capture subgraph fetch duration for GraphOS. This will
eventually be used to power subgraph-level insights in Apollo Studio.

This can be toggled on using a new boolean config flag:

```yaml
telemetry:
  apollo:
    experimental_subgraph_metrics: true
```

The new instrument is only sent to GraphOS and is not available in 3rd-party OTel export targets. It is not currently 
customizable. Users requiring a customizable alternative can use the existing `http.client.request.duration` 
instrument, which measures the same value.

By [@rregitsky](https://github.com/rregitsky) in https://github.com/apollographql/router/pull/8013 and https://github.com/apollographql/router/pull/8045

### Redis cache metrics ([PR #7920](https://github.com/apollographql/router/pull/7920))

The router now provides Redis cache monitoring with new metrics that help track performance, errors, and resource usage.

Connection and performance metrics:
  - `apollo.router.cache.redis.connections`: Number of active Redis connections
  - `apollo.router.cache.redis.command_queue_length`: Commands waiting to be sent to Redis, indicates if Redis is keeping up with demand
  - `apollo.router.cache.redis.commands_executed`: Total number of Redis commands executed
  - `apollo.router.cache.redis.redelivery_count`: Commands retried due to connection issues
  - `apollo.router.cache.redis.errors`: Redis errors by type, to help diagnose authentication, network, and configuration problems

**Experimental** performance metrics:
  - `experimental.apollo.router.cache.redis.network_latency_avg`: Average network latency to Redis
  - `experimental.apollo.router.cache.redis.latency_avg`: Average Redis command execution time  
  - `experimental.apollo.router.cache.redis.request_size_avg`: Average request payload size
  - `experimental.apollo.router.cache.redis.response_size_avg`: Average response payload size

> [!NOTE]
> The experimental metrics may change in future versions as we improve the underlying Redis client integration.

You can configure how often metrics are collected using the `metrics_interval` setting:

```yaml
supergraph:
  query_planning:
    cache:
      redis:
        urls: ["redis://localhost:6379"]
        ttl: "60s"
        metrics_interval: "1s"  # Collect metrics every second (default: 1s)
```

By [@BrynCooke](https://github.com/BrynCooke) in https://github.com/apollographql/router/pull/7920

### Granular license enforcement ([PR #7917](https://github.com/apollographql/router/pull/7917))

The router license functionality now allows granular specification of features enabled to support current and future pricing plans.

By [@DMallare](https://github.com/DMallare) in https://github.com/apollographql/router/pull/7917

### Additional Connector Custom Instrument Selectors ([PR #8045](https://github.com/apollographql/router/pull/8045))

This adds new [custom instrument selectors](https://www.apollographql.com/docs/graphos/routing/observability/telemetry/instrumentation/selectors#connector) for Connectors and enhances some existing selectors. The new selectors are:
 - `supergraph_operation_name`
   - The supergraph's operation name
 - `supergraph_operation_kind`
   - The supergraph's operation type (e.g. `query`, `mutation`, `subscription`)
 - `request_context`
   - Takes the value of the given key on the request context
 - `connector_on_response_error`
   - Returns true when the response does not meet the `is_successful` condition. Or, if that condition is not set,
     returns true when the response has a non-200 status code

These selectors were modified to add additional functionality:
 - `connector_request_mapping_problems`
   - Adds a new `boolean` variant that will return `true` when a mapping problem exists on the request
 - `connector_response_mapping_problems`
   - Adds a new `boolean` variant that will return `true` when a mapping problem exists on the response

By [@rregitsky](https://github.com/rregitsky) in https://github.com/apollographql/router/pull/8045

### Enable jemalloc on MacOS ([PR #8046](https://github.com/apollographql/router/pull/8046))

This PR enables the jemalloc allocator on MacOS by default, making it easier to do memory profiling. Previously, this was only done for Linux.

By [@Velfi](https://github.com/Velfi) in https://github.com/apollographql/router/pull/8046

## 🐛 Fixes

### Entity caching: fix inconsistency in cache-control header handling ([PR #7987](https://github.com/apollographql/router/pull/7987))

When the [Subgraph Entity Caching] feature is in use, it determines the `Cache-Control` HTTP response header sent to supergraph clients based on those received from subgraph servers.
In this process, Apollo Router only emits the `max-age` [directive] and not `s-maxage`.
This PR fixes a bug where, for a query that involved a single subgraph fetch that was not already cached, the subgraph response’s `Cache-Control` header would be forwarded as-is.
Instead, it now goes through the same algorithm as other cases.

[Subgraph Entity Caching]: https://www.apollographql.com/docs/graphos/routing/performance/caching/entity
[directive]: https://developer.mozilla.org/en-US/docs/Web/HTTP/Reference/Headers/Cache-Control#response_directives

By [@SimonSapin](https://github.com/SimonSapin) in https://github.com/apollographql/router/pull/7987

### Query planning errors with progressive override on interface implementations ([PR #7929](https://github.com/apollographql/router/pull/7929))

The router now correctly generates query plans when using [progressive override](https://www.apollographql.com/docs/graphos/schema-design/federated-schemas/entities/migrate-fields#incremental-migration-with-progressive-override) (`@override` with labels) on types that implement interfaces within the same subgraph. Previously, the Rust query planner would fail to generate plans for these scenarios with the error `"Was not able to find any options for {}: This shouldn't have happened."`, while the JavaScript planner handled them correctly.

This fix resolves planning failures when your schema uses:
- Interface implementations local to a subgraph
- Progressive override directives on both the implementing type and its fields
- Queries that traverse through the overridden interface implementations

The router will now successfully plan and execute queries that previously resulted in query planning errors.

By [@TylerBloom](https://github.com/TylerBloom) in https://github.com/apollographql/router/pull/7929

### Reliably distinguish GraphQL errors and transport errors in subscriptions ([PR #7901](https://github.com/apollographql/router/pull/7901))

The [Multipart HTTP protocol for GraphQL Subscriptions](https://www.apollographql.com/docs/graphos/routing/operations/subscriptions/multipart-protocol) distinguishes between GraphQL-level errors and fatal transport-level errors. The router previously used a heuristic to determine if a given error was fatal or not, which could sometimes cause errors to be wrongly classified. For example, if a subgraph returned a GraphQL-level error for a subscription and then immediately ended the subscription, the router might propagate this as a fatal transport-level error.

This is now fixed. Fatal transport-level errors are tagged as such when they are constructed, so the router can reliably know how to serialize errors when sending them to the client.

By [@goto-bus-stop](https://github.com/goto-bus-stop) in https://github.com/apollographql/router/pull/7901

## 📚 Documentation

### Update Documentation To Add DockerHub References

Now that we have a DockerHub account we have published the Runtime Container to that account.
This fix simply adds a reference to that to the documentation

By [@jonathanrainer](https://github.com/jonathanrainer) in https://github.com/apollographql/router/pull/8054



# [2.5.0] - 2025-07-28

## 🚀 Features

### Introduce per-origin CORS policies ([PR #7853](https://github.com/apollographql/router/pull/7853))

Configuration can now specify different Cross-Origin Resource Sharing (CORS) rules for different origins using the `cors.policies` key. See the [CORS documentation](https://www.apollographql.com/docs/graphos/routing/security/cors) for details.

```yaml
cors:
  policies:
    # The default CORS options work for Studio.
    - origins: ["https://studio.apollographql.com"]
    # Specific config for trusted origins
    - match_origins: ["^https://(dev|staging|www)?\\.my-app\\.(com|fr|tn)$"]
      allow_credentials: true
      allow_headers: ["content-type", "authorization", "x-web-version"]
    # Catch-all for untrusted origins
    - origins: ["*"]
      allow_credentials: false
      allow_headers: ["content-type"]
```

By [@Velfi](https://github.com/Velfi) in https://github.com/apollographql/router/pull/7853

### jemalloc metrics ([PR #7735](https://github.com/apollographql/router/pull/7735))

This PR adds the following new metrics when running the router on Linux with its default `global-allocator` feature:

- [apollo_router_jemalloc_active](https://jemalloc.net/jemalloc.3.html#stats.active): Total number of bytes in active pages allocated by the application.
- [apollo_router_jemalloc_allocated](https://jemalloc.net/jemalloc.3.html#stats.allocated): Total number of bytes allocated by the application.
- [apollo_router_jemalloc_mapped](https://jemalloc.net/jemalloc.3.html#stats.mapped): Total number of bytes in active extents mapped by the allocator.
- [apollo_router_jemalloc_metadata](https://jemalloc.net/jemalloc.3.html#stats.metadata): Total number of bytes dedicated to metadata, which comprise base allocations used for bootstrap-sensitive allocator metadata structures and internal allocations.
- [apollo_router_jemalloc_resident](https://jemalloc.net/jemalloc.3.html#stats.resident): Maximum number of bytes in physically resident data pages mapped by the allocator, comprising all pages dedicated to allocator metadata, pages backing active allocations, and unused dirty pages.
- [apollo_router_jemalloc_retained](https://jemalloc.net/jemalloc.3.html#stats.retained): Total number of bytes in virtual memory mappings that were retained rather than being returned to the operating system via e.g. `munmap(2)` or similar.

By [@Velfi](https://github.com/Velfi) in https://github.com/apollographql/router/pull/7735

## 🐛 Fixes

### Coprocessor: improve handling of invalid GraphQL responses with conditional validation ([PR #7731](https://github.com/apollographql/router/pull/7731))

The router was creating invalid GraphQL responses internally, especially when subscriptions terminate. When a coprocessor is configured, it validates all responses for correctness, causing errors to be logged when the router generates invalid internal responses. This affects the reliability of subscription workflows with coprocessors.

Fix handling of invalid GraphQL responses returned from coprocessors, particularly when used with subscriptions. Added conditional response validation and improved testing to ensure correctness. Added the `response_validation` configuration option at the coprocessor level to enable the response validation (by default it's enabled).

By [@BrynCooke](https://github.com/BrynCooke) in https://github.com/apollographql/router/pull/7731

### Fix deduplicated subscriptions hanging when one subscription closes ([PR #7879](https://github.com/apollographql/router/pull/7879))

Fixes a regression introduced in v1.50.0. When multiple client subscriptions are deduped onto a single subgraph subscription in WebSocket passthrough mode, and the first client subscription closes, the Router would close the subgraph subscription. The other deduplicated subscriptions would then silently stop receiving events.

Now outgoing subscriptions to subgraphs are kept open as long as _any_ client subscription uses them.

By [@bnjjj](https://github.com/bnjjj) in https://github.com/apollographql/router/pull/7879

### Fix several hot reload issues with subscriptions ([PR #7746](https://github.com/apollographql/router/pull/7777))

When a hot reload is triggered by a configuration change, the router attempted to apply updated configuration to open subscriptions. This could cause excessive logging.

When a hot reload was triggered by a schema change, the router closed subscriptions with a `SUBSCRIPTION_SCHEMA_RELOAD` error.  This happened *before* the new schema was fully active and warmed up, so clients could reconnect to the _old_ schema, which should not happen.

To fix these issues, a configuration and a schema change now have the same behavior. The router waits for the new configuration and schema to be active, and then closes all subscriptions with a `SUBSCRIPTION_SCHEMA_RELOAD`/`SUBSCRIPTION_CONFIG_RELOAD` error, so clients can reconnect.

By [@goto-bus-stop](https://github.com/goto-bus-stop) and [@bnjjj](https://github.com/bnjjj) in https://github.com/apollographql/router/pull/7777

### Fix error when removing non-UTF-8 headers with Rhai plugin ([PR #7801](https://github.com/apollographql/router/pull/7801))

When trying to remove non-UTF-8 headers from a Rhai plugin, users were faced with an unhelpful error. Now, non-UTF-8 values will be lossy converted to UTF-8 when accessed from Rhai. This change affects `get`, `get_all`, and `remove` operations.

By [@Velfi](https://github.com/Velfi) in https://github.com/apollographql/router/pull/7801

### Query planning errors with progressive override on interface implementations ([PR #7929](https://github.com/apollographql/router/pull/7929))

The router now correctly generates query plans when using [progressive override](https://www.apollographql.com/docs/graphos/schema-design/federated-schemas/entities/migrate-fields#incremental-migration-with-progressive-override) (`@override` with labels) on types that implement interfaces within the same subgraph. Previously, the Rust query planner would fail to generate plans for these scenarios with the error `"Was not able to find any options for {}: This shouldn't have happened."`, while the JavaScript planner handled them correctly.

This fix resolves planning failures when your schema uses:
- Interface implementations local to a subgraph
- Progressive override directives on both the implementing type and its fields
- Queries that traverse through the overridden interface implementations

The router will now successfully plan and execute queries that previously resulted in query planning errors.

By [@TylerBloom](https://github.com/TylerBloom) in https://github.com/apollographql/router/pull/7929

### Fix startup hang with an empty Persisted Queries list ([PR #7831](https://github.com/apollographql/router/pull/7831))

When the Persisted Queries feature is enabled, the router no longer hangs during startup when using a GraphOS account with no Persisted Queries manifest.

### Remove `@` from error paths ([Issue #4548](https://github.com/apollographql/router/issues/4548))

When a subgraph returns an unexpected response (ie not a body with at least one of `errors` or `data`), the errors surfaced by the router include an `@` in the path which indicates an error applied to all elements in the array. This is not a behavior defined in the GraphQL spec and is not easily parsed.

This fix expands the `@` symbol to reflect all paths that the error applies to.

#### Example
Consider a federated graph with two subgraphs, `products` and `inventory`, and a `topProducts` query which fetches a list of products from `products` and then fetches an inventory status for each product.

A successful response might look like:
```json
{
    "data": {
        "topProducts": [
            {"name": "Table", "inStock": true},
            {"name": "Chair", "inStock": false}
        ]
    }
}
```

Prior to this change, if the `inventory` subgraph returns a malformed response, the router response would look like:
```json
{
    "data": {"topProducts": [{"name": "Table", "inStock": null}, {"name": "Chair", "inStock": null}]}, 
    "errors": [
        {
            "message": "service 'inventory' response was malformed: graphql response without data must contain at least one error", 
            "path": ["topProducts", "@"], 
            "extensions": {"service": "inventory", "reason": "graphql response without data must contain at least one error", "code": "SUBREQUEST_MALFORMED_RESPONSE"}
        }
    ]
}
```

With this change, the response will look like:
```json
{
    "data": {"topProducts": [{"name": "Table", "inStock": null}, {"name": "Chair", "inStock": null}]},
    "errors": [
        {
            "message": "service 'inventory' response was malformed: graphql response without data must contain at least one error",
            "path": ["topProducts", 0],
            "extensions": {"service": "inventory", "reason": "graphql response without data must contain at least one error", "code": "SUBREQUEST_MALFORMED_RESPONSE"}
        },
        {
            "message": "service 'inventory' response was malformed: graphql response without data must contain at least one error",
            "path": ["topProducts", 1],
            "extensions": {"service": "inventory", "reason": "graphql response without data must contain at least one error", "code": "SUBREQUEST_MALFORMED_RESPONSE"}
        }
    ]
}
```

The above examples reflect the behavior with `include_subgraph_errors = true`; if `include_subgraph_errors` is false:
```json
{
    "data": {"topProducts": [{"name": "Table", "inStock": null}, {"name": "Chair", "inStock": null}]},
    "errors": [
        {
            "message": "Subgraph errors redacted",
            "path": ["topProducts", 0]
        },
        {
            "message": "Subgraph errors redacted",
            "path": ["topProducts", 1]
        }
    ]
}
```

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/7684

### Remove use of APOLLO_TELEMETRY_DISABLED from the fleet detector plugin ([PR #7907](https://github.com/apollographql/router/pull/7907))

The `APOLLO_TELEMETRY_DISABLED` environment variable only disables anonymous telemetry, it was never meant for disabling identifiable telemetry. This includes metrics from the fleet detection plugin.

By [@DMallare](https://github.com/DMallare) in https://github.com/apollographql/router/pull/7907

# [2.4.0] - 2025-06-30

## 🚀 Features

### Support JWT audience (`aud`) validation ([PR #7578](https://github.com/apollographql/router/pull/7578))

The router now supports JWT audience (`aud`) validation. This allows the router to ensure that the JWT is intended
for the specific audience it is being used with, enhancing security by preventing token misuse across different audiences.

The following sample configuration will validate the JWT's `aud` claim against the specified audiences and ensure a match with either `https://my.api` or `https://my.other.api`. If the `aud` claim does not match either of those configured audiences, the router will reject the request.

```yaml
authentication:
 router:
   jwt:
     jwks: # This key is required.
       - url: https://dev-zzp5enui.us.auth0.com/.well-known/jwks.json
         issuers: # optional list of issuers
           - https://issuer.one
           - https://issuer.two
         audiences: # optional list of audiences
           - https://my.api
           - https://my.other.api
         poll_interval: <optional poll interval>
         headers: # optional list of static headers added to the HTTP request to the JWKS URL
           - name: User-Agent
             value: router
     # These keys are optional. Default values are shown.
     header_name: Authorization
     header_value_prefix: Bearer
     on_error: Error
     # array of alternative token sources
     sources:
       - type: header
         name: X-Authorization
         value_prefix: Bearer
       - type: cookie
         name: authz
```

By [@Velfi](https://github.com/Velfi) in https://github.com/apollographql/router/pull/7578

### Prioritize existing requests over query parsing and planning during "warm up" ([PR #7223](https://github.com/apollographql/router/pull/7223))

The router warms up its query planning cache during a hot reload. This change decreases the priority
of warm up tasks in the compute job queue to reduce the impact of warmup on serving requests.

This change adds new values to the `job.type` dimension of the following metrics:
- `apollo.router.compute_jobs.duration` - A histogram of time spent in the compute pipeline by the job, including the queue and query planning.
  - `job.type`: (`query_planning`, `query_parsing`, `introspection`, **`query_planning_warmup`, `query_parsing_warmup`**)
  - `job.outcome`: (`executed_ok`, `executed_error`, `channel_error`, `rejected_queue_full`, `abandoned`)
- `apollo.router.compute_jobs.queue.wait.duration` - A histogram of time spent in the compute queue by the job.
  - `job.type`: (`query_planning`, `query_parsing`, `introspection`, **`query_planning_warmup`, `query_parsing_warmup`**)
- `apollo.router.compute_jobs.execution.duration` - A histogram of time spent to execute job (excludes time spent in the queue).
  - `job.type`: (`query_planning`, `query_parsing`, `introspection`, **`query_planning_warmup`, `query_parsing_warmup`**)
- `apollo.router.compute_jobs.active_jobs` - A gauge of the number of compute jobs being processed in parallel.
  - `job.type`: (`query_planning`, `query_parsing`, `introspection`, **`query_planning_warmup`, `query_parsing_warmup`**)

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/7223

### Persisted queries: include operation name in `PERSISTED_QUERY_NOT_IN_LIST` error for debuggability ([PR #7768](https://github.com/apollographql/router/pull/7768))

When persisted query safelisting is enabled and a request has an unknown PQ ID, the GraphQL error now has the extension field `operation_name` containing the GraphQL operation name (if provided explicitly in the request). Note that this only applies to the `PERSISTED_QUERY_NOT_IN_LIST` error returned when manifest-based PQs are enabled, APQs are disabled, and the request contains an operation ID that is not in the list.

By [@glasser](https://github.com/glasser) in https://github.com/apollographql/router/pull/7768

## Introduce cooperative cancellation for query planning

The cooperative cancellation feature allows the router to gracefully handle query planning timeouts and cancellations, improving resource utilization.

The `mode` can be set to `measure` or `enforce`. We recommend starting with `measure`. In `measure` mode, the router will measure the time taken for query planning and emit metrics accordingly. In `enforce` mode, the router will cancel query planning operations that exceed the specified timeout.

To observe this behavior, the router telemetry has been updated:

- Add an `outcome` attribute to the `apollo.router.query_planning.plan.duration` metric
- Add an `outcome` attribute to the `query_planning` span

Below is a sample configuration to configure cooperative cancellation in measure mode:

```yaml
supergraph:
  query_planning:
    experimental_cooperative_cancellation:
      enabled: true
      mode: measure
      timeout: 1s
```

By [@Velfi](https://github.com/Velfi) in https://github.com/apollographql/router/pull/7604

## 🐛 Fixes

### Align `on_graphql_error` selector with `subgraph_on_graphql_error` ([PR #7676](https://github.com/apollographql/router/pull/7676))

The `on_graphql_error` selector will now return `true` or `false`, in alignment with the `subgraph_on_graphql_error` selector. Previously, the selector would return `true` or `None`.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/7676

### Return valid GraphQL response when performing a websocket handshake ([PR #7680](https://github.com/apollographql/router/pull/7680))

[PR #7141](https://github.com/apollographql/router/pull/7141) added checks on GraphQL responses returned from coprocessors to ensure compliance with GraphQL specifications. This surfaced an issue where subscription responses over websockets could omit the required `data` field during the handshake, resulting in invalid GraphQL response payloads. All websocket subscription responses will now return a valid GraphQL response when doing the websocket handshake.

By [@bnjjj](https://github.com/bnjjj) in https://github.com/apollographql/router/pull/7680

### Fix SigV4 configuration handling ([PR #7726](https://github.com/apollographql/router/pull/7726))

Fixed an issue introduced in Router 2.3.0 where some SigV4 configurations would fail to start, preventing communication with SigV4-enabled services.

By [@dylan-apollo](https://github.com/dylan-apollo) in https://github.com/apollographql/router/pull/7726

### Improve error message for invalid variables  ([Issue #2984](https://github.com/apollographql/router/issues/2984))

When a variable in a GraphQL request is missing or contains an invalid value, the router now returns more useful error messages. Example:

```diff
-invalid type for variable: 'x'
+invalid input value at x.coordinates[0].longitude: found JSON null for GraphQL Float!
```

By [@SimonSapin](https://github.com/SimonSapin) in https://github.com/apollographql/router/pull/7567

### Support exporting resources on all Prometheus metrics ([PR #7394](https://github.com/apollographql/router/pull/7394))

By default, the Prometheus metrics exporter will only export resources as `target_info` metrics, not inline on every metric. Now, you can add resources to every metric by setting `resource_selector` to `all` (default is `none`).

```yaml
telemetry:
  exporters:
    metrics:
      common:
        resource:
          "test-resource": "test"
      prometheus:
        enabled: true
        resource_selector: all # This will add resources on every metrics
```

Note: this change only affects Prometheus, not OTLP.

By [@bnjjj](https://github.com/bnjjj) in https://github.com/apollographql/router/pull/7394

### Forbid unknown `@link` directives for supergraph schemas where `purpose` is `EXECUTION` or `SECURITY`

The legacy JavaScript query planner forbid any usage of unknown `@link` specs in supergraph schemas with either `EXECUTION` or `SECURITY` value set for the `for` argument (aka, the spec's "purpose"). This behavior had not been ported to the native query planner previously. This PR implements the expected behavior in the native query planner.

By [@duckki](https://github.com/duckki) in https://github.com/apollographql/router/pull/7587

### Supergraph stage correctly receives `on_graphql_error` selector ([PR #7669](https://github.com/apollographql/router/pull/7669))

The `on_graphql_error` selector will now correctly fire on the supergraph stage; previously it only worked on the router stage.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/7669

### Invalid type condition in `@defer` fetch

The query planner was adding an inline spread (`...`) conditioned on the `Query` type in deferred subgraph fetch queries. Such a query would be invalid in the subgraph when the subgraph schema renamed the root `query` type to somethhing other than `Query`. The fix removes the root type condition from all subgraph queries, so that they stay valid even when root types are renamed.

By [@duckki](https://github.com/duckki) in https://github.com/apollographql/router/pull/7580

### Preserve `content-type` for file uploads when Rhai scripts are in use ([PR #7559](https://github.com/apollographql/router/pull/7559))

If a Rhai script was invoked during file upload processing, then the "Content-Type" of the request was not preserved correctly. This would cause a file upload to fail.

The error message would be something like:

```
"message": "invalid multipart request: Content-Type is not multipart/form-data",
```

This issue has now been fixed.

By [@garypen](https://github.com/garypen) in https://github.com/apollographql/router/pull/7559

### Improve OTLP metric HTTP endpoint behavior ([PR #7595](https://github.com/apollographql/router/pull/7595))

We made substantial updates to OpenTelemetry in router 2.0, but didn't catch that OpenTelemetry changed how it processed "endpoints" (destinations for metrics and traces) until now.

With the undetected change, the router wasn't setting the path correctly, resulting in failure to export metrics over HTTP when using the "default" endpoint. **Neither metrics via gRPC nor traces were impacted**.

We have fixed our interactions with the dependency and improved our testing to make sure this does not occur again.  Additionally, the router now supports setting standard OpenTelemetry environment variables for endpoints.

There is still a known problem when using environment variables to configure endpoints for the HTTP protocol when transmitting to an un-encrypted endpoint (i.e., TLS not configured).  This affects the following environment variables:

- `OTEL_EXPORTER_OTLP_ENDPOINT`
- `OTEL_EXPORTER_OTLP_METRICS_ENDPOINT`
- `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`

When these environment variables are set to insecure hosts, messages will appear in the logs indicating an error, but **the metrics and traces will still be sent correctly**:

```
2025-06-06T15:12:47.992144Z ERROR  OpenTelemetry metric error occurred: Metrics exporter otlp failed with the grpc server returns error (Unknown error): , detailed error message: h2 protocol error: http2 error tonic::transport::Error(Transport, hyper::Error(Http2, Error { kind: GoAway(b"", FRAME_SIZE_ERROR, Library) }))
2025-06-06T15:12:47.992763Z ERROR  OpenTelemetry trace error occurred: Exporter otlp encountered the following error(s): the grpc server returns error (Unknown error): , detailed error message: h2 protocol error: http2 error tonic::transport::Error(Transport, hyper::Error(Http2, Error { kind: GoAway(b"", FRAME_SIZE_ERROR, Library) }))
```

This is tracked upstream at https://github.com/open-telemetry/opentelemetry-collector/issues/10952.

By [@garypen](https://github.com/garypen) in https://github.com/apollographql/router/pull/7595

### Add `graphql.operation.name` attribute to `apollo.router.opened.subscriptions` counter ([PR #7606](https://github.com/apollographql/router/pull/7606))

The `apollo.router.opened.subscriptions` metric has an `graphql.operation.name` attribute applied to identify the named operation of open subscriptions.

By [@bnjjj](https://github.com/bnjjj) in https://github.com/apollographql/router/pull/7606

## 🛠 Maintenance

### Measure `preview_extended_error_metrics` in Apollo config telemetry ([PR #7597](https://github.com/apollographql/router/pull/7597))

By [@timbotnik](https://github.com/timbotnik) in https://github.com/apollographql/router/pull/7597

## 📚 Documentation

### Document Apollo Runtime Container deployment ([PR #7734](https://github.com/apollographql/router/pull/7734) and [PR #7668](https://github.com/apollographql/router/pull/7668))

The Apollo Runtime Container is now included in our documentation for deployment options.  It also includes instructions for running Apollo Router with the Apollo MCP Server.

By [@jonathanrainer](https://github.com/jonathanrainer) and [@lambertjosh](https://github.com/lambertjosh) in https://github.com/apollographql/router/pull/7734 and https://github.com/apollographql/router/pull/7668

### Fix incorrect reference to `apollo.router.schema.load.duration` ([PR #7582](https://github.com/apollographql/router/pull/7582))

The [in-memory cache documentation](https://www.apollographql.com/docs/graphos/routing/performance/caching/in-memory#cache-warm-up) was referencing an incorrect metric to track schema load times. Previously it was referred to as `apollo.router.schema.loading.time`, whereas the metric being emitted by the router since v2.0.0 is actually `apollo.router.schema.load.duration`. This is now fixed.

By [@lrlna](https://github.com/lrlna) in https://github.com/apollographql/router/pull/7582

# [2.3.0] - 2025-06-02

## 🚀 Features

**Connectors improvements**: Router 2.3.0 supports Connect spec v0.2, including batch requests, error customization, and direct access to HTTP headers. To use these features: upgrade your Router to 2.3, update your version of Federation to 2.11, and update the @link directives in your subgraphs to https://specs.apollo.dev/connect/v0.2.

See the [Connectors changelog](https://www.apollographql.com/docs/graphos/connectors/reference/changelog) for more details.

### Log whether safe-listing enforcement was skipped ([Issue #7509](https://github.com/apollographql/router/issues/7509))

When logging unknown operations encountered during safe-listing, include information about whether enforcement was skipped. This will help distinguish between truly problematic external operations (where `enforcement_skipped` is false) and internal operations that are intentionally allowed to bypass safelisting (where `enforcement_skipped` is true).

By [@DaleSeo](https://github.com/DaleSeo) in https://github.com/apollographql/router/pull/7509

### Add response body telemetry selector ([PR #7363](https://github.com/apollographql/router/pull/7363))

The Router now supports a `response_body` selector which provides access to the response body in telemetry configurations. This enables more detailed monitoring and logging of response data in the Router.

Example configuration:
```yaml
telemetry:
  instrumentation:
    spans:
      router:
        attributes:
          "my_attribute":
            response_body: true
```

By [@Velfi](https://github.com/Velfi) in https://github.com/apollographql/router/pull/7363

### Support non-JSON and JSON-like content types for connectors ([PR #7380](https://github.com/apollographql/router/pull/7380))

Connectors now inspect the `content-type` header of responses to determine how they should treat the response. This allows more flexibility as prior to this change, all responses were treated as JSON which would lead to errors on non-json responses.

The behavior is as follows:

- If `content-type` ends with `/json` (like `application/json`) OR `+json` (like `application/vnd.foo+json`): content is parsed as JSON.
- If `content-type` is `text/plain`: content will be treated as a UTF-8 `string`. Content can be accessed in `selection` mapping via `$` variable.
- If `content-type` is any other value: content will be treated as a JSON `null`.
- If no `content-type` header is provided: content is assumed to be JSON and therefore parsed as JSON.

If deserialization fails, an error message of `Response deserialization failed` with a error code of `CONNECTOR_DESERIALIZE` will be returned:

```json
"errors": [
    {
        "message": "Response deserialization failed",
        "extensions": {
            "code": "CONNECTOR_DESERIALIZE"
        }
    }
]
```

By [@andrewmcgivery](https://github.com/andrewmcgivery) in https://github.com/apollographql/router/pull/7380

### Include message and path for certain errors in Apollo telemetry ([PR #7378](https://github.com/apollographql/router/pull/7378))

For errors pertaining to connectors and demand control features, Apollo telemetry will now include the original error message and path as part of the traces sent to GraphOS.

By [@timbotnik](https://github.com/timbotnik) in https://github.com/apollographql/router/pull/7378

### Support ignoring specific headers during subscriptions deduplication ([PR #7070](https://github.com/apollographql/router/pull/7070))

The Router now supports ignoring specific headers when deduplicating requests to subgraphs which provide subscription events. Previously, any differing headers which didn't actually affect the subscription response (e.g., `user-agent`) would prevent or limit the potential of deduplication.

The introduction of the `ignored_headers` option allows you to specify headers to ignore during deduplication, enabling you to benefit from subscription deduplication even when requests include headers with unique or varying values that don't affect the subscription's event data.

Configuration example:

```yaml
subscription:
  enabled: true
  deduplication:
    enabled: true # optional, default: true
    ignored_headers: # (optional) List of ignored headers when deduplicating subscriptions
      - x-transaction-id
      - custom-header-name
```

By [@bnjjj](https://github.com/bnjjj) in https://github.com/apollographql/router/pull/7070

## 🐛 Fixes

### Support disabling the health check endpoint ([PR #7519](https://github.com/apollographql/router/pull/7519))

During the development of Router 2.0, the health check endpoint support was converted to be a plugin. Unfortunately, the support for disabling the health check endpoint was lost during the conversion.

This is now fixed and a new unit test ensures that disabling the health check does not result in the creation of a health check endpoint.

By [@garypen](https://github.com/garypen) in https://github.com/apollographql/router/pull/7519

### Propagate client name and version modifications through telemetry ([PR #7369](https://github.com/apollographql/router/pull/7369))

The Router accepts modifications to the client name and version (`apollo::telemetry::client_name` and `apollo::telemetry::client_version`), but those modifications were not propagated through the telemetry layers to update spans and traces.

After this change, the modifications from plugins **on the `router` service** are propagated through the telemetry layers.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/7369

### Prevent connectors error when using a variable in a nested input argument ([PR #7472](https://github.com/apollographql/router/pull/7472))

The connectors plugin will no longer error when using a variable in a nested input argument. The following example would error prior to this change:

```graphql
query Query ($query: String){
    complexInputType(filters: { inSpace: true, search: $query })
}
```

By [@andrewmcgivery](https://github.com/andrewmcgivery) in https://github.com/apollographql/router/pull/7472

### Spans should only include path in `http.route` ([PR #7390](https://github.com/apollographql/router/pull/7390))

Per the [OpenTelemetry spec](https://opentelemetry.io/docs/specs/semconv/attributes-registry/http/#http-route), the `http.route` should only include "the matched route, that is, the path template used in the format used by the respective server framework."

Prior to this change, the Router sends the full URI in `http.route`, which can be high cardinality (ie `/graphql?operation=one_of_many_values`). The Router will now only include the path (`/graphql`).

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/7390

### Decrease log level for JWT authentication failure ([PR #7396](https://github.com/apollographql/router/pull/7396))

A recent change increased the log level of JWT authentication failures from `info` to `error`. This reverts that change.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/7396

### Prefer headers propagated with Router YAML config over headers from Connector directives ([PR #7499](https://github.com/apollographql/router/pull/7499))

When configuring the same header name in both `@connect(http: { headers: })` (or `@source(http: { headers: })`) in SDL and `propagate` in Router YAML configuration, the request had both headers, even if the value is the same. After this change, Router YAML configuration always wins.

By [@andrewmcgivery](https://github.com/andrewmcgivery) in https://github.com/apollographql/router/pull/7499

## 🛠 Maintenance

### Add timeouts and connection health checks to Redis connections ([Issue #6855](https://github.com/apollographql/router/issues/6855))

The Router's internal Redis configuration has been improved to increase client resiliency under various failure modes (TCP failures and timeouts, unresponsive sockets, Redis server failures, etc.). It also adds heartbeats (a PING every 10 seconds) to the Redis clients.

By [@aembke](https://github.com/aembke), [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/7526

## 📚 Documentation

### Fix discrepancies in coprocessor metrics documentation ([PR #7359](https://github.com/apollographql/router/pull/7359))

The documentation for standard metric instruments for [coprocessors](https://www.apollographql.com/docs/graphos/routing/observability/telemetry/instrumentation/standard-instruments#coprocessor) has been updated:

- Rename `apollo.router.operations.coprocessor.total` to `apollo.router.operations.coprocessor`
- Clarify that `coprocessor.succeeded` attribute applies to `apollo.router.operations.coprocessor` only.

By [@shorgi](https://github.com/shorgi) in https://github.com/apollographql/router/pull/7359

### Add example Rhai script for returning Demand Control metrics as response headers ([PR #7564](https://github.com/apollographql/router/pull/7564))

A new section has been added to the [demand control documentation](https://www.apollographql.com/docs/graphos/routing/security/demand-control#accessing-programmatically) to demonstrate how to use Rhai scripts to expose cost estimation data in response headers. This allows clients to see the estimated cost, actual cost, and other demand control metrics directly in HTTP responses, which is useful for debugging and client-side optimization.

By [@abernix](https://github.com/abernix) in https://github.com/apollographql/router/pull/7564



# [2.2.1] - 2025-05-13

## 🐛 Fixes

### Redis connection leak on schema changes ([PR #7319](https://github.com/apollographql/router/pull/7319))

The router performs a 'hot reload' whenever it detects a schema update. During this reload, it effectively instantiates a new internal router, warms it up (optional), redirects all traffic to this new router, and drops the old internal router.

This change fixes a bug in that "drop" process where the Redis connections are never told to terminate, even though the Redis client pool is dropped. This leads to an ever-increasing number of inactive Redis connections as each new schema comes in and goes out of service, which eats up memory.

The solution adds a new up-down counter metric, `apollo.router.cache.redis.connections`, to track the number of open Redis connections. This metric includes a `kind` label to discriminate between different Redis connection pools, which mirrors the `kind` label on other cache metrics (ie `apollo.router.cache.hit.time`).

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/7319

### Propagate client name and version modifications through telemetry ([PR #7369](https://github.com/apollographql/router/pull/7369))

The router accepts modifications to the client name and version (`apollo::telemetry::client_name` and `apollo::telemetry::client_version`), but those modifications are not currently propagated through the telemetry layers to update spans and traces.

This PR moves where the client name and version are bound to the span, so that the modifications from plugins **on the `router` service** are propagated.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/7369

### Progressive overrides are not disabled when connectors are used ([PR #7351](https://github.com/apollographql/router/pull/7351))

Prior to this fix, introducing a connector disabled the progressive override plugin.

By [@lennyburdette](https://github.com/lennyburdette) in https://github.com/apollographql/router/pull/7351

### Avoid unnecessary cloning in the deduplication plugin ([PR #7347](https://github.com/apollographql/router/pull/7347))

The deduplication plugin always cloned responses, even if there were not multiple simultaneous requests that would benefit from the cloned response.

We now check to see if deduplication will provide a benefit before we clone the subgraph response.

There was also an undiagnosed race condition which meant that a notification could be missed. This would have resulted in additional work being performed as the missed notification would have led to another subgraph request.

By [@garypen](https://github.com/garypen) in https://github.com/apollographql/router/pull/7347

### Spans should only include path in `http.route` ([PR #7390](https://github.com/apollographql/router/pull/7390))

Per the [OpenTelemetry spec](https://opentelemetry.io/docs/specs/semconv/attributes-registry/http/#http-route), the `http.route` should only include "the matched route, that is, the path template used in the format used by the respective server framework."

The router currently sends the full URI in `http.route`, which can be high cardinality (ie `/graphql?operation=one_of_many_values`). After this change, the router will only include the path (`/graphql`).

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/7390

### Decrease log level for JWT authentication failure ([PR #7396](https://github.com/apollographql/router/pull/7396))

A recent change inadvertently increased the log level of JWT authentication failures from `info` to `error`. This reverts that change returning it to the previous behavior.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/7396

### Avoid fractional decimals when generating `apollo.router.operations.batching.size` metrics for GraphQL request batch sizes ([PR #7306](https://github.com/apollographql/router/pull/7306))

Corrects the calculation of the `apollo.router.operations.batching.size` metric to reflect accurate batch sizes rather than occasionally returning fractional numbers.

By [@bnjjj](https://github.com/bnjjj) in https://github.com/apollographql/router/pull/7306

## 📃 Configuration

### Log warnings for deprecated coprocessor `context` configuration usage ([PR #7349](https://github.com/apollographql/router/pull/7349))

`context: true` is an alias for `context: deprecated` but should not be used. The router now logs a runtime warning on startup if you do use it.

Instead of:

```yaml
coprocessor:
  supergraph:
    request:
      context: true # ❌
```

Explicitly use `deprecated` or `all`:

```yaml
coprocessor:
  supergraph:
    request:
      context: deprecated # ✅
```

See [the 2.x upgrade guide](https://www.apollographql.com/docs/graphos/routing/upgrade/from-router-v1#context-keys-for-coprocessors) for more detailed upgrade steps.

By [@goto-bus-stop](https://github.com/goto-bus-stop) in https://github.com/apollographql/router/pull/7349

## 🛠 Maintenance

### Linux: Compatibility with glibc 2.28 or newer ([PR #7355](https://github.com/apollographql/router/pull/7355))

The default build images provided in our CI environment have a relatively modern version of `glibc` (2.35). This means that on some distributions, notably those based around RedHat, it wasn't possible to use our binaries since the version of `glibc` was older than 2.35.

We now maintain a build image which is based on a distribution with `glibc` 2.28. This is old enough that recent releases of either of the main Linux distribution families (Debian and RedHat) can make use of our binary releases.

By [@garypen](https://github.com/garypen) in https://github.com/apollographql/router/pull/7355

### Reject `@skip`/`@include` on subscription root fields in validation ([PR #7338](https://github.com/apollographql/router/pull/7338))

This implements a [GraphQL spec RFC](https://github.com/graphql/graphql-spec/pull/860), rejecting subscriptions in validation that can be invalid during execution.

By [@goto-bus-stop](https://github.com/goto-bus-stop) in https://github.com/apollographql/router/pull/7338

## 📚 Documentation

### Query planning best practices ([PR #7263](https://github.com/apollographql/router/pull/7263))

Added a new page under Routing docs about [Query Planning Best Practices](https://www.apollographql.com/docs/graphos/routing/query-planning/query-planning-best-practices).

By [@smyrick](https://github.com/smyrick) in https://github.com/apollographql/router/pull/7263

# [2.2.0] - 2025-04-28

## 🚀 Features

### Add support for connector header propagation via YAML config ([PR #7152](https://github.com/apollographql/router/pull/7152))

Added support for connector header propagation via YAML config. All of the existing header propagation in the Router now works for connectors by using
`headers.connector.all` to apply rules to all connectors or `headers.connector.sources.*` to apply rules to specific sources.

Note that if one of these rules conflicts with a header set in your schema, either in `@connect` or `@source`, the value in your Router config will
take priority and be treated as an override.

```yaml
headers:
  connector:
    all: # configuration for all connectors across all subgraphs
      request:
        - insert:
            name: "x-inserted-header"
            value: "hello world!"
        - propagate:
            named: "x-client-header"
    sources:
      connector-graph.random_person_api:
        request:
          - insert:
              name: "x-inserted-header"
              value: "hello world!"
          - propagate:
              named: "x-client-header"
```

By [@andrewmcgivery](https://github.com/andrewmcgivery) in https://github.com/apollographql/router/pull/7152

### Enable configuration auto-migration for minor version bumps ([PR #7162](https://github.com/apollographql/router/pull/7162))

To facilitate configuration evolution within major versions of the router's lifecycles (e.g., within 2.x.x versions), YAML configuration migrations are applied automatically. To avoid configuration drift and facilitate maintenance, when upgrading to a new major version the migrations from the previous major (e.g., 1.x.x) will not be applied automatically. These will need to be applied with `router config upgrade` prior to the upgrade.  To facilitate major version upgrades, we recommend regularly applying the configuration changes using `router config upgrade` and committing those to your version control system.

By [@bnjjj](https://github.com/bnjjj) in https://github.com/apollographql/router/pull/7162

### Allow expressions in more locations in Connectors URIs ([PR #7220](https://github.com/apollographql/router/pull/7220))

Previously, we only allowed expressions in very specific locations in Connectors URIs:

1. A path segment, like `/users/{$args.id}`
2. A query parameter's _value_, like `/users?id={$args.id}`

Expressions can now be used anywhere in or after the path of the URI.
For example, you can do
`@connect(http: {GET: "/users?{$args.filterName}={$args.filterValue}"})`.
The result of any expression will _always_ be percent encoded.

> Note: Parts of this feature are only available when composing with Apollo Federation v2.11 or above (currently in preview).

By [@dylan-apollo](https://github.com/dylan-apollo) in https://github.com/apollographql/router/pull/7220

### Enables reporting of persisted query usage by PQ ID to Apollo ([PR #7166](https://github.com/apollographql/router/pull/7166))

This change allows the router to report usage metrics by persisted query ID to Apollo, so that we can show usage stats for PQs.

By [@bonnici](https://github.com/bonnici) in https://github.com/apollographql/router/pull/7166

### Instrument coprocessor request with `http_request` span ([Issue #6739](https://github.com/apollographql/router/issues/6739))

Coprocessor requests will now emit an `http_request` span. This span can help to gain
insight into latency that may be introduced over the network stack when communicating with coprocessor.

Coprocessor span attributes are:

- `otel.kind`: `CLIENT`
- `http.request.method`: `POST`
- `server.address`: `<target address>`
- `server.port`: `<target port>`
- `url.full`: `<url.full>`
- `otel.name`: `<method> <url.full>`
- `otel.original_name`: `http_request`

By [@theJC](https://github.com/theJC) in https://github.com/apollographql/router/pull/6776

### Enables reporting for client libraries that send the library name and version information in operation requests. ([PR #7264](https://github.com/apollographql/router/pull/7264))

Apollo client libraries can send the library name and version information in the `extensions` key of an operation request. If those values are found in a request the router will include them in the telemetry operation report sent to Apollo.

By [@calvincestari](https://github.com/calvincestari) in https://github.com/apollographql/router/pull/7264

### Add compute job pool spans ([PR #7236](https://github.com/apollographql/router/pull/7236))

The compute job pool in the router is used to execute CPU intensive work outside of the main I/O worker threads, including GraphQL parsing, query planning, and introspection.
This PR adds spans to jobs that are on this pool to allow users to see when latency is introduced due to
resource contention within the compute job pool.

* `compute_job`:
  - `job.type`: (`query_parsing`|`query_planning`|`introspection`)
* `compute_job.execution`
  - `job.age`: `P1`-`P8`
  - `job.type`: (`query_parsing`|`query_planning`|`introspection`)

Jobs are executed highest priority (`P8`) first. Jobs that are low priority (`P1`) age over time, eventually executing
at highest priority. The age of a job is can be used to diagnose if a job was waiting in the queue due to other higher
priority jobs also in the queue.

By [@bryncooke](https://github.com/bryncooke) in https://github.com/apollographql/router/pull/7236

### JWT authorization supports multiple issuers ([Issue #6172](https://github.com/apollographql/router/issues/6172))

Allow JWT authorization options to support multiple issuers using the same JWKS.

**Configuration change**: any `issuer` defined on currently existing `authentication.router.jwt.jwks` needs to be
migrated to an entry in the `issuers` list.  This configuration will happen automatically until the next major version of the router. This change can be committed using `./router config upgrade` prior to the next major release.

For example, the following configuration:

```yaml
authentication:
  router:
    jwt:
      jwks:
        - url: https://dev-zzp5enui.us.auth0.com/.well-known/jwks.json
          issuer: https://issuer.one
```

Will be changed to contain an array of `issuers` rather than a single `issuer`:

```yaml
authentication:
  router:
    jwt:
      jwks:
        - url: https://dev-zzp5enui.us.auth0.com/.well-known/jwks.json
          issuers:
            - https://issuer.one
            - https://issuer.two
```

By [@theJC](https://github.com/theJC) in https://github.com/apollographql/router/pull/7170

## 🐛 Fixes

### Fix JWT metrics discrepancy ([PR #7258](https://github.com/apollographql/router/pull/7258))

This fixes the `apollo.router.operations.authentication.jwt` counter metric to behave [as documented](https://www.apollographql.com/docs/graphos/routing/security/jwt#observability): emitted for every request that uses JWT, with the `authentication.jwt.failed` attribute set to true or false for failed or successful authentication.

Previously, it was only used for failed authentication.

The attribute-less and accidentally-differently-named `apollo.router.operations.jwt` counter was and is only emitted for successful authentication, but is deprecated now.

By [@SimonSapin](https://github.com/SimonSapin) in https://github.com/apollographql/router/pull/7258

### Fix potential telemetry deadlock ([PR #7142](https://github.com/apollographql/router/pull/7142))

The `tracing_subscriber` crate uses `RwLock`s to manage access to a `Span`'s `Extensions`. Deadlocks are possible when
multiple threads access this lock, including with reentrant locks:
```
// Thread 1              |  // Thread 2
let _rg1 = lock.read();  |
                         |  // will block
                         |  let _wg = lock.write();
// may deadlock          |
let _rg2 = lock.read();  |
```

This fix removes an opportunity for reentrant locking while extracting a Datadog identifier.

There is also a potential for deadlocks when the root and active spans' `Extensions` are acquired at the same time, if
multiple threads are attempting to access those `Extensions` but in a different order. This fix removes a few cases
where multiple spans' `Extensions` are acquired at the same time.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/7142

### Check if JWT claim is part of the context before getting the JWT expiration with subscriptions ([PR #7069](https://github.com/apollographql/router/pull/7069))

In v2.1.0 we introduced [logs](https://github.com/apollographql/router/pull/6930/files#diff-7597092ab9d509e0ffcb328691f1dded20f69d849f142628095f0455aa49880cR648) for the `jwt_expires_in` function which caused an unexpectedly chatty logging when using subscriptions.

By [@bnjjj](https://github.com/bnjjj) in https://github.com/apollographql/router/pull/7069

### Parse nested input types and report them ([PR #6900](https://github.com/apollographql/router/pull/6900))

Fixes a bug where enums that were arguments to nested queries were not being reported.

By [@merylc](https://github.com/merylc) in https://github.com/apollographql/router/pull/6900

### Add compute job pool metrics ([PR #7184](https://github.com/apollographql/router/pull/7184))

The compute job pool is used within the router for compute intensive jobs that should not block the Tokio worker threads.
When this pool becomes saturated it is difficult for users to see why so that they can take action.
This change adds new metrics to help users understand how long jobs are waiting to be processed.

New metrics:
- `apollo.router.compute_jobs.queue_is_full` - A counter of requests rejected because the queue was full.
- `apollo.router.compute_jobs.duration` - A histogram of time spent in the compute pipeline by the job, including the queue and query planning.
  - `job.type`: (`query_planning`, `query_parsing`, `introspection`)
  - `job.outcome`: (`executed_ok`, `executed_error`, `channel_error`, `rejected_queue_full`, `abandoned`)
- `apollo.router.compute_jobs.queue.wait.duration` - A histogram of time spent in the compute queue by the job.
  - `job.type`: (`query_planning`, `query_parsing`, `introspection`)
- `apollo.router.compute_jobs.execution.duration` - A histogram of time spent to execute job (excludes time spent in the queue).
  - `job.type`: (`query_planning`, `query_parsing`, `introspection`)
- `apollo.router.compute_jobs.active_jobs` - A gauge of the number of compute jobs being processed in parallel.
  - `job.type`: (`query_planning`, `query_parsing`, `introspection`)

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/7184

### Preserve trailing slashes in Connectors URIs ([PR #7220](https://github.com/apollographql/router/pull/7220))

Previously, a URI like `@connect(http: {GET: "/users/"})` could be normalized to `@connect(http: {GET: "/users"})`. This
change preserves the trailing slash, which is significant to some web servers.

By [@dylan-apollo](https://github.com/dylan-apollo) in https://github.com/apollographql/router/pull/7220

### Support @context/@fromContext when using Connectors ([PR #7132](https://github.com/apollographql/router/pull/7132))

This fixes a bug that dropped the `@context` and `@fromContext` directives when introducing a connector.

By [@lennyburdette](https://github.com/lennyburdette) in https://github.com/apollographql/router/pull/7132

### telemetry: correctly apply conditions on events ([PR #7325](https://github.com/apollographql/router/pull/7325))

Fixed a issue where conditional telemetry events weren't being properly evaluated.
This affected both standard events (`response`, `error`) and custom telemetry events.

For example in config like this:
```yaml
telemetry:
  instrumentation:
    events:
      supergraph:
        request:
          level: info
          condition:
            eq:
            - request_header: apollo-router-log-request
            - testing
        response:
          level: info
          condition:
            eq:
            - request_header: apollo-router-log-request
            - testing
```

The Router would emit the `request` event when the header matched, but never emit the `response` event - even with the same matching header.

This fix ensures that all event conditions are properly evaluated, restoring expected telemetry behavior and making conditional logging work correctly throughout the entire request lifecycle.

By [@IvanGoncharov](https://github.com/IvanGoncharov) in https://github.com/apollographql/router/pull/7325

### Connection shutdown timeout 1.x ([PR #7058](https://github.com/apollographql/router/pull/7058))

When a connection is closed we call `graceful_shutdown` on hyper and then await for the connection to close.

Hyper 0.x has various issues around shutdown that may result in us waiting for extended periods for the connection to eventually be closed.

This PR introduces a configurable timeout from the termination signal to actual termination, defaulted to 60 seconds. The connection is forcibly terminated after the timeout is reached.

To configure, set the option in router yaml. It accepts human time durations:
```
supergraph:
  connection_shutdown_timeout: 60s
```

Note that even after connections have been terminated the router will still hang onto pipelines if `early_cancel` has not been configured to true. The router is trying to complete the request.

Users can either set `early_cancel` to `true`
```
supergraph:
  early_cancel: true
```

AND/OR use traffic shaping timeouts:
```
traffic_shaping:
  router:
    timeout: 60s
```

By [@BrynCooke](https://github.com/BrynCooke) in https://github.com/apollographql/router/pull/7058

###  Clarify tracing error messages in coprocessor's stages (PR #6791)

Trace messages in coprocessors used `external extensibility` namespace. They now use `coprocessor` in the message instead for clarity.

By [@briannafugate408](https://github.com/briannafugate408)

### Fix crash when an invalid query plan is generated ([PR #7214](https://github.com/apollographql/router/pull/7214))

When an invalid query plan is generated, the router could panic and crash.
This could happen if there are gaps in the GraphQL validation implementation.
Now, even if there are unresolved gaps, the router will handle it gracefully and reject the request.

By [@goto-bus-stop](https://github.com/goto-bus-stop) in https://github.com/apollographql/router/pull/7214

### Fix Apollo request metadata generation for errors ([PR #7021](https://github.com/apollographql/router/pull/7021))

* Fixes the Apollo operation ID and name generated for requests that fail due to parse, validation, or invalid operation name errors.
* Updates the error code generated for operations with an invalid operation name from GRAPHQL_VALIDATION_FAILED to GRAPHQL_UNKNOWN_OPERATION_NAME

By [@bonnici](https://github.com/bonnici) in https://github.com/apollographql/router/pull/7021

### Enable Integer Error Code Reporting ([PR #7226](https://github.com/apollographql/router/pull/7226))

Fixes an issue where numeric error codes (e.g. 400, 500) were not properly parsed into a string and thus were not
reported to Apollo error telemetry.

By [@rregitsky](https://github.com/rregitsky) in https://github.com/apollographql/router/pull/7226

### Increase compute job pool queue size ([PR #7205](https://github.com/apollographql/router/pull/7205))

The compute job pool in the router is used to execute CPU intensive work outside of the main I/O worker threads, including GraphQL parsing, query planning, and introspection. When the pool is busy, jobs enter a queue.

We previously set this queue size to 20 (per thread). However, this may be too small on resource constrained environments.

This patch increases the queue size to 1,000 jobs per thread. For reference, in older router versions before the introduction of the compute job worker pool, the equivalent queue size was *1,000*.

By [@goto-bus-stop](https://github.com/goto-bus-stop) in https://github.com/apollographql/router/pull/7205

### Relax percent encoding for Connectors ([PR #7220](https://github.com/apollographql/router/pull/7220))

Characters outside of `{ }` expressions will no longer be percent encoded unless they are completely invalid for a
URI. For example, in an expression like `@connect(http: {GET: "/products?filters[category]={$args.category}"})` the
square
braces `[ ]` will no longer be percent encoded. Any string from within a dynamic `{ }` will still be percent encoded.

By [@dylan-apollo](https://github.com/dylan-apollo) in https://github.com/apollographql/router/pull/7220

### Preserve `data: null` when handling coprocessor GraphQL responses which included `errors` ([PR #7141](https://github.com/apollographql/router/pull/7141))

Previously, Router incorrectly swallowed `data: null` conditions on GraphQL responses returned from a coprocessor.

According to [GraphQL Spectification](https://spec.graphql.org/draft/#sel-FAPHLJCAACEBxlY):

> If an error was raised during the execution that prevented a valid response, the "data" entry in the response **should be null**.

That means if coprocessor returned a valid execution error, for example:

```json
{
  "data": null,
  "errors": [{ "message": "Some execution error" }]
}
```

It was incorrect (and inadvertent) to return the following response to the client:

```json
{
  "errors": [{ "message": "Some execution error" }]
}
```

This fix ensures compliance with the GraphQL specification in this regard by preserving the complete structure of the response returned from coprocessors.

Contributed by [@IvanGoncharov](https://github.com/IvanGoncharov) in [#7141](https://github.com/apollographql/router/pull/7141)

### Helm: Correct default telemetry `resource` property in `ConfigMap` ([Issue #6104](https://github.com/apollographql/router/issues/6104))

The Helm chart was using an outdated value when emitting the `telemetry.exporters.metrics.common.resource.service.name` values.  This has been updated to use the correct (singular) version of `resource` (rather than the incorrect `resources` which was used earlier in 1.x's life-cycle).

By [@vatsalpatel](https://github.com/vatsalpatel) in https://github.com/apollographql/router/pull/6105

### Update Dockerfile exec script to use `#!/bin/bash` instead of `#!/usr/bin/env bash` ([Issue #3517](https://github.com/apollographql/router/issues/3517))

For users of Google Cloud Platform (GCP) Cloud Run platform, using the router's default Docker image was not possible due to an error that would occur during startup:

```sh
"/usr/bin/env: 'bash ': No such file or directory"
```

To avoid this issue, we've changed the script to use `#!/bin/bash` instead of `#!/usr/bin/env bash`, as we use a fixed Linux distribution in Docker which has the Bash binary located in a fixed location.

By [@lleadbet](https://github.com/lleadbet) in https://github.com/apollographql/router/pull/7198

### Remove "setting resource attributes is not allowed" warning ([PR #7272](https://github.com/apollographql/router/pull/7272))

If Uplink was enabled, Router 2.1.x emitted this warning at startup even when there was no user configuration responsible for the condition:

```
WARN  setting resource attributes is not allowed for Apollo telemetry
```

The warning is removed entirely.

By [@SimonSapin](https://github.com/SimonSapin) in https://github.com/apollographql/router/pull/7272

## 📃 Configuration

### Customization of "header read timeout" ([PR #7262](https://github.com/apollographql/router/pull/7262))

This change exposes the server's header read timeout as the `server.http.header_read_timeout` configuration option.

By default, the `server.http.header_read_timeout` is set to previously hard-coded 10 seconds. A longer timeout can be configured using the `server.http.header_read_timeout` option.

```yaml title="router.yaml"
server:
  http:
    header_read_timeout: 30s
```

By [@gwardwell ](https://github.com/gwardwell) in https://github.com/apollographql/router/pull/7262

### Fine-grained control over `include_subgraph_errors` ([Issue #6402](https://github.com/apollographql/router/pull/6402)

Update `include_subgraph_errors` with additional configuration options for both global and subgraph levels. This update provides finer control over error messages and extension keys for each subgraph.
For more details, please read [subgraph error inclusion](https://www.apollographql.com/docs/graphos/routing/observability/subgraph-error-inclusion).

```yaml
include_subgraph_errors:
  all:
    redact_message: true
    allow_extensions_keys:
      - code
  subgraphs:
    product:
      redact_message: false  # Propagate original error messages
      allow_extensions_keys: # Extend global allow list - `code` and `reason` will be propagated
        - reason
      exclude_global_keys:   # Exclude `code` from global allow list - only `reason` will be propagated.
        - code
    account:
      deny_extensions_keys:  # Overrides global allow list
        - classification
    review: false            # Redact everything.

    # Undefined subgraphs inherits default global settings from `all`
```

**Note:** Using a `deny_extensions_keys` approach carries security risks because any sensitive information not explicitly included in the deny list will be exposed to clients. For better security, subgraphs should prefer to redact everything or `allow_extensions_keys` when possible.

By [@Samjin](https://github.com/Samjin) and [@bryncooke](https://github.com/bryncooke) in https://github.com/apollographql/router/pull/7164

### Add new configurable delivery pathway for high cardinality GraphOS Studio metrics ([PR #7138](https://github.com/apollographql/router/pull/7138))

This change provides a secondary pathway for new "realtime" GraphOS Studio metrics whose delivery interval is configurable due to their higher cardinality. These metrics will respect `telemetry.apollo.batch_processor.scheduled_delay` as configured on the realtime path.  All other Apollo metrics will maintain the previous hardcoded 60s send interval.

By [@rregitsky](https://github.com/rregitsky) and [@timbotnik](https://github.com/timbotnik) in https://github.com/apollographql/router/pull/7138

## 📚 Documentation

### GraphQL error codes that can occur during router execution ([PR #7160](https://github.com/apollographql/router/issues/7160))

Added documentation for more GraphQL error codes that can occur during router execution, including better differentiation between HTTP status codes and GraphQL error extensions codes.

By [@timbotnik](https://github.com/timbotnik) in https://github.com/apollographql/router/pull/7160

### Update API Gateway tech note ([PR #7261](https://github.com/apollographql/router/pull/7261))

Update the [Router vs Gateway Tech Note](https://www.apollographql.com/docs/graphos/routing/router-api-gateway-comparison) with more details now that we have connectors

By [@smyrick](https://github.com/smyrick) in https://github.com/apollographql/router/pull/7261

### Extended errors preview configuration ([PR 7038](https://github.com/apollographql/router/pull/7038))

We've introduced documentation for [GraphOS extended error reporting](https://www.apollographql.com/docs/graphos/routing/configuration#extended-error-reporting).

By [@timbotnik](https://github.com/timbotnik) in https://github.com/apollographql/router/pull/7038

### Add tip about `Apollo-Expose-Query-Plan: dry-run` to Cache warm-up ([PR #6973](https://github.com/apollographql/router/pull/6973))

The [Cache warm-up documentation](https://www.apollographql.com/docs/graphos/routing/performance/caching/in-memory#cache-warm-up) now flags the availability of the `Apollo-Expose-Query-Plan: dry-run` header.

By [@smyrick](https://github.com/smyrick) in https://github.com/apollographql/router/pull/6973

# [2.1.3] - 2025-04-16

## 🐛 Fixes

### Entity-cache: handle multiple key directives ([PR #7228](https://github.com/apollographql/router/pull/7228))

This PR fixes a bug in entity caching introduced by the fix in https://github.com/apollographql/router/pull/6888 for cases where several `@key` directives with different fields were declared on a type as documented [here](https://www.apollographql.com/docs/graphos/schema-design/federated-schemas/reference/directives#managing-types).

For example if you have this kind of entity in your schema:

```graphql
type Product @key(fields: "upc") @key(fields: "sku") {
  upc: ID!
  sku: ID!
  name: String
}
```

By [@duckki](https://github.com/duckki) & [@bnjjj](https://github.com/bnjjj) in https://github.com/apollographql/router/pull/7228

### Improve Error Message for Invalid JWT Header Values ([PR #7121](https://github.com/apollographql/router/pull/7121))

Enhanced parsing error messages for JWT Authorization header values now provide developers with clear, actionable feedback while ensuring that no sensitive data is exposed.

Examples of the updated error messages:
```diff
-         Header Value: '<invalid value>' is not correctly formatted. prefix should be 'Bearer'
+         Value of 'authorization' JWT header should be prefixed with 'Bearer'
```

```diff
-         Header Value: 'Bearer' is not correctly formatted. Missing JWT
+         Value of 'authorization' JWT header has only 'Bearer' prefix but no JWT token
```

By [@IvanGoncharov](https://github.com/IvanGoncharov) in https://github.com/apollographql/router/pull/7121

### Fix crash when an invalid query plan is generated ([PR #7214](https://github.com/apollographql/router/pull/7214))

When an invalid query plan is generated, the router could panic and crash.
This could happen if there are gaps in the GraphQL validation implementation.
Now, even if there are unresolved gaps, the router will handle it gracefully and reject the request.

By [@goto-bus-stop](https://github.com/goto-bus-stop) in https://github.com/apollographql/router/pull/7214

# [2.1.2] - 2025-04-14

## 🐛 Fixes

### Support `@context`/`@fromContext` when using Connectors ([PR #7132](https://github.com/apollographql/router/pull/7132))

This fixes a bug that dropped the `@context` and `@fromContext` directives when introducing a connector.

By [@lennyburdette](https://github.com/lennyburdette) in https://github.com/apollographql/router/pull/7132

## 📃 Configuration

### Add new configurable delivery pathway for high cardinality Apollo Studio metrics ([PR #7138](https://github.com/apollographql/router/pull/7138))

This change provides a secondary pathway for new "realtime" Studio metrics whose delivery interval is configurable due to their higher cardinality. These metrics will respect `telemetry.apollo.batch_processor.scheduled_delay` as configured on the realtime path.

All other Apollo metrics will maintain the previous hardcoded 60s send interval.

By [@rregitsky](https://github.com/rregitsky) and [@timbotnik](https://github.com/timbotnik) in https://github.com/apollographql/router/pull/7138



# [2.1.1] - 2025-04-07

## 🔒 Security

### Certain query patterns may cause resource exhaustion

Corrects a set of denial-of-service (DOS) vulnerabilities that made it possible for an attacker to render router inoperable with certain simple query patterns due to uncontrolled resource consumption. All prior-released versions and configurations are vulnerable except those where `persisted_queries.enabled`, `persisted_queries.safelist.enabled`, and `persisted_queries.safelist.require_id` are all `true`.

See the associated GitHub Advisories [GHSA-3j43-9v8v-cp3f](https://github.com/apollographql/router/security/advisories/GHSA-3j43-9v8v-cp3f), [GHSA-84m6-5m72-45fp](https://github.com/apollographql/router/security/advisories/GHSA-84m6-5m72-45fp), [GHSA-75m2-jhh5-j5g2](https://github.com/apollographql/router/security/advisories/GHSA-75m2-jhh5-j5g2), and [GHSA-94hh-jmq8-2fgp](https://github.com/apollographql/router/security/advisories/GHSA-94hh-jmq8-2fgp), and the `apollo-compiler` GitHub Advisory [GHSA-7mpv-9xg6-5r79](https://github.com/apollographql/apollo-rs/security/advisories/GHSA-7mpv-9xg6-5r79) for more information.

By [@sachindshinde](https://github.com/sachindshinde) and [@goto-bus-stop](https://github.com/goto-bus-stop).

# [2.1.0] - 2025-03-25

## 🚀 Features

### Connectors: support for traffic shaping ([PR #6737](https://github.com/apollographql/router/pull/6737))

Traffic shaping is now supported for connectors. To target a specific source, use the `subgraph_name.source_name` under the new `connector.sources` property of `traffic_shaping`. Settings under `connector.all` will apply to all connectors. `deduplicate_query` is not supported at this time.

Example config:

```yaml
traffic_shaping:
  connector:
    all:
      timeout: 5s
    sources:
      connector-graph.random_person_api:
        global_rate_limit:
          capacity: 20
          interval: 1s
        experimental_http2: http2only
        timeout: 1s
```

By [@andrewmcgivery](https://github.com/andrewmcgivery) in https://github.com/apollographql/router/pull/6737

### Connectors: Support TLS configuration ([PR #6995](https://github.com/apollographql/router/pull/6995))

Connectors now supports TLS configuration for using custom certificate authorities and utilizing client certificate authentication.

```yaml
tls:
  connector:
    sources:
      connector-graph.random_person_api:
        certificate_authorities: ${file.ca.crt}
        client_authentication:
          certificate_chain: ${file.client.crt}
          key: ${file.client.key}
```

By [@andrewmcgivery](https://github.com/andrewmcgivery) in https://github.com/apollographql/router/pull/6995

### Update JWT handling ([PR #6930](https://github.com/apollographql/router/pull/6930))

This PR updates JWT-handling in the `AuthenticationPlugin`;

- Users may now set a new config option `config.authentication.router.jwt.on_error`.
  - When set to the default `Error`, JWT-related errors will be returned to users (the current behavior).
  - When set to `Continue`, JWT errors will instead be ignored, and JWT claims will not be set in the request context.
- When JWTs are processed, whether processing succeeds or fails, the request context will contain a new variable `apollo::authentication::jwt_status` which notes the result of processing.

By [@Velfi](https://github.com/Velfi) in https://github.com/apollographql/router/pull/6930

### Add `batching.maximum_size` configuration option to limit maximum client batch size ([PR #7005](https://github.com/apollographql/router/pull/7005))

Add an optional `maximum_size` parameter to the batching configuration.

* When specified, the router will reject requests which contain more than `maximum_size` queries in the client batch.
* When unspecified, the router performs no size checking (the current behavior).

If the number of queries provided exceeds the maximum batch size, the entire batch fails with error code 422 (`Unprocessable Content`). For example:

```json
{
  "errors": [
    {
      "message": "Invalid GraphQL request",
      "extensions": {
        "details": "Batch limits exceeded: you provided a batch with 3 entries, but the configured maximum router batch size is 2",
        "code": "BATCH_LIMIT_EXCEEDED"
      }
    }
  ]
}
```

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/7005

### Introduce PQ manifest `hot_reload` option for local manifests ([PR #6987](https://github.com/apollographql/router/pull/6987))

This change introduces a [`persisted_queries.hot_reload` configuration option](https://www.apollographql.com/docs/graphos/routing/security/persisted-queries#hot_reload) to allow the router to hot reload local PQ manifest changes.

If you configure `local_manifests`, you can set `hot_reload` to `true` to automatically reload manifest files whenever they change. This lets you update local manifest files without restarting the router.

```yaml
persisted_queries:
  enabled: true
  local_manifests:
    - ./path/to/persisted-query-manifest.json
  hot_reload: true
```

Note: This change explicitly does _not_ piggyback on the existing `--hot-reload` flag.

By [@trevor-scheer](https://github.com/trevor-scheer) in https://github.com/apollographql/router/pull/6987

### Add support to get/set URI scheme in Rhai ([Issue #6897](https://github.com/apollographql/router/issues/6897))

This adds support to read and write the scheme from the `request.uri.scheme`/`request.subgraph.uri.scheme` functions in Rhai,
enabling the ability to switch between `http` and `https` for subgraph fetches. For example:

```rs
fn subgraph_service(service, subgraph){
    service.map_request(|request|{
        log_info(`${request.subgraph.uri.scheme}`);
        if request.subgraph.uri.scheme == {} {
            log_info("Scheme is not explicitly set");
        }
        request.subgraph.uri.scheme = "https"
        request.subgraph.uri.host = "api.apollographql.com";
        request.subgraph.uri.path = "/api/graphql";
        request.subgraph.uri.port = 1234;
        log_info(`${request.subgraph.uri}`);
    });
}
```
By [@starJammer](https://github.com/starJammer) in https://github.com/apollographql/router/pull/6906

### Add `router config validate` subcommand ([PR #7016](https://github.com/apollographql/router/pull/7016))

Adds new `router config validate` subcommand to allow validation of a router config file without fully starting up the Router.

```
./router config validate <path-to-config-file.yaml>
```

By [@andrewmcgivery](https://github.com/andrewmcgivery) in https://github.com/apollographql/router/pull/7016

### Enable remote proxy downloads of the Router

This enables users without direct download access to specify a remote proxy mirror location for the GitHub download of
the Apollo Router releases.

By [@LongLiveCHIEF](https://github.com/LongLiveCHIEF) in https://github.com/apollographql/router/pull/6667

### Add metric to measure cardinality overflow frequency ([PR #6998](https://github.com/apollographql/router/pull/6998))

Adds a new counter metric, `apollo.router.telemetry.metrics.cardinality_overflow`, that is incremented when the [cardinality overflow log](https://github.com/open-telemetry/opentelemetry-rust/blob/d583695d30681ee1bd910156de27d91be3711822/opentelemetry-sdk/src/metrics/internal/mod.rs#L134) from [opentelemetry-rust](https://github.com/open-telemetry/opentelemetry-rust) occurs. This log means that a metric in a batch has reached a cardinality of > 2000 and that any excess attributes will be ignored.

By [@rregitsky](https://github.com/rregitsky) in https://github.com/apollographql/router/pull/6998

### Add metrics for value completion errors ([PR #6905](https://github.com/apollographql/router/pull/6905))

When the router encounters a value completion error, it is not included in the GraphQL errors array, making it harder to observe. To surface this issue in a more obvious way, router now counts value completion error metrics via the metric instruments `apollo.router.graphql.error` and `apollo.router.operations.error`, distinguishable via the `code` attribute with value `RESPONSE_VALIDATION_FAILED`.

By [@timbotnik](https://github.com/timbotnik) in https://github.com/apollographql/router/pull/6905

### Add `apollo.router.pipelines` metrics ([PR #6967](https://github.com/apollographql/router/pull/6967))

When the router reloads, either via schema change or config change, a new request pipeline is created.
Existing request pipelines are closed once their requests finish. However, this may not happen if there are ongoing long requests that do not finish, such as Subscriptions.

To enable debugging when request pipelines are being kept around, a new gauge metric has been added:

- `apollo.router.pipelines` - The number of request pipelines active in the router
    - `schema.id` - The Apollo Studio schema hash associated with the pipeline.
    - `launch.id` - The Apollo Studio launch id associated with the pipeline (optional).
    - `config.hash` - The hash of the configuration

By [@BrynCooke](https://github.com/BrynCooke) in https://github.com/apollographql/router/pull/6967

### Add `apollo.router.open_connections` metric ([PR #7023](https://github.com/apollographql/router/pull/7023))

To help users to diagnose when connections are keeping pipelines hanging around, the following metric has been added:
- `apollo.router.open_connections` - The number of request pipelines active in the router
    - `schema.id` - The Apollo Studio schema hash associated with the pipeline.
    - `launch.id` - The Apollo Studio launch id associated with the pipeline (optional).
    - `config.hash` - The hash of the configuration.
    - `server.address` - The address that the router is listening on.
    - `server.port` - The port that the router is listening on if not a unix socket.
    - `http.connection.state` - Either `active` or `terminating`.

You can use this metric to monitor when connections are open via long running requests or keepalive messages.

By [@bryncooke](https://github.com/bryncooke) in https://github.com/apollographql/router/pull/7023

### Add span events to error spans for connectors and demand control plugin ([PR #6727](https://github.com/apollographql/router/pull/6727))

New span events have been added to trace spans which include errors. These span events include the GraphQL error code that relates to the error. So far, this only includes errors generated by connectors and the demand control plugin.

By [@bonnici](https://github.com/bonnici) in https://github.com/apollographql/router/pull/6727

### Changes to experimental error metrics ([PR #6966](https://github.com/apollographql/router/pull/6966))

In 2.0.0, an experimental metric `telemetry.apollo.errors.experimental_otlp_error_metrics` was introduced to track errors with additional attributes. A few related changes are included here:

- Sending these metrics now also respects the subgraph's `send` flag e.g. `telemetry.apollo.errors.subgraph.[all|(subgraph name)].send`.
- A new configuration option `telemetry.apollo.errors.subgraph.[all|(subgraph name)].redaction_policy` has been added. This flag only applies when `redact` is set to `true`. When set to `ErrorRedactionPolicy.Strict`, error redaction will behave as it has in the past. Setting this to `ErrorRedactionPolicy.Extended` will allow the `extensions.code` value from subgraph errors to pass through redaction and be sent to Studio.
- A warning about incompatibility of error telemetry with connectors will be suppressed when this feature is enabled, since it _does_ support connectors when using the new mode.

By [@timbotnik](https://github.com/timbotnik) in https://github.com/apollographql/router/pull/6966


## 🐛 Fixes

### Export gauge instruments ([Issue #6859](https://github.com/apollographql/router/issues/6859))

Previously in router 2.x, when using the router's OTel `meter_provider()` to report metrics from Rust plugins, gauge instruments such as those created using `.u64_gauge()` weren't exported. The router now exports these instruments.

By [@yanns](https://github.com/yanns) in https://github.com/apollographql/router/pull/6865

### Use `batch_processor` config for Apollo metrics `PeriodicReader` ([PR #7024](https://github.com/apollographql/router/pull/7024))

The Apollo OTLP `batch_processor` configurations `telemetry.apollo.batch_processor.scheduled_delay` and `telemetry.apollo.batch_processor.max_export_timeout` now also control the Apollo OTLP `PeriodicReader` export interval and timeout, respectively. This update brings parity between Apollo OTLP metrics and [non-Apollo OTLP exporter metrics](https://github.com/apollographql/router/blob/0f88850e0b164d12c14b1f05b0043076f21a3b28/apollo-router/src/plugins/telemetry/metrics/otlp.rs#L37-L40).

By [@rregitsky](https://github.com/rregitsky) in https://github.com/apollographql/router/pull/7024

### Reduce Brotli encoding compression level ([Issue #6857](https://github.com/apollographql/router/issues/6857))

The Brotli encoding compression level has been changed from `11` to `4` to improve performance and mimic other compression algorithms' `fast` setting. This value is also a much more reasonable value for dynamic workloads.

By [@carodewig](https://github.com/carodewig) in https://github.com/apollographql/router/pull/7007

### CPU count inference improvements for `cgroup` environments ([PR #6787](https://github.com/apollographql/router/pull/6787))

This fixes an issue where the `fleet_detector` plugin would not correctly infer the CPU limits for a system which used `cgroup` or `cgroup2`.

By [@nmoutschen](https://github.com/nmoutschen) in https://github.com/apollographql/router/pull/6787

### Separate entity keys and representation variables in entity cache key ([Issue #6673](https://github.com/apollographql/router/issues/6673))

This fix separates the entity keys and representation variable values in the cache key, to avoid issues with `@requires` for example.

> [!IMPORTANT]
>
> If you have enabled [Distributed query plan caching](https://www.apollographql.com/docs/router/configuration/distributed-caching/#distributed-query-plan-caching), this release contains changes which necessarily alter the hashing algorithm used for the cache keys.  On account of this, you should anticipate additional cache regeneration cost when updating between these versions while the new hashing algorithm comes into service.

By [@bnjjj](https://github.com/bnjjj) in https://github.com/apollographql/router/pull/6888

### Replace Rhai-specific hot-reload functionality with general hot-reload ([PR #6950](https://github.com/apollographql/router/pull/6950))

In Router 2.0 the rhai hot-reload capability was not working. This was because of architectural improvements to the router which meant that the entire service stack was no longer re-created for each request.

The fix adds the rhai source files into the primary list of elements, configuration, schema, etc..., watched by the router and removes the old Rhai-specific file watching logic.

If --hot-reload is enabled, the router will reload on changes to Rhai source code just like it would for changes to configuration, for example.

By [@garypen](https://github.com/garypen) in https://github.com/apollographql/router/pull/6950

## 📃 Configuration

### Make experimental OTLP error metrics feature flag non-experimental ([PR #7033](https://github.com/apollographql/router/pull/7033))

Because the OTLP error metrics feature is being promoted to `preview` from `experimental`, this change updates its feature flag name from `experimental_otlp_error_metrics` to `preview_extended_error_metrics`.

By [@merylc](https://github.com/merylc) in https://github.com/apollographql/router/pull/7033



> [!TIP]
> All notable changes to Router v2.x after its initial release will be documented in this file.  To see previous history, see the [changelog prior to v2.0.0](https://github.com/apollographql/router/blob/1.x/CHANGELOG.md).

# [2.0.0] - 2025-02-17

This is a major release of the router containing significant new functionality and improvements to behaviour, resulting in more predictable resource utilisation and decreased latency.

Router 2.0.0 introduces general availability of Apollo Connectors, helping integrate REST services in router deployments.

This entry summarizes the overall changes in 2.0.0. To learn more details, go to the [What's New in router v2.x](https://www.apollographql.com/docs/graphos/routing/about-v2) page.

To upgrade to this version, follow the [upgrading from router 1.x to 2.x](https://www.apollographql.com/docs/graphos/reference/upgrade/from-router-v1) guide.

## ❗ BREAKING CHANGES ❗

In order to make structural improvements in the router and upgrade some of our key dependencies, some breaking changes were introduced in this major release. Most of the breaking changes are in the areas of configuration and observability. All details on what's been removed and changed can be found in the [upgrade guide](https://www.apollographql.com/docs/graphos/reference/upgrade/from-router-v1).

## 🚀 Features

Router 2.0.0 comes with many new features and improvements. While all the details can be found in the [What's New guide](https://www.apollographql.com/docs/graphos/routing/about-v2), the following features are the ones we are most excited about.

**Simplified integration of REST services using Apollo Connectors.** Apollo Connectors are a declarative programming model for GraphQL, allowing you to plug your existing REST services directly into your graph. Once integrated, client developers gain all the benefits of GraphQL, and API owners gain all the benefits of GraphOS, including incorporation into a supergraph for a comprehensive, unified view of your organization's data and services. [This detailed guide](https://www.apollographql.com/docs/graphos/schema-design/connectors/router) outlines how to configure connectors with the router.  Moving from Connectors Preview can be accomplished by following the steps in the [Connectors GA upgrade guide](https://www.apollographql.com/docs/graphos/schema-design/connectors/changelog).

**Predictable resource utilization and availability with back pressure.** Back pressure was not maintained in router 1.x, which meant _all_ requests were being accepted by the router. This resulted in issues for routers which are accepting high levels of traffic. Router 2.0.0 improves the handling of back pressure so that traffic shaping measures are more effective while also improving integration with telemetry. Improvements to back pressure then allows for significant improvements in traffic shaping, which improves router's ability to observe timeout and traffic shaping restrictions correctly. You can read about traffic shaping changes in [this section of the upgrade guide](https://www.apollographql.com/docs/graphos/reference/upgrade/from-router-v1#traffic-shaping).

**Metrics now all follow OpenTelemetry naming conventions.** Some of router's earlier metrics were created before the introduction of OpenTelemetry, resulting in naming inconsistencies. Along with standardising metrics to OpenTelemetry, traces submitted to GraphOS also default to using OpenTelemetry in router 2.0.0. Quite a few existing metrics had to be changed in order to do this properly and correctly, and we encourage you to carefully read through the upgrade guide for all the metrics changes.

**Improved validation of CORS configurations, preventing silent failures.** While CORS configuration did not change in router 2.0.0, we did improve CORS value validation. This results in things like invalid regex or unknown `allow_methods` returning errors early and preventing starting the router.

**Documentation for context keys, improving usability for advanced customers.** Router 2.0.0 creates consistent naming semantics for request context keys, which are used to share data across internal router pipeline stages. If you are relying on context entries in rust plugins, rhai scripts, coprocessors, or telemetry selectors, please refer to [this section](https://www.apollographql.com/docs/graphos/reference/upgrade/from-router-v1#context-keys) to see what keys changed.

## 📃 Configuration

Some changes to router configuration options were necessary in this release. Descriptions for both breaking changes to previous configuration and configuration for new features can be found in the [upgrade guide](https://www.apollographql.com/docs/graphos/reference/upgrade/from-router-v1)).

## 🛠 Maintenance

Many external Rust dependencies (crates) have been updated to modern versions where possible. As the Rust ecosystem evolves, so does the router. Keeping these crates up to date helps keep the router secure and stable.

Major upgrades in this version include:

- `axum`
- `http`
- `hyper`
- `opentelemetry`
- `redis`
