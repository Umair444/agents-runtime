# Operations

This page is for the person who runs `arun`: build it, configure it, start it, watch it, repair it, test it. Clients are covered in {doc}`client-guide`. The turn lifecycle (leases, orphans, quarantine) is covered in {doc}`lifecycle`. The harness table is in {doc}`harnesses`. The model gateway, which holds provider keys and meters every model call, is described in {doc}`gateway`; this page covers how to run it.

## Build

```sh
cargo build --release
```

The binary is `target/release/arun`. The release profile sets `opt-level = 3`, fat LTO, one codegen unit, `panic = "abort"` and `strip = true`. The minimum Rust version is 1.88. The runtime is Linux-only in practice: it uses `setsid`, `PR_SET_PDEATHSIG` and `/proc/<pid>/stat`.

## Commands

| command | does |
|---|---|
| `arun migrate` | Applies `sql/rt.sql` (embedded in the binary). Idempotent. Prints `arun: rt schema applied`. |
| `arun run` | The dispatcher and the hub in one process, and the gateway too when `ARUN_GATEWAY` is set. Reads `harnesses.json` first and exits if it is missing or invalid. |
| `arun hub` | The hub alone. No dispatcher, no harnesses, no `harnesses.json`. |
| `arun gateway` | The model gateway alone. Listens on `ARUN_GATEWAY`, or on `127.0.0.1:8480` if that is unset. Prints `gateway: listening on <addr>`. |
| `arun client <tenant> <name>` | Mints a client token for a tenant and prints it on stdout. |
| `arun credential <tenant> <name> <base_url> [daily_token_cap\|-] [shared]` | Stores a provider key as an operator credential. The secret is read from stdin and never printed. |

Every command needs `ARUN_DSN`. Without it the process prints `arun: ARUN_DSN is required` and exits 2. Any other command word prints the usage line and exits 1.

The schema policy is additive only: no column is renamed or removed, and a new column is nullable or defaulted. `sql/rt.sql` holds only `CREATE ... IF NOT EXISTS` statements, so `arun migrate` creates what is missing and never alters an existing table. It is safe to run on every deploy.

### Client tokens

`arun client default my-app` inserts a row in `rt.client` and prints a token of the form `c_` plus 32 hex characters. A repeat of the same command for the same `(tenant, name)` replaces the token. The old token stops working at once. That is how you rotate one.

The token is stored in clear in `rt.client.token`. Anyone who can read that table can act as the client. Treat database read access as token access.

### Credentials

`arun credential` stores a provider key in `rt.credential`. The key is read from stdin, so it stays out of the shell history and the process list:

```sh
printf '%s' "$PROVIDER_KEY" | arun credential default openai https://api.openai.com 2000000 shared
```

| argument | meaning |
|---|---|
| `<tenant>` `<name>` | The key of the row. A repeat of the same pair replaces the row's `base_url`, `secret`, `daily_token_cap` and `shared`. It leaves `client` as it was. |
| `<base_url>` | The provider's OpenAI-compatible root, for example `https://api.openai.com`. |
| `[daily_token_cap\|-]` | Input plus output tokens per UTC day for this credential. `-`, or any value that is not an integer, stores no cap. |
| `[shared]` | The literal word `shared` makes the credential usable by every client of the tenant. Anything else, or nothing, leaves it operator-only. |

It prints `arun: credential <name> of tenant <tenant> stored (<n> chars, never printed)` and whether it is shared. Leading and trailing whitespace of the secret is trimmed. An empty stdin fails with `arun: no secret on stdin`.

A credential made this way has no `client`. No client may bind it to an agent until you mark it shared or assign it a client (see Operator SQL below). A client can also store its own key with the `credential` tool; see {doc}`client-guide`. The secret is stored in clear in `rt.credential.secret`. Anyone who can read that table can read every key. Encryption at rest is not built.

### The gateway

`arun gateway` runs the gateway alone. `arun run` starts it in the same process when `ARUN_GATEWAY` is set. If it is unset, `arun run` starts no gateway and an agent that has a `credential` waits (see Model keys). What the gateway does is in {doc}`gateway`. The points an operator needs:

- It speaks plain HTTP on `ARUN_GATEWAY`. It has no TLS on that side. Harness processes on the same host reach it. Keep it on loopback.
- It accepts only a gateway token (`g_` plus 32 hex characters) as the bearer. Any other bearer, or none, gets 401.
- It forwards only `/v1/chat/completions`, `/v1/responses`, `/v1/embeddings` and `/v1/models` (and paths below them). Anything else is 404.
- It reads each credential from `rt.credential` on each call, so a replaced secret takes effect on the next call.
- It keeps up to 16 idle Postgres connections.
- `arun run` hands each gateway-mode harness the URL `http://<ARUN_GATEWAY>`, so give `ARUN_GATEWAY` an address a harness can connect to, not `0.0.0.0`.

### `arun hub` on its own

`arun hub` serves the contract without running turns. A message sent to an agent then stays pending. Give the hub the same `ARUN_LEASE_S` and `ARUN_MAX_TURN_S` as the dispatcher: an agent's `send` extends its turn's lease by `ARUN_LEASE_S`, never past `ARUN_MAX_TURN_S`.

## Environment

Configuration is the environment, then `$ARUN_HOME/arun.env`: every `ARUN_*` setting the environment leaves unset is read from that file (its first line for a key; `ARUN_HOME` itself comes only from the environment). `arun init` writes the file; `install.sh` reads it the same way. An empty variable counts as unset. A numeric variable that does not parse falls back to its default without a message.

`arun config` lists every setting with its value and where it came from (`env`, `arun.env` or `default`; a password in `ARUN_DSN` shows as `***`). `arun config get <KEY>` prints one value on stdout, the default when nothing sets it. A client reads a runtime setting this way (the hub address, the database container, its image) instead of copying arun's defaults. A key arun does not read exits 2. A key that is unset and has no default (`ARUN_DSN`, `ARUN_GATEWAY`) prints nothing and exits 1.

```sh
HUB=$(arun config get ARUN_HUB_URL)          # http://127.0.0.1:8470/mcp unless the host set otherwise
PG=$(arun config get ARUN_PG_CONTAINER)      # the database server's container
```

| variable | default | meaning |
|---|---|---|
| `ARUN_DSN` | none, required | Postgres connection string. If it carries no password, the runtime looks one up in `~/.pgpass` (below). |
| `ARUN_HOME` | `~/.arun` | The runtime's own directory, resolved against the working directory. Holds `arun.env`, `harnesses.json` and `workspaces/`. |
| `ARUN_HARNESSES` | `<ARUN_HOME>/harnesses.json` | Path to the harness table. |
| `ARUN_HUB` | `127.0.0.1:8470` | The address the hub binds. Unless `ARUN_HUB_URL` is set, `arun run` also hands harnesses the URL `http://<ARUN_HUB>/mcp`, so give it an address a harness can connect to, not `0.0.0.0`. |
| `ARUN_HUB_URL` | `http://<ARUN_HUB>/mcp` | The hub URL that harnesses are given. Set it when harnesses reach the hub through another address, such as a proxy or TLS. It does not change where the hub binds. |
| `ARUN_GATEWAY` | unset | The address the gateway binds. Unset: `arun run` runs no gateway, and `arun gateway` binds `127.0.0.1:8480`. With `arun run`, harnesses are given `http://<ARUN_GATEWAY>` as the gateway URL. |
| `ARUN_WORKSPACES` | `<ARUN_HOME>/workspaces` | One directory per agent, `<ARUN_WORKSPACES>/<agent>`, created on the agent's first turn. It is the session's working directory. The path uses the agent name only, not the tenant. |
| `ARUN_SLOTS` | `4` | Turns running at once in this process. |
| `ARUN_LEASE_S` | `60` | A turn's lease, in seconds. Extended on progress. The heartbeat runs every third of this. |
| `ARUN_MAX_TURN_S` | `900` | The hard ceiling on one turn. The lease is never extended past `started_at` plus this. A backstop timeout fires at this plus `ARUN_LEASE_S`. |
| `ARUN_MAX_ATTEMPTS` | `3` | Failed attempts on one span of mail before the span is quarantined and its sender told. `infra` ends count at three times this (see Ending a stuck lease). |
| `ARUN_POLL_MS` | `100` | The inbox poll interval, in milliseconds. |
| `ARUN_CANCEL_GRACE_S` | `20` | After `session/cancel`, how long the harness has to answer the prompt before its process is killed. |
| `ARUN_ORPHAN_S` | `15` | A runtime whose heartbeat is older than this is dead, and its leases are orphans. A runtime writes its heartbeat every fifth of this. |
| `ARUN_KEEP_IDLE_S` | `900` | An idle agent session is kept this long before its process is let go. |
| `ARUN_ALLOW_PRIVATE_SERVERS` | unset | Any non-empty value, including `0`, lets a client's `servers` name loopback, link-local or private hosts. Leave it unset on a public runtime. Set it for a single-tenant lab. |
| `ARUN_TURN_SEND_CAP` | `32` | Sends one turn attempt may make. The hub refuses the next one with `this turn has sent <n> messages, its limit; end the turn`. It counts the attempt's rows in `rt.sent`. A repeat send the hub absorbs is not counted. Read by the process that runs the hub. A value that does not parse falls back to 32. |
| `ARUN_GATEWAY_DEBUG` | unset | Any non-empty value makes the gateway log one `gateway: debug` line per call: harness, model, path, body size, and the body's top-level keys with `model`, `stream`, `reasoning`, `include` and `text`. The prompt is not logged, unless the body is not JSON: then its first 300 bytes are. Use it when a provider rejects a harness's requests. |
| `ARUN_HARNESS_STDERR` | unset | Any non-empty value lets a harness's stderr join the runtime's own stderr. Unset, it is discarded. |
| `ARUN_PG_CONTAINER` | `arun-pg` | The database server's container. `install.sh` records it in `arun.env` when it starts one; `arun doctor` judges the container only when it is recorded. |
| `ARUN_PG_IMAGE` | `arun/pg:18` | The image that container runs. |
| `ARUN_PG_PROJECT` | `arun-pg` | That container's compose project. |
| `ARUN_PG_PORT` | `5432` | That container's loopback port. |
| `ARUN_PG_DATA` | unset | An existing data directory the container runs on (a bind). Unset: the named volume `<container>-data`. `arun doctor` checks it against the bind the container actually runs on. |
| `ARUN_PG_ENV_FILE` | `<ARUN_HOME>/pg.env` | The compose env file holding the server's password (below). |
| `ARUN_PG_JUDGE` | unset | Databases (comma-separated) whose installed extension versions `arun doctor` judges, not only reports. |
| `ARUN_REFUSE_SUBSTR` | unset | Lab only. If set and non-empty, an agent session's `send` whose body contains this string is refused with `refused: the body contains a value this lab run forbids on the wire`. Read on every send. The lab scripts use it to test loss. Never set it in production. |

Two more variables are read for the database password: `PGPASSFILE` (path to the password file) and `HOME`. A third, `ARUN_TEST_DSN`, belongs to the tests.

### Password-less DSN

If `ARUN_DSN` has no password, the runtime reads `$PGPASSFILE`, or `$HOME/.pgpass` if that is unset. The format is libpq's: `host:port:database:user:password`. A `*` matches anything. Lines starting with `#` are skipped. The first match wins. The port defaults to 5432 when the DSN has none.

```sh
export ARUN_DSN=postgresql://arun@127.0.0.1:5432/arun
# ~/.pgpass, mode 0600:
# 127.0.0.1:5432:arun:arun:the-password
```

The connection is plain TCP, with no TLS: the runtime expects its database on the same host or a trusted private link.

### The database server's settings and its secret

`install.sh` starts the database server only when `ARUN_DSN` is unset in both the environment and `arun.env`. When `ARUN_DSN` is set, the server is yours, and `install.sh` builds, starts and recreates no container.

A host `install.sh` set up takes that branch on every re-run: its last step, `arun init`, records `ARUN_DSN` in `arun.env`. So a re-run (a version bump) on such a host never makes a docker call. The guard below is a belt for a host made by hand, or one whose first install stopped before `arun init`.

When a container named `ARUN_PG_CONTAINER` already exists and `ARUN_DSN` is unset, `install.sh` runs `docker compose up` against it only when `up` would change nothing:

- the container, project and image are recorded (in the environment or `arun.env`), the project is the container's compose project, and its env file exists;
- the data compose would mount is the data it runs on: `ARUN_PG_DATA` equal to its bind, or unset for its named volume `<container>-data` (this check has its own fix line);
- `docker compose ... config --hash pg` equals the container's `com.docker.compose.config-hash` label. Compose recreates a container on any rendered difference (another port, image, env file, data), so an equal hash is the one case where `up` is a no-op.

Anything else is refused, printing both hashes and what to record, and nothing is changed. The image of an existing container is never built.

A version bump therefore never upgrades the database server's image. Upgrading the server is a deliberate operator act. Build the new image under a new tag (`docker build -t arun/pg:<new> infra/pg`). Take a backup (`pg_dumpall`, or a copy of the stopped data directory). Record the new tag as `ARUN_PG_IMAGE` in `arun.env`. Then recreate it yourself, `docker compose -f infra/pg/docker-compose.yml --env-file <ARUN_PG_ENV_FILE> up -d`, with every `ARUN_PG_*` setting it runs with exported (`arun config` lists them; `ARUN_PG_DATA` names its data), and check `arun doctor`. A major Postgres version needs `pg_upgrade` or a dump and restore, not a recreate.

`pg.env` (`ARUN_PG_ENV_FILE`) holds the server's real password, `POSTGRES_PASSWORD`. It is a secret: `install.sh` creates it with mode 0600 under `umask 077` and keeps it 0600. Do not copy it into a repository, a ticket or a backup others can read. The runtime never reads it; it connects with the password in `~/.pgpass`.

### Connections

Each live turn holds three Postgres connections: the turn, its heartbeat and its step writer. The dispatcher holds two (the poll and the instance heartbeat). The hub keeps up to 16 idle connections, and so does the gateway if it runs. The steady count is `ARUN_SLOTS` x 3 + 2 + 16 at most, plus 16 with a gateway. The hub and the gateway open more when requests overlap, so leave headroom in `max_connections`.

## harnesses.json

`arun run` reads a JSON object. Each key is a harness name, the same string an agent's `harness` field carries. An agent that names a harness missing from the file is left alone by this runtime, with the log line `dispatch: <agent>: no harness '<name>' configured here; its mail waits for a runtime that has it`. The line is logged once per agent, not on each poll. The mail stays pending for a runtime that has the harness.

| field | type | default | meaning |
|---|---|---|---|
| `argv` | array of strings | required | The command that starts the harness speaking ACP on stdio. |
| `env` | object of strings | `{}` | Environment set for the harness process. |
| `pass` | array of strings | `[]` | Names of variables copied from the runtime's own environment into the harness process, if set there. |
| `model_via` | string | `"fixed"` | How the harness is told the agent's model: `"option"` (an ACP `model` config option, set per session), `"env:NAME"` (the model goes in variable `NAME` when the process starts), or `"fixed"` (the harness decides). |
| `streams` | boolean | `true` | Whether the harness emits `session/update` mid-turn. If `false`, its lease follows the ceiling only, because there is no progress to extend it on. |
| `gateway` | object of strings | `{}` | Gateway mode. Environment set for a process that serves an agent with a `credential`, templated (below). Empty means the harness cannot be gated. |
| `gateway_files` | object of strings | `{}` | Gateway mode. Files written into the process's fresh home before it starts: path to content, both templated. Mode 0600. |

The harness process starts with a cleared environment. It gets `env`, then the variables named in `pass`, then the model variable if `model_via` is `env:NAME`, then `PATH` from the runtime's environment unless `env` sets one. Nothing else leaks in. Its stderr is discarded unless `ARUN_HARNESS_STDERR` is set, so by default a harness's own errors do not reach the runtime's log.

One process serves one `(tenant, pool, harness, model, credential)`. The `credential` is the agent's `credential` field, empty for an agent with none. Many agent sessions live in it. The agent's `pool` field (default `shared`) splits processes: agents in different pools never share one, and neither do agents with different credentials.

`lab/harnesses.example.json` holds entries for `opencode`, `dsh`, `claude` and `codex`. Two of them need no gateway. As in the file (the `claude` `HOME` is a placeholder there too):

```json
{
 "dsh": {
  "argv": ["dsh", "--profile", "acp", "--patch", "/etc/arun/dsh-acp.yml"],
  "env": {"HOME": "/var/lib/arun/dsh-home", "PATH": "/usr/local/bin:/usr/bin:/bin"},
  "pass": ["OPENAI_API_KEY"],
  "model_via": "option",
  "streams": false
 },
 "claude": {
  "argv": ["claude-agent-acp"],
  "env": {"HOME": "<the login's HOME>"},
  "pass": [],
  "model_via": "fixed"
 }
}
```

The file also carries a `_note` field per entry. The runtime ignores unknown fields. Notes for each harness:

- **dsh** (DeepSeek Harness) takes the model per session through the ACP config option, so `model_via` is `"option"`. It emits no `session/update` mid-turn, so `streams` is `false` and its lease follows the ceiling only.
- **claude** (`claude-agent-acp`) uses a subscription login, which is a `HOME` directory and not a key. The process runs as that `HOME`. `pass` is empty.
- **opencode** and **codex** have gateway mappings, shown below. They also list `pass: ["OPENAI_API_KEY"]`, which applies only to an agent with no `credential`.

### Gateway mode

A process is in gateway mode when the agent has a `credential`, the runtime runs a gateway, and the harness has a non-empty `gateway` field. In that mode the runtime does this at spawn:

1. It mints a gateway token (`g_` plus 32 hex characters).
2. It makes a fresh, empty home directory, `<ARUN_WORKSPACES>/.homes/<16 characters of the token>`. This is `{home}`.
3. It writes each `gateway_files` entry under that home, with mode 0600.
4. It sets each `gateway` variable, and the spec's own `env` with `{home}` filled in.
5. It does not copy any `pass` variable. A process in gateway mode gets no key from the runtime's environment.
6. After the process starts, it records the process in `rt.proc` and the token in `rt.gateway_token`. The token is usable only once that row exists.

Templates. Four are substituted in `gateway` values and in `gateway_files` paths and contents. `{home}` is also substituted in the spec's `env` values, in gateway mode only.

| template | value |
|---|---|
| `{home}` | The fresh home directory of this process. |
| `{token}` | The process's gateway token. It is the process's "API key". |
| `{url}` | The gateway's base URL, `http://<ARUN_GATEWAY>`, with no path. Providers' `/v1` goes in the template. |
| `{model}` | The model of the agent row. |

When the process is dropped, the runtime kills its process group, removes its home, revokes its token and deletes its `rt.proc` row. A dead runtime's processes are swept by a live one (see Several runtimes).

:::{warning}
A harness's key store, or a login kept in its home, is a leak. In the 1.1 proofs, opencode kept a real key in its auth store, and Codex used a key left in its home by an earlier run in preference to anything in its environment. This is why gateway mode never reuses a home. Do not point `{home}` at a directory that holds a key or a login. Non-gateway harnesses (the `dsh` and `claude` entries above) still run in the home you give them.
:::

The example file has gateway mappings for `codex` and `opencode`. Their variables and files are:

```json
{
 "codex": {
  "argv": ["codex-acp"],
  "env": {"HOME": "{home}", "CODEX_HOME": "{home}/.codex"},
  "pass": ["OPENAI_API_KEY"],
  "model_via": "fixed",
  "gateway": {"OPENAI_API_KEY": "{token}"},
  "gateway_files": {
   "{home}/.codex/config.toml": "model = \"{model}\"\nmodel_provider = \"arun\"\napproval_policy = \"never\"\nsandbox_mode = \"workspace-write\"\n\n[model_providers.arun]\nname = \"arun gateway\"\nbase_url = \"{url}/v1\"\nenv_key = \"OPENAI_API_KEY\"\nwire_api = \"responses\"\n"
  }
 },
 "opencode": {
  "argv": ["opencode", "acp"],
  "env": {"HOME": "{home}", "XDG_CONFIG_HOME": "{home}/.config", "XDG_DATA_HOME": "{home}/.local/share", "XDG_CACHE_HOME": "{home}/.cache"},
  "pass": ["OPENAI_API_KEY"],
  "model_via": "fixed",
  "gateway": {"OPENAI_API_KEY": "{token}"},
  "gateway_files": {
   "{home}/.config/opencode/opencode.json": "<one JSON line: see lab/harnesses.example.json>"
  }
 }
}
```

The `codex` file, as TOML once the `\n` are expanded:

```toml
model = "{model}"
model_provider = "arun"
approval_policy = "never"
sandbox_mode = "workspace-write"

[model_providers.arun]
name = "arun gateway"
base_url = "{url}/v1"
env_key = "OPENAI_API_KEY"
wire_api = "responses"
```

Notes from the example file:

- **codex** ignores `OPENAI_BASE_URL` and reads the built-in provider's key only from `auth.json`. So gateway mode gives it a custom `model_provider` in `CODEX_HOME/config.toml`, with `base_url` set to the gateway and `env_key` naming the variable that holds the token. `gpt-5.4-nano` rejects Codex's `tool_search` tool, so use `gpt-5.4-mini` or above.
- **opencode** falls back to its own free provider when a model is unavailable, and its built-in `openai` provider sends reasoning options some models reject once a custom base URL is set. So gateway mode writes a fresh config per process: a custom OpenAI-compatible provider named `arun`, its `baseURL` set to `{url}/v1`, the model pinned to `{model}`, and the built-in providers `opencode` and `openai` disabled.

The `opencode` file is one long line of JSON. It is not repeated here; copy it from `lab/harnesses.example.json`.

### Model keys

There are two ways for a model key to reach a harness.

**Through `pass`** (an agent with no `credential`). The runtime copies the key from its own environment into the harness process. Every such process gets the same value, and any tool the harness starts can inherit it. Only `turn_token_cap` (from streamed usage) and the turn ceiling stop a looping agent.

**Through the gateway** (an agent whose `credential` names a row in `rt.credential`). The key stays in the database and the gateway. The harness process holds a gateway token and nothing else. The gateway meters each call into `rt.call`, refuses with 402 once the turn's `turn_token_cap` or the credential's `daily_token_cap` is reached. The dispatcher ends an attempt that saw a turn-cap 402 as `budget`, and one that saw a daily-cap 402 as `held` (see Ending a stuck lease).

An agent with a `credential` is claimed only if all of these hold, otherwise its mail waits:

- `ARUN_GATEWAY` is set on this runtime.
- Its harness exists in `harnesses.json` and has a non-empty `gateway` field.

If the harness is missing, the log says `dispatch: <agent>: no harness '<name>' configured here; its mail waits for a runtime that has it`. If the gateway or the mapping is missing, it says `dispatch: <agent>: credential '<name>' needs a gateway and a harness with a gateway mapping; its mail waits`. Each line is logged once per agent, not on every poll. The row is left for a runtime that can serve it. Nothing quarantines it.

After a credentialed turn ends normally, the runtime checks the turn's gateway record. If the turn produced output with no successful gateway call, or the usage the harness reported is more than a quarter above what the gateway metered, the runtime writes `BYPASS: the harness reached a model by another route: ...` into the turn's `error`, sends a message from `arun` to each sender of the span (thread `arun-bypass-<agent>`, `reply_to` the span start) with that text and a note that the reply was unmetered, and logs it. Calls recorded as `shared` for the same tenant by the turn's own process during the turn count as seen, and so do calls attributed to the turn. It cannot stop the call. Use egress rules on the harness process for that.

A key in the gateway is held in clear in `rt.credential`. A process in gateway mode holds a token, and the token works until it is revoked. It reaches only the four paths above, with the credential's key and the agent row's model.

The runtime also answers every ACP permission request by choosing `allow_once`, or `allow_always` if that is all that is offered. If neither is offered it answers `cancelled`. A harness acts with the rights of the user that runs `arun`. A sandbox is not built.

## Several runtimes on one database

Run as many `arun run` processes as you like against one database. Each has an owner id built from the hostname, its process id and eight random hex characters. Each turn row carries the owner that leased it.

- A runtime writes `rt.runtime.heartbeat_at` every `ARUN_ORPHAN_S` / 5 seconds.
- Each runtime, on each poll, ends the leases of any other owner whose heartbeat is older than `ARUN_ORPHAN_S`. The turn ends as `expired` with the error `owner gone`. The sweep first kills the dead attempt's harness process group. It then does the same for every group the dead runtime recorded in `rt.proc`, idle or not: it kills the group (only if `/proc/<pgid>/stat` still shows the recorded start time), revokes the group's gateway token and deletes the row. It logs `dispatch: dead runtime left <n> harness group(s): killed, their gateway tokens revoked`.
- The claim uses `FOR UPDATE SKIP LOCKED`, so two runtimes do not take the same agent.
- A harness session lives in one runtime's process. If a different runtime serves the agent's next turn, it builds a new session and rotates the agent's hub token. It rebuilds the session from the charter, the memory and the last 40 messages on the wire with that agent.

Limits. The sweep signals process groups by id on the machine that runs it, so run all runtimes of one database on one host. A cross-host sweep is not built. A gateway token is stamped with the owner that minted it, so a call is attributed only to turns of that runtime. Give every runtime a `harnesses.json` with the same harness names, or an agent whose harness a runtime lacks is skipped by that runtime only. An orphaned turn counts as a failed attempt toward `ARUN_MAX_ATTEMPTS`.

## Logs

All output goes to stderr. There is no log file and no log level. Line prefixes:

| prefix | example | meaning |
|---|---|---|
| `arun:` | `arun: rt schema applied` | A command's own result or error. |
| `hub:` | `hub: listening on 127.0.0.1:8470` | The hub started, or failed (`arun: hub: Address already in use (os error 98)` and exit 1). |
| `dispatch:` | `dispatch: owner <id>, 4 slots, lease 60s, ceiling 900s, poll 100ms` | Startup, database retries, orphan sweeps, skipped agents, quarantines. |
| `turn N:` | `turn 12: probe on opencode/gpt-5.4-nano: end_turn, 3 steps, 4.2s` | A turn ended. A failure reads `turn N: <agent>: <reason>: <detail>`. |
| `gateway:` | `gateway: default opencode gpt-5.4-nano /v1/chat/completions → 200 in=8000 out=40 turn=12` | The gateway started, or one call recorded: tenant, harness, model, path, status, tokens (`(estimated)` after them if the provider gave no usage), the attributed turn (`-` if none) and `shared` if two turns shared the process. A refused call is logged as `gateway: <tenant> <harness> <model> <path> → 402 <turn_cap|daily_cap> turn=<id or ->`. `gateway: upstream <status> for ...` shows the first 300 bytes of a provider error (status 400 or above). `gateway: FAILED to record a call (...); the caps undercount by it` means a call row could not be written after one retry. `gateway: FAILED to record a refusal (...)` means a 402 row could not be written. |
| `acp:` | `acp: harness asked fs/read_text_file (params ...); answered method-not-found` | A harness sent a request the runtime does not serve (answered with JSON-RPC error -32601), or a notification other than `session/update` (logged as `acp: harness notification <method>`). |
| `pool:` | `pool: opencode/gpt-5.4-nano up for default:shared (loadSession=true, mcp=…)` | A harness process started for a `(tenant, pool)`, with the capabilities it reported. |
| `pg:` | `pg: connection ended: …` | A database connection dropped. |

The log is a convenience. The record is `rt.turn` and `rt.step`; see {doc}`record`.

## Operator SQL

Run these as a database user that owns the `rt` schema.

### Create an agent as the operator

An agent made in SQL has no client, and no client may change it or retire it until you assign one.

```sql
INSERT INTO rt.agent (tenant, name, charter, harness, model)
VALUES ('default', 'ops-bot', 'You are ops-bot. Answer in one sentence.', 'opencode', 'gpt-5.4-nano');

-- hand it to a client; from then on that client owns it
UPDATE rt.agent SET client = 'my-app' WHERE tenant = 'default' AND name = 'ops-bot';
```

Until `client` is set, an `agent` call on that name returns `refused: agent ops-bot was made by the operator: only the operator changes it (or assigns it a client)`.

### Give a credential to a client, or share it

A credential made with `arun credential` has no client and is not shared, so no client may bind it to an agent. A client's `agent` call that names it returns `refused: credential <name> was stored by the operator and is not shared`. Choose one:

```sql
-- hand it to one client; only that client's agents may use it, and only that client may replace it
UPDATE rt.credential SET client = 'my-app' WHERE tenant = 'default' AND name = 'openai';

-- or share it with every client of the tenant
UPDATE rt.credential SET shared = true WHERE tenant = 'default' AND name = 'openai';
```

A credential that belongs to client A is refused to client B (`credential <name> belongs to another client of this tenant`). A name that does not exist is refused with `credential <name>: no such credential in your tenant`. A client cannot overwrite an operator credential: the `credential` tool returns `refused: credential <name> was stored by the operator`.

### Read the gateway's record

One row of `rt.call` per call. Tokens per credential per UTC day, the same day the daily cap uses:

```sql
SELECT tenant, credential,
       (at AT TIME ZONE 'UTC')::date AS day,
       count(*)                                   AS calls,
       count(*) FILTER (WHERE status = 402)       AS refused,
       count(*) FILTER (WHERE estimated)          AS estimated,
       sum(coalesce(tokens_in, 0))                AS tokens_in,
       sum(coalesce(tokens_out, 0))               AS tokens_out
FROM rt.call
GROUP BY 1, 2, 3
ORDER BY day DESC, tenant, credential;

-- calls of one turn
SELECT id, path, status, tokens_in, tokens_out, estimated, shared FROM rt.call WHERE turn_id = 12 ORDER BY id;

-- the credential, without its secret
SELECT tenant, name, base_url, daily_token_cap, client, shared FROM rt.credential;
```

Limits of the record. `turn_id` is set only when exactly one live turn ran in the calling process; with two, the row has `shared = true` and no `turn_id`. Where a call with status 200 (not a model list) came back with no usage the gateway can read, the row is an estimate (`estimated = true`): request bytes divided by 4 as input, 0 as output. A streamed call whose stream carries no usage is estimated the same way. An error or a model list carries no tokens and is not estimated. A 402 row has no tokens and a `note` (`turn_cap` or `daily_cap`). Each cap is checked before a call and not during it, so a turn or a day can end past its cap by one call.

### Inspect turns

```sql
-- the last turns, newest first
SELECT id, tenant, agent, harness, model, started_at, ended_at, stop_reason, tokens_in, tokens_out, error
FROM rt.turn ORDER BY id DESC LIMIT 20;

-- live leases (a row with ended_at IS NULL is the lease)
SELECT id, agent, owner, started_at, heartbeat_at, lease_until FROM rt.turn WHERE ended_at IS NULL;

-- one turn's steps, in order
SELECT seq, kind, left(content, 80), update->>'status' FROM rt.step WHERE turn_id = 12 ORDER BY seq;

-- quarantined spans
SELECT id, agent, from_msg_id, to_msg_id, error FROM rt.turn WHERE stop_reason = 'quarantined';
```

### Ending a stuck lease

Wait first. The runtime ends every lease by itself:

1. A harness that stops producing events stops extending its lease. The heartbeat sees the lease behind the clock, cancels the prompt, waits `ARUN_CANCEL_GRACE_S` for the harness to answer, kills the harness if it does not, and ends the turn as `expired`.
2. A turn that outlives `ARUN_MAX_TURN_S` is fenced the same way. With `streams: false` this is the only limit.
3. A lease whose task is gone inside a live runtime is ended as `infra` on the next poll.
4. A lease whose runtime died is ended by another runtime after `ARUN_ORPHAN_S`.

What the gateway refused on a turn decides how an attempt that ends in error is recorded. The count comes from the turn's `rt.call` rows with status 402 and a `note`:

| refusals on the turn | `stop_reason` | error text ends | counts toward `ARUN_MAX_ATTEMPTS` |
|---|---|---|---|
| at least one `turn_cap` | `budget` | `; the gateway refused <n> call(s): turn token cap` | yes |
| else at least one `daily_cap` | `held` | `; the gateway refused <n> call(s): the credential's daily cap; the mail waits` | no |

A `held` turn is not claimed again for 10 minutes. The mail stays pending and is retried after the pause, so a credential's bad day does not quarantine healthy mail.

The heartbeat also fences a turn as `budget` when the usage the harness streams, or the gateway-attributed `rt.turn.spent`, is over `turn_token_cap`. The first is checked every 250 ms, the second on each database beat. The error then starts `budget; cancel acknowledged` or `budget; cancel not acknowledged: harness killed`.

If no runtime is running to do any of that, end the lease by hand:

```sql
UPDATE rt.turn SET ended_at = now(), stop_reason = 'infra', error = 'ended by operator'
WHERE id = 12 AND ended_at IS NULL;
```

`infra` is the reason the runtime uses for faults that are not the message's. It does not count toward `ARUN_MAX_ATTEMPTS`; `expired`, `error`, `timeout` and `budget` do. `held` counts toward neither. `infra` ends have a limit of their own: a span with `3 × ARUN_MAX_ATTEMPTS` of them is quarantined, so a span that fails the same infrastructure way every 30 seconds is given up. The agent is not claimed again for 30 seconds after an `infra` end. If the owner is alive, its next heartbeat finds the row ended, cancels the prompt and writes nothing more to the turn. The mail stays pending and the agent wakes on it.

No command re-queues a quarantined span (not built). Setting its messages back to `pending` does not help: the failed attempts still count against the span, and it is quarantined again at once. Send a new message instead. It starts a new span.

## Tests

| command | what it runs |
|---|---|
| `cargo test` | Unit tests inside `src/`: tool lists per principal, server URL checks, `mcp_servers` construction, the ACP permission policy, model-option matching, update routing, and the gateway's usage parsing, path allowlist, model forcing, `max_tokens` rewrite and stream-usage injection. No database needed. |
| `ARUN_TEST_DSN=postgresql://user@127.0.0.1/db cargo test --test gateway` | The gateway test, `tests/gateway.rs`, against a real Postgres and a fake provider, so it spends nothing. Without `ARUN_TEST_DSN` it prints `ARUN_TEST_DSN not set: gateway test skipped` and passes. |
| `ARUN_TEST_DSN=postgresql://user@127.0.0.1/db cargo test --test hub` | The contract test, `tests/hub.rs`, against a real Postgres. Without `ARUN_TEST_DSN` it prints `ARUN_TEST_DSN not set: hub contract test skipped` and passes. |

The contract test applies the schema, creates a random tenant, starts a hub on an ephemeral port and drives it over HTTP. It covers: the 401 rules (no token, bad token); four tools for a client (`send`, `receive`, `credential`, `agent`) and one for an agent session; `agent` create, update and retire; `servers` checks and header redaction; name ownership between clients and agents; idempotent `send` with `key`; `reply_to` checks; at-least-once `receive` acked by `after`; the agent session `send` fenced to a live turn and written to `rt.sent`; the resources for agent, turns (paged) and turn; tenant isolation; the `credential` tool (write-only, owned by the storing client, refused for a non-http URL or a private host); binding a credential to an agent (own: yes; another client's: no; an operator's: only if shared); and the operator-made agent rule. It deletes its rows at the end.

The gateway test applies the schema, makes a random tenant, and drives the gateway against a fake provider. It covers: 401 for a missing, unknown or revoked token; 404 for a path off the allowlist and for traversal; embeddings recorded with real usage and `estimated = false`; the real key reaching the provider in place of the token; the model forced to the token's; attribution to one live turn and the turn's `spent`; streaming usage read from the final chunk; 402 on the turn cap (the refused call recorded, adding nothing to `spent`); 402 on the daily cap; and `shared` attribution with no `turn_id` when two turns share a process. It deletes its rows at the end.

The lab scripts run the real thing and need `psql`, `curl`, `jq` and a model key (the gateway scripts need the key only to store it once as a credential). They use hub address `127.0.0.1:8471`, a lab database named by `ARUN_DSN` (or `lab/.env`), and a `lab/harnesses.json` you write from the example.

| script | what it does |
|---|---|
| `lab/client_e2e.sh` | A client's whole day over MCP alone: token, `agent`, `send` with a key (a repeat returns the same id), `receive`, `reply_to`, ack by `after`, then the turns and a turn as resources. |
| `lab/kill_test.sh` | `kill -9` of the runtime in a live turn. Prints a verdict for PDEATHSIG (harnesses die with the runtime), ORPHAN (the lease ends by owner staleness), RETRY (the span re-runs) and ONCE (one reply row). It also shows the known loss: after a kill between a receipt and an answer, the answer is lost. That case is not detectable today. |
| `lab/gateway_test.sh` | The gateway on real harnesses. Stores the key from `OPENAI_API_KEY` as a shared credential, then starts the runtime with `ARUN_GATEWAY` and no provider key in its environment. Arm A: opencode answers, its calls are `rt.call` rows attributed to the turn, and its process environment holds the gateway token and no key. Arm B: the same for codex. Arm C: `turn_token_cap` 1500 on a task needing several calls; the gateway answers 402 and the turn ends `budget`. Arm D: a client MCP server attached by `agent(servers=...)`, which you run yourself on the address the script names. The script prints each arm's rows and counts; it does not assert them. It needs `lab/harnesses.json` with `gateway` mappings. |
| `lab/proc_sweep_test.sh` | A dead runtime's idle harness process. A turn ends and the codex process stays warm. The runtime is killed with SIGKILL, which takes the wrapper and leaves the binary alive. A successor starts, and within the orphan window the group is gone, its gateway token is revoked and no `rt.proc` row remains for the dead owner. It prints SWEPT or STILL ALIVE. It uses a credential named `openai` that is already stored. |
| `lab/install_test.sh` | `install.sh`'s database step against a fake `docker` that records every call; needs no daemon, network or root. `ARUN_DSN` in `arun.env`: not one docker call. An existing bind-mounted container with `ARUN_PG_DATA` unset, a different path, or the project unrecorded: refused, no compose. `ARUN_PG_DATA` equal to the bind, or a recorded container on its named volume: compose runs. Another port, image or env file with the data matching: refused by the config hash, no build. A fresh host: build and compose; `pg.env` is 0600. |
| `lab/quarantine_test.sh` | A poison span, run with a short lease and ceiling and a command that outlives both: three `expired` attempts, then `quarantined`, the message marked `delivery.quarantined`, and a message from `arun` to the sender. |

## CI

`.github/workflows/ci.yml` runs on every push and pull request. It starts a `postgres:17` service, then runs `cargo build --release --locked` and `cargo test --locked` with `ARUN_TEST_DSN` pointing at the service. So CI runs the contract test. It does not run the lab scripts, which need a harness and a model key.

## Deployment

The supported shape is one VM: one Postgres, one or more `arun run` processes, the harness binaries they need.

A systemd unit sketch:

```ini
[Unit]
Description=arun
After=network-online.target postgresql.service

[Service]
User=arun
WorkingDirectory=/var/lib/arun
EnvironmentFile=/etc/arun/arun.env
ExecStart=/usr/local/bin/arun run
Restart=always
RestartSec=2

[Install]
WantedBy=multi-user.target
```

`/etc/arun/arun.env` holds `ARUN_DSN`, `ARUN_GATEWAY` if you run the gateway, and the model keys named in `pass` (agents with a `credential` need none of those keys in this file; their keys are in `rt.credential`). Set its mode to 0600. Run `arun migrate` before the first start and after each upgrade.

Restart behaviour:

- `arun` installs no signal handler, so `SIGTERM` ends it at once. Harnesses die with it (`PR_SET_PDEATHSIG`), and systemd's default `KillMode=control-group` removes their children.
- A turn in flight at that moment stays a live lease. After `ARUN_ORPHAN_S` the next runtime ends it as `expired` and retries it. That is one failed attempt on the span. Restarting a busy runtime repeatedly can quarantine a span.
- If the database is down, `arun run` retries every two seconds.

### Exposing the hub

The hub speaks plain HTTP/1.1 on `ARUN_HUB`, bound to loopback by default. It has no TLS. It checks bearer tokens only. It sets no body size limit and no read timeout. Do not bind it to a public address.

For a public tenant, put a reverse proxy in front:

- Terminate TLS at the proxy. Forward `POST /mcp` to the hub. The hub answers `GET /mcp` with 405 and any other path with 404.
- Pass the `Authorization` header through unchanged. The hub does the authentication; the proxy must not strip or replace the header.
- Limit request body size and set read and idle timeouts at the proxy.
- Rate-limit per client address at the proxy. The runtime has no rate limit and no admission control (not built).
- Leave `ARUN_ALLOW_PRIVATE_SERVERS` unset. A client's `servers` entries are fetched by the harness, and the private-host check is what keeps a tenant from pointing a harness at your internal network.
- Keep `arun hub` and `arun run` in the same trust zone as Postgres, and Postgres off the public network.

## The other tables

`rt.client`, `rt.client_name`, `rt.runtime`, `rt.credential`, `rt.gateway_token`, `rt.call` and `rt.proc` are the runtime's own bookkeeping. Clients never read them directly.

| Table | Columns | Role |
|---|---|---|
| `rt.client` | `tenant`, `name`, `token` (unique), `created_at`; key `(tenant, name)` | One row per client. `arun client` writes it. The token is stored in clear. |
| `rt.client_name` | `tenant`, `name`, `client`; key `(tenant, name)` | The names a client speaks for and receives as. Claimed on a client's first `send` from the name, or by `agent` with `retire`. Moves to `rt.agent` when the client registers an agent under that name. |
| `rt.runtime` | `id`, `started_at`, `heartbeat_at` | One row per `arun run` instance. A lease whose owner has no fresh heartbeat here is an orphan. See {doc}`lifecycle`. |
| `rt.credential` | `tenant`, `name`, `base_url`, `secret`, `daily_token_cap`, `client`, `shared`, `created_at`; key `(tenant, name)` | A model provider key. `arun credential` or a client's `credential` tool writes it. `client` is NULL for an operator's; `shared` (default false) lets every client of the tenant bind it. `secret` is stored in clear. |
| `rt.gateway_token` | `token` (key), `tenant`, `pool`, `harness`, `model`, `credential`, `pgid`, `owner`, `created_at`, `revoked_at` | The token one gateway-mode harness process presents to the gateway. `pgid` ties it to the live turns that process serves; `owner` is the runtime that minted it. A row with `revoked_at` set is refused. |
| `rt.call` | `id`, `tenant`, `pool`, `harness`, `model`, `credential`, `turn_id`, `shared`, `path`, `status`, `tokens_in`, `tokens_out`, `estimated`, `at`, `note`, `pgid` | One row per call through the gateway, including a refused one (status 402, `note` = `turn_cap` or `daily_cap`). `pgid` is the calling process; a `shared` call counts as seen by the bypass detector only for a turn of that process. The daily cap sums this table. |
| `rt.proc` | `owner`, `pgid`, `starttime`, `tenant`, `pool`, `harness`, `model`, `token`, `started_at`; key `(owner, pgid)` | Every harness process a runtime spawned. The owner deletes the row when it drops the process. A live runtime kills the groups of a dead one by this table and revokes their tokens. |

`rt.agent` has a unique index on `token` (`rt_agent_token`), and `rt.turn` has an index on `(tenant, agent, from_msg_id)` (`rt_turn_span`) that serves the attempt count. `rt.call` has indexes on `(tenant, credential, at)` (`rt_call_day`, for the daily cap) and on `turn_id` (`rt_call_turn`). `rt.turn.spent` is the running input plus output tokens of a live turn as the gateway saw them; the heartbeat reads it against `turn_token_cap`.
