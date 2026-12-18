### Fix authorization plugin handling of named fragments on union members

Updates the auth plugin to correctly enforce access control requirements on union members selected through named fragments.

When a union member was protected by `@authenticated`, `@requiresScopes`, or `@policy`, the auth plugin correctly filtered it when selected through an inline fragment, but not when selected through a named fragment. In that case the original, unfiltered query was planned and executed, which could result in unauthorized access to protected data.

The auth plugin now filters these selections the same way as the equivalent inline fragments. Unauthorized selections are removed from the query, and the response contains an `UNAUTHORIZED_FIELD_OR_TYPE` error (or the request is rejected when `reject_unauthorized` is enabled).

By [@tninesling](https://github.com/tninesling) and [@inanna-malick](https://github.com/inanna-malick)
