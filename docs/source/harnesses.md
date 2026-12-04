# Harnesses and ACP

A harness is a coding-agent program that runs one agent turn. The runtime drives it over the Agent Client Protocol (ACP), JSON-RPC over the harness's stdin and stdout. The client sends `initialize`, `session/new`, `session/set_config_option`, `session/prompt` and the notification `session/cancel`. It receives `session/update` and `session/request_permission`. It uses no other ACP method. The ACP client is `src/acp.rs`; the process pool is `src/pool.rs`.

An agent is a row in `rt.agent`; its `harness` and `model` columns pick its body. See {doc}`agents` for the row and {doc}`design` for the rationale.

## harnesses.json

`arun run` reads `harnesses.json` at startup. The path is `ARUN_HARNESSES`, default `<ARUN_HOME>/harnesses.json`. The file is a JSON object from harness name to spec. A missing or invalid file stops `arun run`.

| Field | Default | Meaning |
|---|---|---|
| `argv` | required | Command and arguments to spawn. |
| `env` | `{}` | Environment variables set in the harness process. |
| `pass` | `[]` | Names of runtime environment variables copied into the harness process. A name that is unset in the runtime is skipped. |
| `model_via` | `"fixed"` | How the harness is told the model: `"option"`, `"env:NAME"` or `"fixed"`. |
| `streams` | `true` | Whether the harness emits `session/update` during a turn. |
| `gateway` | `{}` | Environment variables that point the harness at the model gateway. Values may use `{url}`, `{token}`, `{home}` and `{model}`. Used only for an agent with a credential. Empty means the harness cannot be gated. |
| `gateway_files` | `{}` | Files written into the process's ephemeral home before spawn, path to content. Paths and content may use `{home}`, `{token}`, `{url}` and `{model}`. Mode `0600`. |

A key that starts with `_` (the examples use `_note`) is not a field; the examples use it for notes. See {doc}`gateway` for credentials and tokens, and "Gateway mode" below for what the runtime does with `gateway` and `gateway_files`.

`model_via` values:

- `option`: the runtime sets the model per session with `session/set_config_option`.
- `env:NAME`: the runtime sets the environment variable `NAME` to the agent's model when it spawns the process.
- `fixed`: the harness uses whatever it is configured with. The agent's `model` column does not reach it.

An example file with `opencode`, `dsh`, `claude`, `codex` and `pi` entries is `lab/harnesses.example.json`. The `opencode` and `codex` entries carry `gateway` and `gateway_files` mappings.

## Processes and sessions

The runtime starts one harness process per (tenant, pool, harness, model, credential). The credential is empty for an agent without one. Many agent sessions share it. An agent's session is created on its first turn in that process.

A session that has a prompt in flight is never given a second turn. A second turn for it fails with `session busy: a previous prompt is still in flight`.

The process is spawned lazily, on the first turn that needs it. A process spawn is the slow part of a wake. Measured over six wakes, the median was 60 ms and the maximum 2.4 s; the slow ones waited on a spawn.

If a cancelled prompt is not acknowledged in time, the runtime kills the harness process. Its sessions are rebuilt from the wire on the next turn. See {doc}`lifecycle` for the rebuild.

## Spawning

The runtime spawns `argv` with the working directory set to the workspace of the agent whose turn caused the spawn. The process is shared, so later agents' sessions get their own workspace through `session/new`. The environment is cleared. The harness gets only:

1. the `env` object from its spec;
2. each variable named in `pass`, if set;
3. the model, if `model_via` is `env:NAME`;
4. `PATH` from the runtime, if the spec's `env` has no `PATH` (`/usr/bin:/bin` if the runtime has none).

In gateway mode (below) item 2 does not apply: the `gateway` variables are set instead of the `pass` variables.

Standard error goes to null, unless `ARUN_HARNESS_STDERR` is set to a non-empty value. Then the harness's standard error joins the runtime's log. Before the program runs, the child does three things:

1. `setsid`, so the harness leads its own process group. Its pid is its group id.
2. `PR_SET_PDEATHSIG` with `SIGKILL`, so the kernel kills the harness if the runtime dies.
3. A `getppid` guard: if the parent is already gone, the child kills itself. This closes the gap between fork and `prctl`.

PDEATHSIG reaches only the direct child. Tool children of the harness, such as a shell in the middle of a build, survive it. The group id and the process start time are recorded on the turn row (`harness_pgid`, `harness_start`). A successor runtime kills the whole group before it ends an orphaned lease.

Every spawned process is also recorded in `rt.proc` (owner, group id, start time, tenant, pool, harness, model, and the gateway token if any). A successor runtime sweeps the groups of a dead owner from that table and revokes their tokens. This reaches a process that held no lease at the time, such as an idle one. Measured: a harness that is a wrapper around a binary (Codex) lost the wrapper to `PDEATHSIG` when the runtime was killed and kept the binary; the successor killed the group in 11 s.

:::{note}
A tool that calls `setsid` itself leaves the process group and escapes the group kill. Only a cgroup contains that. It is not built.
:::

## Gateway mode

An agent with a credential runs its harness in gateway mode, if the runtime runs a gateway (`ARUN_GATEWAY`) and the harness spec has a non-empty `gateway`. The harness then holds no key. It holds a gateway token (prefix `g_`) and the gateway's address. If the agent has a credential and either condition fails, the process is not spawned and the turn does not start; the dispatcher leaves the message for a runtime that has both and logs that once per agent. See {doc}`gateway`.

For such a process the runtime does this, in order:

1. Mints a token and creates a fresh home directory for the process. The directory is `.homes/<id>` beside the agents' workspaces, where `<id>` is 16 characters of the token.
2. Writes each `gateway_files` entry into it, mode `0600`, after substituting `{home}`, `{token}`, `{url}` and `{model}`.
3. Sets each `gateway` variable, with the same substitutions. `{home}` is also substituted in the spec's own `env` values.
4. Passes no `pass` variables. The key never enters the process.
5. Records the token in `rt.gateway_token` (with its owner and group id) and the process in `rt.proc`.

When the process is dropped, the runtime kills it, removes the home, revokes the token and deletes its `rt.proc` row. A cancel that is not acknowledged drops the process the same way, and so does a turn that fails with `harness exited` or `stdin closed`.

`{home}` is substituted only in gateway mode. Without a credential, a spec that contains `{home}` gets the literal text.

The reason for the fresh home: a harness keeps state of its own. In measurement, opencode kept a real key in its auth store, and Codex read a key from `auth.json` left by an earlier run and preferred it to the environment. A new home per process leaves nothing for a previous run to leave behind.

The gateway meters every call. Its figure and the harness's own report can differ widely: in one measured run the harness reported 106 input tokens and the gateway metered 17,801. See {doc}`gateway` for how metering feeds the caps.

## The ACP conversation

### initialize

```json
{"protocolVersion": 1,
 "clientInfo": {"name": "arun", "version": "<crate version>"},
 "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}}}
```

The client offers no file-system methods. The harness uses its own file tools. The runtime keeps the harness's `agentCapabilities` and logs `loadSession` and `mcpCapabilities` when a process comes up.

### session/new

| Param | Value |
|---|---|
| `cwd` | The agent's workspace: `<ARUN_WORKSPACES>/<agent>`, created if missing. Default `<ARUN_HOME>/workspaces/<agent>`. |
| `mcpServers` | The hub first, then the agent's own servers. |

The first entry is always the hub:

```json
{"type": "http", "name": "wire", "url": "http://<ARUN_HUB>/mcp",
 "headers": [{"name": "Authorization", "value": "Bearer <agent token>"}]}
```

The token is minted for this session and stored on `rt.agent.token`. The name `wire` is reserved.

Next come the entries of `rt.agent.servers`, which has the form `[{name, url, headers: {k: v}}]`. The runtime converts each to `{"type": "http", "name", "url", "headers": [{"name", "value"}]}`. An entry without a `name` or `url`, or named `wire`, is dropped. A header whose value is not a string is dropped. The harness calls these servers directly; the runtime is not in that path. See {doc}`client-guide`.

:::{important}
Client servers must be HTTP. No harness measured (opencode, DeepSeek Harness, claude-agent-acp) advertises stdio MCP over ACP; they offer http and sse only. The runtime always sends `type: "http"`. A stdio server is not built.
:::

### session/set_config_option

Used only when `model_via` is `option`. The runtime looks for a config option with `id` `model` in the `configOptions` that `session/new` returned. If there is none, it does nothing. Otherwise it sends:

```json
{"sessionId": "<id>", "configId": "model", "value": "<matched value>"}
```

The runtime finds the value by walking the option's `options`, flattening groups. Entries are tried in this order, and the first rule that matches wins:

1. an entry whose `value` equals the agent's model;
2. an entry whose `name` equals the agent's model;
3. an entry whose `value` contains the model in double quotes, for example `"gpt-5.4-nano"`.

The third rule handles encoded values. DeepSeek Harness uses `["provider","model"]` as a string, so the agent's model `gpt-5.4-nano` matches the value `["openai","gpt-5.4-nano"]`. Matching is exact: `gpt-5.4-nan` matches nothing. With no match the session fails with `harness offers no model option matching '<model>'`.

### session/prompt

One call per turn. The prompt is a single text block:

```json
{"sessionId": "<id>", "prompt": [{"type": "text", "text": "<prompt>"}]}
```

A fresh session gets a prompt rebuilt from the database. On a first turn that is the charter, then memory, then recent wire history, then the unread messages. The call returns a `stopReason` and, if the harness sends it, a `usage` object with `inputTokens`, `outputTokens` and `cachedReadTokens`.

### session/update

One reader task owns the harness's stdout. It routes each `session/update` to the session it names. Updates for a session with no prompt in flight are dropped.

| `sessionUpdate` | What the runtime does |
|---|---|
| `agent_message_chunk` | Text accumulates into one `response` row in `rt.step`, rewritten at most every 250 ms and closed when a tool call starts or the turn ends. |
| `tool_call` | Opens a `tool` row holding the raw update. |
| `tool_call_update` | Merged into that tool row, matched by `toolCallId`. |
| `usage_update` | Recorded as the turn's usage and as the spent-token count for the per-turn cap. |
| anything else | Ignored, but counted as progress. |

Every update, whatever its kind, counts as progress, and progress extends the lease at the next beat. See {doc}`record` for the step rows and {doc}`lifecycle` for leases.

:::{warning}
opencode and DeepSeek Harness both deliver `usage_update` once, as the turn ends, not per step. The check on streamed usage for the per-turn token cap (`turn_token_cap` on `rt.agent`) therefore never fired in measurement for them. For an agent with a credential, the gateway also enforces the cap and the heartbeat fences on `rt.turn.spent`; see {doc}`gateway`. Without a credential, only the turn ceiling stops a looping agent.
:::

### session/request_permission

The reader answers in place, from a fixed policy. It picks the option whose `kind` is `allow_once`; failing that, `allow_always`. It replies with the result `{"outcome": {"outcome": "selected", "optionId": ...}}`. With neither option it replies with the result `{"outcome": {"outcome": "cancelled"}}`. There is no per-agent policy. Nothing confines the harness to the agent's workspace; the runtime allows.

A JSON-RPC id from the harness may be a number or a string. The runtime echoes it back as given. Codex sends string ids on its permission requests. Before 1.1 the router read a message with a string id as a notification, so Codex's tool calls hung for 60 s. The runtime's own requests use numeric ids.

Any other request from the harness gets a JSON-RPC error, code `-32601`, message set to the method name. The runtime also logs it: the method and the first 200 characters of the params. A notification from the harness other than `session/update` is logged by method name and otherwise ignored. Neither is an error for the turn. Both log lines go to the runtime's standard error.

### session/cancel

A notification. The runtime sends it when a turn is fenced and when a turn times out.

- Fenced: the lease ran out, the turn row ended elsewhere, or the token cap fired. The turn row stays live until the harness answers the prompt or is killed after the grace, so no second turn overlaps it.
- Timeout: the prompt did not end within `ARUN_MAX_TURN_S + ARUN_LEASE_S`.

After the cancel the runtime waits `ARUN_CANCEL_GRACE_S` (default 20) for the prompt to return, which is ACP's `stopReason: cancelled`. If it does not, the runtime kills the harness process group with `SIGKILL`. Every other session on that process loses its harness session and is rebuilt on its next turn. The turn's error text records `cancel acknowledged` or `cancel not acknowledged: harness killed`.

A fenced turn writes nothing after its fence: step writes check that the turn row is still live.

## Lease and progress

The turn row is the lease. The dispatcher beats every `ARUN_LEASE_S / 3` seconds. A beat extends the lease by `ARUN_LEASE_S`, never past `ARUN_MAX_TURN_S` after the turn started. It extends only if the harness produced a `session/update` since the last beat. A call to the hub's `send` tool also extends the lease.

A harness with `streams: false` gets no progress check: every beat extends the lease. Its lease follows the ceiling only. A silent hang on such a harness is detected only at `ARUN_MAX_TURN_S`.

| Variable | Default | Role here |
|---|---|---|
| `ARUN_LEASE_S` | `60` | Lease length, extended on progress. |
| `ARUN_MAX_TURN_S` | `900` | Hard ceiling from turn start. |
| `ARUN_CANCEL_GRACE_S` | `20` | Wait for a cancelled prompt before the kill. |
| `ARUN_ORPHAN_S` | `15` | A lease whose owning runtime has not written its own heartbeat for this long is an orphan. |
| `ARUN_HARNESSES` | `<ARUN_HOME>/harnesses.json` | The spec file. |
| `ARUN_WORKSPACES` | `<ARUN_HOME>/workspaces` | Parent of the agents' workspaces. |
| `ARUN_HUB` | `127.0.0.1:8470` | Hub address; harnesses get `http://<ARUN_HUB>/mcp`. |
| `ARUN_HUB_URL` | `http://<ARUN_HUB>/mcp` | The URL harnesses are given for the hub, when it differs from the bind address. |
| `ARUN_HARNESS_STDERR` | unset | Non-empty: harness standard error joins the runtime's log. |
| `ARUN_GATEWAY` | unset | Gateway address; set to run the gateway inside `arun run`. |

## The harnesses

| Harness | Command | MCP | Streams | Model | Status |
|---|---|---|---|---|---|
| opencode | `opencode acp` | http, sse | yes | `fixed`; gated by its own catalog | Driven end to end, with and without the gateway. |
| DeepSeek Harness | `dsh --profile acp --patch <file>` | http, sse | no | `model_via: option` | Driven end to end. |
| Claude Code | `claude-agent-acp` | http, sse | not recorded | `fixed` | Driven end to end. No gateway mapping in the example. |
| Codex | `codex-acp` | not recorded | not recorded | `fixed` | Driven end to end, through the gateway. |
| Pi | `pi-acp` (`harnesses/pi`) | http, by patch | not recorded | `fixed`, gateway only | Driven end to end, through the gateway (a wire message woke it; it replied with the hub's `send`, `reply_to` set). |

All five have been driven through `arun`: a wire message wakes the agent, the agent replies through the hub's `send`.

### opencode

Run it as `opencode acp`. It streams chunks and tool calls, so the progress lease works. opencode gates models on its own catalog. In measurement, a model missing from the catalog did not run, and a model declared in opencode's config was ignored; it ran after the model was added to opencode's cached catalog. Set `model_via` to `fixed`. The agent's `model` column still names the process (it is part of the process key), but without the gateway it does not choose the model.

Two faults were measured. First, opencode falls back to its own built-in free provider when the model is unavailable. In one day's logs, 303 of 684 stream events were served by that provider, so some earlier runs labelled with the OpenAI model were not. Second, its native `openai` provider sends reasoning options that some models reject once a custom base URL is set.

Gateway mode avoids both. The example's `gateway_files` writes `.config/opencode/opencode.json` into the ephemeral home. It defines a custom OpenAI-compatible provider named `arun` (package `@ai-sdk/openai-compatible`) with `baseURL` `{url}/v1` and the token as its key. It pins `model` and `small_model` to `arun/{model}`, sets `reasoningEffort` to `none`, and lists `opencode` and `openai` in `disabled_providers`. The example's `gateway` sets `OPENAI_API_KEY` to `{token}`, and its `env` sets `HOME` and the three XDG directories under `{home}`. The compatible provider sends `max_tokens` on chat completions, which current OpenAI models reject. The gateway rewrites it to `max_completion_tokens`. Measured through the gateway: a one-message task made 3 calls, all attributed to the turn.

Measured: a one-process-per-turn run peaked at 474 MB RSS (process tree). As a long-lived server, resident cost was about 6.5 MB per session.

### DeepSeek Harness

Run it as `dsh --profile acp --patch <file>`. It takes the model per session through the config option, with the `["provider","model"]` value encoding, so use `model_via: option`. It emits no `session/update` until the turn ends, so set `streams: false`. Without that, a progress lease would starve and fence every turn. Its lease follows the ceiling only. It advertises http and sse MCP only.

Measured: a one-process-per-turn run peaked at 292 MB RSS; as a server, resident cost was about 0.4 MB per session.

### Claude Code

Use the ACP adapter `claude-agent-acp`. A subscription login is a `HOME` directory, not a key. Set `HOME` in `env` to the directory that holds the login; the harness process runs as that `HOME`, and `pass` stays empty. Claude Code has no multi-session server mode: it runs one CLI process per session, about 340 MB each when measured. The adapter advertises a per-session `systemPrompt.override`. The runtime does not use it; the charter goes in the prompt.

Status: driven through `arun` end to end. A message woke the agent and its reply reached the wire through the hub's `send`. Claude Code does not list the hub's tools up front. In the measured run its steps show it reaching `mcp__wire__send` through its own ToolSearch tool first. The example has no `gateway` mapping, so an agent with a credential cannot use this harness.

### Codex

Use the upstream adapter `codex-acp`. Status: driven through `arun`, through the gateway. Its MCP transports and whether it streams are not recorded. The example sets `model_via` to `fixed`. In gateway mode the model comes from the `config.toml` the runtime writes (`{model}`).

Four facts from measurement:

- Codex reads its key for the built-in provider only from `CODEX_HOME/auth.json`. It never reads it from the environment, and it ignores `OPENAI_BASE_URL`. A stale `auth.json` was used in preference to the environment.
- In gateway mode the example writes `{home}/.codex/config.toml` with a custom `model_provider` named `arun`: `base_url` is `{url}/v1`, `env_key` is `OPENAI_API_KEY` (set to the token by `gateway`), `wire_api` is `responses`. It also sets `model`, `approval_policy = "never"` and `sandbox_mode = "workspace-write"`.
- Codex sends its permission requests with string JSON-RPC ids. The runtime answers them; see `session/request_permission` above.
- `gpt-5.4-nano` rejects Codex's `tool_search` tool with a 400. Use `gpt-5.4-mini` or above. Measured through the gateway with `gpt-5.4-mini`: 2 calls, both attributed.

`codex-acp` is a wrapper around a binary. The wrapper dies with the runtime; the binary can survive. The `rt.proc` sweep covers it.

## Costs

- **Process spawn.** The first turn on a new (tenant, pool, harness, model, credential) pays it. Measured maximum wake latency was 2.4 s, caused by a spawn.
- **Prompt cache.** The working directory is part of the cached prompt. Each agent has one stable workspace path, never a temporary directory. With a fixed directory, a Claude Code wake re-cached 0 prompt tokens after the first; with a fresh directory per wake it re-cached 13,440.
- **Harness system prompt.** Claude Code's own system prompt measured about 24k tokens per wake, before the charter. It is cheap only as a cache hit.
- **Rebuilds.** After a kill or a harness move, sessions start fresh from the wire. A fact an agent saw only in a tool result is not in the wire and is lost.


## Session options, resume and the hub

Three more fields of a harness spec, for long-lived agents whose world is not the runtime's:

| Field | Default | Effect |
|---|---|---|
| `session_meta` | none | ACP `_meta` sent with every `session/new` and `session/load`, its strings templated with `{workspace}`, `{agent}` and `{model}`. For options ACP has no field for: claude-agent-acp reads `_meta.claudeCode.options` (for example `strictMcpConfig: true` with `extraArgs: {"mcp-config": "{workspace}/.mcp.json"}`, so the session's MCP servers are exactly that file's and not the login user's). |
| `resume` | `false` | When the process does not hold the agent's session and `rt.agent.session_id` names one, reopen it with `session/load` (the harness must advertise `loadSession`). The conversation survives a restart or a reap. A load that fails never opens a new session in its place: the turn ends `held` (never an attempt) and its mail waits until the session is restored or `agent(session='')` clears it. |
| `framing` | `wire` | `raw` puts a turn's mail to the session as the bodies alone, with no runtime header: for a client whose messages carry their own envelope and whose harness reads its charter from its own files. |
| `hub` | `true` | Give sessions the hub's `send`. `false` for an agent whose own world already has a send path, so it has one, not two. |

A resident of a client like astryx is typically: its own `pool`, `keep: forever`, a `workspace` that is its home on
the host, a long `max_turn_s`, and a harness spec with `resume: true`, `hub: false` and a `session_meta` that pins its
MCP world to its home's file.
