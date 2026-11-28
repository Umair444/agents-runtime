# Operations

This page is for the person who runs `arun`: build it, configure it, start it, watch it, repair it, test it. Clients are covered in {doc}`client-guide`. The turn lifecycle (leases, orphans, quarantine) is covered in {doc}`lifecycle`. The harness table is in {doc}`harnesses`.

## Build

```sh
cargo build --release
```

The binary is `target/release/arun`. The release profile sets `opt-level = 3`, fat LTO, one codegen unit, `panic = "abort"` and `strip = true`. The minimum Rust version is 1.88. The runtime is Linux-only in practice: it uses `setsid`, `PR_SET_PDEATHSIG` and `/proc/<pid>/stat`.

## Commands

| command | does |
|---|---|
| `arun migrate` | Applies `sql/rt.sql` (embedded in the binary). Idempotent. Prints `arun: rt schema applied`. |
| `arun run` | The dispatcher and the hub in one process. Reads `harnesses.json` first and exits if it is missing or invalid. |
| `arun hub` | The hub alone. No dispatcher, no harnesses, no `harnesses.json`. |
| `arun client <tenant> <name>` | Mints a client token for a tenant and prints it on stdout. |

Every command needs `ARUN_DSN`. Without it the process prints `arun: ARUN_DSN is required` and exits 2. Any other command word prints the usage line and exits 1.

The schema policy is additive only: no column is renamed or removed, and a new column is nullable or defaulted. `sql/rt.sql` holds only `CREATE ... IF NOT EXISTS` statements, so `arun migrate` creates what is missing and never alters an existing table. It is safe to run on every deploy.

### Client tokens

`arun client default my-app` inserts a row in `rt.client` and prints a token of the form `c_` plus 32 hex characters. A repeat of the same command for the same `(tenant, name)` replaces the token. The old token stops working at once. That is how you rotate one.

The token is stored in clear in `rt.client.token`. Anyone who can read that table can act as the client. Treat database read access as token access.

### `arun hub` on its own

`arun hub` serves the contract without running turns. A message sent to an agent then stays pending. Give the hub the same `ARUN_LEASE_S` and `ARUN_MAX_TURN_S` as the dispatcher: an agent's `send` extends its turn's lease by `ARUN_LEASE_S`, never past `ARUN_MAX_TURN_S`.

## Environment

Configuration is the environment and nothing else. An empty variable counts as unset. A numeric variable that does not parse falls back to its default without a message.

| variable | default | meaning |
|---|---|---|
| `ARUN_DSN` | none, required | Postgres connection string. If it carries no password, the runtime looks one up in `~/.pgpass` (below). |
| `ARUN_HOME` | `.` | The runtime's own directory, resolved against the working directory. Holds `harnesses.json` and `workspaces/`. |
| `ARUN_HARNESSES` | `<ARUN_HOME>/harnesses.json` | Path to the harness table. |
| `ARUN_HUB` | `127.0.0.1:8470` | The address the hub binds. `arun run` also hands harnesses the URL `http://<ARUN_HUB>/mcp`, so give it an address a harness can connect to, not `0.0.0.0`. |
| `ARUN_WORKSPACES` | `<ARUN_HOME>/workspaces` | One directory per agent, `<ARUN_WORKSPACES>/<agent>`, created on the agent's first turn. It is the session's working directory. The path uses the agent name only, not the tenant. |
| `ARUN_SLOTS` | `4` | Turns running at once in this process. |
| `ARUN_LEASE_S` | `60` | A turn's lease, in seconds. Extended on progress. The heartbeat runs every third of this. |
| `ARUN_MAX_TURN_S` | `900` | The hard ceiling on one turn. The lease is never extended past `started_at` plus this. A backstop timeout fires at this plus `ARUN_LEASE_S`. |
| `ARUN_MAX_ATTEMPTS` | `3` | Failed attempts on one span of mail before the span is quarantined and its sender told. |
| `ARUN_POLL_MS` | `100` | The inbox poll interval, in milliseconds. |
| `ARUN_CANCEL_GRACE_S` | `20` | After `session/cancel`, how long the harness has to answer the prompt before its process is killed. |
| `ARUN_ORPHAN_S` | `15` | A runtime whose heartbeat is older than this is dead, and its leases are orphans. A runtime writes its heartbeat every fifth of this. |
| `ARUN_ALLOW_PRIVATE_SERVERS` | unset | Any non-empty value, including `0`, lets a client's `servers` name loopback, link-local or private hosts. Leave it unset on a public runtime. Set it for a single-tenant lab. |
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

### Connections

Each live turn holds three Postgres connections: the turn, its heartbeat and its step writer. The dispatcher holds two (the poll and the instance heartbeat). The hub keeps up to 16 idle connections. The steady count is `ARUN_SLOTS` x 3 + 2 + 16 at most. The hub opens more when requests overlap, so leave headroom in `max_connections`.

## harnesses.json

`arun run` reads a JSON object. Each key is a harness name, the same string an agent's `harness` field carries. An agent that names a harness missing from the file is skipped, with the log line `dispatch: <agent>: no harness '<name>' configured; skipped`. The line repeats on each poll while the agent has mail.

| field | type | default | meaning |
|---|---|---|---|
| `argv` | array of strings | required | The command that starts the harness speaking ACP on stdio. |
| `env` | object of strings | `{}` | Environment set for the harness process. |
| `pass` | array of strings | `[]` | Names of variables copied from the runtime's own environment into the harness process, if set there. |
| `model_via` | string | `"fixed"` | How the harness is told the agent's model: `"option"` (an ACP `model` config option, set per session), `"env:NAME"` (the model goes in variable `NAME` when the process starts), or `"fixed"` (the harness decides). |
| `streams` | boolean | `true` | Whether the harness emits `session/update` mid-turn. If `false`, its lease follows the ceiling only, because there is no progress to extend it on. |

The harness process starts with a cleared environment. It gets `env`, then the variables named in `pass`, then the model variable if `model_via` is `env:NAME`, then `PATH` from the runtime's environment unless `env` sets one. Nothing else leaks in. Its stderr is discarded, so a harness's own errors do not reach the runtime's log.

One process serves one `(tenant, pool, harness, model)`. Many agent sessions live in it. The agent's `pool` field (default `shared`) splits processes: agents in different pools never share one.

`lab/harnesses.example.json` is the example:

```json
{
 "opencode": {
  "argv": ["opencode", "acp"],
  "env": {"HOME": "/var/lib/arun/opencode-home", "OPENCODE_MODEL": "openai/gpt-5.4-nano"},
  "pass": ["OPENAI_API_KEY"],
  "model_via": "fixed"
 },
 "dsh": {
  "argv": ["dsh", "--profile", "acp", "--patch", "/etc/arun/dsh-acp.yml"],
  "env": {"HOME": "/var/lib/arun/dsh-home", "PATH": "/usr/local/bin:/usr/bin:/bin"},
  "pass": ["OPENAI_API_KEY"],
  "model_via": "option",
  "streams": false
 },
 "claude": {
  "argv": ["claude-agent-acp"],
  "env": {"HOME": "/var/lib/arun/claude-home"},
  "pass": [],
  "model_via": "fixed"
 }
}
```

The file also carries a `_note` field per entry. The runtime ignores unknown fields. Notes for each harness:

- **opencode** gates models on its own catalog. Declare the model in its config under the `HOME` you give it. It streams, so the default `streams: true` applies.
- **dsh** (DeepSeek Harness) takes the model per session through the ACP config option, so `model_via` is `"option"`. It emits no `session/update` mid-turn, so `streams` is `false`.
- **claude** (`claude-agent-acp`) uses a subscription login, which is a `HOME` directory and not a key. The process runs as that `HOME`. `pass` is empty.

### Model keys

A model key reaches a harness through `pass`. The runtime copies it from its own environment into the harness process. Every harness process gets the same value, and any tool the harness starts can inherit it. A gateway that holds the key and meters each model call is the roadmap. It is not built. Until it exists, no token budget fires from the model side: only `turn_token_cap` (from streamed usage) and the turn ceiling stop a looping agent. `rt.agent.credential` is stored, but neither the dispatcher nor the agent resource reads it today.

The runtime also answers every ACP permission request by choosing `allow_once`, or `allow_always` if that is all that is offered. If neither is offered it answers `cancelled`. A harness acts with the rights of the user that runs `arun`. A sandbox is not built.

## Several runtimes on one database

Run as many `arun run` processes as you like against one database. Each has an owner id built from the hostname, its process id and eight random hex characters. Each turn row carries the owner that leased it.

- A runtime writes `rt.runtime.heartbeat_at` every `ARUN_ORPHAN_S` / 5 seconds.
- Each runtime, on each poll, ends the leases of any other owner whose heartbeat is older than `ARUN_ORPHAN_S`. The turn ends as `expired` with the error `owner gone`. The sweep first kills the dead attempt's harness process group.
- The claim uses `FOR UPDATE SKIP LOCKED`, so two runtimes do not take the same agent.
- A harness session lives in one runtime's process. If a different runtime serves the agent's next turn, it builds a new session and rotates the agent's hub token. It rebuilds the session from the charter, the memory and the last 40 messages on the wire with that agent.

Limits. The sweep signals process groups by id on the machine that runs it, so run all runtimes of one database on one host. A cross-host sweep is not built. Give every runtime a `harnesses.json` with the same harness names, or an agent whose harness a runtime lacks is skipped by that runtime only. An orphaned turn counts as a failed attempt toward `ARUN_MAX_ATTEMPTS`.

## Logs

All output goes to stderr. There is no log file and no log level. Line prefixes:

| prefix | example | meaning |
|---|---|---|
| `arun:` | `arun: rt schema applied` | A command's own result or error. |
| `hub:` | `hub: listening on 127.0.0.1:8470` | The hub started, or failed (`arun: hub: Address already in use (os error 98)` and exit 1). |
| `dispatch:` | `dispatch: owner <id>, 4 slots, lease 60s, ceiling 900s, poll 100ms` | Startup, database retries, orphan sweeps, skipped agents, quarantines. |
| `turn N:` | `turn 12: probe on opencode/gpt-5.4-nano: end_turn, 3 steps, 4.2s` | A turn ended. A failure reads `turn N: <agent>: <reason>: <detail>`. |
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

If no runtime is running to do any of that, end the lease by hand:

```sql
UPDATE rt.turn SET ended_at = now(), stop_reason = 'infra', error = 'ended by operator'
WHERE id = 12 AND ended_at IS NULL;
```

`infra` is the reason the runtime uses for faults that are not the message's. It does not count toward `ARUN_MAX_ATTEMPTS`; `expired`, `error` and `timeout` do. The agent is not claimed again for 30 seconds after an `infra` end. If the owner is alive, its next heartbeat finds the row ended, cancels the prompt and writes nothing more to the turn. The mail stays pending and the agent wakes on it.

No command re-queues a quarantined span (not built). Setting its messages back to `pending` does not help: the failed attempts still count against the span, and it is quarantined again at once. Send a new message instead. It starts a new span.

## Tests

| command | what it runs |
|---|---|
| `cargo test` | Unit tests inside `src/`: tool lists per principal, server URL checks, `mcp_servers` construction, the ACP permission policy, model-option matching, update routing. No database needed. |
| `ARUN_TEST_DSN=postgresql://user@127.0.0.1/db cargo test --test hub` | The contract test, `tests/hub.rs`, against a real Postgres. Without `ARUN_TEST_DSN` it prints `ARUN_TEST_DSN not set: hub contract test skipped` and passes. |

The contract test applies the schema, creates a random tenant, starts a hub on an ephemeral port and drives it over HTTP. It covers: the 401 rules (no token, bad token); three tools for a client and one for an agent session; `agent` create, update and retire; `servers` checks and header redaction; name ownership between clients and agents; idempotent `send` with `key`; `reply_to` checks; at-least-once `receive` acked by `after`; the agent session `send` fenced to a live turn and written to `rt.sent`; the resources for agent, turns (paged) and turn; tenant isolation; and the operator-made agent rule. It deletes its rows at the end.

The lab scripts run the real thing and need `psql`, `curl`, `jq` and a model key. They use hub address `127.0.0.1:8471`, a lab database named by `ARUN_DSN` (or `lab/.env`), and a `lab/harnesses.json` you write from the example.

| script | what it proves |
|---|---|
| `lab/client_e2e.sh` | A client's whole day over MCP alone: token, `agent`, `send` with a key (a repeat returns the same id), `receive`, `reply_to`, ack by `after`, then the turns and a turn as resources. |
| `lab/kill_test.sh` | `kill -9` of the runtime in a live turn. Prints a verdict for PDEATHSIG (harnesses die with the runtime), ORPHAN (the lease ends by owner staleness), RETRY (the span re-runs) and ONCE (one reply row). It also shows the known loss: after a kill between a receipt and an answer, the answer is lost. That case is not detectable today. |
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

`/etc/arun/arun.env` holds `ARUN_DSN` and the model keys named in `pass`. Set its mode to 0600. Run `arun migrate` before the first start and after each upgrade.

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

`rt.client`, `rt.client_name` and `rt.runtime` are the runtime's own bookkeeping. Clients never read them directly.

| Table | Columns | Role |
|---|---|---|
| `rt.client` | `tenant`, `name`, `token` (unique), `created_at`; key `(tenant, name)` | One row per client. `arun client` writes it. The token is stored in clear. |
| `rt.client_name` | `tenant`, `name`, `client`; key `(tenant, name)` | The names a client speaks for and receives as. Claimed on a client's first `send` from the name, or by `agent` with `retire`. Moves to `rt.agent` when the client registers an agent under that name. |
| `rt.runtime` | `id`, `started_at`, `heartbeat_at` | One row per `arun run` instance. A lease whose owner has no fresh heartbeat here is an orphan. See {doc}`lifecycle`. |

`rt.agent` has a unique index on `token` (`rt_agent_token`), and `rt.turn` has an index on `(tenant, agent, from_msg_id)` (`rt_turn_span`) that serves the attempt count.
