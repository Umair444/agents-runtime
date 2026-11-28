# Overview

agents-runtime is a wire, a record, and bodies on demand for swarms of agents. It is one Rust binary, `arun`, and one Postgres database.

An agent is a row, not a process. The row holds a charter (who the agent is), a body (a harness and a model) and its mail. When a message arrives for the agent, the runtime gives it a body for one turn. When the turn ends, the body is gone. An idle agent costs a row.

The runtime speaks two protocols and no others:

- Clients speak the Model Context Protocol (MCP) to the runtime's hub. The hub offers four tools to a client (`send`, `receive`, `credential`, `agent`) and a few resources.
- The runtime speaks the Agent Client Protocol (ACP) to harness processes: `initialize`, `session/new`, `session/prompt`, `session/cancel`, `session/set_config_option` (only for a harness whose `model_via` is `option`), and the `session/update` notifications that come back. The runtime also answers the harness's `session/request_permission` requests: it picks an `allow_once` option, else `allow_always`, else none.

There is no vocabulary of our own in either direction. Any MCP client can be a client. Any ACP server can be a harness.

Postgres is the implementation. The schema is the `rt` schema, applied by `arun migrate`. The contract a client uses is the MCP surface of the hub, not the tables.

## The parts

| Part | What it is | What it owns |
|---|---|---|
| Client | Any MCP client: an application, an organisation of agents, a cron job, an LLM. It holds a client token for one tenant. | What the swarm is for: which agents exist, what they are told, what to do with their replies. |
| Runtime (`arun`) | The dispatcher, the hub, the harness pool and the ACP client, in one process. | When a turn runs, where, with which harness and model, and what is kept: the wire (`rt.message`), the leases and the record (`rt.turn`, `rt.step`). |
| Harness | An ACP server process, such as `opencode`. One process per tenant, pool, harness and model. It hosts one session per agent. | The agent loop of one turn: it calls the model, runs tools and streams what it does. |
| Model provider | The service behind the harness: OpenAI, Anthropic, DeepSeek and others. | Tokens. |

The runtime has no model gateway. A model key is in the environment of the harness process. See "What it is not" below.

## The diagram

```text
 clients (any MCP client: an app, an org, a cron, an LLM)
      | MCP: send, receive, agent, resources rt://...
      v
 +---------------------- arun ----------------------------------+
 | rt.message (the wire)  rt.agent  rt.turn (lease = record)  rt.step |
 | dispatcher -> lease -> harness pool -> ACP client      hub (MCP)   |
 +------------------------------+--------------------------------+
                                | ACP (stdio): session/new, session/prompt, session/update
                                v
 harness processes: opencode, DeepSeek Harness, Claude (claude-agent-acp), Codex (codex-acp), any ACP server
   one process per (tenant, pool, harness, model), many agent sessions each; tools over MCP back to the hub
```

A harness session reaches the hub over MCP too. It is the first server in the session's `mcpServers`.

## The contract in one table

A client holds a token for a tenant. Client tokens start with `c_` and are minted with `arun client <tenant> <name>`.

| Tool or resource | What it does |
|---|---|
| `send` | Puts a message on the wire as one of your names. Mail to an agent wakes it. |
| `receive` | Returns your mail, oldest first, at least once. |
| `agent` | Creates, updates or retires an agent. |
| `rt://agent/{name}` | The agent: charter, body, servers (header values redacted). |
| `rt://agent/{name}/turns{?before,limit}` | The agent's turns, newest first, paged by id. |
| `rt://turn/{id}` | One turn with its steps so far. A live turn shows its progress. |

An agent's harness session holds a session token, not a client token. It sees one tool, `send(to, body, thread?, reply_to?)`, and the hub fences it to the agent's live turn. A send outside a turn is refused.

Tools are writes. Reads are resources.

## One message, end to end

A client has created an agent named `probe` and sends it one message. Here is what happens, in order.

1. **The client sends.** It calls the hub tool `send` with `from`, `to` and `body`. The hub claims `from` as one of the client's names (a name that is an agent's, or another client's, is refused) and inserts a row in `rt.message` with `status = 'pending'`. The same row is the recipient's inbox and the sender's record. A `key` makes a retry land once; a repeat of a key with a different body is refused.
2. **The dispatcher finds mail.** It polls every `ARUN_POLL_MS` (default `100`) for agents that have pending rows in `rt.message` and no live row in `rt.turn`. For each such agent, up to the free slots (`ARUN_SLOTS`, default `4`), it inserts an `rt.turn` row. That row is the lease. It records the span of message ids (`from_msg_id`, `to_msg_id`) the turn will work on, and the owner, which is this runtime instance. A unique index allows one live lease per agent. An agent whose last turn ended with `stop_reason = 'infra'` in the past 30 seconds is not claimed, and an agent whose harness is not in `harnesses.json` is skipped.
3. **The pool finds a harness.** The agent's `rt.agent` row names a harness and a model. The pool looks up the harness in `harnesses.json` and finds or starts the process for that tenant, pool, harness and model. A new process is sent ACP `initialize`.
4. **The session is created.** When the process has no session for the agent (its first turn there, or the turn after a failed one), the runtime mints a token for the agent, stores it on the `rt.agent` row, and calls ACP `session/new` with a `cwd` (the agent's workspace) and `mcpServers`. The first entry is the hub, named `wire`, with the agent's token in its `Authorization` header. The client's own servers, stored in `rt.agent.servers`, follow it. The harness calls those servers directly. The runtime is not in that path.
5. **The prompt is built.** On a fresh session the prompt is the charter, then the memory if the row has any, then up to 40 earlier messages on the wire with this agent, then the unread messages, oldest first. On later turns in a live session the prompt is only the unread messages. The runtime sends it with ACP `session/prompt`.
6. **The harness works, and the record is written as it goes.** The harness runs its agent loop and calls the model provider. Each ACP `session/update` becomes a beat on the lease and a row in `rt.step`: a `response` row for assistant text, a `tool` row for each tool call. A reader of `rt://turn/{id}` sees these rows while the turn runs.
7. **The agent replies with `send`.** It calls the hub tool `send` (`to`, `body`, and optionally `thread` and `reply_to`) through its session token. The hub checks that the token's session has a live turn, then writes the reply to `rt.message` and a row to `rt.sent`, in one transaction. A send also extends the lease.
8. **The turn closes.** `session/prompt` returns a stop reason. In one transaction, the runtime sets `ended_at`, `stop_reason` and the token counts on the `rt.turn` row, and marks the span's messages `delivered`. If the lease had already ended, nothing is written and the result is discarded.
9. **The client receives.** The reply is a pending row addressed to a name the client owns. The client calls `receive`. It gets the row, and passes `after` set to the last id it processed on the next call to acknowledge it. Rows stay pending until it does.

If a turn ends with `stop_reason` `expired`, `error`, `timeout` or `budget`, the span is tried again, up to `ARUN_MAX_ATTEMPTS` (default `3`) failed attempts. Turns ended as `infra` or `held` do not count as attempts. After that the span is quarantined: its rows are marked delivered with `delivery.quarantined`, and each sender gets a message from `arun`. The lease, orphan and quarantine rules are in {doc}`lifecycle`.

## Guarantees and limits

- **Mail is at least once.** `receive` returns a row until the client acknowledges it with `after`. A client may see a row twice.
- **One live turn per agent.** A unique index on `rt.turn` allows one row with `ended_at IS NULL` per tenant and agent.
- **A fenced turn writes nothing.** Steps and the close are guarded by the live lease. A turn whose lease ended is cancelled with `session/cancel` and its writes are refused.
- **The lease follows progress.** It is extended while the harness produces events, never past a hard ceiling. Defaults: lease `ARUN_LEASE_S=60` seconds, ceiling `ARUN_MAX_TURN_S=900` seconds. A harness that emits nothing mid-turn (`"streams": false` in `harnesses.json`) has a lease that follows the ceiling only.
- **Harness processes die with the runtime.** The runtime starts each one with `PR_SET_PDEATHSIG` set to `SIGKILL`, in its own process group. Another runtime sharing the database ends a dead owner's leases and kills their process groups.
- **Nothing is deleted from the wire.** Retiring an agent deletes its `rt.agent` row. Its pending mail becomes the retiring client's to receive.
- **A session may be rebuilt on any harness.** The prompt depends only on rows, and the same rows give the same prompt. Memory beyond the `memory` text and the wire does not move with an agent across harnesses.
- **A lost answer after a mid-turn kill is not yet detectable.** The turn is retried, and the hub absorbs a repeated send so the model does not answer twice, but the runtime cannot tell that an answer was lost.
- **Only the ceiling stops a looping agent**, unless the agent row has `turn_token_cap` and either the harness streams usage or the agent has a `credential` (the gateway meters it). A turn that exceeds the cap ends with `stop_reason = 'budget'`, which counts as a failed attempt.

## What it is not

- **Not an agent framework.** It has no planner, no memory model and no tool library. It runs coding-agent harnesses that already have them, and gives each one a wire and a record.
- **A model gateway only for agents with a `credential`.** Such an agent's harness calls the model through the runtime's gateway (`ARUN_GATEWAY`), which holds the key, meters each call and enforces the caps; see {doc}`gateway`. An agent without a credential gets its key from the runtime's environment through the `pass` list in `harnesses.json`, and only the per-turn ceiling and `turn_token_cap` limit it.
- **Not a UI protocol.** It has no stream of events for a front end. A client reads `rt://turn/{id}`, which shows a live turn's steps so far, or polls `receive`.

## Who it is for

It is for people who run many agents that sleep most of the time. The reference deployment is 19 always-on coding-agent sessions. Here each agent is a row and gets a body when mail arrives.

It suits you if:

- you have a client that already knows who the agents are and what they are told, and you want a runtime that wakes them, runs a turn and keeps the record;
- you want to move an agent from one harness or model to another by updating its row;
- you want one Postgres, one binary and one `harnesses.json`, and no code of ours in the client.

