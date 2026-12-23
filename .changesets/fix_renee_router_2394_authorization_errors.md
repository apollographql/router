### Fix stale `authorization.directives.errors` configuration with distributed caching ([PR #10920](https://github.com/apollographql/router/pull/10920))

When using distributed query plan caching, a change to `authorization.directives.errors` could previously not take effect for query plans that were already cached.
Now, this configuration value is not cached and always takes effect immediately.

This only affected the reporting configuration for authorization. Security-critical configuration was not affected by this bug.

By [@goto-bus-stop](https://github.com/goto-bus-stop) in https://github.com/apollographql/router/pull/10920