### Enforce `max_root_fields` on root fields selected through fragments

The `limits.max_root_fields` operation limit now counts root fields selected through inline and named fragments, as documented.

Previously, only root fields selected directly in the operation were counted. Root fields wrapped in an inline fragment (`... { a b c }`) or a named fragment spread (`...RootFields`) were ignored, so an operation could select any number of root fields without exceeding the limit. Such operations are now rejected with `MAX_ROOT_FIELDS_LIMIT` like any other operation over the limit.

Root fields are counted by response name: each alias counts separately, while a field selected more than once under the same name, for example directly and again through a fragment, counts once. The `max_depth`, `max_height`, and `max_aliases` limits are unchanged.

For example, the operation `{ a ...F } fragment F on Query { a b c }` used to report a `root_fields` count of `1`. It now reports `3`, because `a` is counted once.

By [@TylerBloom](https://github.com/TylerBloom) and [@inanna-apollo](https://github.com/inanna-apollo)
