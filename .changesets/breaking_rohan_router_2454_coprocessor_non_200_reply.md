### Coprocessor replies with a status other than 200 fail the request ([PR #PULL_NUMBER](https://github.com/apollographql/router/pull/PULL_NUMBER))

The router now treats a coprocessor reply with any HTTP status other than `200` as a failed coprocessor call, at every stage. The client request fails as it does when the coprocessor times out or returns a body that isn't valid JSON, and the router logs an error such as ``Coprocessor returned the wrong HTTP status: expected `200 OK` found `401 Unauthorized` ``.

Previously the router read the reply body whatever its status. Because every coprocessor request already contains `"control": "continue"`, a coprocessor that rejected a request with, for example, a `401` and echoed its input back was read as letting the request continue.

You need to act if your coprocessor replies with a status other than `200` on success, such as `201`: change it to reply with `200`. To stop a client request, keep replying with `200` and set `control` to `{ "break": <status> }`, as [the coprocessor documentation](https://www.apollographql.com/docs/graphos/routing/customization/coprocessor#terminating-a-client-request) describes.

By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/PULL_NUMBER
