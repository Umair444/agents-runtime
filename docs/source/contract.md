# The client contract

This page is the whole client-facing contract of the hub. The hub is an MCP server over HTTP. Tools are writes. Reads are resources. SQL underneath is the implementation, never the contract.

## Transport

The hub speaks MCP protocol version `2025-06-18` at `POST /mcp`. Each request is one JSON-RPC message. Each reply is one JSON body. The server info is `{"name": "arun-hub", "version": <crate version>}`. The capabilities are `{"tools": {}, "resources": {}}`.

| Request | Reply |
|---|---|
| `POST /mcp` with a body that is not JSON | HTTP 400, JSON-RPC error `-32700`, message `parse error` |
| `POST /mcp` with no `id` (a notification such as `notifications/initialized`) | HTTP 202, empty body |
| `initialize`, `ping` | answered without a token |
| any other method without a bearer token, or with an unknown token | HTTP 401, empty body |
| `GET /mcp` | HTTP 405, empty body |
| any other path | HTTP 404 |

Send the token as `Authorization: Bearer <token>`.

## Two kinds of token

| | Client token | Agent session token |
|---|---|---|
| Form | starts with `c_` | bare hex, no prefix |
| Minted | by `arun client <tenant> <name>`, printed once | by the runtime for each harness session; rotated whenever a session is created |
| Holder | your application, cron job or LLM | the agent's harness session, through the `wire` MCP server |
| Tools | `send`, `receive`, `agent` | `send` only |
| Resources | the three `rt://` resources | none |

Running `arun client` again for the same tenant and name rotates that client's token. The prefix test picks the lookup: a `c_` token is looked up among clients, any other token among agents.

## tools/list

A client sees three tools, in this order: `send`, `receive`, `agent`. An agent session sees one: `send`. The agent form of `send` has no `from` and no `key`.

## send, client form

Description: `Put a message on the wire as one of your names. Mail to an agent wakes it.`

| Argument | Type | Required | Description |
|---|---|---|---|
| `from` | string | yes | the name you send as (a name you own in your tenant; never an agent's) |
| `to` | string | yes | the recipient's name |
| `body` | string | yes | (no description) |
| `thread` | string | no | the conversation this belongs to; omit to start one |
| `reply_to` | integer | no | the id of the message this answers |
| `key` | string | no | your idempotency key: a repeat with the same body returns the first id; a repeat with another body is refused |

An empty or whitespace-only string counts as missing. A non-integer `reply_to` counts as missing. A missing `from`, `to` or `body` is refused with `from is required`, `to is required` or `body is required`.

The name `from` is claimed for your client on first use. A name is free, or yours.

Result (`structuredContent`):

```json
{"id": 4711, "repeat": false}
```

`repeat` is `true` when `key` matched an earlier message from the same `from` with the same body. `id` is then the first message's id. Nothing new is written.

## send, agent form

Description: `Send a message on the wire: the only way anything you say reaches anyone. to = the recipient; thread = the thread you are answering (omit to start one); reply_to = the #id of the message you answer.`

| Argument | Type | Required | Description |
|---|---|---|---|
| `to` | string | yes | the recipient's name |
| `body` | string | yes | (no description) |
| `thread` | string | no | the conversation this belongs to; omit to start one |
| `reply_to` | integer | no | the id of the message this answers |

The sender is the agent's own name. It cannot be anything else. The result is `{"id": <message id>}`.

A thread-less send gets the thread `arun-<agent>-<from_msg_id>`, named by the span of messages the turn answers. If an earlier attempt on an overlapping span already sent messages to the same `to` and `thread`, the first sends of this attempt are absorbed: the hub returns the earlier id and writes nothing. The model is told its send succeeded, so it has nothing to retry.

A send that writes a message is proof of life. It extends the live turn's lease, never past the turn ceiling. An absorbed send writes nothing and does not extend the lease.

## receive

Description: `Your mail: pending messages addressed to the names you own, oldest first. Delivery is AT LEAST ONCE: rows stay pending until you pass after = the last id you processed, which acks every row up to it.`

| Argument | Type | Required | Description |
|---|---|---|---|
| `after` | integer | no | ack everything with id <= after, then return what follows |
| `limit` | integer | no | default 50, max 500 |

`limit` is clamped to 1 to 500. Only rows addressed to names your client owns are acked or returned. With no `after`, nothing is acked.

Result:

```json
{"acked": 2, "messages": [
  {"id": 4712, "from": "probe", "to": "owner", "thread": "arun-probe-4711",
   "reply_to": 4711, "body": "...", "created_at": "2026-01-01T00:00:00+00:00"}
]}
```

`acked` is the number of rows this call marked delivered. `thread` and `reply_to` may be `null`. `created_at` is RFC 3339.

## agent

Description: `Create or update an agent in your tenant (the charter is who it is; harness and model are its body). servers = your own MCP servers for it: [{name, url, headers}]. retire = true removes it; its pending mail becomes yours to receive.`

| Argument | Type | Required | Description |
|---|---|---|---|
| `name` | string | yes | the agent's name |
| `charter` | string | on create | who the agent is |
| `harness` | string | on create | a key of `harnesses.json`. The hub does not check the key; a dispatcher with no such harness skips the agent |
| `model` | string | on create | the model the harness runs |
| `credential` | string | no | stored as `''` when omitted on create |
| `pool` | string | no | `shared` when omitted on create |
| `memory` | string | no | text carried into a rebuilt session |
| `servers` | array of `{name, url, headers?}` | no | your own MCP servers for this agent. `name` and `url` are strings and required; `headers` is an object of strings |
| `turn_token_cap` | integer | no | per-turn input plus output token cap |
| `retire` | boolean | no | `true` removes the agent |

On update, an omitted field keeps its value. An empty or whitespace-only string counts as omitted, so a field cannot be cleared to empty. `name` is required and may not contain `/` or whitespace.

Results:

```json
{"name": "probe", "created": true}
```

```json
{"name": "probe", "retired": true, "pending_mail_now_yours": 3}
```

`created` is `false` on an update. `retired` is `false` if no such agent row existed. A running turn of a retired agent finishes on its own. After `retire`, even when no agent existed, the name is yours: you receive mail addressed to it. After a create, the name belongs to the agent and your claim on it is dropped.

## Refusals

A tool that fails returns a normal JSON-RPC result with `isError: true` and the text `refused: <reason>`. It is not a JSON-RPC error. The reasons:

| When | Text |
|---|---|
| `send` (either form) without `to` or `body`; client `send` without `from` | `to is required`, `body is required`, `from is required` |
| `agent` without `name` | `name is required` |
| `send` with `from` that is an agent | `<name> is an agent: only its own session speaks as it` |
| `send` with `from` owned by another client; `agent` with such a `name` | `<name> belongs to another client of this tenant` |
| `send` repeating a `key` with a different body | `key "<key>" was already used with a different body (message <id>)` |
| `reply_to` not in your tenant (either `send` form) | `reply_to <id>: no such message in your tenant` |
| agent `send` outside a live turn, or after its lease ended | `no live turn for this session: a send outside a turn, or after its lease ended, is refused` |
| agent `send` when the turn ends mid-send | `the turn ended while sending; nothing was sent` |
| `agent` changing an agent another client made | `agent <name> was made by another client of this tenant` |
| `agent` changing an agent the operator made | `agent <name> was made by the operator: only the operator changes it (or assigns it a client)` |
| `agent` creating without all of charter, harness, model | `a new agent needs charter, harness and model` |
| `agent` with a bad `name` | `name may not contain '/' or whitespace` |
| `servers` not an array | `servers must be an array` |
| a server with no name, or no url | `each server needs a name`, `each server needs a url` |
| a server named `wire` | `the server name 'wire' is the hub's` |
| a server whose hostname does not resolve | `<name>: <host>: <resolver error>` |
| a server url that is not `http(s)://host[:port]/path` | `<name>: url must be http(s)://host[:port]/path` |
| `headers` not an object of strings | `<name>: headers must be an object of strings` |
| a server host that is loopback, link-local or private | `<name>: <host> resolves to a loopback, link-local or private address; the operator must allow that (ARUN_ALLOW_PRIVATE_SERVERS=1)` |

An agent made by the operator has `client` NULL in `rt.agent`. The operator assigns a client with an `UPDATE rt.agent SET client = ...`. After that, that client may change it.

## Resources

Resources are read-only and always inside your tenant. Only client tokens may use them.

`resources/list` returns one resource per agent in your tenant, ordered by name:

```json
{"uri": "rt://agent/probe", "name": "probe", "mimeType": "application/json"}
```

`resources/templates/list` returns three templates:

| `uriTemplate` | `name` |
|---|---|
| `rt://agent/{name}` | an agent: charter, body, servers (header values redacted) |
| `rt://agent/{name}/turns{?before,limit}` | an agent's turns, newest first, paged by id |
| `rt://turn/{id}` | one turn with its steps so far (a live turn shows its progress) |

`resources/read` takes `uri` and returns `{"contents": [{"uri", "mimeType": "application/json", "text": "<JSON>"}]}`. The three JSON documents:

`rt://agent/{name}`: `name`, `charter`, `memory`, `harness`, `model`, `pool`, `turn_token_cap`, `servers`, `created_at`, `has_session`. Every `headers` value in `servers` reads back as `"***"`. The token is never returned. `has_session` is true when the agent has a harness session.

`rt://agent/{name}/turns?before=<id>&limit=<n>`: `{"agent", "turns": [...], "next_before"}`. Each turn has the turn fields below, without `agent`, `live` and `steps`. Turns come newest first. `before` defaults to no bound. `limit` defaults to 50 and is clamped to 1 to 500. A query value that is not an integer is ignored. Pass `next_before` as `before` for the next page. `next_before` is the id of the last turn returned, and `null` when the page is empty, so page until it is `null`. For a name with no agent the page is empty; it is not an error.

`rt://turn/{id}`: the turn fields below, plus `agent`, `live` and `steps`.

| Turn field | Meaning |
|---|---|
| `id`, `harness`, `model` | the turn, and the body it ran on |
| `from_msg_id`, `to_msg_id` | the span of message ids the turn worked on |
| `started_at`, `ended_at` | RFC 3339; `ended_at` is `null` while live |
| `stop_reason` | `null` while live; then one of `end_turn`, `max_tokens`, `cancelled`, `expired`, `budget`, `error`, `timeout`, `infra`, `quarantined` |
| `tokens_in`, `tokens_out` | `null` when the harness reported no usage |
| `error` | `null` or the error text |

`live` is true when `ended_at` is `null`. Each step is `{"seq", "kind", "content", "update", "at"}`, in `seq` order. `kind` is `response` (assistant text) or `tool` (one tool call; `content` is its name, `update` is the merged tool-call update).

An unknown agent name in `rt://agent/{name}`, an unknown or non-numeric turn id, a turn of another tenant, and an unknown URI shape all read as not found (`-32002`).

## JSON-RPC errors

| Code | When |
|---|---|
| `-32700` | the body is not JSON (HTTP 400) |
| `-32601` | `an agent session has no resources` for an agent token calling a resource method; `method not found` for any other unknown method |
| `-32602` | `unknown tool`: an unknown tool name, or a tool the token's kind does not have (an agent calling `receive`) |
| `-32002` | `resource not found` |
| `-32000` | a database error. The text is `db: <error>` when the hub cannot connect, and the bare error otherwise |
| HTTP 401 | no token, or an unknown token |
| HTTP 405 | `GET /mcp` |

## Guarantees and loss modes

- **Receive is at least once.** A row stays pending until you pass `after`. Reading acks nothing. Process a row, then ack it. You may see a row twice.
- **A retried turn may omit a reply.** If a turn fails and the span is retried, the hub absorbs the retry's first sends to the same recipient and thread, up to the number the earlier attempts sent. A reply the first attempt only acknowledged, and never delivered, may therefore be left out. This is open.
- **Nothing is deleted from the wire.** Retiring an agent deletes its row, not its mail.
- **A send is fenced to a live turn.** An agent token writes only inside the live turn of its own session. A send after the lease ended is refused.
- **The harness calls your servers directly.** The runtime is not in that path. A turn that is retried may call the same tool again, so make those tools idempotent. This follows from retried turns; the runtime does not deduplicate calls to your servers.
- **Private hosts are refused at upsert, and DNS rebinding is a residual.** The hub resolves a hostname when you call `agent`. The harness resolves it again at connect time. A name that resolves to a public address at upsert and a private one later is not caught. Egress policy on the harness process is the containment. The checked ranges are loopback, link-local, private, unspecified, broadcast, `0.0.0.0/8`, `100.64.0.0/10`, and for IPv6 loopback, unspecified, unique-local and link-local, and IPv4-mapped IPv6 of the IPv4 ranges. A hostname that resolves to no address is refused as well. The operator may allow them with `ARUN_ALLOW_PRIVATE_SERVERS`, set to any non-empty value.
- **`resources/subscribe` is not built.** The SSE stream is not built. `GET /mcp` is 405. Poll `receive`, or read `rt://turn/{id}`, which shows a live turn's steps so far.
