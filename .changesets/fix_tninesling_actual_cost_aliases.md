### Count aliased fields in a response's actual cost

Demand control's actual cost looked for each field's data under the field's name. A field with an alias has its data under the alias, so aliased fields in a client response, and in a subgraph response to an aliased entity fetch, added nothing to the actual cost. Each field's data is now read under its alias when it has one.

By [@tninesling](https://github.com/tninesling) in https://github.com/apollographql/router/pull/10963
