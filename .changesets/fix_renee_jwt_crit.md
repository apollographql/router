### Stricter JWT checks ([PR #10806](https://github.com/apollographql/router/pull/10806))

Two minor JWT strictness rules are now enforced:
- A JWT with a `crit` entry that the router doesn't recognize is now rejected, as required by the JWT spec. `crit` entries let clients specify that the router _must_ support a certain field to accept the JWT.
- Any JWK that the router cannot use to create a decoding key is now ignored on startup with an error log. In particular a JWK with key type `oct` and an empty `k` value was previously allowed, but is now discarded.

By [@goto-bus-stop](https://github.com/goto-bus-stop) in https://github.com/apollographql/router/pull/10806
