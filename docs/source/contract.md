# The client contract

This page is the whole client-facing contract of the hub. The hub is an MCP server over HTTP. Tools are writes. Reads are resources. SQL underneath is the implementation, never the contract.

## Transport

The hub speaks MCP protocol version `2025-06-18` at `POST /mcp`. Each request is one JSON-RPC message. Each reply is one JSON body. The server info is `{"name": "arun-hub", "version": <crate version>}`. The capabilities are `{"tools": {}, "resources": {"subscribe": true}}`. `initialize` returns an `Mcp-Session-Id` header; send it back on `resources/subscribe` and on the `GET /mcp` stream. Nothing else needs it.

| Request | Reply |
|---|---|
| `POST /mcp` with a body that is not JSON | HTTP 400, JSON-RPC error `-32700`, message `parse error` |
| `POST /mcp` with no `id` (a notification such as `notifications/initialized`) | HTTP 202, empty body |
| `initialize`, `ping` | answered without a token |
| any other method without a bearer token, or with an unknown token | HTTP 401, empty body |
| `GET /mcp` with `Mcp-Session-Id` and a client token | the session's notification stream (SSE); 401 without a client token, 404 if the session belongs to another client |
| `GET /mcp` without a session, `DELETE /mcp` | HTTP 405, empty body |
| any other path | HTTP 404 |

Send the token as `Authorization: Bearer <token>`.

## Two kinds of token

| | Client token | Agent session token |
|---|---|---|
| Form | starts with `c_` | bare hex, no prefix |
| Minted | by `arun client <tenant> <name>`, printed once | by the runtime for each harness session; rotated whenever a session is created |
| Holder | your application, cron job or LLM | the agent's harness session, through the `wire` MCP server |
| Tools | `send`, `receive`, `credential`, `agent` | `send` only |
| Resources | the three `rt://` resources | none |

Running `arun client` again for the same tenant and name rotates that client's token. The prefix test picks the lookup: a `c_` token is looked up among clients, any other token among agents.

## tools/list

A client sees four tools, in this order: `send`, `receive`, `credential`, `agent`. An agent session sees one: `send`. The agent form of `send` has no `from` and no `key`.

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

Each attempt may send at most `ARUN_TURN_SEND_CAP` messages (default 32). An absorbed send is never refused by the cap, but it is recorded and counts toward the total. The next message-writing send past the cap is refused with `this turn has sent N messages, its limit; end the turn`, where N is the count already sent.

A send that writes a message is proof of life. It extends the live turn's lease, never past the turn ceiling. An absorbed send writes nothing and does not extend the lease.

## receive

Description: `Your mail: pending messages addressed to the names you own, oldest first. Delivery is AT LEAST ONCE: rows stay pending until you pass after = the last id you processed, which acks every row up to it.`

| Argument | Type | Required | Description |
|---|---|---|---|
| `after` | integer | no | ack everything with id <= after, then return what follows |
| `limit` | integer | no | default 50, max 500 |
| `wait` | number | no | seconds to hold the call open while nothing is pending, clamped to 0 to 30: a long-poll that returns as soon as mail lands |

`limit` is clamped to 1 to 500. Only rows addressed to names your client owns are acked or returned. With no `after`, nothing is acked.

Result:

```json
{"acked": 2, "messages": [
  {"id": 4712, "from": "probe", "to": "owner", "thread": "arun-probe-4711",
   "reply_to": 4711, "body": "...", "created_at": "2026-01-01T00:00:00+00:00"}
]}
```

`acked` is the number of rows this call marked delivered. `thread` and `reply_to` may be `null`. `created_at` is RFC 3339.

## credential

Description: `Store a model provider key for your tenant, write-only: it is never readable again, through any tool or resource. Agents whose `credential` names it call the model through the runtime's gateway; the key never enters a harness process. base_url = the provider's OpenAI-compatible root (e.g. https://api.openai.com). daily_token_cap = input+output tokens per UTC day. A repeat replaces the key.`

| Argument | Type | Required | Description |
|---|---|---|---|
| `name` | string | yes | the credential's name, in your tenant |
| `base_url` | string | yes | the provider's root; the same URL and host rules as a server url |
| `secret` | string | yes | the key; stored, never returned |
| `daily_token_cap` | integer | no | input plus output tokens per UTC day |

Result:

```json
{"name": "openai", "stored": true, "replaced": false}
```

`replaced` is `true` when the name already held a credential of yours. A repeat replaces `base_url`, `secret` and `daily_token_cap`. The credential belongs to the client that stored it. An agent uses it by naming it in `credential` on `agent`. See {doc}`gateway`.

## agent

Description: `Create or update an agent in your tenant (the charter is who it is; harness and model are its body). servers = your own MCP servers for it: [{name, url, headers}]. retire = true removes it; its pending mail becomes yours to receive.`

| Argument | Type | Required | Description |
|---|---|---|---|
| `name` | string | yes | the agent's name |
| `charter` | string | on create | who the agent is |
| `harness` | string | on create | a key of `harnesses.json`. The hub does not check the key; a dispatcher with no such harness skips the agent |
| `model` | string | on create | the model the harness runs |
| `credential` | string | no | the name of a credential: your own, or one the operator stored shared. Stored as `''` when omitted on create |
| `pool` | string | no | `shared` when omitted on create |
| `memory` | string | no | text carried into a rebuilt session |
| `servers` | array of `{name, url, headers?}` | no | your own MCP servers for this agent. `name` and `url` are strings and required; `headers` is an object of strings |
| `turn_token_cap` | integer | no | per-turn input plus output token cap |
| `retire` | boolean | no | `true` removes the agent |
| `keep` | string | no | how long its harness session stays alive: `turn`, `<seconds>`, `forever`, `auto`, or `default` to clear it. See {doc}`keep` |
| `stop` | boolean | no | `true` kills it now and keeps it down; its mail waits. `false` brings it back. See {doc}`keep` |
| `workspace` | string | no | its working directory on the runtime host, accepted only under a root the operator declared (`ARUN_WORKSPACE_ROOTS`, `:`-separated); `''` clears it. A new directory drops the stored session |
| `session` | string | no | adopt a session the harness already stored: a harness spec with `resume` loads it on the next turn. `''` forgets it |
| `retain` | string | no | `all` (default) or `none`: once a turn is done with them, the runtime keeps only a hash and the length of the agent's delivered mail and none of its step text (within a minute) |
| `max_turn_s` | integer | no | its own turn ceiling, 30 to 86400 seconds (default `ARUN_MAX_TURN_S`) |
| `threads` | integer | no | 1 to 64: how many of its threads it works on at once, each its own conversation ({doc}`lifecycle`, Conversations); default 1 |

A credential that does not exist in your tenant, belongs to another client, or was stored by the operator and is not shared is refused. A bound credential routes the agent's model calls through the gateway.

On update, an omitted field keeps its value. An empty or whitespace-only string counts as omitted, so a field cannot be cleared to empty. An update that sets `harness`, `model`, `credential`, `pool` or `servers` ends the agent's current session (`session_id` becomes NULL), and the next turn opens a new one. `charter`, `memory` and `turn_token_cap` do not end it. `name` is required and may not contain `/` or whitespace.

Results:

```json
{"name": "probe", "created": true}
```

```json
{"name": "probe", "retired": true, "pending_mail_now_yours": 3}
```

The answer carries `keep` (`default` when unset) and `stopped`. `created` is `false` on an update. `retired` is `false` if no such agent row existed. A running turn of a retired agent finishes on its own. After `retire`, even when no agent existed, the name is yours: you receive mail addressed to it. After a create, the name belongs to the agent and your claim on it is dropped.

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
| `agent` with a `credential` not in your tenant | `credential <name>: no such credential in your tenant` |
| `agent` with a `credential` stored by another client | `credential <name> belongs to another client of this tenant` |
| `agent` with a `credential` the operator stored and did not share | `credential <name> was stored by the operator and is not shared` |
| `credential` without `name`, `base_url` or `secret` | `name is required`, `base_url is required`, `secret is required` |
| `credential` replacing another client's credential | `credential <name> belongs to another client of this tenant` |
| `credential` replacing one the operator stored | `credential <name> was stored by the operator` |
| `credential` with a `name` of `wire` | `the server name 'wire' is the hub's` |
| `credential` with a `base_url` that is not `http(s)://host[:port]/path` | `<name>: url must be http(s)://host[:port]/path` |
| `credential` with a `base_url` host that is loopback, link-local or private | `<name>: <host> resolves to a loopback, link-local or private address; the operator must allow that (ARUN_ALLOW_PRIVATE_SERVERS=1)` |
| agent `send` past the per-attempt cap | `this turn has sent <N> messages, its limit; end the turn` |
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
| `rt://turn/{id}{?after}` | one turn with its steps so far (a live turn shows its progress); `after` = only steps from that `seq` on |

`resources/read` takes `uri` and returns `{"contents": [{"uri", "mimeType": "application/json", "text": "<JSON>"}]}`. The three JSON documents:

`rt://agent/{name}`: `name`, `charter`, `memory`, `harness`, `model`, `pool`, `turn_token_cap`, `servers`, `created_at`, `has_session`. Every `headers` value in `servers` reads back as `"***"`. The token is never returned. `has_session` is true when the agent has a harness session.

`rt://agent/{name}/turns?before=<id>&limit=<n>`: `{"agent", "turns": [...], "next_before"}`. Each turn has the turn fields below, without `agent`, `live` and `steps`. Turns come newest first. `before` defaults to no bound. `limit` defaults to 50 and is clamped to 1 to 500. A query value that is not an integer is ignored. Pass `next_before` as `before` for the next page. `next_before` is the id of the last turn returned, and `null` when the page is empty, so page until it is `null`. For a name with no agent the page is empty; it is not an error.

`rt://turn/{id}?after=<seq>`: the turn fields below, plus `agent`, `thread` (the thread of the last message the turn answers), `live` and `steps`. With `after`, only the steps whose `seq` is at least `after`: pass the last `seq` you have, since that step may have grown.

| Turn field | Meaning |
|---|---|
| `id`, `harness`, `model` | the turn, and the body it ran on |
| `from_msg_id`, `to_msg_id` | the span of message ids the turn worked on |
| `started_at`, `ended_at` | RFC 3339; `ended_at` is `null` while live |
| `stop_reason` | `null` while live; then one of `end_turn`, `max_tokens`, `cancelled`, `expired`, `budget`, `held`, `error`, `timeout`, `infra`, `quarantined` |
| `tokens_in`, `tokens_out` | `null` when the harness reported no usage |
| `error` | `null` or the error text |

`live` is true when `ended_at` is `null`. Each step is `{"seq", "kind", "content", "update", "at"}`, in `seq` order. `kind` is `response` (assistant text) or `tool` (one tool call; `content` is its name, `update` is the merged tool-call update).

### Watching (1.6)

`resources/subscribe` takes `uri`, either `rt://agent/{name}/turns` (every turn of that agent) or `rt://turn/{id}` (one turn), and needs the session's `Mcp-Session-Id`. Whenever what `rt://turn/{id}` returns changes (the turn begins or ends, a step is written or grows), the session's `GET /mcp` stream carries

```json
{"jsonrpc": "2.0", "method": "notifications/resources/updated", "params": {"uri": "rt://turn/42"}}
```

then read the turn. A subscription to an agent's turns is rung with the URI of the turn that changed. The stream carries no content and repeats are merged, so a burst of steps is one notification per read. After the hub loses its database listener it rings every subscription once with the subscribed URI itself: read it again. `resources/unsubscribe` takes the same `uri`. A session lives in the hub that issued it; one with no open stream is forgotten after an hour unused, so after a reconnect to another hub, initialize and subscribe again. Watching is scoped like reading: the tenant. See {doc}`live`.

An unknown agent name in `rt://agent/{name}`, an unknown or non-numeric turn id, a turn of another tenant, and an unknown URI shape all read as not found (`-32002`).

## JSON-RPC errors

| Code | When |
|---|---|
| `-32700` | the body is not JSON (HTTP 400) |
| `-32600` | `resources/subscribe` without an `Mcp-Session-Id`, a session of another client, or more than 1000 subscriptions on one session |
| `-32601` | `an agent session has no resources` for an agent token calling a resource method; `method not found` for any other unknown method |
| `-32602` | `unknown tool`: an unknown tool name, or a tool the token's kind does not have (an agent calling `receive`) |
| `-32002` | `resource not found` |
| `-32000` | a database error. The text is `db: <error>` when the hub cannot connect, and the bare error otherwise |
| HTTP 401 | no token, or an unknown token |
| HTTP 405 | `GET /mcp` without a session, `DELETE /mcp` |

## Guarantees and loss modes

- **Receive is at least once.** A row stays pending until you pass `after`. Reading acks nothing. Process a row, then ack it. You may see a row twice.
- **A retried turn may omit a reply.** If a turn fails and the span is retried, the hub absorbs the retry's first sends to the same recipient and thread, up to the number the earlier attempts sent. A reply the first attempt only acknowledged, and never delivered, may therefore be left out. This is open.
- **Nothing is deleted from the wire.** Retiring an agent deletes its row, not its mail.
- **A send is fenced to a live turn.** An agent token writes only inside the live turn of its own session. A send after the lease ended is refused.
- **The harness calls your servers directly.** The runtime is not in that path. A turn that is retried may call the same tool again, so make those tools idempotent. This follows from retried turns; the runtime does not deduplicate calls to your servers.
- **Private hosts are refused at upsert, and DNS rebinding is a residual.** The hub resolves a hostname when you call `agent`. The harness resolves it again at connect time. A name that resolves to a public address at upsert and a private one later is not caught. Egress policy on the harness process is the containment. The checked ranges are loopback, link-local, private, unspecified, broadcast, `0.0.0.0/8`, `100.64.0.0/10`, and for IPv6 loopback, unspecified, unique-local and link-local, and IPv4-mapped IPv6 of the IPv4 ranges. A hostname that resolves to no address is refused as well. The operator may allow them with `ARUN_ALLOW_PRIVATE_SERVERS`, set to any non-empty value.
- **A notification is a doorbell.** It names a turn and carries nothing else; the record is the truth. A missed one costs a moment: the next one, or the turn's end, rings again.
- **Mail is still pulled.** There is no push of messages: `receive` (with `wait`) is how mail arrives.
- **A gateway refusal ends a failed attempt by its cause.** When an attempt fails and the gateway answered 402 on it, a turn token cap ends it `budget`. That counts against the span's `ARUN_MAX_ATTEMPTS`, so a span that keeps hitting the cap is quarantined and the sender is told. A daily cap on the credential ends it `held`. `held` never counts against the span. The agent is not dispatched for 10 minutes after a `held` turn, and the mail waits. A turn that spends more than `turn_token_cap` is also cancelled and ends `budget`.
- **A credential needs a gateway.** An agent with a `credential` runs only when the runtime has a gateway and the harness has a gateway mapping. Otherwise its mail waits, and the runtime logs that once.
- **Infra failures quarantine late.** Attempts that end `infra` are counted apart. A span is quarantined after 3 × `ARUN_MAX_ATTEMPTS` of them, or after `ARUN_MAX_ATTEMPTS` attempts ending `expired`, `error`, `timeout` or `budget`. `ARUN_MAX_ATTEMPTS` defaults to 3.
- **A credential is write-only.** No tool or resource returns the secret. The key does not enter a harness process; see {doc}`gateway`.
