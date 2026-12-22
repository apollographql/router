### Fix composition of connectors that return only some members of a union

With connect `v0.4`, composition failed with an internal error (`Union type "Pet"'s member "Dog" does not refer to an existing object`) when a connector's `selection` mapped only some of the members of the union it returns. For example, this subgraph now composes:

```graphql
type Query {
  pet: Pet @connect(source: "json", http: { GET: "/pet" }, selection: "__typename: $('Cat') id")
  dog: Dog @connect(source: "json", http: { GET: "/dog" }, selection: "id")
}

type Cat {
  id: ID!
}

type Dog {
  id: ID!
}

union Pet = Cat | Dog
```

By [@dariuszkuc](https://github.com/dariuszkuc)
