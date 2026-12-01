### Use less CPU per request in the request pipeline ([PR #PULL_NUMBER](https://github.com/apollographql/router/pull/PULL_NUMBER))

Router 3.x pre-releases spent noticeably more CPU on each request than router 2.x, because handling a request repeatedly copied large parts of the router's request pipeline. The router now shares that pipeline between requests instead of copying it, so each request uses less CPU.

No configuration change is needed.

By [@BrynCooke](https://github.com/BrynCooke) in https://github.com/apollographql/router/pull/PULL_NUMBER
