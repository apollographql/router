### Fix composition of connectors that return an object without returning the interfaces it implements

With connect `v0.4`, composition failed with an internal error (`Object type "Product"'s implements "Node" does not refer to an existing interface`) when a connector returned an object type that implements an interface, unless the same connector also returned that interface. For example, this subgraph now composes:

```graphql
type Query {
  products: [Product] @connect(source: "json", http: { GET: "/products" }, selection: "id name")
}

interface Node {
  id: ID!
}

type Product implements Node {
  id: ID!
  name: String
}
```

By [@dariuszkuc](https://github.com/dariuszkuc)
