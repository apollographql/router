### Lower CPU use for header processing on subgraph and connector calls ([PR #10950](https://github.com/apollographql/router/pull/10950))

Subgraph and connector calls spend much less CPU on header processing. For a large request, a call to a subgraph or connector source with no header rules, or with rules that don't read the request body, now takes under 1 µs for headers, down from about 12 µs for a subgraph and 17 µs for a connector. An `insert` rule that takes its value from the request body (`path`) still reads the body on every call, so calls that use one save much less.

By [@BrynCooke](https://github.com/BrynCooke) in https://github.com/apollographql/router/pull/10950
