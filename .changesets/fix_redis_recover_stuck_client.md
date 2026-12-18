### The router replaces a Redis client that stops processing commands

A Redis client could fail every cache command until the router restarted, while Redis itself stayed healthy. Each command failed with `Backpressure` ("Max in-flight commands reached.") or timed out. The client's connection task stayed alive but stopped taking commands from its queue. The router replaced a client only when its connection task exited. It never replaced this one.

The router's Redis heartbeat PINGs every client every 10 seconds. It now checks the results. When a connected client refuses six PINGs in a row because its queue is full, or doesn't answer them, the router replaces that client's pool. That takes about a minute. The router logs a warning when it happens: `Redis client is not processing commands; recreating its client pool`. The next cache command starts the rebuild and fails with the existing `client pool being recreated after connection interrupt` error.

Dropping a Redis client pool, during a rebuild or a configuration reload, now also ends its connection tasks. A stuck client no longer keeps running in the background.

This fix isn't backported to 2.10.x. That line doesn't have the client recreation this fix builds on.

By [@te-agql](https://github.com/te-agql) in https://github.com/apollographql/router/pull/PULL_NUMBER
