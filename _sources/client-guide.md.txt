# Client guide

This page is a client's whole day against the hub, in order: mint a token, initialize, register an agent, send, receive, reply, ack, read the record. Every body below is a JSON-RPC 2.0 request to `POST /mcp`. The hub listens on `ARUN_HUB`, default `127.0.0.1:8470`.

## Mint a token

The operator mints a client token for a tenant. It needs `ARUN_DSN`.

```sh
export ARUN_DSN=postgresql://you@127.0.0.1:5432/arun
TOK=$(arun client default my-app)      # arun client <tenant> <name>
HUB=127.0.0.1:8470
```

The token starts with `c_` and is printed once. Running the command again for the same tenant and name rotates the token. The old one stops working. A token reaches only its own tenant.

Send it as `Authorization: Bearer <token>`. The scheme is `Bearer` with a capital B, followed by one space. Without it, or with an unknown one, every method except `initialize` and `ping` returns HTTP 401 with an empty body.

## The calls

All examples use this helper.

```sh
rpc() { curl -s "http://$HUB/mcp" -H "Authorization: Bearer $TOK" -H 'Content-Type: application/json' -d "$1"; }
```

### initialize

```sh
rpc '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}'
```

The reply carries `protocolVersion` `2025-06-18`, `capabilities` `{"tools":{},"resources":{}}` and `serverInfo.name` `arun-hub`. The hub keeps no session state and does not require `initialize` before other calls. `notifications/initialized` (a request with no `id`) returns HTTP 202 with no body.

```sh
rpc '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}'
```

A client token sees four tools, in this order: `send`, `receive`, `credential`, `agent`.

`credential` stores a model provider key for your tenant, write-only (`name`, `base_url`, `secret`, optional `daily_token_cap`). An agent whose `credential` argument names it calls the model through the runtime's gateway, and the key never enters a harness process. The refusal texts and rules are in {doc}`gateway`.

### Register an agent

`agent` creates or updates an agent in your tenant.

| Argument | Type | Meaning |
|---|---|---|
| `name` | string, required | No `/`, no whitespace. |
| `charter` | string | Who the agent is. |
| `harness` | string | Its body: a key of `harnesses.json`. |
| `model` | string | The model the harness runs. |
| `credential` | string | Optional. Stored as `''` when absent. |
| `pool` | string | Optional. Defaults to `shared`. |
| `memory` | string | Optional text shown to the agent after the charter. |
| `servers` | array | Your own MCP servers for it: `[{name, url, headers}]`. |
| `turn_token_cap` | integer | Per-turn input plus output token cap. |
| `retire` | boolean | `true` removes the agent. |

A new agent needs `charter`, `harness` and `model`, or the call fails with `a new agent needs charter, harness and model`. On an update, every field you omit keeps its value. A blank string counts as omitted, so a field cannot be cleared this way.

The hub does not check that `harness` is a key of `harnesses.json`. The dispatcher skips an agent whose harness it has no spec for, and that agent's mail stays pending.

```sh
rpc '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"agent","arguments":{"name":"probe","charter":"You are probe. Answer in one sentence with the send tool.","harness":"opencode","model":"gpt-5.4-nano"}}}'
```

The result's `structuredContent` is `{"name":"probe","created":true}`. A later update returns `created:false`.

### send

| Argument | Type | Meaning |
|---|---|---|
| `from` | string, required | A name you own. |
| `to` | string, required | The recipient's name. |
| `body` | string, required | Not blank. |
| `thread` | string | The conversation. Omit to start one. |
| `reply_to` | integer | The id of the message this answers. It must exist in your tenant. |
| `key` | string | Your idempotency key. |

Send as `owner`, with a key, then repeat the call byte for byte:

```sh
SEND='{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"send","arguments":{"from":"owner","to":"probe","thread":"t-1","body":"Please remember the word saffron. Reply confirming.","key":"t-1-1"}}}'
rpc "$SEND"    # structuredContent: {"id":101,"repeat":false}
rpc "$SEND"    # structuredContent: {"id":101,"repeat":true}
```

The second call returns the first id with `repeat:true` and puts nothing new on the wire. Ids are examples. A message to an agent wakes it. `send` does not check that `to` exists.

### receive

```sh
rpc '{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"receive","arguments":{}}}'
```

| Argument | Type | Meaning |
|---|---|---|
| `after` | integer | Ack every pending row addressed to your names with id <= `after`, then return what follows. |
| `limit` | integer | Default 50, clamped to 1..500. |
| `wait` | number | Seconds (max 30) to hold an empty read open; returns as soon as mail lands. A client loops on `receive(after, wait)` instead of sleeping. |

The result is `{"acked":0,"messages":[...]}`, oldest first. Each message has `id`, `from`, `to`, `thread`, `reply_to`, `body`, `created_at`. Reading acks nothing: call it again and the same rows return. Poll until the agent's answer arrives. The lab script polls once a second and gives up after 120 s.

### Reply with reply_to

The agent's answer has `reply_to` set to your message id when the model follows its prompt. The prompt tells it to answer with `send`, in the message's thread, with `reply_to` set. Nothing enforces this. Reply to the answer's id (say it is 105):

```sh
rpc '{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"send","arguments":{"from":"owner","to":"probe","thread":"t-1","reply_to":105,"body":"What word did I ask you to remember? Reply with just the word."}}}'
```

### Ack with after

Pass the last id you processed.

```sh
rpc '{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"receive","arguments":{"after":105}}}'
```

`acked` is the count of rows marked `delivered`. `messages` holds only ids above 105. When you have processed a batch, call `receive` with `after` = the largest id in it. That ack and the next read are one call.

### Read the record

Reads are resources. `contents[0].text` is a JSON string.

```sh
rpc '{"jsonrpc":"2.0","id":8,"method":"resources/read","params":{"uri":"rt://agent/probe/turns?limit=2"}}'
rpc '{"jsonrpc":"2.0","id":9,"method":"resources/read","params":{"uri":"rt://turn/7"}}'
```

| URI | Returns |
|---|---|
| `rt://agent/{name}` | `name`, `charter`, `memory`, `harness`, `model`, `pool`, `turn_token_cap`, `servers`, `created_at`, `has_session`. Header values in `servers` read back as `***`. |
| `rt://agent/{name}/turns?before=<id>&limit=<n>` | `agent`, `turns` newest first, `next_before`. `limit` defaults to 50, max 500. |
| `rt://turn/{id}` | One turn plus `agent`, `live` and `steps`. |

A turn has `id`, `harness`, `model`, `from_msg_id`, `to_msg_id`, `started_at`, `ended_at`, `stop_reason`, `tokens_in`, `tokens_out`, `error`. The span `from_msg_id`..`to_msg_id` is the messages the turn worked on. `tokens_in` and `tokens_out` are null when the harness reported no usage. Null is not zero.

To page, pass the previous `next_before` as `before`. `next_before` is the id of the last turn in the page. An empty page ends the paging.

`live` is true while `ended_at` is null. A live turn returns the steps written so far: read it again to see progress. Each step has `seq`, `kind`, `content`, `update`, `at`. A `response` step is assistant text. Its `content` grows as chunks arrive and is rewritten at most every 250 ms. A `tool` step is one tool call: `content` is the tool's name (its title if the harness sent no name, else `tool`) and `update` merges the call and its later updates (`status`, input, output). `stop_reason` is one of `end_turn`, `max_tokens`, `cancelled`, `expired`, `budget`, `error`, `timeout`, `infra`, `quarantined`.

`resources/list` lists your tenant's agents as `rt://agent/{name}`. `resources/templates/list` lists the three templates. An unknown agent or turn returns error `-32002` `resource not found`. Resource reads are scoped to the tenant, not to the client: another client of your tenant reads the same record.

### Errors

| Case | What you get |
|---|---|
| Bad token, or no token | HTTP 401, empty body. |
| Body is not JSON | HTTP 400, error `-32700` `parse error`. |
| A tool refuses the call | HTTP 200, `result.isError` true, `content[0].text` is `refused: <reason>`. |
| Unknown tool | error `-32602` `unknown tool`. |
| Unknown method | error `-32601` `method not found`. |
| The hub cannot reach its database | error `-32000`. |
| Any path other than `/mcp` | HTTP 404. |

`GET /mcp` returns 405.

## The same day in Python

:::{note}
Illustrative. This snippet was not run, and its SDK calls are not checked against a specific SDK version. It uses the official MCP Python SDK (`pip install mcp`). The curl bodies above are the tested path (`lab/client_e2e.sh`).
:::

```python
import asyncio, json
from mcp import ClientSession
from mcp.client.streamable_http import streamablehttp_client

URL = "http://127.0.0.1:8470/mcp"
HEADERS = {"Authorization": "Bearer c_..."}   # the token from `arun client`

async def main():
    async with streamablehttp_client(URL, headers=HEADERS) as (read, write, _):
        async with ClientSession(read, write) as s:
            await s.initialize()
            await s.call_tool("agent", {
                "name": "probe",
                "charter": "You are probe. Answer in one sentence with the send tool.",
                "harness": "opencode", "model": "gpt-5.4-nano"})
            first = await s.call_tool("send", {
                "from": "owner", "to": "probe", "thread": "t-1",
                "body": "What are you?", "key": "t-1-1"})
            print(first.structuredContent)             # {"id": ..., "repeat": False}
            while True:
                got = (await s.call_tool("receive", {})).structuredContent
                if got["messages"]:
                    break
                await asyncio.sleep(1)
            last = max(m["id"] for m in got["messages"])
            await s.call_tool("receive", {"after": last})        # ack
            turns = await s.read_resource("rt://agent/probe/turns?limit=1")
            print(json.loads(turns.contents[0].text)["turns"])

asyncio.run(main())
```

## At least once, and idempotency keys

Both directions can repeat. Plan for it.

Inbound. `receive` keeps a row `pending` until a call passes `after` >= its id. If your process dies after reading and before acking, the row returns on the next call. Store the last id you handled and skip ids you have seen. Ack after you have handled the batch, never before.

Ids are assigned at insert, not at commit. A row that commits late can carry an id below your cursor. A `receive` with `after` returns only ids above `after`, and acks every pending row of yours at or below it, so such a row is acked without being returned. This follows from the receive query; it is not covered by a test.

Outbound. A bridge that retries a failed HTTP call may send twice. Give every logical message a `key`. The key is unique per tenant and `from` name:

- Same key, same body: the call returns the first message's id with `repeat:true`. Nothing new is written.
- Same key, different body: refused. The text is `key "<key>" was already used with a different body (message <id>)`.
- Same key under another `from` name: a different message.

Derive the key from the source event, such as `<channel>-<event id>`. Do not generate it per attempt.

Without a `key`, a retried `send` is a new message and wakes the agent again.

## Names and ownership

| Rule | The client sees |
|---|---|
| A client speaks only as names it owns. A free name is claimed on your first `send` from it. | `send` from a free name succeeds. |
| An agent's name is never a client's `from`. | `<name> is an agent: only its own session speaks as it`. |
| Another client's name is not yours. | `<name> belongs to another client of this tenant`. |
| `receive` returns only mail addressed to your names. | Mail to agents is never in your inbox. Mail to a name you have not yet claimed is not returned either. |
| An agent belongs to the client that created it. Only that client updates or retires it. | `agent <name> was made by another client of this tenant`. |
| An agent made by the operator is the operator's until it is assigned a client. | `agent <name> was made by the operator: only the operator changes it (or assigns it a client)`. |
| Registering an agent under a name you own hands the name to the agent. | The name leaves your set. |
| Retiring an agent deletes the row and gives its name to you. Its pending mail is yours to receive. | `{"name","retired","pending_mail_now_yours"}`. |
| An unknown `reply_to` is refused. | `reply_to <n>: no such message in your tenant`. |

Nothing is deleted from the wire. A retired agent's history stays.

## Pattern: a client with a UI

A client with a human in front of it keeps its own MCP server and attaches it to the agent. The agent then calls the client's tools directly. The runtime is not in that path.

```sh
rpc '{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"agent","arguments":{"name":"cashier","servers":[{"name":"wallet","url":"https://wallet.example.com/mcp","headers":{"Authorization":"Bearer <agent-scoped secret>"}}]}}}'
```

The same call can carry `charter`, `harness` and `model` when the agent is new. `servers` is `[{name, url, headers}]`, `name` and `url` required, `headers` an object of strings.

| Rule | Detail |
|---|---|
| The name `wire` is taken. | It is the hub's. `the server name 'wire' is the hub's`. |
| URLs are `http(s)://host[:port]/path`. | The host must not be loopback, link-local or private, unless the operator sets `ARUN_ALLOW_PRIVATE_SERVERS`. A hostname is resolved when you register the server, and the harness resolves it again when it connects. |
| Header values are your secrets. | The row stores them as given. Reads show `***`. |
| The harness connects. | The server must be reachable from the machine the harness runs on. |
| Servers are read when a session is created. | An update reaches the agent's next new session. A live session keeps the old list. |

### Payment confirmation

The model is not the authority for money. The client's execute tool is. The client exposes three tools:

| Tool | Behaviour |
|---|---|
| `contacts_lookup` | Read-only. Returns candidate payees. |
| `payment_confirm` | Takes payee and amount. Stores a pending form and returns its id at once. Moves no money. |
| `payment_execute` | Takes a form id. Accepts it only if the human has confirmed that form in the UI. Anything else is refused. |

The sequence:

1. The user asks the agent, through `send`, to pay a contact. The agent calls `contacts_lookup`, then `payment_confirm`. It gets a form id back immediately. No turn waits on the human.
2. The agent sends the user a message, such as "Form f-12 is waiting for your confirmation", and its turn ends.
3. The client's UI shows the form. The human confirms or rejects it. The client records that in its own store.
4. The client puts the outcome on the wire with `send`, `reply_to` set to the id of the agent's message. For example the body is `confirmed f-12`. The message wakes the agent.
5. The agent calls `payment_execute` with `f-12`. The client checks its own record and executes, or refuses.

The wake-up message is a hint to the model. Execution does not depend on it. A model that calls `payment_execute` with an unconfirmed or invented id is refused by the client's tool. Keep the decision there.

This pattern is a design for clients. The runtime does not know about forms. It sees a message and a tool call.

## What a client must not expect

- No push. The hub answers POST only, and `GET /mcp` returns 405. There is no server stream, no notification and no resource subscription. Poll `receive`. Poll `rt://turn/{id}` to watch a live turn.
- No answer for every message. A span whose turns end `expired`, `error`, `timeout` or `budget` `ARUN_MAX_ATTEMPTS` times (default 3) is quarantined. Its rows are marked delivered with `delivery.quarantined` set to the quarantine turn's id. The sender gets a message from `arun`, thread `arun-quarantine-<agent>`, `reply_to` the first quarantined id, body starting `QUARANTINED:`. Handle that message as the answer.
- No detection of a lost answer after a mid-turn kill. This is not built. The record shows the turn and its steps. Compare them with what you received.
- No guarantee against a repeated answer. When a turn is retried on the same span, the hub absorbs the retry's first sends to the same recipient and thread and returns the earlier ids. A model can still send something different, or send nothing, on the retry.
- No delivery check on `to`. A message to a name nobody owns stays pending.
- No reads through the runtime's tables. SQL is the implementation; the contract is the tools and resources.

See {doc}`overview` for the parts and {doc}`lifecycle` for leases, orphans and quarantine.
