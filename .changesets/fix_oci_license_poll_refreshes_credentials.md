### The OCI license poller picks up refreshed registry credentials ([PR #10790](https://github.com/apollographql/router/pull/10790))

The license polling loop built its registry credential and OCI client once, at startup, and reused both for the life of the process. A registry whose docker credential helper hands out short-lived tokens (a GCP Artifact Registry mirror's one-hour access token, an ECR twelve-hour token) would authenticate the first fetches and then fail every poll once that first token expired: the token exchange failed silently, the request went out anonymous, and the registry returned 401 every 30 seconds. The router kept serving on the license it already had, but a long-lived process could never renew it and eventually reached the license's warn and halt dates. Schema fetches were unaffected because they already build a fresh credential and client on every call.

The credential and client are now rebuilt on every poll, so a refreshed credential from the helper is actually used.

By [@samaanghani](https://github.com/samaanghani) in https://github.com/apollographql/router/pull/10790
