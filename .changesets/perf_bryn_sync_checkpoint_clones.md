### Stop copying the request pipeline for synchronous request checks ([PR #10944](https://github.com/apollographql/router/pull/10944))

Several checks that decide whether a request may continue copied the rest of the request pipeline on every request, even though they never wait on anything. They now pass the request on without the copy, as in router 2.x. This covers CSRF protection, client library validation, content negotiation and the landing page, which run on every request, and JWT authentication, `authorization.require_authentication`, `authorization.directives.reject_unauthorized`, demand control, `forbid_mutations`, `expose_query_plan`, file uploads and subscriptions when configured. This lowers CPU use per request.

No configuration change is needed.

By [@BrynCooke](https://github.com/BrynCooke) in https://github.com/apollographql/router/pull/10944
