### Update apollo-compiler to 1.33.2 ([PR #11035](https://github.com/apollographql/router/pull/11035))

This picks up the following fixes from [apollo-compiler 1.33.2](https://github.com/apollographql/apollo-rs/releases/tag/apollo-compiler%401.33.2):

- `limits.introspection_max_depth` now counts fragments that are spread more than once, so an introspection query written with fragments hits the same depth limit as the same query written inline.
- Validation errors inside a fragment are reported once, instead of once for every operation in the document that spreads the fragment.
- Validating schemas with long chains of input object types is faster.

By [@tninesling](https://github.com/tninesling) in https://github.com/apollographql/router/pull/11035
