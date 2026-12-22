### Parse nested connector selections in linear time ([PR #11135](https://github.com/apollographql/router/pull/11135))

The parser for `@connect(selection:)` parsed some nested `{ ... }` bodies, dropped the result and parsed them again, so parsing time doubled with each level of nesting. A selection of a few hundred bytes could keep a CPU busy for seconds or longer, both during composition and when the router loaded a supergraph that uses connectors.

Each nesting level is now parsed once. Which selections are accepted is unchanged.

By [@dariuszkuc](https://github.com/dariuszkuc) in https://github.com/apollographql/router/pull/11135
