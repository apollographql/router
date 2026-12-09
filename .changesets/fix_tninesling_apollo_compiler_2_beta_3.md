### Update apollo-compiler to 2.0.0-beta.3 ([PR #11037](https://github.com/apollographql/router/pull/11037))

This picks up the following fixes from [apollo-compiler 2.0.0-beta.3](https://github.com/apollographql/apollo-rs/releases/tag/apollo-compiler%402.0.0-beta.3):

- `limits.introspection_max_depth` now counts fragments that are spread more than once, so an introspection query written with fragments hits the same depth limit as the same query written inline.
- Validation errors inside a fragment are reported once, instead of once for every operation in the document that spreads the fragment.
- Parsing and validation are faster.

By [@tninesling](https://github.com/tninesling) in https://github.com/apollographql/router/pull/11037
