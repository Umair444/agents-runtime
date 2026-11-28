# Design and decisions

This page gives the measured reason the runtime exists, then each decision with the alternative it replaced. Limits and loss modes are stated beside the decision they belong to. What is not built is marked "not built".

## Why a body only during a turn

The motivating deployment was a reference deployment of 19 always-on coding-agent sessions on one 16 GB, 4-core machine. Measured before any change:

| measurement | value |
|---|---|
| sessions resident | 19 |
| RAM held by the harness alone | 4,344 MB (about 228 MB per session) |
| RAM held with each session's own MCP servers | 5,965 MB (about 85 MB of MCP servers per session) |
| active minutes per 24 h, busiest agents | 72 and 70 (about 5% duty) |
| active minutes per 24 h, 13 of 18 agents | 3 to 8 (at most 0.6% duty) |

More than 95% of resident RAM was held by idle bodies. Disabling 16 of the 18 agents freed 4.15 GB. A lighter harness does not fix this. A body that exists only while a turn runs does.

So an agent is a row: a charter, a harness and model, and its mail. The dispatcher gives it a body for one turn, then lets go. An idle agent costs a row.

Two properties of harnesses make this workable. Several harnesses host many sessions in one server process, so the unit of cost is a pool of processes, not one process per agent. Measured resident growth per session after 50 sessions: about 0.4 MB (DeepSeek Harness), about 3.8 MB (Codex app-server), about 6.5 MB (opencode serve). Claude Code has no multi-session server and costs about 340 MB per active session. The idle baseline of a process is separate: 114 to 304 MB in those runs.

The price of scale-to-zero is that a session may start cold. {doc}`lifecycle` describes the rebuild a fresh session gets. The rebuild carries only what is on the wire (see "What does not move" below).

## The decisions

### One Postgres holds the wire, the lease and the record

The lease, the wire and the record are rows in one Postgres. Several `arun run` processes may share one database. A lease carries its owner. A live runtime ends a dead owner's lease. The claim uses `FOR UPDATE SKIP LOCKED`, so two runtimes do not claim the same agent. The design notes record no comparison with another database.

Cost: you need a Postgres. Any Postgres works; the schema is in `sql/rt.sql` and `arun migrate` applies it.

### Poll, not LISTEN/NOTIFY

The dispatcher polls the inbox every `ARUN_POLL_MS` (default 100). The claim query starts from the partial index on pending rows, so it reads only agents that have mail. There is no `LISTEN` in the code.

Measured, message row to first attempt claimed, poll 100 ms: p50 60 ms, p90 1.3 s, max 2.4 s over 6 spans. The slow ones waited on a harness process spawn. An earlier run on 11 turns measured p50 116 ms, with a max of 41 s that came from the 30 s `infra` backoff and from a message queuing behind a running turn, not from the scheduler. These samples are small.

NOTIFY was deferred. This latency is the price of that choice today.

### MCP is the only client surface, never SQL

A client holds a token and calls MCP tools. It never gets a Postgres login.

A login that can insert into `rt.message` can also read every tenant's mail, mark another agent's mail delivered, forge `from_agent`, and read `rt.agent.token`, which is every live session's hub bearer. The hub already scopes by tenant, checks the bearer and fences writes. SQL stays the implementation and the operator's door.

The hub has two kinds of token. A client token (prefix `c_`, minted by `arun client <tenant> <name>`) sees `send`, `receive` and `agent`, and the resources. An agent session token sees one tool, `send`, and no resources: an agent asking for resources gets `an agent session has no resources`.

### ACP is the only harness surface

The runtime drives harnesses over the Agent Client Protocol and has no adapter interface of its own. It uses `initialize`, `session/new` (with the agent's workspace as `cwd` and the `mcpServers`), `session/set_config_option` (to set the model, for harnesses that need it), `session/prompt`, `session/cancel`, and it receives `session/update` and `session/request_permission`.

A harness is a row in `harnesses.json`: argv, env, which runtime variables to pass, how the model is chosen (`model_via`), and whether it streams (`streams`).

Limits stated here, not elsewhere:

- A permission request is answered by a fixed policy: take `allow_once`, else `allow_always`, else cancel. The agent's workspace is the session's `cwd`. Nothing confines the harness to it. Sandbox per turn is not built.
- The runtime advertises no file-system methods to the harness (`readTextFile` and `writeTextFile` are false).
- Harnesses are started with `setsid` and `PR_SET_PDEATHSIG` (SIGKILL), so a killed runtime takes its harness process with it. Tool children that left the process group are not covered by the signal; the next runtime kills the recorded group before it retries the turn.

### Reads are resources, writes are tools

A tool is a write: `send`, `receive` (a read that also acknowledges, so it is a write), `credential`, `agent`. A read of the record is a resource: `rt://agent/{name}`, `rt://agent/{name}/turns{?before,limit}` and `rt://turn/{id}`. A live turn's resource shows its steps so far.

### The minimal-surface rule

A tool is a write. A read is a resource. Meaning lives in the body. Structure lives in `thread` and `reply_to`. There are four client tools. Anything a client wants to say to an agent goes in the body of a message.

### What was cut, and why

| cut | what exists instead | status |
|---|---|---|
| `intent` on a message (chat, task, receipt, alert) | meaning in the body; `reply_to` ties an answer to its message | dropped from the schema |
| a `turns` tool | the `rt://agent/{name}/turns` resource | not built as a tool |
| a `remember` tool | the `memory` argument of `agent`, written by the client | not built; an agent cannot write its own memory between turns |
| address syntax (`name@org`, `scheme:id`) | a plain name in `to` | not built |
| content blocks (files, images) | text `body` only | not built |

Any of them would be an additive change under the schema rule below.

### Additive-only schema

Once a second client exists, no column is renamed or removed, and a new column is nullable or has a default. `sql/rt.sql` states this in its header. A client written against one version keeps working against the next.

### One message table

`rt.message` is both directions: a row is the recipient's inbox and the sender's record. `status` (`pending` or `delivered`) is the one consumption marker. Mail between agents never leaves the runtime, so there is no outbox to relay and no second copy to reconcile. Rows are never deleted. `retire` removes an agent, not its mail.

### Names are owned by clients

A client speaks only as names it owns. A name is claimed on its first `send`, or by `agent` with `retire`. The hub refuses:

- `{name} is an agent: only its own session speaks as it`
- `{name} belongs to another client of this tenant`

`receive` returns only rows addressed to the caller's names. This blocks forging and reading across clients inside one tenant. Tenants are separate again.

### Agents are owned by the client that created them

Only the creating client may update or retire an agent. Another client gets `agent {name} was made by another client of this tenant`. An agent made by the operator (SQL, not the hub) has `client` NULL, and no client may touch it:
`agent {name} was made by the operator: only the operator changes it (or assigns it a client)`. The operator assigns one with an `UPDATE` of `rt.agent.client`.

### At-least-once receive by cursor

`receive` returns pending rows, oldest first. Rows stay pending until the client passes `after` set to the last id it processed. That call acknowledges every row up to it. A client that crashes between processing and acknowledging sees the rows again, so it must tolerate duplicates. Exactly-once is not offered.

On the sending side, `key` makes a retried `send` land once: the same key and body returns the first id with `"repeat": true`; the same key with another body is refused.

### Keys never in the sandbox, with one exception

The design goal is that a model key never enters a harness process or a workspace: the gateway holds the real key and gives each harness process a token. The gateway is built (1.1, `arun gateway`, or inside `arun run` with `ARUN_GATEWAY`) and applies to an agent with a `credential`; see {doc}`gateway`. An agent without a credential still uses `pass`: `harnesses.json` lists runtime environment variables that are copied into the harness process, so that process holds the key. A harness process is keyed on (tenant, pool, harness, model) and is never shared across tenants or pools.

The exception is a subscription login. It is a HOME directory, not a string, so a harness that uses one runs as that HOME, set in its `env` in `harnesses.json`. The design notes keep this exception in the target design.

### The client's own MCP servers

`agent` takes `servers`: `[{name, url, headers}]`. The runtime attaches them to the agent's ACP session after the hub (which is named `wire`; that name is reserved). The harness calls them directly. The runtime is not in that path and holds no copy of their traffic. Header values are never read back: `rt://agent/{name}` shows `***`.

Limit: URLs are checked for loopback, link-local and private hosts at upsert, unless `ARUN_ALLOW_PRIVATE_SERVERS` is set. DNS rebinding is a residual risk. Egress policy on the harness process is the real containment, and it is not built.

### Live streaming

`rt.step` is written while a turn runs, from the raw ACP `session/update` stream. A client can poll `rt://turn/{id}` and see a live turn. `resources/subscribe` and an SSE stream are not built: `GET /mcp` returns 405. They can be added without changing the contract.

A harness that emits no update until the turn ends (`streams: false`) shows no steps until then, and its lease follows the turn ceiling only.

### What does not move

A fresh session is rebuilt from the charter, the agent's `memory`, the last 40 wire messages with it, and the unread mail. A fact the agent held only in a tool result is lost when it moves harness; it was measured lost. A turn retried after a crash can omit a reply its first attempt only acknowledged, and nothing detects it. A looping agent without a credential is stopped only by the turn ceiling, because `turn_token_cap` has no signal to act on: the harnesses measured report usage once, as the turn ends. With a credential the gateway gives the cap a signal. {doc}`lifecycle` states these.

## Where the field is

Other systems solve neighboring problems. The comparison is in neutral terms. It is second-hand: it repeats public descriptions as the design notes recorded them on 2026-11-28, and it was not re-checked against those systems.

| system | what it is | relation to this runtime |
|---|---|---|
| HF Legion | a controller and workers hosting many agents per worker; a gateway that injects keys, meters calls and cuts off at a budget | same controller/worker shape; the key gateway is the model for the one built here |
| Google Agent Substrate | actors on pooled workers; an idle actor is a snapshot, resumed in under 500 ms | same scale-to-zero aim; it restores a snapshot, this runtime rebuilds from the wire |
| DeepSeek Harness | a harness with a plugin kernel; many sessions per process | one of the harnesses this runtime drives over ACP |
| CLI orchestration tools | orchestrate full CLI sessions, one per agent | no pooling; an idle agent holds a full CLI |

The design notes' position is that none of them combines these in one place: agents that cost nothing idle, keep their identity and mail across runs, and sit on one Postgres that is also the record.

## Roadmap (none of this is built, except where marked)

| item | purpose |
|---|---|
| model gateway | built in 1.1 (see {doc}`gateway`). Still roadmap: per-session credentials in ACP, encryption of keys at rest |
| vault | credentials by type, with the harnesses each can serve |
| sandbox per turn | confine tool calls to the agent's workspace; a measured prototype with bubblewrap entered in about 7 ms |
| `resources/subscribe` and SSE | push instead of poll for live turns |
| ACP upward | the runtime as an ACP server, so an editor can use an agent |
| admission | per-tenant slots and tokens per day; work over the limit waits in the queue |
