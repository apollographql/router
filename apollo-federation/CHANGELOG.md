# Changelog

All notable changes to Apollo Composition are documented in this file.

> [!NOTE]
> Query planner changes are documented in the router [CHANGELOG](../CHANGELOG.md).

This project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

<!-- # [x.x.x] (unreleased) - 2023-mm-dd

> Important: X breaking changes below, indicated by **BREAKING**

## ❗ BREAKING CHANGES ❗
### Only merge federation directives that a subgraph links ([PR #11133](https://github.com/apollographql/router/pull/11133))

Composition merged a directive as a federation directive when any subgraph
imported it, even in subgraphs that defined their own directive with the same
name without importing it. Composition now merges it only in subgraphs that link
it, either by importing it or with the `@federation__` prefix.

If a subgraph defines `@authenticated`, `@requiresScopes`, `@policy`,
`@inaccessible`, `@tag` or another federation directive itself without importing
it, its applications are no longer in the supergraph. **For access control
directives and `@inaccessible`, this means the elements are no longer protected
or hidden.** This includes federation 1 subgraphs that define `@authenticated`,
`@requiresScopes` or `@policy`. Their `@tag` and `@inaccessible` applications
are still merged.

Composition reports these cases with an `UNMERGED_ELEMENT_NAME_COLLISION`
warning. To migrate, import the directive from the federation spec:

```graphql
extend schema
  @link(url: "https://specs.apollo.dev/federation/v2.12", import: ["@key", "@authenticated"])
```

The same hint is reported when a subgraph has a type or directive that is not
merged while the supergraph has a different one with that name, including
directives composed with `@composeDirective`.

By [@dariuszkuc](https://github.com/dariuszkuc) in <https://github.com/apollographql/router/pull/11133>

## 🚀 Features
## 🐛 Fixes
## 🛠 Maintenance
## 📚 Documentation
-->

# [3.x](unreleased) - Unreleased

## ❗ BREAKING CHANGES ❗

### Reject subgraphs that link supergraph specs ([PR #10938](https://github.com/apollographql/router/pull/10938))

Subgraphs may only link the federation, link and connect specs, and must import
supported directives such as `@requiresScopes` or `@cost` through the federation
spec. Federation 2 composition warns about other `specs.apollo.dev` links with
`SUPERGRAPH_SPEC_LINKED_IN_SUBGRAPH`. Composition now rejects them with a
`SUPERGRAPH_SPEC_LINKED_IN_SUBGRAPH` error instead.

To migrate, replace the direct spec link with a federation spec import, e.g.
replace `@link(url: "https://specs.apollo.dev/requiresScopes/v0.1", import: ["@requiresScopes"])`
with `@link(url: "https://specs.apollo.dev/federation/v2.12", import: ["@requiresScopes"])`.

By [@dariuszkuc](https://github.com/dariuszkuc) in <https://github.com/apollographql/router/pull/10938>

### Add a minimum hint level to `CompositionOptions` ([PR #10962](https://github.com/apollographql/router/pull/10962))

`CompositionOptions` has a new `hint_level` field. `compose` drops hints below
this level from both successful and failed results. For example,
`HintLevel::Warn` filters out all `DEBUG` and `INFO` hints. The default is
`HintLevel::Debug`, which keeps every hint.

`HintLevel` now derives `Ord`, `Copy`, `Eq`, `Hash` and `Default`, and is
re-exported from `apollo_federation::composition`.

Code that builds `CompositionOptions` with a struct literal must set
`hint_level` or use `..Default::default()`.

By [@dariuszkuc](https://github.com/dariuszkuc) in <https://github.com/apollographql/router/pull/10962>

## 🚀 Features

### Support the GraphQL September 2026 specification ([PR #10981](https://github.com/apollographql/router/pull/10981))

Composition now uses `apollo-compiler` 2.0.0-beta.2, which implements the
GraphQL September 2026 specification.

- Directive definitions accept directives. Composition keeps `@deprecated` on
  composed directive definitions. Other directives applied to a directive
  definition are not composed, and composition emits a
  `DIRECTIVE_COMPOSITION_WARN` hint for each one.
- Operations may now contain empty selection sets, such as `product {}`. Field
  sets in `@key`, `@requires` and `@provides` still reject them, with
  `KEY_INVALID_FIELDS`, `REQUIRES_INVALID_FIELDS` and `PROVIDES_INVALID_FIELDS`
  respectively.

By [@tninesling](https://github.com/tninesling) in <https://github.com/apollographql/router/pull/10981>

### Add `@contact` as a federation directive in `federation/v2.16` ([PR #11042](https://github.com/apollographql/router/pull/11042))

Subgraphs can now import `@contact` from the federation spec instead of
defining it themselves:

```graphql
extend schema
  @link(url: "https://specs.apollo.dev/federation/v2.16", import: ["@key", "@contact"])
  @contact(
    name: "Accounts Team"
    url: "https://myteam.slack.com/archives/teams-chat-room-url"
    description: "send urgent issues to [#oncall](https://yourteam.slack.com/archives/oncall)"
  )
```

The directive is defined as
`directive @contact(name: String!, url: String, description: String) on SCHEMA`.
It is subgraph metadata only and is not included in the composed supergraph.
Subgraphs that already define `@contact` keep working, whether they import it
or not, as long as an imported definition matches.

By [@dariuszkuc](https://github.com/dariuszkuc) in <https://github.com/apollographql/router/pull/11042>

## 🐛 Fixes

### Report conflicting directive imports instead of an internal error ([PR #11121](https://github.com/apollographql/router/pull/11121))

When one subgraph imported a federation directive such as `@tag`, and another
imported a different spec directive under the same name, for example
`import: [{name: "@requiresScopes", as: "@tag"}]`, composition failed with an
internal error ("The https://specs.apollo.dev/requiresScopes/v0.1 specification
should have been added to the schema before this is called"). Composition now
reports the conflicting import as an `INVALID_LINK_DIRECTIVE_USAGE` error, as
the JavaScript composition does.

By [@dariuszkuc](https://github.com/dariuszkuc) in <https://github.com/apollographql/router/pull/11121>

### Reject circular `@requires` instead of overflowing the stack ([PR #11132](https://github.com/apollographql/router/pull/11132))

When `f @requires(fields: "g")` in one subgraph and `g @requires(fields: "f")`
in another, resolving either field's conditions asked for the other's, then for
its own again, until the stack overflowed and composition aborted. A
`@fromContext` selection that selects its own field did the same. The query
planner hit the same recursion for a supergraph that was not composed by Apollo
Federation, such as one written by hand, including cycles whose field sets use
`@include` or `@skip`.

A condition resolution that needs itself is now treated as unsatisfied.
Composition reports a `SATISFIABILITY_ERROR` for the circular fields, and the
query planner returns an error for operations that select them.

By [@dariuszkuc](https://github.com/dariuszkuc) in <https://github.com/apollographql/router/pull/11132>

### Limit the size of merged `@requiresScopes` and `@policy` requirements ([PR #11134](https://github.com/apollographql/router/pull/11134))

Composition combines `@requiresScopes` and `@policy` values by taking every
combination of their alternatives. This happens when a type is defined in
several subgraphs, when object requirements are copied to the interfaces the
object implements, and when checking the requirements of `@requires` and
`@fromContext` fields. The number of combinations multiplies with each value,
and removing redundant alternatives afterwards is quadratic in that number. Two
implementations of one interface with 200 single-policy alternatives each, about
4 KB of schema, took over 2 seconds to compose in a release build, and the time
grows much faster than the schema.

Composition now fails with a `DIRECTIVE_COMPOSITION_ERROR` when a
`@requiresScopes` or `@policy` value, or the result of combining values, could
have more than 1,000 alternatives or more than 10,000 scope or policy names in
total. Each value is counted as written, including redundant alternatives such
as `["a", "b"]` next to `["a"]`. Redundant alternatives are removed before
counting combinations, and alternatives that already contain an alternative from
the other side are kept without being combined, so overlapping requirements,
such as the same roles listed in several subgraphs, don't multiply.

By [@dariuszkuc](https://github.com/dariuszkuc) in <https://github.com/apollographql/router/pull/11134>

### Fix name collisions between subgraph and spec elements ([PR #11133](https://github.com/apollographql/router/pull/11133))

- A subgraph's own `@context(name: Int)` no longer makes composition panic when
  another subgraph imports `@context`.
- An executable directive such as `directive @inaccessible on FIELD` no longer
  removes the federation directive and its applications from the supergraph.
- Importing a federation type such as `Policy` or `FieldSet` no longer fails
  composition with an internal error when another subgraph defines its own type
  with that name. The imported type is not merged with it.
- A subgraph's own `@cacheTag` no longer fails composition with an internal error
  when another subgraph imports `@cacheTag`.

By [@dariuszkuc](https://github.com/dariuszkuc) in <https://github.com/apollographql/router/pull/11133>

# [2.x](unreleased) - Unreleased

## ❗ BREAKING CHANGES ❗

### Composition enforces default value validation per the GraphQL 2025 spec ([PR #10119](https://github.com/apollographql/router/pull/10119))

Composition now validates default values against their declared types, as
required by the GraphQL September 2025 specification. Subgraph schemas with
invalid defaults (e.g. `{}` for an input type with required fields) that
previously composed successfully will now produce composition errors.

By [@tninesling](https://github.com/tninesling) in <https://github.com/apollographql/router/pull/10119>

## 🚀 Features

### Warn when subgraphs link supergraph specs ([PR #10937](https://github.com/apollographql/router/pull/10937))

Subgraphs should only link the federation, link and connect specs, and import
supported directives such as `@requiresScopes` or `@cost` through the federation
spec. Linking a supergraph spec directly (e.g.
`@link(url: "https://specs.apollo.dev/requiresScopes/v0.1", import: ["@requiresScopes"])`)
still composes, but those links skip handling that federation imports get, such as
access control propagation and federation version gating, so the directives are
only partially applied to the supergraph.

Composition now raises a `SUPERGRAPH_SPEC_LINKED_IN_SUBGRAPH` warning for every
`specs.apollo.dev` link in a subgraph other than the federation, link and connect
specs. Federation 3 will reject these links.

By [@dariuszkuc](https://github.com/dariuszkuc) in <https://github.com/apollographql/router/pull/10937>

### Support `@oneOf` input object composition ([PR #10124](https://github.com/apollographql/router/pull/10124))

The `@oneOf` directive on input object types is now preserved during
composition. If any subgraph marks an input type with `@oneOf`, the
supergraph will include `@oneOf` on that type. Subgraphs are not
required to agree on whether `@oneOf` is present, but composition emits an
`INCONSISTENT_ONE_OF_INPUT_OBJECT` warning when they disagree.

Once any subgraph applies `@oneOf` to a type, the other subgraphs' uses of
that type must also satisfy the `@oneOf` rules: its fields must be nullable,
and default values of that type must specify exactly one non-null field.
Composition reports violations against the subgraph that declares them.

The supergraph doesn't record which subgraphs applied `@oneOf`, so
subgraphs extracted from it mark the type `@oneOf` in every subgraph that
defines it.

By [@tninesling](https://github.com/tninesling) in <https://github.com/apollographql/router/pull/10124>

## 🐛 Fixes

### Skip partial-definition hints for `@inaccessible` output elements ([PR #10888](https://github.com/apollographql/router/pull/10888))

Composition no longer emits `INCONSISTENT_OBJECT_VALUE_TYPE_FIELD`,
`INCONSISTENT_INTERFACE_VALUE_TYPE_FIELD`,
`INCONSISTENT_ENUM_VALUE_FOR_OUTPUT_ENUM`, or `INCONSISTENT_UNION_MEMBER` when
the element that only some subgraphs define is marked `@inaccessible`, either
directly or through its parent type. This lets you stage a new field, enum
value, or union member with `@inaccessible` without these hints.

By [@dariuszkuc](https://github.com/dariuszkuc) in <https://github.com/apollographql/router/pull/10888>
### Coerce and validate the values of `@requiresScopes` and `@policy`

Composition now applies GraphQL list input coercion to the `scopes` argument of `@requiresScopes` and the `policies` argument of `@policy`, and rejects scopes and policies that aren't strings.

Both arguments are lists of lists, and GraphQL accepts a single value in place of a list, so `"a"` and `["a", "b"]` are valid. Composition previously didn't coerce values that aren't lists of lists, with these results:

1. When composition didn't need to merge the value, it was written to the supergraph schema as it was, where the router ignored it.
2. When composition merged the value with a different one, the merged requirement was wrong. A single value was left out of it. A flat list emptied it, which also removed the requirements it was merged with. Composition merges values when:
   - A type or field has the directive in several subgraphs.
   - Implementations of an interface have the directive. The interface gets the merged requirement.
   - A field of an `@interfaceObject` type and the same field of an implementing type have the directive.
3. The transitive access control check for `@requires` and `@fromContext` treated the value as no requirement.

Each of these could result in unauthorized access to protected data.

Composition now coerces the value before using it: `"a"` becomes `[["a"]]`, and `["a", "b"]` becomes `[["a"], ["b"]]`, which requires `a` **OR** `b`. Because that's easy to misread, composition reports an `IMPLICITLY_COERCED_ACCESS_CONTROL_ARGUMENT` hint for each value it coerces. To avoid the hint, write the value as a list of lists.

Composition also now reports a `NON_STRING_AUTH_REQUIREMENT` error for a scope or policy that isn't a string, such as `[[admin]]`, `[[1]]`, or the extra level of lists in `[[["admin"]]]`. The router can only match strings, so such a requirement wasn't enforced as written.

**Schemas that composed before may now fail to compose or report this hint.** Besides `NON_STRING_AUTH_REQUIREMENT`, composition can now report `MISSING_TRANSITIVE_AUTH_REQUIREMENTS` where it previously missed a requirement.

**Recompose your supergraph to get the fix.** A router release with the matching fix enforces values that were written to the supergraph schema as they were, so it covers the first case above. The other two cases need recomposition.

By [@sachindshinde](https://github.com/sachindshinde)

### Error on fields provided by multiple `@interfaceObject`s ([PR #10323](https://github.com/apollographql/router/pull/10323))

When an implementation type is missing a field that several of its interfaces
provide through `@interfaceObject`, composition copied the definition from the
first interface in the `implements` clause. If the definitions differed, the
result depended on that order: one order composed, while the other failed with a
raw schema validation error. Even when composition succeeded, query planning
could resolve the field through an `@interfaceObject` whose field doesn't match
the copied definition.

Composition now reports an `INTERFACE_OBJECT_USAGE_ERROR` when a field of an
implementation type is provided through more than one `@interfaceObject`, even
if the definitions are identical. Supergraphs that relied on this now fail to
compose.

By [@dariuszkuc](https://github.com/dariuszkuc) in <https://github.com/apollographql/router/pull/10323>

## 🛠 Maintenance

### Composition errors print shape types in the newer `shape` notation ([PR #10118](https://github.com/apollographql/router/pull/10118))

Composition error messages that quote a shape now use the notation introduced by
`shape` 0.8: `List<T>` prints as `[...T]`, `Dict<T>` as `{...T}`, and a shape
carrying an error as `<type> (err "message")` rather than `Error<"message">`.

No validation outcome changes. Anything matching on the previous strings, such as
a test snapshot or a log query, needs updating.

By [@benjamn](https://github.com/benjamn) and [@tninesling](https://github.com/tninesling) in <https://github.com/apollographql/router/pull/10118>

### Connectors validation describes GraphQL types more precisely and stops losing selection errors ([PR #10233](https://github.com/apollographql/router/pull/10233))

Two changes to how connectors validation reasons about shapes, both of which
can change whether a schema composes.

**A connector selection whose mapping is invalid is now reported.** It could
previously pass validation silently, depending on whether the selection was
named:

```graphql
selection: "a: $->echo({x: 1})->first"   # reported nothing
selection: "$->echo({x: 1})->first"      # reported an error
```

Both forms now fail with `INVALID_SELECTION` and `Method ->first requires an
array or string input`. The mapping was always wrong; at runtime the arrow
passed its input through and reported the same message per request.

**A field whose type is a built-in scalar now carries that scalar's shape
rather than `Unknown`.** `ID` is `One<String, Int>`, `String` is `String`, and
a list keeps the nullability of both itself and its elements. Because
`Unknown` was compatible with everything, a mapping that fed one of these into
an incompatible position could validate clean and can now be rejected: an `ID`
no longer satisfies a `String` on the strength of saying nothing. Custom
scalars are still `Unknown`, which is correct, since the schema does not say
what JSON they carry.

Composition messages quoting such a shape now name the real type:

```
does not accept `One<{ val: One<String, null> }, null>`
```

where it previously said `{ val: Unknown }`. Anything matching on the old
strings, such as a test snapshot or a log query, needs updating.

By [@benjamn](https://github.com/benjamn) and [@tninesling](https://github.com/tninesling) in <https://github.com/apollographql/router/pull/10233>

# [2.19.0](https://crates.io/crates/apollo-federation/2.19.0) - 2026-10-22

## 🐛 Fixes

### Fix connector mappings misreading names that begin with a keyword or a number ([PR #10260](https://github.com/apollographql/router/pull/10260))

`JSONSelection` could stop reading a name partway through and treat the rest as a
separate selection:

- **Names beginning with `null`, `true`, or `false`.** `displayName: nullableName`
  parsed as `displayName: null ableName`, assigning `null` to `displayName` and
  adding a selection for `ableName`. In other positions, such as
  `$(nullField ?? "fallback")`, it failed with an opaque
  `nom::error::ErrorKind::Eof`.
- **Paths rooted at a number.** `alias: 1.foo` parsed as `alias: 1.0 foo`, and
  `$(1.foo)` failed to parse.

Bare keys like `nullableName` or `outer { nullableName }` were never affected.

A selection list also now rejects two items that abut with an identifier character
on each side and nothing between them, so input like `alias: 1b: 2` is an error
rather than two selections. Minified input like `{a{x}b}` still parses.

By [@benjamn](https://github.com/benjamn) in <https://github.com/apollographql/router/pull/10260>

### Cache sorted out-edges during query graph followup precompute ([PR #9690](https://github.com/apollographql/router/pull/9690))

During federated query graph construction, `precompute_non_trivial_followup_edges()`
called `out_edges()` once per edge, and each of those calls filtered and sorted a
fresh list of the tail node's outgoing edges. On connector-heavy supergraphs, where
many synthetic subgraphs share entity types and produce a dense cross-subgraph key
graph, the same lists were rebuilt over and over.

The filtered and sorted list is now computed once per tail node and reused. The
edge set and its order are unchanged. On a connector-expanded supergraph with 32
connectors, total allocation during router startup drops from 5.85 GB to 0.85 GB
and startup time drops from 40.8s to 31.7s.

By [@benjamn](https://github.com/benjamn) in <https://github.com/apollographql/router/pull/9690>

## 🛠 Maintenance

### Connectors are validated as part of subgraph validation ([PR #10035](https://github.com/apollographql/router/pull/10035))

Connectors validation used to run outside this crate, in `federation-rs`, which
wrapped the individual composition phases and interleaved connectors work between
them. It now runs inside `Subgraph::validate`, so `compose` owns the whole
pipeline and connectors validation cannot be skipped. Diagnostic codes are
unchanged.

By [@dariuszkuc](https://github.com/dariuszkuc) in <https://github.com/apollographql/router/pull/10035>

# [2.18.0](https://crates.io/crates/apollo-federation/2.18.0) - 2026-09-30

## 🐛 Fixes

### Fix `GROUP_SELECTION_IS_NOT_OBJECT` for union/interface fields in nested `@connect` selections ([PR #9990](https://github.com/apollographql/router/pull/9990))

Connectors validation rejected `->match` results assigned to union- or
interface-typed fields nested inside another object (e.g. `Stop.location:
StopLocation` where `StopLocation` is a union). The top-level validation path
already expanded abstract types to their concrete members, but the recursive
`walk_selection_with_shape` did not, causing a spurious
`GROUP_SELECTION_IS_NOT_OBJECT` error. The recursive path now mirrors the
top-level expansion for both union and interface types.

By [@tninesling](https://github.com/tninesling) in <https://github.com/apollographql/router/pull/9990>

### Upgrading federation 1 subgraphs no longer clones subgraph metadata once per type ([PR #9946](https://github.com/apollographql/router/pull/9946))

Composition constructs a schema upgrader as soon as **one** input subgraph is a
federation 1 schema. The upgrader indexes the object and interface types of every
subgraph in the composition — including the federation 2 subgraphs it will never
upgrade, because the upgrade rules have to look at what those subgraphs define —
and each index entry carried a full clone of the defining subgraph's
`SubgraphMetadata`. The index therefore cost the sum, over all subgraphs, of (that
subgraph's type count) × (that subgraph's own metadata size), and the great majority
of it was spent on behalf of subgraphs that are passed through untouched.

The index now records only where each type is defined. The schema and the metadata a
lookup needs are read from the subgraph the entry names, which the upgrader already
holds, so exactly one metadata value exists per subgraph instead of one per (type,
subgraph) pair. Composition output is unchanged.

On a generated fixture of 40 federation 2 subgraphs, each declaring 120 entity types
and 12 interfaces, beside a single 120-byte federation 1 subgraph, peak
requested-live heap across composition drops from 1.35 GB to 0.14 GB — a 9.3×
reduction. Composing those same 40 federation 2 subgraphs on their own — no
federation 1 subgraph, so no upgrader is built — peaks at 0.14 GB, which is the
measure of what the one small subgraph used to cost: it added 1.21 GB of peak heap
before this change, and adds 0.15 MB after it. The effect grows with the size and
number of the federation 2 subgraphs, since they are what the index was being built
over.

By [@martijnwalraven](https://github.com/martijnwalraven) in <https://github.com/apollographql/router/pull/9946>

### Reject `@external` fields on nested `@key` paths with cross-subgraph `@requires` ([PR #9832](https://github.com/apollographql/router/pull/9832))

When a subgraph declared a nested `@key` (e.g., `@key(fields: "id u { x }")`) where
fields along the key path were marked `@external`, and also had a `@requires` that
pulled data from a different subgraph, the query planner would fail at planning time
with an internal error. Composition passed without errors, so there was no warning
until the query failed at runtime.

Composition now catches this as a `SATISFIABILITY_ERROR`. To fix affected schemas,
replace `@external` with `@shareable` on key-path fields, which is the intended
Federation 2 pattern.

By [@tninesling](https://github.com/tninesling) in <https://github.com/apollographql/router/pull/9832>

### Process renamed root operation types in deterministic order ([PR #10396](https://github.com/apollographql/router/pull/10396))

Renamed root operation types were processed using `HashMap`, which led to
non-deterministic order. Re-generating the same supergraph schema could result in
semantically equivalent schemas with different type ordering. Renamed root
operation types are now processed in order using `IndexMap`.

By [@dariuszkuc](https://github.com/dariuszkuc) in <https://github.com/apollographql/router/pull/10396>

### Allow nested object literals in requestless connectors ([PR #10394](https://github.com/apollographql/router/pull/10394))

A `@connect` directive with no `http:` (a virtual connector) failed composition
with `REQUESTLESS_SELECTION_USES_REQUEST_DATA` when its selection contained a
nested object literal, such as `price: { amount: 1395, currencyCode: "USD" }`,
even though it reads nothing from a response. These selections now compose as
expected. Selections that do read the response body, like `price { amount }` or a
bare `$`, are still rejected.

By [@benjamn](https://github.com/benjamn) in <https://github.com/apollographql/router/pull/10394>

### Connector validation no longer rejects some `->` method calls that work at runtime ([PR #10286](https://github.com/apollographql/router/pull/10286))

Composition could reject connector expressions that succeed at runtime, such as
`$args.ids->map(@)->joinNotNull(",")`, because the shape checks for several `->`
methods were stricter than the methods themselves. Validation now only rejects a
method call when no possible value could make it succeed.

The same applies to `isSuccess`, which counts a missing or non-boolean value as
failure at runtime. Expressions like `$args.s?->eq("a")` or a `->match` without a
boolean fallback no longer fail composition. Only an `isSuccess` expression that
can never be a boolean, like `$.items->size`, is rejected.

By [@benjamn](https://github.com/benjamn) in <https://github.com/apollographql/router/pull/10286>

### Connector validation reports errors in `->` method arguments and accepts `null` array elements ([PR #10316](https://github.com/apollographql/router/pull/10316))

Composition now rejects expressions with an error inside most `->` method
arguments, like `$(true)->and($(1)->gt("x"))`, which always fail at runtime.
`->in`, `->contains` and `->joinNotNull` no longer reject array elements that are
`null` or have no value, which the runtime skips.

By [@benjamn](https://github.com/benjamn) in <https://github.com/apollographql/router/pull/10316>

### Fix connector mappings misreading names that begin with a keyword or a number ([PR #10260](https://github.com/apollographql/router/pull/10260))

`JSONSelection` could stop reading a name partway through and treat the rest as a
separate selection:

- **Names beginning with `null`, `true`, or `false`.** `displayName: nullableName`
  parsed as `displayName: null ableName`, assigning `null` to `displayName` and
  adding a selection for `ableName`. In other positions, such as
  `$(nullField ?? "fallback")`, it failed with an opaque
  `nom::error::ErrorKind::Eof`.
- **Paths rooted at a number.** `alias: 1.foo` parsed as `alias: 1.0 foo`, and
  `$(1.foo)` failed to parse.

Bare keys like `nullableName` or `outer { nullableName }` were never affected.

A selection list also now rejects two items that abut with an identifier character
on each side and nothing between them, so input like `alias: 1b: 2` is an error
rather than two selections. Minified input like `{a{x}b}` still parses.

By [@benjamn](https://github.com/benjamn) in <https://github.com/apollographql/router/pull/10260>

### Cache sorted out-edges during query graph followup precompute ([PR #9690](https://github.com/apollographql/router/pull/9690))

During federated query graph construction, `precompute_non_trivial_followup_edges()`
called `out_edges()` once per edge, and each of those calls filtered and sorted a
fresh list of the tail node's outgoing edges. On connector-heavy supergraphs, where
many synthetic subgraphs share entity types and produce a dense cross-subgraph key
graph, the same lists were rebuilt over and over.

The filtered and sorted list is now computed once per tail node and reused. The
edge set and its order are unchanged. On a connector-expanded supergraph with 32
connectors, total allocation during router startup drops from 5.85 GB to 0.85 GB
and startup time drops from 40.8s to 31.7s.

By [@benjamn](https://github.com/benjamn) in <https://github.com/apollographql/router/pull/9690>

### Reduce memory use and repeated work during query graph construction ([PR #10358](https://github.com/apollographql/router/pull/10358))

Dense federated query graphs, including connector-expanded schemas, could reserve
excessive memory and repeatedly filter identical outgoing edges during graph
construction, increasing the cost of schema composition.

Root-resolution and subgraph-entry transitions now reuse the final filtered
followups for each destination. Filtered key followup vectors grow with the
surviving edges instead of reserving space for every candidate. Transitions that
retain all candidates keep exact-size preallocation, avoiding excess capacity on
wide graphs. Followup edge membership and ordering are preserved.

By [@cgati](https://github.com/cgati) in <https://github.com/apollographql/router/pull/10358>

## 🛠 Maintenance

### Connectors are validated as part of subgraph validation ([PR #10035](https://github.com/apollographql/router/pull/10035))

Connectors validation used to run outside this crate, in `federation-rs`, which
wrapped the individual composition phases and interleaved connectors work between
them. It now runs inside `Subgraph::validate`, so `compose` owns the whole
pipeline and connectors validation cannot be skipped. Diagnostic codes are
unchanged.

By [@dariuszkuc](https://github.com/dariuszkuc) in <https://github.com/apollographql/router/pull/10035>

### Composition errors print shape types in the newer `shape` notation ([PR #10118](https://github.com/apollographql/router/pull/10118))

Composition error messages that quote a shape now use the notation introduced by
`shape` 0.8: `List<T>` prints as `[...T]`, `Dict<T>` as `{...T}`, and a shape
carrying an error as `<type> (err "message")` rather than `Error<"message">`.

No validation outcome changes. Anything matching on the previous strings, such as
a test snapshot or a log query, needs updating.

By [@benjamn](https://github.com/benjamn) and [@tninesling](https://github.com/tninesling) in <https://github.com/apollographql/router/pull/10118>

### Connectors validation describes GraphQL types more precisely and stops losing selection errors ([PR #10233](https://github.com/apollographql/router/pull/10233))

Two changes to how connectors validation reasons about shapes, both of which
can change whether a schema composes.

**A connector selection whose mapping is invalid is now reported.** It could
previously pass validation silently, depending on whether the selection was
named:

```graphql
selection: "a: $->echo({x: 1})->first"   # reported nothing
selection: "$->echo({x: 1})->first"      # reported an error
```

Both forms now fail with `INVALID_SELECTION` and `Method ->first requires an
array or string input`. The mapping was always wrong; at runtime the arrow
passed its input through and reported the same message per request.

**A field whose type is a built-in scalar now carries that scalar's shape
rather than `Unknown`.** `ID` is `One<String, Int>`, `String` is `String`, and
a list keeps the nullability of both itself and its elements. Because
`Unknown` was compatible with everything, a mapping that fed one of these into
an incompatible position could validate clean and can now be rejected: an `ID`
no longer satisfies a `String` on the strength of saying nothing. Custom
scalars are still `Unknown`, which is correct, since the schema does not say
what JSON they carry.

Composition messages quoting such a shape now name the real type:

```
does not accept `One<{ val: One<String, null> }, null>`
```

where it previously said `{ val: Unknown }`. Anything matching on the old
strings, such as a test snapshot or a log query, needs updating.

By [@benjamn](https://github.com/benjamn) and [@tninesling](https://github.com/tninesling) in <https://github.com/apollographql/router/pull/10233>

# [2.16.4](https://crates.io/crates/apollo-federation/2.16.4) - 2026-09-24

## 🚀 Features

### Add federation 3 compatibility shim for GraphQL 2025 spec `@deprecated` changes ([PR #10029](https://github.com/apollographql/router/pull/10029))

Composition now automatically upgrades federation 2 subgraph schemas for
compatibility with the GraphQL September 2025 spec (federation 3). Two
transformations are applied during the upgrade phase, with composition hints
emitted for each:

- `@deprecated(reason: null)` has its `reason` argument stripped, leaving a
  bare `@deprecated`, because `reason` became non-nullable in the 2025 spec.
- `@deprecated` on an implementing field whose interface field is not
  deprecated is removed, as this is disallowed by the 2025 spec.

By [@tninesling](https://github.com/tninesling) in <https://github.com/apollographql/router/pull/10029>

## 🐛 Fixes

### Deduplicate equivalent paths during satisfiability validation ([PR #10134](https://github.com/apollographql/router/pull/10134))

During satisfiability validation, advancing subgraph paths across a transition
can produce multiple options that share the same tail node, subgraph-entry
source, contexts, and runtime types. These equivalent options advance identically
from that point on, so keeping more than one exemplar per equivalence class only
multiplies work on every subsequent transition.

This change deduplicates such options after each transition, keeping one exemplar
per equivalence class. Trade-off: satisfiability error messages may omit some
subgraph bullets that would have appeared without dedup. The set of schemas that
pass or fail validation is unchanged.

By [@tninesling](https://github.com/tninesling) in <https://github.com/apollographql/router/pull/10134>

# [2.16.2](https://crates.io/crates/apollo-federation/2.16.2) - 2026-08-13

### Propagate directives from `@interfaceObject` fields to `@external` implementations ([PR #9831](https://github.com/apollographql/router/pull/9831))

When an implementation re-declares a field as `@external` (e.g. to reference it in `@requires`), the field's only resolvable definition lives on the abstracting `@interfaceObject`. Directives like `@tag` applied there were not being propagated to the implementation's copy in the supergraph.

During `add_interface_object_fields`, detect implementation fields where every `@join__field` is `external: true` and the field is provided by an `@interfaceObject`, then copy applicable directives onto the implementation field.

By [@dariuszkuc](https://github.com/dariuszkuc) in <https://github.com/apollographql/router/pull/9831>

### Fix composition field merging when subtyping ([PR #9751](https://github.com/apollographql/router/pull/9751))

When composition merges fields with different return types, it was previously allowing nullable types to be considered subtypes of non-null supertypes. The resulting supergraph schema could cause query plan execution to error if the subgraph returns null at runtime. This bug has been fixed, and composition will now appropriately error.

By [@sachindshinde](https://github.com/sachindshinde) in <https://github.com/apollographql/router/pull/9751>

### Skip `@requires` field set validation during fed v1 schema upgrade ([PR #9722](https://github.com/apollographql/router/pull/9722))

Updates `@requires` validation logic to allow type selection conditions in the field selections that are only valid
against the supergraph. `@requires` is now partially validated against subgraph schema during subgraph upgrade process
and fully validated against supergraph schema during the merge process.

By [@dariuszkuc](https://github.com/dariuszkuc) in <https://github.com/apollographql/router/pull/9722>

# [2.16.1](https://crates.io/crates/apollo-federation/2.16.1) - 2026-07-21

### Fix various issues in GraphQL value coercion and validation

The `coerce_value()` function in `compat.rs` has been rewritten to fix multiple bugs in how default values in schemas and operations are coerced and validated.

Bug fixes include:

- Invalid default values are now correctly reported as errors.
- Removed default value auto-expansion logic.
- Non-list value coercion is now only applied to operations.
- Fixed missing coercion edge cases to always reject null values applied to non-null types.
- Fixed validation of unknown fields in input object default values.
- Added missing enum value validations to ensure they are valid and are part of the enum definition.
- Adds missing validation for `@deprecated` on required arguments and input fields.

By [@sachindshinde](https://github.com/sachindshinde)

# [2.16.0](https://crates.io/crates/apollo-federation/2.16.0) - 2026-06-30

Adds support for Apollo Federation v2.15.

Composition is now written in Rust. No new directives or composition behavior were introduced. Your supergraphs are semantically equivalent to those built with the previous version. The main benefits are faster builds and significantly improved error messages.

Because the Rust implementation is more rigorous, composition now catches several categories of schema problems that were previously inconsistent or missing. If you upgrade and encounter new errors, the following sections explain what to fix.

#### New validations

##### Interfaces implementing `@interfaceObject` now fail explicitly

Federation doesn't support interfaces implementing `@interfaceObject` interfaces. If your schema uses this pattern, composition now reports `INTERFACE_OBJECT_USAGE_ERROR`.

##### Invalid `@override` labels are dropped

If an `@override` directive's `label` references a subgraph name that doesn't exist in your graph, composition now drops that label. Review your `@override` usage to ensure all labels are valid subgraph names.

##### Merged directives on `@external` fields are rejected

Applying a merged directive to an `@external` field now produces a `MERGED_DIRECTIVE_APPLICATION_ON_EXTERNAL` error. Review your `@external` field definitions.

##### Custom spec URLs can't use the Apollo domain

Custom specifications can no longer import from `https://specs.apollo.dev`. This prevents future conflicts with new Apollo specifications.

##### `@tag` validation runs during composition

`@tag` errors now surface during the main composition process so you can catch tag problems at build time.

##### Root type inference fix

Composition ensures that it only infers default root operation types (e.g. `Mutation`) if they aren't referenced by
other schema elements.

##### `FieldSet` arguments must be strings

The `_FieldSet` scalar no longer accepts non-string values through automatic coercion. Make sure all `fields` arguments on `@key`, `@requires`, and `@provides` directives use quoted strings.

#### Improved error messages

##### Hints are emitted on composition failure

The composition process now emits hints even when composition fails, giving you more context to diagnose what went wrong.

##### Default values are normalized to their correct types

If a field's default value is a coercible type (for example, an integer default on a `Float` field), composition normalizes it — for example, `weight: Float = 1` becomes `weight: Float = 1.0`.

##### Errors include line numbers and schema references

Error messages now include line numbers and point to the relevant parts of your schema, making it faster to locate and fix problems.
