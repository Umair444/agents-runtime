# agents-runtime

**A wire, a record, and bodies on demand for swarms of agents.** One Rust binary, `arun`, and one Postgres.

An agent is a row: a charter, a harness and a model, and its mail. When a message arrives for it, the runtime gives it
a body for one turn on the coding-agent harness its row names, over the Agent Client Protocol, and takes the body back
when the turn ends. Clients speak MCP to the runtime; the runtime speaks ACP to harnesses; there is no vocabulary of
our own in either direction.

```{toctree}
:maxdepth: 2
:caption: Understand

overview
design
```

```{toctree}
:maxdepth: 2
:caption: Use it as a client

contract
client-guide
wire
agents
keep
live
```

```{toctree}
:maxdepth: 2
:caption: Run it

operations
gateway
harnesses
lifecycle
record
```

```{toctree}
:maxdepth: 1
:caption: Project

measurements
```

- Source: <https://github.com/Umair444/agents-runtime>
- The contract in one screen: {doc}`contract`
- A client's whole day, with curl: {doc}`client-guide`
