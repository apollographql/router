### Measure the time spent receiving request bodies ([PR #PULL_NUMBER](https://github.com/apollographql/router/pull/PULL_NUMBER))

The router span and `apollo.router.overhead` start as soon as the request headers arrive, but the request body is streamed and read later by the first stage that needs it, such as a `RouterRequest` coprocessor stage, a Rhai script, or GraphQL request parsing. When a client sends its body slowly, the router waits for it, and that wait was reported as router overhead with no way to tell it apart from router processing. The existing debug-level `receive_body` span didn't help either: it was only created for bodies sent without a `Content-Length` that no earlier stage had read, so it never appeared with a `RouterRequest` coprocessor.

The router now measures this wait whichever stage reads the body first:

- A new `apollo.router.request.body.receive.duration` histogram, from the first read of the body until its last byte is received:

  ```yaml title="router.yaml"
  telemetry:
    instrumentation:
      instruments:
        router:
          apollo.router.request.body.receive.duration: true
  ```

- A new `receive_body` span, child of the `router` span, with `http.request.body.size` and `apollo.router.request.body.scheduling_delay_ns` attributes. The scheduling delay is the part of the wait where the body data was already available but the router's async runtime hadn't resumed reading it yet, which helps tell a slow client apart from CPU pressure on the router:

  ```yaml title="router.yaml"
  telemetry:
    instrumentation:
      spans:
        router:
          receive_body: true
  ```

- A new `request_body_receive_duration` router selector, to use the value in custom instruments, events, or span attributes.

`apollo.router.overhead` is unchanged and still includes this time.

By [@jhrldev](https://github.com/jhrldev) in https://github.com/apollographql/router/pull/PULL_NUMBER
