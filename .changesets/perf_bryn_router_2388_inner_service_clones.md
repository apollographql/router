### Stop copying the request pipeline in stages that don't need it ([PR #10912](https://github.com/apollographql/router/pull/10912), [PR #10944](https://github.com/apollographql/router/pull/10944))

Several stages of the router's request handling copied the rest of the request pipeline on every request, then discarded the copy. They now skip the copy when they don't need it. Authorization, usage reporting, license enforcement, the persisted query safelist and the check that mutations use POST never need it. The others copy only for the requests that do, such as subscriptions, multipart file uploads, batched requests, automatic persisted queries (APQ) requests that send only a hash, calls to subgraphs with APQ enabled, and queries under query deduplication.

No configuration change is needed.

By [@BrynCooke](https://github.com/BrynCooke) in https://github.com/apollographql/router/pull/10912 and https://github.com/apollographql/router/pull/10944
