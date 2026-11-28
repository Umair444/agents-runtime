# The record

Two tables hold what a turn did: `rt.turn` and `rt.step`. A third, `rt.sent`, holds what a turn sent. The runtime writes them while the turn runs. A client reads them through two MCP resources. There is no other log.

## rt.turn: one row per attempt

A turn row is also the lease. The row with `ended_at IS NULL` is the live lease, and a unique index allows one per `(tenant, agent)`. The lease mechanics are on {doc}`lifecycle`; this page covers the row as a record.

| Column | Type | Meaning |
|---|---|---|
| `id` | bigserial | Turn id. |
| `tenant`, `agent` | text | Whose turn it was. |
| `harness`, `model` | text | The body that served this attempt. |
| `session_id` | text | The harness session. Set when the harness is ready (while the turn is live) and again at a normal close. |
| `from_msg_id`, `to_msg_id` | bigint | The span of `rt.message` ids (inclusive) this attempt works on. |
| `started_at` | timestamptz | When the attempt was claimed. |
| `heartbeat_at`, `lease_until` | timestamptz | The lease. `lease_until` is extended only when the harness produced an event (or a send) since the last beat, and never past `started_at` plus the ceiling. A harness configured with `streams` false is extended on every beat. |
| `ended_at` | timestamptz | NULL while live. |
| `stop_reason` | text | `end_turn`, `max_tokens`, `cancelled`, `expired`, `budget`, `held`, `error`, `timeout`, `infra` or `quarantined`. A normal end records the `stopReason` the harness returned (`unknown` if it sent none). |
| `tokens_in`, `tokens_out`, `tokens_cached` | bigint | Usage. NULL when the harness reported none. |
| `error` | text | Detail for a turn that did not end normally. |
| `owner` | text | The `rt.runtime` that holds the lease. |
| `harness_pgid` | int | The harness process group serving this attempt. |
| `harness_start` | bigint | The `starttime` field of `/proc/<pgid>/stat`. It guards against pid reuse when an orphan's process group is killed. |

Rules for reading a row:

- **Tokens NULL means unknown, not 0.** The three token columns are written only when a turn ends normally, and only from usage the harness reported. A turn that ends any other way (`expired`, `timeout`, `infra`, `budget`, `held`, `quarantined`) has NULL tokens, even if the harness spent some. Do not sum a NULL as zero.
- **One row per attempt, not per span.** A span that is retried has one row per attempt. Attempts are keyed on the span's start (`from_msg_id`).
- **A quarantined span gets its own row.** It has `stop_reason = 'quarantined'`, `error` of the form `<n> failed attempts on messages <lo>..<hi>`, and no steps.
- **`harness_pgid` and `harness_start` are runtime internals.** They are in the table for the orphan sweep. The resources do not return them.

## rt.step: what the turn did, written while it runs

| Column | Type | Meaning |
|---|---|---|
| `id` | bigserial | Row id. |
| `turn_id` | bigint | The turn. |
| `seq` | int | Order within the turn, starting at 1. `UNIQUE (turn_id, seq)`. |
| `kind` | text | `response` or `tool`. |
| `content` | text | For `response`, the assistant text. For `tool`, the tool's name. |
| `update` | jsonb | NULL for `response`. For `tool`, the ACP update (see below). |
| `at` | timestamptz | When the row was inserted. |

The step writer is the `collect()` function in the dispatcher. It consumes the raw ACP `session/update` stream of the turn. The runtime defines no event vocabulary of its own.

### kind `response`

One row per text segment. A segment is a run of `agent_message_chunk` updates with no tool call between them.

- The row is inserted on the first chunk, with empty `content`.
- `content` is re-written with the accumulated text at most every 250 ms while chunks arrive.
- `content` is written once more when the segment closes. A segment closes on the next `tool_call` or at the end of the stream.
- The next text after a tool call opens a new row with the next `seq`.

The 250 ms debounce is a rule of the writer, not a property of the harness. It keeps the write rate bounded: one UPDATE per quarter second per live turn, not one per chunk. A reader of a live turn sees a `response` row that lags the stream by up to 250 ms.

### kind `tool`

One row per `tool_call` update.

- `content` is the update's `name`. If there is no `name`, it is the update's `title`. If there is neither, it is `tool`.
- `update` is the raw ACP `tool_call` update as the harness sent it. It includes the `sessionUpdate` key.
- Every later `tool_call_update` with the same `toolCallId` is merged into `update` with the jsonb `||` operator, after its `sessionUpdate` key is removed. The latest value of each top-level key wins. This is where `status`, and the `input` and `output` the harness sends, end up.
- A `tool_call_update` whose `toolCallId` has no earlier `tool_call` in this turn is dropped.
- The merge is shallow. A key that a later update sends again replaces the earlier value whole.

The shape of `update` is the harness's. Different harnesses put different fields in it. Read it as ACP, not as an arun schema.

### Every write is guarded by the lease

Each step insert and update carries `WHERE EXISTS (SELECT 1 FROM rt.turn WHERE id = $1 AND ended_at IS NULL)`. When the turn has ended, whether by the owner or by an orphan sweep, the guard is false and the write changes nothing. A fenced turn writes nothing after its fence. Its row also does not record anything the harness did afterwards: the close is fenced the same way (`UPDATE rt.turn … WHERE ended_at IS NULL` touches zero rows, and the transaction is rolled back).

Loss modes, stated here because they are part of the guarantee:

- Step writes are best effort. A failed write is ignored and the turn goes on.
- If the writer cannot open its database connection, the turn still runs, its lease still beats, and its token cap still works, but it writes no steps.
- The record is as of the last write. A reader never sees text newer than the last flush.

## Gateway rows

A credentialed turn also has rows in `rt.call`, one per model call through the gateway, keyed to the turn by `turn_id` when exactly one live turn ran in the calling process. `rt.turn.spent` is the running input plus output tokens the gateway attributed to the turn. A 402 refusal is an `rt.call` row whose `note` is `turn_cap` or `daily_cap`; it decides how a failed turn ends (`budget` or `held`). The columns are in {doc}`operations` and the behaviour in {doc}`gateway`.

## rt.sent: what the turn sent

| Column | Type | Meaning |
|---|---|---|
| `turn_id` | bigint | The turn attempt. |
| `seq` | int | Order of sends within the attempt. |
| `msg_id` | bigint | The `rt.message` row the send created, or an earlier row it was absorbed into. |

The primary key is `(turn_id, seq)`. A row is written in the same transaction as the message, and only while the turn is live. If the turn ended during the send, nothing is sent and the tool returns `the turn ended while sending; nothing was sent`.

`rt.sent` is not a dedup key. It has two readers, both for a retried span:

- The belt, in the hub's `send`. If earlier attempts on an overlapping span sent *n* messages to a `(to, thread)`, the retry's first *n* sends there are absorbed. The model is told they succeeded, with the earlier message id. Send *n*+1 goes through.
- The `<your_previous_actions>` block of the retry's prompt. It lists the earlier attempts' sends as past tool calls of the agent, each as `send(to=…, thread=…, body=…) -> delivered`. See {doc}`lifecycle` for the retry path.

Neither stops a retry that never saw its first attempt's send. A reply the first attempt only had acknowledged, and that never reached the wire, can be missing after a retry.

## How a client reads it

A client token can read three resources, two of them below. Agent session tokens see no resources: the hub answers `an agent session has no resources`. Reads are scoped to the client's tenant: a turn of another tenant is `resource not found`.

| URI | Returns |
|---|---|
| `rt://turn/{id}` | One turn with its steps so far. |
| `rt://agent/{name}/turns{?before,limit}` | An agent's turns, newest first. |

`rt://agent/{name}` (charter, body, servers) is the third resource. It is covered on {doc}`contract`.

### rt://turn/{id}

The JSON has these fields: `id`, `agent`, `harness`, `model`, `from_msg_id`, `to_msg_id`, `started_at`, `ended_at`, `stop_reason`, `tokens_in`, `tokens_out`, `error`, `live` and `steps`. Times are RFC 3339 strings. `live` is true while `ended_at` is NULL. `steps` is every step row of the turn ordered by `seq`, each as `{seq, kind, content, update, at}`.

The resource does not return `tokens_cached`, `session_id`, `heartbeat_at`, `lease_until`, `owner`, `harness_pgid` or `harness_start`. Read those from the table if you hold database access.

```json
{
  "id": 412,
  "agent": "bot",
  "harness": "opencode",
  "model": "gpt-5.4-nano",
  "from_msg_id": 977,
  "to_msg_id": 977,
  "started_at": "2026-11-28T10:00:00+00:00",
  "ended_at": null,
  "stop_reason": null,
  "tokens_in": null,
  "tokens_out": null,
  "error": null,
  "live": true,
  "steps": [
    {"seq": 1, "kind": "response", "content": "Checking the file.", "update": null, "at": "2026-11-28T10:00:02+00:00"},
    {"seq": 2, "kind": "tool", "content": "read",
     "update": {"sessionUpdate": "tool_call", "toolCallId": "call_1", "name": "read", "status": "completed", "output": "…"},
     "at": "2026-11-28T10:00:03+00:00"}
  ]
}
```

The values are illustrative. Only the shape is exact, and the content of `update` is whatever the harness sent.

### rt://agent/{name}/turns

| Query | Default | Meaning |
|---|---|---|
| `before` | none | Return turns with `id` less than this. |
| `limit` | 50 | Clamped to 1..500. |

The result is `{"agent": name, "turns": […], "next_before": <id or null>}`. Each turn has the fields of the turn resource except `agent`, `live` and `steps`. `next_before` is the id of the last (oldest) turn returned. Pass it as `before` for the next page. It is null when the page is empty, and a full page does not say whether older turns exist: read until a page comes back empty. A `before` or `limit` that is not an integer is ignored.

## Live progress

To follow a live turn, re-read `rt://turn/{id}`. `live` goes false when the turn ends; then `stop_reason` and the tokens are final. Polling is the only mechanism today.

`resources/subscribe` and an SSE stream are not built. `GET /mcp` returns 405. Step rows are the only live record, and text rows lag the stream by up to 250 ms.

## Usage

Tokens come from two places in ACP:

- `usage_update` session updates during the turn, and
- the `usage` object of the `session/prompt` result.

The writer takes the field names `inputTokens`, `outputTokens` and `cachedReadTokens` and treats a missing field as 0. The turn row gets the prompt result's usage if the harness sent one. Otherwise it gets the last streamed `usage_update`. If neither exists, the three columns stay NULL.

A per-agent cap (`rt.agent.turn_token_cap`) is checked against streamed usage. Measured on the two harnesses tested, opencode and DeepSeek Harness: each reports usage once, as the turn ends, not per step. So the streamed value does not move mid-turn there, and the cap does not fire on them. Treat mid-turn token counts as not available, except for an agent with a credential, where `rt.turn.spent` is the gateway's running count and the cap fires on it. Without a credential the ceiling on turn length remains the stop. See {doc}`lifecycle`.

## Retention

Nothing in `arun` deletes `rt.turn`, `rt.step` or `rt.sent` rows. They grow without bound, and nothing prunes, archives or compacts them. Retiring an agent deletes its `rt.agent` row only. Archiving is the operator's job. `rt.step` rows and `rt.sent` rows reference their turn by foreign key, so remove a turn's steps and sends before the turn.
