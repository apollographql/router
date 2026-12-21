### Recreate the Redis client pool when any one client in it stops ([PR #10840](https://github.com/apollographql/router/pull/10840))

When a Redis client pool had more than one client (`pool_size` > 1), the router recreated the pool only after **every** client in it had stopped. If one client used up its reconnect attempts (for example, during a long Redis Sentinel failover) and the others reconnected, the pool kept sending that client its share of commands. Those commands timed out and, once the client's command buffer filled, failed with `Backpressure` errors ("Max in-flight commands reached.") until the router restarted.

The router now recreates the pool as soon as any one of its clients stops. Any pool with `pool_size` above 1 was affected. That includes the response cache even if you didn't change its config, because its `pool_size` defaults to 5. The APQ, query planner and entity caches default to `pool_size: 1` and were affected only if it was raised.

By [@jeffutter](https://github.com/jeffutter) in <https://github.com/apollographql/router/pull/10840>
