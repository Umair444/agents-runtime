# The model gateway

The gateway is the one place a provider key is used. A harness process is started pointed at the gateway. Its "API key" is a per-process token that starts with `g_`. The gateway swaps the token for the real key, forwards the call, streams the answer back, reads the usage, writes one `rt.call` row and adds the tokens to `rt.turn.spent`. A call over a cap is refused with 402 before it leaves.

The gateway is new in 1.1. The source is `src/gateway.rs`. For the harness side see {doc}`harnesses`. For the tables see {doc}`record`. For the turn lifecycle see {doc}`lifecycle`.

## What it protects and what it does not

:::{note}
In gateway mode the key never enters a harness process. A harness that can reach the network by another route, hold its own login, or use a keyless provider of its own is not contained by the gateway. Egress rules on the harness process and a fresh home per process are the containment for that. See the end of this page.
:::

## Credentials

A credential is a row in `rt.credential`.

| Column | Meaning |
|---|---|
| `tenant`, `name` | Primary key. |
| `base_url` | The provider's OpenAI-compatible root, for example `https://api.openai.com`. |
| `secret` | The provider key. |
| `daily_token_cap` | Input plus output tokens per UTC day, or NULL for no cap. |
| `client` | The client that stored it, or NULL if the operator stored it. |
| `shared` | An operator-stored credential that every client of the tenant may bind. Default false. |
| `created_at` | Row creation time. |

The secret is stored in plaintext in 1.1. Encryption at rest is roadmap, not built. The secret leaves the table only on the wire to the provider. No tool or resource returns it.

### Storing a credential from a client

The hub gives a client a write-only `credential` tool. Its description, byte for byte:

> Store a model provider key for your tenant, write-only: it is never readable again, through any tool or resource. Agents whose `credential` names it call the model through the runtime's gateway; the key never enters a harness process. base_url = the provider's OpenAI-compatible root (e.g. https://api.openai.com). daily_token_cap = input+output tokens per UTC day. A repeat replaces the key.

| Argument | Type | Required |
|---|---|---|
| `name` | string | yes |
| `base_url` | string | yes |
| `secret` | string | yes |
| `daily_token_cap` | integer | no |

The client tool list is `send`, `receive`, `credential`, `agent`. An agent's tool list is `send` only.

The result is `{"name": …, "stored": true, "replaced": <bool>}`. A repeat by the same client replaces `base_url`, `secret` and `daily_token_cap`. A repeat that omits `daily_token_cap` clears the cap. It leaves `shared` unchanged. Refusals, byte for byte:

| Case | Text |
|---|---|
| Another client of the tenant stored it | `credential <name> belongs to another client of this tenant` |
| The operator stored it | `credential <name> was stored by the operator` |
| `base_url` fails the host rule | the server-URL error text, see below. For a private host: `<name>: <host> resolves to a loopback, link-local or private address; the operator must allow that (ARUN_ALLOW_PRIVATE_SERVERS=1)`. For another scheme: `<name>: url must be http(s)://host[:port]/path`. |

A credential named `wire` is refused, because the name goes through the same check as a server name and `wire` is the hub's.

### Storing a credential as the operator

```bash
printf '%s' "$KEY" | arun credential <tenant> <name> <base_url> [daily_token_cap|-] [shared]
```

The secret is read from stdin and trimmed. An empty secret stops the command. The secret is not an argument and is not printed; the command logs only its length. The cap argument is a number. Any other value, `-` included, means no cap. The literal word `shared` as the next argument sets `shared = true`. Without it the credential is operator-only.

A repeat of the command replaces `base_url`, `secret`, `daily_token_cap` and `shared`. A repeat without a cap clears the cap. It leaves `client` unchanged.

### Ownership

| Stored by | `client` | Who may bind it to an agent |
|---|---|---|
| A client | that client | that client only |
| The operator | NULL | nobody, until `shared = true` (then every client of the tenant) |

### The base_url host rule

`base_url` goes through the same check as an agent's `servers` URLs. It must be `http(s)://host[:port]/path`. Unless `ARUN_ALLOW_PRIVATE_SERVERS` is set to any non-empty value, it may not name a loopback, link-local or private host. When private hosts are refused, a hostname is resolved at store time, and a name that does not resolve is refused. With `ARUN_ALLOW_PRIVATE_SERVERS` set, nothing is resolved at store time. The upstream HTTP client resolves the name again when it connects; see the limits at the end.

## Binding a credential to an agent

`rt.agent.credential` is the credential's name; the empty string means none. A client sets it through the `agent` tool. The hub checks it in the agent's tenant:

| Case | Text |
|---|---|
| No such name in the tenant | `credential <name>: no such credential in your tenant` |
| Another client's | `credential <name> belongs to another client of this tenant` |
| Operator-stored, not shared | `credential <name> was stored by the operator and is not shared` |

Changing `credential`, `harness`, `model`, `pool` or `servers` on an existing agent sets its `session_id` to NULL. The next turn opens a new session. The harness process key includes the credential, so agents with different credentials never share a process.

An agent with a credential waits when this runtime has no gateway (`ARUN_GATEWAY` unset) or its harness has no `gateway` mapping. The dispatcher logs this once per tenant, agent, harness and credential: `dispatch: <agent>: credential '<name>' needs a gateway and a harness with a gateway mapping; its mail waits`. The mail stays pending.

## Tokens

A token is a row in `rt.gateway_token`.

| Column | Meaning |
|---|---|
| `token` | `g_` followed by random text. Primary key. |
| `tenant`, `pool`, `harness`, `model`, `credential` | What the process was started for. |
| `pgid` | The process group of the harness. Ties the token to its live turns. |
| `owner` | The runtime that minted it. Attribution never crosses runtimes. |
| `created_at`, `revoked_at` | Lifetime. A call with a revoked token gets 401. |

One token is minted per gateway-mode process, at spawn. Its row is written after the process starts and before the process serves a turn. The same spawn writes an `rt.proc` row with the owner, the pgid, the process start time and the token.

The token is revoked in two places:

- `drop_proc` kills the process, removes its home, revokes the token and deletes its `rt.proc` row.
- The dispatcher sweep. If the owner of an `rt.proc` row has no fresh `rt.runtime` heartbeat, the successor kills that process group, revokes the token and deletes the row. The kill is skipped if the pgid's start time no longer matches the recorded one (pid reuse). The sweep covers idle processes, which have no lease.

## Harness mappings

Two fields of a harness spec in `harnesses.json` make it gateable.

| Field | Meaning |
|---|---|
| `gateway` | Environment variables for the process. Values may use `{url}` (the gateway's base, for example `http://127.0.0.1:8480`) and `{token}`. Empty or absent means the harness cannot be gated. |
| `gateway_files` | Files written into the process's home before spawn, path to content. Paths and contents may use `{home}`, `{token}`, `{url}` and `{model}`. Mode 0600. |

In gateway mode the runtime creates a fresh, ephemeral home for each process. `{home}` is that directory. Values in the spec's own `env` may also use `{home}`. The home is removed when the process is dropped. Nothing a previous run stored in a home (a key, a login) can reach the new process.

A gateway-mode process gets no `pass` keys. For an agent without a credential, the spec's `pass` list applies as before. An agent with a credential never falls back to `pass`: with no gateway or no mapping its mail waits (see above).

### Codex

```json
"codex": {
  "argv": ["codex-acp"],
  "env": {"HOME": "{home}", "CODEX_HOME": "{home}/.codex"},
  "pass": ["OPENAI_API_KEY"],
  "model_via": "fixed",
  "gateway": {"OPENAI_API_KEY": "{token}"},
  "gateway_files": {
    "{home}/.codex/config.toml": "model = \"{model}\"\nmodel_provider = \"arun\"\napproval_policy = \"never\"\nsandbox_mode = \"workspace-write\"\n\n[model_providers.arun]\nname = \"arun gateway\"\nbase_url = \"{url}/v1\"\nenv_key = \"OPENAI_API_KEY\"\nwire_api = \"responses\"\n"
  }
}
```

Why. Codex ignores `OPENAI_BASE_URL`. For its built-in provider it reads the key only from `auth.json`. So the home gets a `config.toml` with a custom `model_provider`. Its `base_url` is the gateway and its `env_key` names the variable that holds the token. The example's note says `gpt-5.4-nano` rejects Codex's `tool_search` tool, so use `gpt-5.4-mini` or above.

### opencode

```json
"opencode": {
  "argv": ["opencode", "acp"],
  "env": {"HOME": "{home}", "XDG_CONFIG_HOME": "{home}/.config", "XDG_DATA_HOME": "{home}/.local/share", "XDG_CACHE_HOME": "{home}/.cache"},
  "pass": ["OPENAI_API_KEY"],
  "model_via": "fixed",
  "gateway": {"OPENAI_API_KEY": "{token}"},
  "gateway_files": {
    "{home}/.config/opencode/opencode.json": "{\"$schema\": \"https://opencode.ai/config.json\", \"model\": \"arun/{model}\", \"small_model\": \"arun/{model}\", \"disabled_providers\": [\"opencode\", \"openai\"], \"provider\": {\"arun\": {\"npm\": \"@ai-sdk/openai-compatible\", \"name\": \"arun gateway\", \"options\": {\"baseURL\": \"{url}/v1\", \"apiKey\": \"{env:OPENAI_API_KEY}\"}, \"models\": {\"{model}\": {\"name\": \"{model}\", \"reasoning\": false, \"tool_call\": true, \"options\": {\"reasoningEffort\": \"none\"}}}}}, \"autoupdate\": false, \"share\": \"disabled\"}"
  }
}
```

Why. The config defines a custom OpenAI-compatible provider named `arun`, pointed at the gateway, with the model pinned. The built-in providers `opencode` and `openai` are disabled. opencode's native `openai` provider adds reasoning options that some models reject once a custom base URL is set. opencode also falls back to its own free provider when a model is unavailable. In one measured day, 303 of 684 stream events were served by that built-in model, not the requested one. The pinned config removes the fallback.

## Requests

The gateway speaks HTTP/1.1 and reads the request body by `Content-Length` only.

| Step | Rule | Result |
|---|---|---|
| Token prefix | `Authorization: Bearer g_…` present | else 401 |
| Path | In the allow-list below | else 404 |
| Token | Known and not revoked, and its credential still exists | else 401 |
| Upstream URL | Built and checked, see below | else 400 |
| Caps | See Caps | 402 |
| Upstream | Sent with `Authorization: Bearer <secret>` | transport failure is 502 |

Error bodies are `{"error": {"message": …, "type": "arun_gateway", "code": <status>}}`.

### Allowed paths

`ALLOWED_PATHS` is exactly:

```text
/v1/chat/completions
/v1/responses
/v1/embeddings
/v1/models
```

A path matches if it equals one of them or continues it after a `/` (for example `/v1/models/<id>`). A query string or fragment is ignored in the match. Any other path gets 404. The path must start with `/`. It is refused if it has an empty segment, a `.` or `..` segment, a `%` or a backslash.

### The host cannot move

The gateway builds the upstream URL from the credential's `base_url` plus the path. After parsing, it asserts that scheme, host, port and userinfo equal the base's. It then checks that the path the provider will see, relative to the base's own path, is still an allowed path. A crafted request line such as `@evil.com/x` or `//evil.com/x` is refused, so the key cannot be sent to another host.

### Body rewrites

Applied to a JSON body (`Content-Type` starting `application/json`) that parses as JSON:

| Rewrite | When |
|---|---|
| `model` is set to the token's model (the agent row's) | always; the body cannot choose the model |
| `max_tokens` becomes `max_completion_tokens` | path contains `/chat/completions` and the body has no `max_completion_tokens` |
| `stream_options.include_usage` is set to true | streaming chat completions |

No other change is made to the body.

## Usage

| Response shape | Input | Output |
|---|---|---|
| Chat completion | `usage.prompt_tokens` | `usage.completion_tokens` |
| Responses result | `usage.input_tokens` | `usage.output_tokens` |
| `response.completed` event | `response.usage.input_tokens` | `response.usage.output_tokens` |
| Embeddings | `usage.prompt_tokens` | absent, recorded as 0 |

For a stream, the gateway reads the last `data:` event that carries usage.

If a response carries no usage, the gateway estimates: input is the request body bytes divided by 4, output is 0, and `rt.call.estimated` is true. Two cases apply. A non-streaming response is estimated only when its status is 200 and the path does not contain `/models`. A streaming response with no usage is always estimated. Response bytes are never counted as tokens. A model list or an error response is recorded with NULL tokens.

## Attribution

The gateway finds the live turns (`ended_at IS NULL`) whose `harness_pgid` equals the token's `pgid`, in the token's tenant and owner.

| Live turns | `rt.call.turn_id` | `shared` |
|---|---|---|
| exactly one | that turn | false |
| none | NULL | false |
| more than one | NULL | true |

Only a call attributed to one turn adds to that turn's `rt.turn.spent`. The turn cap is enforced only for such a call.

:::{note}
Exact per-turn metering needs one live turn per process. With more, the call is still metered against the process and the credential, and flagged `shared`, but no turn cap can act on it. The general fix is a per-session credential in ACP. That extension is not built.
:::

## Caps

| Cap | Where | Check |
|---|---|---|
| `rt.agent.turn_token_cap` | per turn | Before forwarding, if the call is attributed to one turn and `spent >= cap`: 402 `turn token cap reached (<spent> of <cap> input+output tokens)` |
| `rt.credential.daily_token_cap` | per credential | Before forwarding: the sum of `tokens_in + tokens_out` over `rt.call` rows of the credential since 00:00 UTC; if `>= cap`: 402 `daily token cap of credential <name> reached (<used> of <cap>)` |

A refused call is recorded as an `rt.call` row with status 402, no tokens and `note` set to `turn_cap` or `daily_cap`. It adds nothing to `spent`. The turn cap is checked first.

Turn cap, end to end:

- The dispatcher's heartbeat fences the attempt with `budget` when the usage the harness streams over ACP, or `rt.turn.spent` as the gateway recorded it, is above the cap. The first is checked every 250 ms, the second on each database beat.
- An attempt whose turn the gateway refused with a turn cap ends with `stop_reason = budget`. A `budget` end counts as an attempt on the span, so a span that keeps hitting the cap is quarantined after `ARUN_MAX_ATTEMPTS` attempts and the sender is told.
- The check runs before the call, so the call that crosses the cap is not stopped. Concurrent calls of one turn can add more before `spent` moves. No bound on the overshoot is guaranteed.

Daily cap: an attempt whose turn the gateway refused with a daily cap (and with no turn-cap refusal) ends with `stop_reason = held`. A `held` end never counts as an attempt. The agent is not claimed again for 10 minutes. The check-then-forward is not atomic. The overshoot is bounded by the number of concurrent calls times the largest call. The day is UTC. Estimated rows count like measured ones.

## Streams and writes

A streaming response is drained to its end even if the client has gone. A cancelled turn is a call the provider bills, so it must be counted.

The `rt.call` insert is retried once on a fresh connection. If that also fails, the gateway logs `gateway: FAILED to record a call (…); the caps undercount by it`. A call whose record is lost is not counted by the caps. The log line says so.

## Logs and debugging

- Each recorded call logs one line: tenant, harness, model, path, status, `in=`, `out=`, `(estimated)` if estimated, `turn=` and `shared`.
- An upstream status of 400 or above on a non-streaming call logs the status and the first 300 bytes of the body.
- `ARUN_GATEWAY_DEBUG` (any non-empty value) logs the shape of each JSON request body: its top-level keys and the fields `model`, `stream`, `reasoning`, `include` and `text`. A body that does not parse as JSON is logged as its first 300 bytes instead. A JSON prompt is not logged. Use it when a provider rejects a harness's requests.
- The bypass detector runs when a credentialed turn closes normally with steps or usage. It counts the turn's `rt.call` rows with status below 400, including `shared` calls of the same tenant made by the turn's own process while it ran. It flags the turn if there are none, or if the usage the harness reported is more than a quarter above the gateway-metered sum. A flagged turn gets `BYPASS: …` in `rt.turn.error`, a log line, and an `rt.message` from `arun` to each sender in the span, in thread `arun-bypass-<agent>` with `reply_to` set to the span start. It means the harness reached a model by another route. It cannot stop that call; see {doc}`operations`. It was not proven on a real bypass in 1.1; see {doc}`measurements`.
- `ARUN_HARNESS_STDERR` (any non-empty value) sends harness stderr to the runtime's log. By default it is dropped.

## Running it

| Mode | How |
|---|---|
| Inside the runtime | Set `ARUN_GATEWAY=<addr>` for `arun run`, for example `127.0.0.1:8480`. Harnesses get `http://<addr>` as `{url}`. |
| Alone | `arun gateway` serves on `ARUN_GATEWAY`, default `127.0.0.1:8480`. It needs only `ARUN_DSN`. |

`arun run` needs a `harnesses.json` entry with a `gateway` mapping for every harness that serves a credentialed agent. Migrate first with `arun migrate`; the gateway tables are additive. See {doc}`operations` for the other variables.

## Tested

`tests/gateway.rs` and `tests/hub.rs` run against a real Postgres and are skipped unless `ARUN_TEST_DSN` is set. They cover: 401 for a missing, unknown or revoked token; 404 for `/v1/files`, a host-moving path and a dot-segment path; the real key reaching a fake provider while the token does not; the forced model; embedding usage with no output; attribution to one turn and `shared` for two; streamed usage; the turn cap and the daily cap returning 402; credential ownership, write-only storage, scheme and private-host refusals, and the binding rules. `lab/gateway_test.sh` and `lab/proc_sweep_test.sh` run the same on real harnesses and kill a runtime to check the sweep; they need a provider key and are not part of the test suite.

## What it cannot contain

- A harness with its own keyless provider, or a stored login, can call a model without the gateway. The fresh home removes stored logins that a previous run left. Egress rules on the harness process are the containment for the rest.
- DNS rebinding. A `base_url` hostname is checked when it is stored, and only when private hosts are refused. It is resolved again when the gateway connects. A name that resolves to a public address at one time and a private address at another is not caught.
- Plaintext keys in the database. Anyone who can read `rt.credential` can read the keys.

:::{note}
If the bypass check itself cannot read `rt.call`, it fails closed: the turn is marked `BYPASS: the bypass check itself could not read rt.call…` and the sender gets the same alert. A check that cannot run is not a clean turn.
:::


## Key chains and other providers (1.5)

A credential has a **kind**, the wire its provider speaks: `openai` (OpenAI-compatible: OpenAI, OpenRouter at
`https://openrouter.ai/api`, any compatible host; the default) or `anthropic` (the Messages API, `x-api-key`). A
harness whose gateway env speaks the Messages API (Claude Code: `ANTHROPIC_BASE_URL={url}`, `ANTHROPIC_API_KEY={token}`)
sets `"kind": "anthropic"` in its spec.

```json
{"name": "work", "base_url": "https://api.openai.com", "secret": "…", "fallback": ["router"]}
{"name": "router", "base_url": "https://openrouter.ai/api", "secret": "…", "model_map": {"gpt-5.4-mini": "openai/gpt-5.4-mini"}}
```

**fallback** names your other credentials of the same kind (yours, or ones the operator shared), tried in order when
a provider refuses before answering: 401, 402, 403, 429 or 5xx. Each attempt is its own `rt.call` row on the credential
that made it, the refused one noted `fallback`. The gateway's own refusals (a turn or daily cap, 402) never fall back,
and a credential over its daily cap is skipped. **model_map** gives a provider's own id for a model where it differs.

A provider that breaks a stream after answering began cannot be fallen back from (the harness has the first bytes):
the call is noted `midstream`, the turn ends `infra` (never an attempt), and after three broken streams on one turn
the gateway forwards none of its calls.

`rt://credentials` lists your credentials and the shared ones: name, kind, host, chain, daily cap, and `mine`. Never a
secret. `credential(name, retire=true)` (1.5.1) deletes one of yours: an agent naming it is refused at its next call,
its processes' gateway tokens are revoked, and a chain that names it skips it.
`rt://harnesses` lists the runtime's harnesses with the credential kind each speaks and the vendor login it can run
on without one, so a client offers only pairs that run.
