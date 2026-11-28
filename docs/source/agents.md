# Agents

An agent is a row in `rt.agent`. It is data, never a process. The row says who the agent is (charter, memory) and which body it gets (harness, model, credential, pool). A body is a harness process; the runtime starts one when the agent has mail and a turn to run.

## The row

```sql
CREATE TABLE rt.agent (
  tenant         text NOT NULL DEFAULT 'default',
  name           text NOT NULL,
  charter        text NOT NULL,
  memory         text,
  harness        text NOT NULL,
  model          text NOT NULL,
  credential     text NOT NULL DEFAULT '',
  pool           text NOT NULL DEFAULT 'shared',
  token          text,
  session_id     text,
  turn_token_cap bigint,
  servers        jsonb,
  client         text,
  created_at     timestamptz NOT NULL DEFAULT now(),
  PRIMARY KEY (tenant, name)
);
```

| column | meaning |
|---|---|
| `tenant` | The tenant the agent lives in. Part of the key. A client sees only its own tenant. |
| `name` | The agent's wire name. The `agent` tool refuses a name containing `/` or whitespace. |
| `charter` | Who the agent is. Text on the row, never a path. |
| `memory` | Text, optional. Put into the prompt of a fresh session after the charter. |
| `harness` | A key of `harnesses.json`. |
| `model` | The model name passed to that harness. |
| `credential` | Default `''`. Names an `rt.credential` of the same tenant. A non-empty value puts the agent's process in gateway mode. See below. |
| `pool` | Default `shared`. Harness processes are shared only within a pool. |
| `token`, `session_id` | The hub bearer of the live session and that session's id. |
| `turn_token_cap` | Per-turn cap on input plus output tokens, or NULL. Enforced by the gateway and the heartbeat. |
| `servers` | The client's own MCP servers for this agent. |
| `client` | The client that created the agent. NULL means the operator made it. |
| `created_at` | Creation time. |

New columns are additive only: a column is never renamed or removed, and a new one is nullable or defaulted.

### charter and memory

Both are text on the row. A client without a filesystem can still create an agent. The charter comes first in the prompt of a fresh session. The memory follows it in a `<memory>` block, only if the column is not NULL.

Who writes `memory`: today only the client, through the `agent` tool, or the operator, through SQL. The agent has no tool to write it. A fact the agent learns during a turn cannot reach `memory` unless the client puts it there. This is open. Not built: a hub tool the agent calls to append to its own memory.

### credential and pool

`pool` names a group of harness processes. The runtime keeps one harness process per tenant, pool, harness, model and credential. Two agents with the same five values share one process, each with its own session and workspace. Agents in different pools never share a process. Give each sensitive agent its own pool.

`credential` is empty or the name of a row in `rt.credential` (see {doc}`gateway`). The two cases:

- Empty. The old path. The harness process gets its secrets from the `pass` list of its entry in `harnesses.json`: runtime environment variables copied in at spawn. The process holds the key.
- Non-empty. Gateway mode. The key stays in `rt.credential`. The process gets no `pass` keys. It gets a gateway token (prefix `g_`, shape `g_…`) and an ephemeral home, both made when the process is spawned. The harness's `gateway` mapping points it at the gateway, and its `gateway_files` are written into the home with mode 0600. The token is recorded in `rt.gateway_token` with its owner and in `rt.proc`. When the process is dropped, the token is revoked, the `rt.proc` row is deleted and the home is removed.

The process key is tenant, pool, harness, model and credential. Two agents share a process only if all five match. The credential is part of the key, so agents bound to different credentials never share a process, whatever their pool.

An agent with a credential waits when its harness has no `gateway` mapping in `harnesses.json`, or when the runtime runs without `ARUN_GATEWAY`. Its mail stays `pending`. The dispatcher logs this once per agent, harness and credential, not once per poll:

```text
dispatch: <agent>: credential '<credential>' needs a gateway and a harness with a gateway mapping; its mail waits
```

The log line is kept in memory. A runtime restart logs it again.

Binding rules, checked by the `agent` tool whenever it is given a `credential` (a refused call replies with `refused: ` before the text):

| input | result |
|---|---|
| no such credential in the tenant | `credential <name>: no such credential in your tenant` |
| credential stored by another client | `credential <name> belongs to another client of this tenant` |
| credential stored by the operator and not shared | `credential <name> was stored by the operator and is not shared` |

A client binds its own credentials. Any client of the tenant binds a credential the operator stored as `shared`. A client stores a credential with the `credential` tool, the operator with `arun credential`. The tool cannot set `credential` back to `''`: an empty or blank argument is treated as omitted. Use SQL. The binding is checked when the agent is created or updated, not when the dispatcher runs.

### token and session_id

The hub token of an agent session is a bearer the harness presents on the `wire` MCP server. The runtime mints it when it creates a session for the agent, not before. It writes the new token to `token` and sets `session_id` to NULL, opens the session, then records the session id. Each new session rotates the token.

A `send` with that token is fenced to the pair `(token, session_id)`. The hub accepts it only while a live turn of the agent carries that same `session_id`. Otherwise it answers:

```text
no live turn for this session: a send outside a turn, or after its lease ended, is refused
```

An agent session sees one tool, `send`, and no resources. See {doc}`wire`.

### turn_token_cap

`turn_token_cap` caps input plus output tokens of one turn. NULL means only the turn ceiling (`ARUN_MAX_TURN_S`, default 900 seconds) stops the turn. Two checks enforce it. Past the cap, the turn ends with `stop_reason = 'budget'`. A `budget` stop counts as an attempt on the span, so a span that keeps hitting the cap is quarantined after `ARUN_MAX_ATTEMPTS` attempts.

| check | where | signal |
|---|---|---|
| gateway | before each model call | `rt.turn.spent`, the tokens the gateway attributed to the turn. At `spent >= cap` the call is refused with 402 and recorded in `rt.call`. |
| heartbeat | every beat of the live turn | `rt.turn.spent > cap` fences the turn. A 250 ms check also compares the tokens the harness streamed so far with the cap. |

An attempt whose turn was refused with a 402 for the turn cap ends as `budget`, whatever else went wrong, and its error text names the refused calls. An attempt refused only for the credential's daily cap ends as `held`: it does not count as an attempt, the error text says the mail waits, and the agent is not claimed again for 10 minutes.

Limits:

- The gateway attributes a call to a turn only when exactly one live turn runs in the calling process. With two or more, the call is recorded as `shared` and is not counted in `spent`, and the per-turn cap does not apply to it. A call made with no live turn is not attributed either.
- The check is before the call. A call that starts under the cap may end over it. The last call's tokens count after it returns. The gateway refuses at `>=`; the heartbeat fences at `>`.
- An agent without a credential has no gateway. Its cap rests on the streamed-usage check alone. Both tested harnesses, opencode and DeepSeek Harness, report usage once, as the turn ends, so that check has no signal before then. A looping agent without a credential is stopped by the ceiling only.
- A credential also has `daily_token_cap`, per UTC day, shared by every agent that uses it. At the cap the gateway answers 402, recorded in `rt.call` with `note = 'daily_cap'`. The daily check applies to every call, attributed or not. See {doc}`gateway`.

### servers

`servers` is the client's own MCP servers for the agent. The harness calls them directly. The runtime is not in that path.

Shape, as stored and as sent to the `agent` tool:

```json
[{"name": "wallet-app", "url": "https://app.example/mcp", "headers": {"Authorization": "Bearer x"}}]
```

When a session is created, the runtime builds the ACP `mcpServers` list. The hub comes first, as `wire`, with the agent's own token. Then come the client's servers, with `headers` converted from an object to ACP's list of `{name, value}`:

```json
[{"type": "http", "name": "wallet-app", "url": "https://app.example/mcp",
  "headers": [{"name": "Authorization", "value": "Bearer x"}]}]
```

Entries without a name or url are dropped. A server named `wire` is skipped.

A change to `servers` ends the agent's current session. The same holds for a change to `harness`, `model`, `credential` or `pool`. The `agent` tool sets `session_id` to NULL in the same update. The pool drops any session the row does not name, and the next turn opens a new one, rebuilt from the row and the wire. A change to `charter`, `memory` or `turn_token_cap` alone keeps the session. Until 1.1 a servers update was ignored by a live session.

Checks, made by the `agent` tool when it stores `servers`. A refused call replies with `refused: ` before the text, and the result carries `isError`. The texts below are the part after it.

| input | result |
|---|---|
| not an array | `servers must be an array` |
| entry without a name | `each server needs a name` |
| name `wire` | `the server name 'wire' is the hub's` |
| entry without a url | `each server needs a url` |
| url not `http://` or `https://` | `<name>: url must be http(s)://host[:port]/path` |
| `headers` not an object of strings | `<name>: headers must be an object of strings` |
| host does not resolve | `<name>: <host>: <resolver error>` |
| host resolves to a loopback, link-local or private address | `<name>: <host> resolves to a loopback, link-local or private address; the operator must allow that (ARUN_ALLOW_PRIVATE_SERVERS=1)` |

The private-host check is off when the operator sets `ARUN_ALLOW_PRIVATE_SERVERS` to any non-empty value. Use that only on a single-tenant lab.

Limits, stated as guarantees:

- Header values are secrets. A read of `rt://agent/{name}` returns `servers` with every header value replaced by `***`. Names and urls are returned.
- The hub resolves the hostname when it stores `servers`. The harness resolves it again when it connects. A host that resolves to a public address at the check and to a private one at connect is not caught. This is DNS rebinding, a residual risk. The real containment is an egress policy on the harness process, which the runtime does not provide.
- A turn that failed with `expired`, `error`, `timeout` or `budget` is run again, up to `ARUN_MAX_ATTEMPTS` (default 3). The runtime does not suppress a repeated call to a client server. Make calls to your servers safe to repeat.

### client

`client` is the owner. Only that client may update or retire the agent. Another client gets `agent <name> was made by another client of this tenant`. An agent created by the operator through SQL has `client` NULL. A client that tries to change it gets `agent <name> was made by the operator: only the operator changes it (or assigns it a client)`. The operator assigns an owner with:

```sql
UPDATE rt.agent SET client = 'my-app' WHERE tenant = 'default' AND name = 'probe';
```

A client may not create an agent whose name belongs to another client (`<name> belongs to another client of this tenant`). If the name is the creating client's own, it moves from `rt.client_name` to `rt.agent`.

## Create

Call the `agent` tool with a client token. A new agent needs `charter`, `harness` and `model`, or the call fails with `a new agent needs charter, harness and model`.

| argument | type | notes |
|---|---|---|
| `name` | string | required |
| `charter` | string | required on create |
| `harness` | string | required on create |
| `model` | string | required on create |
| `credential` | string | default `''`; a name from `rt.credential`, see above |
| `pool` | string | default `shared` |
| `memory` | string | optional |
| `servers` | array | `[{name, url, headers}]` |
| `turn_token_cap` | integer | optional |
| `retire` | boolean | `true` removes the agent |

The reply is `{"name": …, "created": true}`. A second call with the same name updates the agent and replies `created: false`. On update, an omitted field keeps its value. There is no way to set an optional field back to NULL through the tool; use SQL.

The agent starts when mail arrives for it. Creating it starts no process. The harness name must be a key in `harnesses.json`. If it is not, the dispatcher logs `dispatch: <agent>: no harness '<name>' configured here; its mail waits for a runtime that has it` once per tenant, agent and harness, and the mail stays pending.

Read an agent with the resource `rt://agent/{name}`. It returns name, charter, memory, harness, model, pool, `turn_token_cap`, redacted `servers`, `created_at` and `has_session`. It does not return `token`, `session_id`, `credential` or `client`. The `credential` tool is write-only: no tool or resource returns the secret.

## Move to another harness

Moving an agent is an update of its row. The charter stays.

```json
{"name": "agent", "arguments": {"name": "probe", "harness": "dsh", "model": "some-model"}}
```

or in SQL:

```sql
UPDATE rt.agent SET harness = 'dsh', model = 'some-model' WHERE tenant = 'default' AND name = 'probe';
```

The update ends the current session. The next turn runs in a process keyed by the new harness and model. The agent has no session there, so the runtime creates one and rebuilds the agent from the row and the wire. One prompt, in this order:

1. `<charter>`
2. `<memory>`, if set
3. `<history>`: the last 40 messages on the wire to or from the agent, in either direction, oldest first, taken from before the unread span
4. a short instruction: you are the agent, reply only with `send`
5. `<wire>`: the unread messages

The same rows give the same prompt on any harness. Later turns in the same session carry only the `<wire>` block.

What moves: the charter, the memory text, the last 40 wire messages, and the files in the workspace.

What does not move: anything the agent learned only through a tool result. Measured: an agent read a nonce from a file, kept it in mind, and was moved from opencode to DeepSeek Harness. The new session, rebuilt from the wire, answered `unknown`. The result is LOST. The harness's own session store is a cache, not state, and the rebuild never reads it. The workaround today is to have the agent send, or write to its workspace, what it needs to keep. Not built: rebuilding from the agent's recent steps.

A message older than the last 40 is not in the rebuild either.

## Retire

Call `agent` with `retire: true`.

```json
{"name": "agent", "arguments": {"name": "probe", "retire": true}}
```

The reply is `{"name": …, "retired": <bool>, "pending_mail_now_yours": <n>}`. `retired` is `true` when a row was deleted. In one transaction the runtime:

- deletes the `rt.agent` row;
- records the name in `rt.client_name` as the retiring client's;
- counts the messages to that name still `pending`.

The name is now the client's. Those pending messages are receivable with `receive`. Nothing wakes for them.

A turn that is running when the agent is retired finishes on its own. Closing a turn does not need the agent row. But a `send` is checked against the agent row, so once the row is gone the token matches nothing and a further `send` from that turn is refused.

Retire is permanent for the row. History stays on the wire, in `rt.turn` and in `rt.step`. To bring the name back, create the agent again.

## Workspaces

Each agent has one stable directory: `ARUN_WORKSPACES/<name>`. The default is `workspaces` under `ARUN_HOME`, made absolute at start-up. The runtime creates it on the agent's first turn. It is the ACP `session/new` `cwd` for the agent's sessions, so the harness runs file tools there.

The path never changes between turns, between sessions or between harnesses. This matters for cost. The working directory is part of the cached prompt. Measured on Claude Code: a random directory per wake re-cached 13,440 prompt tokens each time. The same directory every wake re-cached 0 after the first. Other harnesses were not measured for this.

The workspace is not a sandbox. The runtime sets the directory and nothing more. It does not restrict a harness's tools to it.

## What is not built

- A tool for an agent to write its own `memory`.
- Rebuilding a session from the agent's tool results.
- A turn cap for an agent without a credential on a harness that reports usage only at the end of the turn.
- Encryption of a credential at rest: the secret is plaintext in `rt.credential`.
- Containment of what a harness may reach on the network.
