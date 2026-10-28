### Retire pooled connections after a maximum age ([PR #TBD](https://github.com/apollographql/router/pull/TBD))

The router only resolves a subgraph's hostname when it opens a new connection, and the connection pool only closes connections that sit idle.  A busy connection—and an HTTP/2 connection is almost always busy—used to stay open until the server closed it, so a DNS change (for example, a global load balancer failing over to another data center) never reached it.  The only way to pick up the new address was to restart or reload the router.

The router now stops reusing a connection once it reaches `connection_max_age`, which defaults to 5 minutes.  Requests already in flight on it finish normally, and the next request opens a new connection, which resolves DNS again.  Each connection's limit is jittered down by up to 20% so connections opened together aren't all replaced together.

This is a change in behavior: expect one reconnect per pooled connection every 5 minutes or so.  To keep the old behavior for a subgraph whose connections are expensive to set up, set it to `null`:

```yaml
traffic_shaping:
  all:
    connection_max_age: 5m # the default
  subgraphs:
    inventory:
      connection_max_age: null # opt out
```

It's also available under `connector` and on the coprocessor `client` block.  `0` is rejected; use `null` to turn it off.

By [@abernix](https://github.com/abernix) in https://github.com/apollographql/router/pull/TBD
