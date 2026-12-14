### Send subgraph batches only to matching destinations and count query plan batches apart

Subgraph batching (`batching.subgraph`) changes in three ways:

- Requests share a batch only when they go to the same URL with the same headers. A plugin that changes one request's URL or headers no longer has the change dropped for the batch's first request.
- A batch response with one answer per request is split, whatever its status. Otherwise, an error status, a body that isn't JSON, or a body without `data` goes to each request whole, so each reports it as it would on its own. A response that holds data but not one answer per request still fails each request as malformed.
- `apollo.router.operations.batching` and `apollo.router.operations.batching.size` for batches sent to a subgraph have a `source` attribute: `client` for a client's batch, `query_plan` for fetches of one query plan sent together.

By [@tninesling](https://github.com/tninesling) in https://github.com/apollographql/router/pull/11014
