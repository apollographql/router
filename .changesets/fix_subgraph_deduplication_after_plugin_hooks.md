### Deduplicate subgraph requests after plugin hooks run

When `traffic_shaping` query deduplication was enabled, the router decided whether two subgraph requests were the same before Rhai scripts, coprocessors, and native plugins had a chance to modify them. Changes those hooks made to the subgraph request's headers or body weren't considered, so requests that the hooks made different could be treated as identical and share a single subgraph response.

Deduplication now runs after subgraph request hooks, so it compares the request that the subgraph actually receives. Load shedding, rate limiting, and the rest of traffic shaping still run before any plugin hooks.

**If you use query deduplication together with Rhai scripts, coprocessors, or native plugins that modify subgraph requests, Apollo encourages you to upgrade.**

This changes how deduplicated requests behave for subgraphs that have deduplication enabled:

- **Plugin hooks:** Subgraph request and response hooks now run for every request instead of once per shared fetch. Coprocessors receive more calls.
- **Circuit breaker:** Each request joined to a shared fetch is recorded as its own sample. A failure shared by several joined requests now counts once per request, so the circuit can open sooner under load.
- **Timeout:** Each joined request has its own timeout instead of sharing one.
- **Backpressure buffer:** Each joined request takes its own buffer slot.

By [@inanna-apollo](https://github.com/inanna-apollo) and [@tninesling](https://github.com/tninesling)
