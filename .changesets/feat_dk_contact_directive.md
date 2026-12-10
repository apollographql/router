### Add `@contact` as a federation directive in `federation/v2.16`

Subgraphs can now import `@contact` from the federation spec instead of defining it themselves:

```graphql
extend schema
  @link(url: "https://specs.apollo.dev/federation/v2.16", import: ["@key", "@contact"])
  @contact(
    name: "Accounts Team"
    url: "https://myteam.slack.com/archives/teams-chat-room-url"
    description: "send urgent issues to [#oncall](https://yourteam.slack.com/archives/oncall)"
  )
```

The directive is defined as `directive @contact(name: String!, url: String, description: String) on SCHEMA`. It is subgraph metadata only and is not included in the composed supergraph. Subgraphs that already define `@contact` keep working, whether they import it or not, as long as an imported definition matches.

By [@dariuszkuc](https://github.com/dariuszkuc) in https://github.com/apollographql/router/pull/11042
