### Stop copying the request pipeline for request checks that don't wait ([PR #10944](https://github.com/apollographql/router/pull/10944))

Several request checks copied the rest of the request pipeline on every request, even when they had nothing to wait for. They now pass the request on without the copy, which lowers CPU use per request.

On every request, this covers CSRF protection, client library validation, content negotiation, the landing page, the check that mutations use POST, automatic persisted queries (except requests that send only a hash) and sending each subgraph request. When configured, it also covers JWT authentication, `authorization.require_authentication`, `authorization.directives.reject_unauthorized`, demand control, `forbid_mutations`, `expose_query_plan`, the persisted query safelist, mutations under query deduplication, subscriptions, and file uploads for requests that aren't multipart.

No configuration change is needed.

By [@BrynCooke](https://github.com/BrynCooke) in https://github.com/apollographql/router/pull/10944
