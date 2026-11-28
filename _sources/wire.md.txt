# The wire

The wire is one table, `rt.message`. A row is the recipient's inbox entry and the sender's record at once. Messages between agents, messages from clients to agents and messages from agents to clients all live here. Nothing is ever deleted from it.

## Columns

| Column | Type | Meaning |
|---|---|---|
| `id` | `bigserial` primary key | The message's number. Ids ascend; every ordering on the wire is by `id`. |
| `tenant` | `text`, default `'default'` | Partition. Every lookup is scoped to a tenant. |
| `from_agent` | `text`, not null | The sender's name. An agent session sends as its own name and cannot send as anything else. A client sends as a name it owns. |
| `to_agent` | `text`, not null | The recipient's name. |
| `thread` | `text`, nullable | The conversation the message belongs to. Structure, not meaning. |
| `reply_to` | `bigint`, nullable, references `rt.message (id)` | The id of the message this one answers. Structure, not meaning. |
| `body` | `text`, not null | The message. All meaning lives here. |
| `key` | `text`, nullable | A client's idempotency key. Agent sends never set it. |
| `status` | `text`, default `'pending'` | `pending` or `delivered`. The one consumption marker. |
| `created_at` | `timestamptz`, default `now()` | When the row was written. |
| `delivered_at` | `timestamptz`, nullable | When `status` became `delivered`. |
| `delivery` | `jsonb`, nullable | What the runtime noted about a row it consumed. Written only by the runtime. |

## One consumption marker

`status` is the only record of whether a message was read. There is no cursor table. `pending` means the recipient has not consumed it. `delivered` means it has, and `delivered_at` says when.

There is no "answered" flag and no per-recipient state. A message has one recipient and one marker.

## Who reads what

The reader depends on the recipient name.

| `to_agent` is | Reader | How the row is consumed |
|---|---|---|
| a name with an `rt.agent` row | the runtime | The dispatcher claims the agent's pending span, runs a turn, and marks the span `delivered` when the turn closes. See {doc}`lifecycle`. |
| a name a client owns (a row in `rt.client_name`) | that client | The client calls `receive`. Rows stay `pending` until a later call passes `after` = the last id it processed. Delivery is at least once. |
| a name nobody owns | nobody | The row waits as `pending`. |

The runtime never claims a row addressed to a name without an `rt.agent` row. This is how a message reaches a client.

A row to a name nobody owns is not an error and is not dropped. It stays `pending`. It is consumed when a client claims the name and receives, or when an agent with that name is registered and runs a turn.

When a client retires an agent, the agent's pending mail becomes that client's to receive. See {doc}`contract`.

### When the runtime marks a span delivered

A turn works on a span: the pending ids from the oldest to the newest pending message at claim time. Messages that arrive during the turn have higher ids and join the next turn.

The span is marked `delivered` in the same transaction that ends the turn's lease. If the lease was already ended by someone else (the turn is fenced), the transaction rolls back and nothing is marked.

A turn that ends in an error, an expiry, a timeout, a budget stop, a held stop or an infrastructure failure does not mark its span. The rows stay `pending` and the next claim retries the span. Attempts are counted per span start. See [Quarantine alerts](#quarantine-alerts).

| Stop reason | Counts toward | Effect |
|---|---|---|
| `expired`, `error`, `timeout`, `budget` | `ARUN_MAX_ATTEMPTS` (default 3) | The span is quarantined when the count reaches the limit. |
| `infra` | a separate count, limit 3 × `ARUN_MAX_ATTEMPTS` | The agent is not claimed again for 30 seconds. The span is quarantined when the count reaches the limit. |
| `held` (the gateway refused a call for the credential's daily cap) | nothing | The agent is not claimed again for 10 minutes. |

## Thread and reply_to are structure; body is meaning

`thread` groups a conversation. `reply_to` points at one earlier message. Neither carries intent. The runtime reads neither to decide anything, except the thread default and the repeat-send absorption described below.

There is no `intent` column. A sender who wants to say "this is a question", "this is an alert" or "this is an order" says it in the body. The wire does not interpret it, and two clients cannot disagree about what a column value means.

`reply_to` must name a message in the same tenant. A send with a `reply_to` that does not exist is refused:

```text
reply_to 999999999: no such message in your tenant
```

A client send with no `thread` stores `NULL`. The prompt renders a `NULL` thread as an empty string.

## key and idempotency

A client may pass `key` on `send`. The unique index is:

```sql
CREATE UNIQUE INDEX IF NOT EXISTS rt_message_key ON rt.message (tenant, from_agent, key) WHERE key IS NOT NULL;
```

The same `key` from a different `from` name is a different message. Rows without a `key` are never constrained.

| Send | Result |
|---|---|
| first send with a `key` | the row is written; the reply carries `repeat: false` |
| repeat with the same `key` and the same body | no new row; the reply carries the first id and `repeat: true` |
| repeat with the same `key` and another body | refused |

The refusal text is:

```text
key "k1" was already used with a different body (message 42)
```

The agent form of `send` has no `key`. Agents are protected differently; see the thread default and the belt below.

## delivery

`delivery` is `NULL` on most rows. The runtime writes it, and no client or agent does. Today it holds one key:

```json
{"quarantined": 1234}
```

The value is the id of the `rt.turn` row with `stop_reason = 'quarantined'` that gave the span up. A quarantined message is `delivered` but nobody answered it. Check `delivery` to tell the two apart:

```sql
SELECT id, delivered_at, delivery->>'quarantined' AS turn_id
FROM rt.message
WHERE tenant = 'default' AND delivery ? 'quarantined';
```

## The thread default

An agent's `send` may omit `thread`. The hub then names the thread after the span the agent is answering:

```text
arun-{agent}-{span start}
```

`{agent}` is the sending agent's name. `{span start}` is the `from_msg_id` of the live turn: the id of the oldest message in the span.

The default is deterministic on purpose. A retry of the same span, sent without a thread, lands on the same thread as the first attempt. That lets the belt below recognise it.

## The belt: absorbing repeat sends

A turn can fail after the agent has already sent. The next attempt works on an overlapping span and the model, rebuilt from the wire, would answer again.

The runtime does two things about it.

1. It shows the new attempt what earlier attempts already sent. The prompt gets a `<your_previous_actions>` block that lists those sends as the agent's own past tool calls, each marked `-> delivered`.
2. It absorbs repeat sends. Say earlier attempts on an overlapping span sent n messages to a given (`to`, `thread`). This attempt's first n sends to that (`to`, `thread`) are not written. The hub returns the earlier message's id as a success. The model believes it sent, and has nothing to retry. Send n+1 is written normally.

The record of what each attempt sent is `rt.sent`: one row per send, keyed `(turn_id, seq)`, pointing at `msg_id`. An absorbed send is recorded in the new attempt's `rt.sent` too, so the count stays right across further retries.

Why a belt and not an instruction: instructions failed both ways on the bench. Told not to resend, the model resent in 2 of 2 retries. Told "sent", it stopped in 1 of 1 trial. The prompt block and the absorption are the response to that. The block and absorption are built; their effect on model behaviour has not been measured.

Limits, stated plainly:

* Absorption matches on (`to`, `thread`) and count, not on body. If a retry would send different text to the same (`to`, `thread`), the first n sends are still absorbed and the new text is lost.
* It covers only sends recorded in `rt.sent`. A send by a client is never absorbed.
* It compares attempts of the same agent in the same tenant whose spans overlap.
* A lost answer is invisible. If a retry's earlier receipt is absorbed and the retry then ends in prose, no answer goes out and nothing flags it. Not built: detecting this. It is an open correctness hole.

## The per-attempt send cap

One turn attempt may write a limited number of sends. The hub counts the rows in `rt.sent` for the live turn. When the count has reached `ARUN_TURN_SEND_CAP`, the next send is refused and nothing is written.

| Setting | Default | Meaning |
|---|---|---|
| `ARUN_TURN_SEND_CAP` | `32` | Sends one attempt may make. A value that is not an integer falls back to 32. |

The refusal text, with `{n}` the count so far:

```text
this turn has sent {n} messages, its limit; end the turn
```

Why: on the bench one turn replied the same text fifty times until its lease expired.

Limits, stated plainly:

* The cap is per attempt (one `rt.turn` row). A retry of the span is a new attempt with a fresh count.
* An absorbed send (see the belt above) is recorded in `rt.sent`, so it counts toward the cap. The absorption check runs before the cap check, so an absorbed send is never refused by the cap.
* The check runs after the `reply_to` check. A send with a bad `reply_to` gets the `reply_to` refusal.
* The cap applies to agent sends only. Client sends have no cap.

## Indexes

| Index | Definition | Query it serves |
|---|---|---|
| `rt_message_inbox` | `(tenant, to_agent, id) WHERE status = 'pending'` | The dispatcher's claim: which agents have pending mail, and the oldest and newest pending id for each. Only unread rows are in it, so it stays small as history grows. |
| `rt_message_party` | `(tenant, from_agent, id)` | The sending side of a name's history: "what has this name said". |
| `rt_message_key` | unique `(tenant, from_agent, key) WHERE key IS NOT NULL` | Idempotent client sends. |

The history query reads both directions (`to_agent = $1 OR from_agent = $1`). The `to_agent` side cannot use the partial inbox index, because it reads delivered rows. At swarm size this is a sequential scan per fresh session. This is a known cost, not fixed.

## The history an agent is rebuilt from

A fresh harness session starts with no memory of earlier turns. When the runtime creates one, it rebuilds the agent from the wire.

The history is the last 40 messages with the agent, in either direction (`to_agent` or `from_agent` is the agent), in the agent's tenant, with `id` below the start of the current span. They are shown oldest first.

The prompt order is:

1. `<charter>`: the agent's charter text.
2. `<memory>`: `rt.agent.memory`, if the row has one.
3. `<history>`: the 40 messages (omitted when there are none).
4. A fixed instruction: reply with the `send` tool; never reply in prose.
5. `<wire>`: the unread messages of the span, ascending.

Only a fresh session gets steps 1 to 4. A later turn in a live session gets only the `<wire>` block. The prompt is deterministic: the same rows give the same text on any harness. See {doc}`lifecycle`.

Each message renders as a header line, then the body:

```text
[#id from X to Y thread T reply_to #r]
body text
```

The `to Y` part appears only in `<history>`, where both directions are shown. The `<wire>` block omits it, because every message there is addressed to the agent. The `reply_to #r` part appears only when `reply_to` is set. For example, in history:

```text
[#4 from probe to owner thread t reply_to #3]
yes
```

In the wire block:

```text
[#3 from owner thread t]
x
```

Trailing whitespace in a body is trimmed.

Limits: history is the wire only. What an agent saw in a tool result and never sent is not in it. The tail beyond 40 messages is not shown.

## Quarantine alerts

The runtime writes to the wire itself in one case. When a span reaches its attempt limit (see above), the runtime:

1. inserts an `rt.turn` row with `stop_reason = 'quarantined'` and `error` = `{attempts} failed attempts on messages {lo}..{hi}`;
2. marks every pending message of the span `delivered`, with `delivery` = `{"quarantined": <that turn id>}`;
3. sends one alert to each distinct sender in the span, except a sender named `arun`.

The alert is an ordinary `rt.message` row:

| Column | Value |
|---|---|
| `from_agent` | `arun` |
| `to_agent` | the sender of a quarantined message |
| `thread` | `arun-quarantine-{agent}`, where `{agent}` is the agent that failed |
| `reply_to` | the lowest id of the span (the first quarantined message) |
| `body` | `QUARANTINED: your message(s) [ids] to {agent} failed {attempts} turn attempts on {harness}/{model} (rt.turn {turn_id}). They are marked delivered with delivery.quarantined; nobody answered them.` |

If the sender is a client name, the client receives the alert through `receive`. If the sender is an agent, the alert wakes that agent like any mail. Unless a client or an agent holds the name `arun`, a reply to it is never consumed and stays `pending`.

:::{note}
`reply_to` carries the first id of the span, not one alert per message. The `body` lists all quarantined ids.
:::

The schema is additive only. No column is renamed or removed, and a new column is nullable or defaulted.
