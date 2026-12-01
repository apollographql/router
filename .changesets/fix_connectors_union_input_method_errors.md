### Connector validation keeps errors from every member of a union method input

When a `->` method is applied to a value that could have several shapes, like
the result of `->match`, validation checks the method against each one and
combines the results. Combining them could drop an error found for one of them
when its result was subsumed by another's, so composition accepted expressions
that report an error at runtime:

```graphql
$args.kind->match(["a", true], [@, "x"])->ifThen(true, false)
```

Here `->ifThen` is applied to `"x"`, which is not a boolean. The error was
dropped because the two results, `true` and `false`, combine to `Bool`.
Composition now rejects this expression, just as it already rejected
`$args.kind->match(["a", true], [@, "x"])->ifThen("a", "b")`.

By [@benjamn](https://github.com/benjamn) in https://github.com/apollographql/router/pull/9970
