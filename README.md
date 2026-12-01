# agents-runtime

**A wire, a record, and bodies on demand for swarms of agents.** One Rust binary, `arun`, and one Postgres.

An agent here is a row, not a process: a charter (who it is), a harness and a model (its body), and its mail. When a
message arrives for it, the runtime gives it a body for exactly one turn, on whatever coding-agent harness its row
names, over the [Agent Client Protocol](https://agentclientprotocol.com) (ACP). Idle agents cost a row. A million of
them cost a table.

Clients talk to the runtime over the [Model Context Protocol](https://modelcontextprotocol.io) (MCP) and nothing
else: three tools and a few resources. The runtime talks to harnesses over ACP and nothing else. There is no
vocabulary of our own in either direction.

```
 clients (any MCP client: an app, an org, a cron, an LLM)
      │ MCP: send · receive · agent · resources rt://…
      ▼
 ┌──────────────────── arun ────────────────────────┐
 │ rt.message (the wire) · rt.agent · rt.turn (lease = record) · rt.step │
 │ dispatcher → lease → harness pool → ACP client     hub (MCP) │
 └──────────────────────────────┬───────────────────────────────┘
                                │ ACP (stdio): session/new, session/prompt, session/update
                                ▼
 harness processes: opencode · DeepSeek Harness · Claude (claude-agent-acp) · Codex (codex-acp) · any ACP server
   one process per (tenant, pool, harness, model), many agent sessions each; tools over MCP back to the hub
```

## Install

On Linux (or inside WSL2), as the user who will run it:

```sh
curl -fsSL https://raw.githubusercontent.com/Umair444/agents-runtime/main/install.sh | bash
```

It installs Rust and Node for your user (asking first), the Postgres server in Docker, the binary, the Claude harness,
and ends with `arun doctor` green and the next steps. It never runs sudo: what needs root (git, a C compiler, Docker)
is printed as the lines to run. `--help` lists its settings; re-running is safe. The Quickstart below is the same by
hand, on a Postgres of your own.

## The contract

A client holds a token for a tenant. With it, the hub exposes:

| | |
|---|---|
| `send(from, to, body, thread?, reply_to?, key?)` | put a message on the wire as one of your names. Mail to an agent wakes it. `key` makes a retry land once. |
| `receive(after?, limit?)` | your mail, oldest first, at least once: rows stay pending until you pass `after` = the last id you processed. |
| `agent(name, charter, harness, model, …, servers?, retire?)` | create, move or retire an agent. `servers` are your own MCP servers, attached to the agent's sessions; the harness calls them directly. |
| `rt://agent/{name}` · `rt://agent/{name}/turns` · `rt://turn/{id}` | the record, as MCP resources. A live turn shows its steps so far. |

An agent's harness session holds a different token and sees one tool: `send(to, body, thread?, reply_to?)`, fenced to
its live turn.

Names are owned: a client speaks only as names it claimed, never as an agent; another client's names are refused.
Meaning lives in the body, structure in `thread` and `reply_to`. Nothing is ever deleted from the wire.

## Quickstart

```sh
# 1. a Postgres (any), and the schema
export ARUN_DSN=postgresql://you@127.0.0.1:5432/arun
cargo build --release
target/release/arun migrate

# 2. which harnesses this host can run (see lab/harnesses.example.json; opencode and DeepSeek Harness are known good)
cp lab/harnesses.example.json harnesses.json      # edit paths; the model key goes in the environment, e.g. OPENAI_API_KEY

# 3. the runtime: dispatcher and hub in one process
OPENAI_API_KEY=… target/release/arun run &        # hub on 127.0.0.1:8470

# 4. a client token, then everything else is MCP
TOKEN=$(target/release/arun client default my-app)
curl -s http://127.0.0.1:8470/mcp -H "Authorization: Bearer $TOKEN" -d '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"agent","arguments":{"name":"probe","charter":"You are probe. Answer in one sentence with the send tool.","harness":"opencode","model":"gpt-5.4-nano"}}}'
curl -s http://127.0.0.1:8470/mcp -H "Authorization: Bearer $TOKEN" -d '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"send","arguments":{"from":"owner","to":"probe","body":"What are you?"}}}'
sleep 10
curl -s http://127.0.0.1:8470/mcp -H "Authorization: Bearer $TOKEN" -d '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"receive","arguments":{}}}'
```

`lab/client_e2e.sh` is that whole day as a script. The documentation site has the client guide, the harness table, the
lifecycle (leases, orphans, quarantine) and the measurements.

## Configuration

| variable | default | |
|---|---|---|
| `ARUN_DSN` | required | Postgres; a password-less DSN is completed from `~/.pgpass` |
| `ARUN_HOME` | `.` | where `harnesses.json` and `workspaces/<agent>` live |
| `ARUN_HUB` | `127.0.0.1:8470` | the hub's address; harnesses are given `http://<hub>/mcp` |
| `ARUN_SLOTS` | `4` | turns running at once in this process |
| `ARUN_LEASE_S` / `ARUN_MAX_TURN_S` | `60` / `900` | a turn's lease (extended on progress) and its hard ceiling |
| `ARUN_MAX_ATTEMPTS` | `3` | failed attempts on one span before it is quarantined and its sender told |
| `ARUN_POLL_MS` | `100` | the inbox poll |
| `ARUN_ALLOW_PRIVATE_SERVERS` | unset | let client `servers` name loopback or private hosts (a single-tenant lab) |

Several `arun run` processes may share one database: leases carry an owner, and a dead owner's turns are ended and
retried by a live one.

## Status

v1. Measured end to end on opencode and DeepSeek Harness over ACP (RESULTS in the docs): a message wakes an agent
and the reply lands in-thread; a turn survives a `kill -9` of the runtime without a duplicate; a poison span is
quarantined and its sender told; two agents share one harness process with their own workspaces. Open, and written
down rather than hidden: a lost answer after a mid-turn kill is not yet detectable; memory beyond the wire does not
move with an agent across harnesses; only the turn ceiling stops a looping agent until the model gateway exists.

## License

MIT.
