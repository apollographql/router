### Stricter JWT checks ([#PR 10806](https://github.com/apollographql/router/pull/10806))

Two minor JWT strictness rules are now enforced:
- JWTs with a `crit` entry that the router doesn't recognize are now rejected, as required by the JWT spec. `crit` entries let clients specify that the Router _must_ support a certain field to accept the JWT.
- JWKSes with an empty `oct` key allow anyone to forge a token, so this is no longer allowed.

By [@goto-bus-stop](https://github.com/goto-bus-stop) in https://github.com/apollographql/router/pull/10806
