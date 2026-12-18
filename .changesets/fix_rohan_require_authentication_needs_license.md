### `authorization.require_authentication` needs a license that includes Authorization

A router configured with `authorization.require_authentication: true` now refuses to start unless its license includes the Authorization feature, and the error names `authorization.require_authentication`. A configuration or license reload that breaks this rule is refused too, and the router keeps serving its current configuration, which still rejects requests without a token.

Before, a license whose feature list omitted Authorization made the router skip the setting with a warning and answer requests that carried no token. Licenses issued today have no feature list and allow every feature, so licensed routers keep working. A router running without a license (not connected to GraphOS) that sets `require_authentication: true` no longer starts: remove the setting, or connect the router to a graph whose license includes Authorization. Router 3.x already behaves this way.

By [@rohan-b99](https://github.com/rohan-b99) in https://github.com/apollographql/router/pull/11130
