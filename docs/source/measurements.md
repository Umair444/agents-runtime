# Measurements

Every number here was measured on one lab machine: a VM with 16 GB RAM, 4 cores and btrfs. All runs are dated 2026-11-28. A PASS below is a PASS on the lab, with the N given. It is not a statement about other hosts, models or loads. Where a test was not rerun on 1.0, the row says so.

Verdicts for runtime behaviour were read from rows (`rt.turn`, `rt.message`, `rt.sent`, `rt.step`), not from logs alone. For the mechanisms under test see {doc}`lifecycle`, {doc}`harnesses` and {doc}`contract`.

## Motivation: what always-on sessions cost

A reference deployment of 19 always-on coding-agent sessions, each a Claude Code process, was measured before any change.

| Quantity | Value |
|---|---|
| Sessions resident | 19 |
| RAM held, harness only | 4,344 MB (about 228 MB each) |
| RAM held, with each session's MCP servers | 5,965 MB (about 85 MB of MCP servers per session) |
| Busiest two agents, active minutes per 24 h | 72 and 70 (about 5% duty) |
| 13 of 18 agents, active minutes per 24 h | 3 to 8 (0.6% duty or less) |

More than 95% of resident RAM was held by idle bodies.

Disabling 16 of the 18 agent sessions on the same machine:

| | Before | After |
|---|---|---|
| Claude Code sessions | 19 (18 agents and one terminal) | 3 |
| RAM used | 11,431 MB | 7,283 MB |
| RAM available | 4,440 MB | 8,588 MB |

4.15 GB was freed by 16 idle sessions, about 260 MB each.

## One Claude Code wake

Model: haiku, no MCP servers, 3 runs per column. One CLI process tree per wake.

| | Random working dir per wake | Same working dir every wake |
|---|---|---|
| Wall time (median) | 4.5 s | 3.9 s |
| Time to first assistant event | 3.1 s | 2.5 s |
| Peak RSS of the process tree | 333 MB | 347 MB |
| Prompt tokens re-cached per wake | 13,440 | 0 (after the first wake) |
| Prompt tokens read from cache per wake | 10,480 | 23,922 |

- The harness's own system prompt is about 24k tokens per wake, before any charter or message.
- The working directory is part of the cached prompt. A fresh directory per wake re-writes about 13k tokens of cache each time. This is why every agent gets one stable workspace path.
- Time to first output is about 2.5 s on a stable directory.

## One-shot harness runs

One headless turn per process, gpt-5.4-nano on an OpenAI key, 3 runs each. Task: write a file, read it back, reply with its contents. Each harness ran with an isolated HOME and one stable working directory.

| Harness | Version | Correct | Peak RSS (process tree) | Wall p50 | Input tokens per turn (cached) | Output tokens |
|---|---|---|---|---|---|---|
| Codex CLI | 0.159.0 | 3/3 | 176 MB | 7.7 s | 23,763 (11,648) | 80 |
| DeepSeek Harness (DSH) | 0.2.2-rc.5 | 3/3 | 292 MB | 6.9 s | about 13,000 (3,584), over 3 calls | 63 |
| opencode | 1.19.6 | 3/3 | 474 MB | 15.1 s | 17,286 (16,896), over 3 calls | 108 |
| Claude Code (haiku) | not recorded | wake only | 333 to 347 MB | 3.9 s | 23,922 (all cached) | 4 |

- One of DSH's three model calls generates a session title, about 4.4k tokens per new session.
- opencode's model catalog lacked gpt-5.4-nano and ignored a config-declared model. It ran after the model was added to its cached catalog in an isolated copy. A harness that gates models on its own catalog is an adapter concern.
- As one process per turn, Codex is the leanest and opencode the heaviest.

## Server mode: many sessions in one process

Same task, N sessions concurrently in one server process, gpt-5.4-nano. RSS is the server's whole process tree, including the sandbox and shell children it spawns. Columns N=1 to N=50 are peak RSS in MB during a batch of N sessions.

| Harness and mode | Idle | N=1 | N=5 | N=10 | N=25 | N=50 | Correct | Resident per session |
|---|---|---|---|---|---|---|---|---|
| DSH, `--profile sdk` (JSON-RPC over stdio) | 304 | 315 | 326 | 343 | 394 | 485 | 50/50 | about 0.4 MB |
| Codex `app-server` (JSON-RPC over stdio) | 114 | 163 | 179 | 200 | 274 | 932 peak, 315 after | 50/50 | about 3.8 MB |
| opencode `serve` (HTTP) | 243 | 482 | 485 | 542 | 859 | 954 | 50/50 | about 6.5 MB |
| Claude Code | no server mode | | | | | | | about 340 MB (one CLI process per session) |

Resident cost per session is the RSS after the N=50 batch minus idle RSS, divided by 50: what a session keeps after its turn. The DSH figure of about 0.4 MB comes from 332 and 312 MB readings, which are not the idle and peak columns above. The other two figures are 315 minus 123 (Codex) and 571 minus 244 (opencode).

Limits of this table:

- Turns took 3 to 9 s and a batch of 50 took 7 to 36 s. At N=50 the turns ran in waves, with roughly 15 to 25 in flight at the peak. This is not 50 turns at one instant.
- The Codex client starts threads about 0.1 s apart, which spreads its turns further.
- The Codex 932 MB peak at N=50 is not diagnosed. A hypothesis is many sandboxed shells from tool calls landing together.
- The cost of N turns truly in flight at once is not measured.

At these numbers, 50 agents as one-shot processes would take 8.8 GB (Codex) to 23.7 GB (opencode). In one server process they took 0.5 to 1 GB. This is why `arun` drives a harness's server mode and keeps a pool of processes per (tenant, pool, harness, model) rather than a process per agent.

## Light loop and sandbox

Light loop: N agents in one Python process, stub model with 2.0 s latency, 3 turns each. This is the floor of what a scheduler costs. No tools ran. It is not comparable to a tool-using harness turn, and it is not `arun`.

| Agents in a turn at once | Peak RSS | Turn time p50 / p95 |
|---|---|---|
| 10 | 23 MB | 2.004 / 2.005 s |
| 100 | 26 MB | 2.03 / 2.04 s |
| 1,000 | 47 MB | 2.32 / 2.34 s |
| 3,000 | 87 MB | 3.12 / 3.33 s |

About 29 KB per agent mid-turn, and about 0 between turns. The added latency at 1,000 and above is the stub sharing one event loop.

Sandbox per tool call: bubblewrap, `--unshare-all`, read-only `/usr`, one writable workspace. Median wall time:

| Command | Median |
|---|---|
| `true`, no sandbox | 0.9 ms |
| `true` in bwrap | 7.1 ms |
| `sh -c 'ls; echo > file'` in bwrap | 9.9 ms |
| `python3 -c 'print(1)'` in bwrap | 22.9 ms |

A sandbox costs about 6 ms to enter.

## The v0 verdicts

The first Rust runtime against a lab database, with opencode and DSH driven over ACP, gpt-5.4-nano. Two test charters, `probe` and `probe2`. Each test ran once (N=1) unless stated.

| Test | Result |
|---|---|
| A message wakes an agent, the turn runs on opencode over ACP, the reply reaches the wire through the hub's `send`, in thread | PASS (turn 1: 411 in, 10,240 cached, 25 out, 8.0 s) |
| The same session recalls a fact from the previous turn | PASS |
| Two agents in one harness process keep their own workspace and identity | PASS. One agent wrote a file into its own cwd, and the other's workspace stayed empty. Its `send` carried its own token. |
| Harness move: an agent re-bound from opencode to DSH, a fresh DSH session rebuilt from the wire alone (charter and last 40 messages), asked to recall | PASS for the mechanics only. The fact was on the wire. This shows a wire-replay rebuild works across harnesses. It does not show continuity of anything held outside the wire. |
| Three failed attempts on one span | Quarantined. Rows marked `delivery.quarantined`, alert row to the sender. |
| A dead runtime's lease ended by its successor | PASS (`expired`, `owner gone`, within the 15 s orphan window) |
| A retry that is told what the first attempt sent does not send again | FAIL, 2 of 2. Both retries re-sent on gpt-5.4-nano. |

The FAIL led to a belt in the hub. Earlier attempts on an overlapping span have already sent some messages to a given (recipient, thread). The retry's first sends there are absorbed: the model is told they succeeded, with the earlier message id, so it has nothing to retry. The belt is measured only through the kill test below, where it produced one reply and no duplicate.

Harness facts measured on the way:

- None of opencode, DSH or claude-agent-acp advertised stdio MCP over ACP (http and sse only). The tool hub is therefore one HTTP MCP server with a per-session bearer token, not a stdio child per session.
- DSH over ACP emits no `session/update` until the turn ends. opencode streams. A harness that emits nothing mid-turn declares `"streams": false` in `harnesses.json` and gets the ceiling only, with no progress lease.
- DSH takes the model per session through `session/set_config_option` with its own value encoding (`["openai","gpt-5.4-nano"]`).

### Kill test on v0

`lab/kill_test.sh`: `kill -9` of the runtime between a receipt and an answer.

| Claim | Verdict |
|---|---|
| The harness process dies with the runtime (PDEATHSIG) | PASS |
| The dead owner's lease is ended by the next runtime | PASS. The first run took the full 60 s lease because the SQL also waited for `lease_until`. It is now ended on owner staleness alone, 15 s. |
| The span is re-run and completes | PASS |
| The sender gets no duplicate | PASS. One row on the thread. The retry's receipt was absorbed as the earlier message. |
| The sender gets the answer | FAIL on that run. The retry made one `send` (absorbed), wrote the file, and ended in prose with no second send. |

A missing answer is the detectable direction, not a duplicate. The suspected cause was prompt wording ("do not send them again"). It was reworded and not re-measured. See W1 below.

Three close failures earlier the same hour were classed `infra` and never counted against the message.

### S3: a fact seen only in a tool result

`lab/s3_probe2.sh`. A nonce in `secret.txt` that the agent could learn only by reading the file. The lab hub refused any send containing it. The file was deleted after leg 1. The agent was moved from opencode to DSH and asked for it.

| Leg | Harness | Reply |
|---|---|---|
| 1: read the file, keep it in mind, reply `kept` | opencode | `kept` (the nonce never reached the wire) |
| 2: what was its content? | DSH, fresh session rebuilt from the wire | `unknown` |

Verdict: LOST. The neutral state is the wire. What an agent learned only through a tool does not move with it. The earlier harness-move PASS is mechanics only. Not built, three candidates: the rebuild reads recent steps with tool results; a rule to send or write what must be kept, since the workspace path is stable across harnesses; an ACP extension to seed a session with history. Earlier instruction-based runs of this probe were inconclusive. Isolation by the hub made this one a fact.

### Wake latency on v0

Poll 100 ms, no NOTIFY, first claim of each span, 11 turns.

| p50 | avg | max |
|---|---|---|
| 116 ms | 5.4 s | 41 s |

The p50 is the poll interval plus one claim transaction. The average and the maximum come from the 30 s `infra` backoff and from the one-live-lease rule queuing a message behind a running turn. They are not scheduler cost. NOTIFY is not built, and this is the price of that choice.

## The v1 schema rerun

After the schema moved to `rt.agent`, `rt.message`, `rt.turn` and `rt.step` (fresh database).

| Test | Result |
|---|---|
| Two messages wake one turn; two sends land on `rt.message`; `rt.step` records tool and response | PASS (opencode, 17.3 s, 60 in, 4 out) |
| Three first attempts failed as `infra` and were retried on the 30 s backoff without counting against the span | PASS as designed. Cause: a relative workspace path; `cwd` is now made absolute at config time. |
| `kill -9` mid-turn | PDEATHSIG PASS, orphan ended at +13 s PASS, retry `end_turn` PASS, one reply PASS, answer lost again (W1) |
| Poison span, lease 8 s, ceiling 12 s, `sleep 40` | PASS: three `expired` attempts (13.2 s each, cancel acknowledged), then `quarantined`, message marked `delivery.quarantined`, alert row to the sender |

Not rerun on v1: the harness move, two agents in one process, and S3. Their mechanics did not change, and their verdicts stand as v0 measurements.

## arun 1.0

The surface is MCP tools and resources on the hub, with client tokens. Everything below is on the release build against a rebuilt lab database.

### Tests

| Test | Result |
|---|---|
| Unit tests: ACP routing, model option, servers conversion, tool lists per token kind, servers checks, redaction, prompt rendering | 13 PASS |
| Hub contract test against Postgres (`tests/hub.rs`) | 1 test, all arms PASS |

The contract test covers: transport codes; tools per principal; agent create, update and read; the private-host refusal and header redaction for `servers`; name ownership (an agent's name refused, another client's name refused, squatting refused); key idempotency and refusal of a different body under the same key; `reply_to` validation; `receive` at least once by cursor and scoped per client; an agent-session `send` fenced to its live turn with `rt.sent`; agents have no resources; resources (a turn with its steps, turns paged); tenant isolation; retire; agent ownership by the creating client; operator-made agents are operator-only.

### The MCP client day

`lab/client_e2e.sh`, N=1 run: create an agent, `send` with a key (a repeat returns the same id), `receive`, `reply_to`, `receive` with `after`, ack, read `rt://agent/probe/turns`, then `rt://turn/{id}` of a live turn showing its completed tool steps. PASS, 12 to 14 s wall.

### Kill -9 and quarantine

| Test | Result |
|---|---|
| `kill -9` of the runtime mid-turn, clean workspace (`lab/kill_test.sh`) | PDEATHSIG PASS. Orphan ended at +15 s, PASS. Retry `end_turn` PASS. One reply PASS. File written by the retry PASS. Answer lost again (W1). |
| Poison span (`lab/quarantine_test.sh`, lease 8 s, ceiling 12 s, `sleep 40`) | Three `expired` attempts (12.9 s each, cancel acknowledged), quarantined, row marked, alert from `arun` to the sender with `reply_to` set to the first quarantined message id |

### Latency, memory and size

| Quantity | Value |
|---|---|
| Hub `receive`, 50 calls, new TCP connection each, before pooling | p50 15.3 ms (a Postgres connect per call) |
| Hub `receive`, same, after pooling | p50 2.0 ms, p90 2.4 ms, min 1.7 ms |
| Wake latency, message row to first attempt claimed, 6 spans, poll 100 ms | p50 60 ms, p90 1.3 s, max 2.4 s (the slow ones waited on a harness process spawn) |
| Runtime resident memory, release build, hub and dispatcher, idle with one harness process up | 4.9 MB |
| Harness process, separate from the runtime | opencode about 470 MB, DSH about 290 MB |
| Release binary | 1.7 MB, LTO, stripped |

The 1.0 wake sample is 6 spans, too few to call p90 and max stable.

### Not rerun on 1.0

The harness move, two agents in one process and S3 were not rerun. Their v0 verdicts stand. The reworded retry prompt was not re-measured as a separate test.

## arun 1.1: proofs from a fresh clone

All rows ran on 2026-11-28 on the lab machine. The first table ran from a fresh clone of the public 1.0.0 repository against a fresh database. Rows marked "working tree" ran on the 1.1 working tree, release build, lab database. Each ran once (N=1) unless stated.

### Fresh-clone proofs

| Proof | Result | Evidence |
|---|---|---|
| Clone, `cargo build --release`, `cargo test` (18 unit tests and the hub contract test), `arun migrate` | PASS | exit codes and test output |
| opencode: one message, one reply ("Earth") through the hub's `send` | PASS, 8 s | reply row on `rt.message` |
| Claude Code through claude-agent-acp: same message, reply "Earth" | PASS, 20 s | `rt.step` rows show it reached the hub's `send` through its own tool search (`mcp__wire__send`) |
| Codex through codex-acp, gpt-5.4-nano | FAIL | nano rejects Codex's `tool_search` tool with a 400. The error was classed `infra` and retried every 30 s, 8 times, and never quarantined. Fixed in 1.1: `infra` failures count at 3 times `max_attempts`. |
| Codex through codex-acp, gpt-5.4-mini, through the gateway (working tree) | PASS | reply "Au". See the gateway table. |
| A live client MCP server attached with `agent(servers=...)` | FAIL, then PASS | First run: the agent's existing harness session was reused, so the new servers never attached. Fixed in 1.1: an `agent()` update that changes the body or `servers` clears `session_id`, and the pool drops a session the row does not name. Rerun on the working tree: the step row is `wallet-app_payment_confirm`; the client server's log shows the call with the client-issued bearer; `rt://agent` shows headers as `***`. |
| `kill -9` mid-turn, from the clone | PASS | the file was written with the run's mtime; W1 still applies to the answer |
| Quarantine (poison span), from the clone | PASS | alert row to the sender with `reply_to` set |
| Hub contract test, from the clone | PASS | all arms |

### Faults the proofs found

The earlier results did not see these.

- **opencode fell back to its own free provider.** Its log in the isolated home shows `providerID=opencode modelID=big-pickle` for 303 of 684 stream events across the day's runs. The other 381 were `openai gpt-5.4-nano`. So some earlier "opencode on nano" rows were served by opencode's built-in model. Token and latency numbers for opencode taken before this are re-graded as mechanics-only: they measure the runtime's behaviour, not gpt-5.4-nano. Which of the opencode rows above were affected was not separated out, so treat all of them as mechanics-only. 1.1 pins the model and disables the built-in provider in a per-process config. The real containment is an egress rule on the harness process.
- **Codex reads its key only from `auth.json`.** A real key sat in `auth.json` in its home from an earlier benchmark, and Codex used it in preference to its environment. Without the file it says "Authentication required". It never reads the key from the environment. 1.1 gives every gateway-mode process a fresh, ephemeral home with the harness's config and key file written there, holding the gateway token. opencode's old home held no key (see K2 below), so the leak class is real for Codex.
- **A grandchild survives PDEATHSIG.** codex-acp is a node wrapper around a binary. `SIGKILL` of the runtime took the wrapper and left the binary running (ppid 1) with a real key in its environment. 1.1 records every spawned process in `rt.proc`. A successor runtime kills a dead runtime's idle process groups and revokes their tokens.
- **A send storm.** One opencode turn replied "f1" fifty times until its lease expired. 1.1: the hub refuses the (n+1)th send of an attempt. The cap is `ARUN_TURN_SEND_CAP`, default 32.
- **A per-poll log line.** A message to an agent whose harness this runtime lacks was re-examined and logged on every poll (every 100 ms). 1.1 logs it once per agent and leaves the row for a runtime that has the harness.
- **String JSON-RPC ids.** Codex's permission requests carry string ids. The router treated them as notifications and never answered, so every Codex tool call hung until the lease expired (60 s in the gateway run). Fixed and unit-tested. Codex then completed through the gateway in 3 s.

### The gateway, live

The gateway is built. It ran on the working tree, release build, lab database (`lab/gateway_test.sh`, `lab/proc_sweep_test.sh`). N=1 per arm.

| Arm | Result |
|---|---|
| opencode through the gateway: custom OpenAI-compatible provider `arun`, pinned to gpt-5.4-nano, `reasoningEffort` none, built-in providers disabled, ephemeral home | PASS. Reply "Au". 3 calls, all attributed to the turn. The gateway metered 17,801 in and 49 out. The harness itself reported 106 input tokens, so the gateway is the billing truth. No real key in the process environment; the gateway token present. |
| Codex through the gateway: custom `model_provider` in a per-process `config.toml` with `env_key`, gpt-5.4-mini | PASS. Reply "Au". 2 calls attributed, 24,501 in and 103 out. No key in the environment. |
| `turn_token_cap` 1500 on a six-step task | PASS. The gateway refused 4 calls with 402. The turn ended `budget` ("the gateway refused 4 call(s) with 402"). Spent 9,931 tokens. |
| A live client MCP server attached by `agent(servers=...)` after the change dropped the session | PASS. Steps `wallet-app_payment_confirm`, then `wire_send`. The client server's log shows the call with the client-issued bearer. Reply "f5". |
| Sweep of an idle Codex process after the runtime was killed | PASS. `SIGKILL` of the runtime took the wrapper (PDEATHSIG) and left the binary alive. The successor killed the group in 11 s from `rt.proc` and revoked its gateway token. |
| Totals of the proof day on the lab database | 154 `rt.call` rows, 9 refusals, 421k input tokens metered |
| Tests | 20 unit tests (`cargo test --lib`, 20 passed). The hub contract test, 20 arms including credential rules. The gateway contract test against a fake upstream: metering, attribution, streaming usage, embeddings, allowlist, traversal, forced model, both caps, revocation. All PASS. |

Cap overshoot. A cap is checked before each call, not after. For sequential calls the design bound is one call over the cap; in general it is calls in flight times the largest call. The 1500 cap was exceeded by far more than that bound suggests: 9,931 tokens were spent. Per-call sizes were not recorded, so the gap is not explained.

The 1.0 bug this exposed: a `budget` stop that never counted as an attempt let the span be retried and burn up to the cap again. 1.1 counts `budget` toward quarantine, so a capped span ends in quarantine and the sender is told.

### Daily cap and bypass detector

Working tree, release build, lab database.

| Arm | Result |
|---|---|
| K1: `daily_token_cap` = 1 on the shared credential, two agents, `max_attempts` = 2 | GREEN, twice. Both spans ended `held`. 6 refusals were noted `daily_cap`. 0 quarantined rows. Both messages stayed pending. After the cap was raised, both ran to `end_turn`. A daily cap no longer quarantines healthy mail. |
| K2: a credentialed turn that reaches a model outside the gateway | PASS (deterministic arm): opencode's provider pointed at a local stub that answers one fixed completion with usage; the turn ended `end_turn` with 1 step, 8 harness-reported tokens and 0 gateway calls; the runtime marked the turn `BYPASS: … no gateway call at all` and put an alert from `arun` on the wire to the sender (thread `arun-bypass-probe`, `reply_to` the message), which the client's `receive` returned. Earlier in the window the detector fired once as a false positive (two live turns in one process, calls recorded as `shared`); it now credits shared calls only from the turn's own process, and a detector query failure is logged instead of read as "no calls". Residual: a mixed turn and a sibling turn in ONE process cannot be told apart. |
| The detector failing closed (design review M1) | Proven at the predicate level in the gateway contract test: a check run on an aborted connection returns `BYPASS: the bypass check itself could not read rt.call…`. The first deterministic K2 run was the real case, silent before this. |
| Same-process credit for shared calls (design review L1) | Built: every `rt.call` row carries the calling process (`pgid`, asserted by the gateway contract test), and a turn is credited only with shared calls from its own process. The two-process arm (one turn through the gateway, a sibling of the same harness bypassing at the same time) was not run: a harness entry's config is the same in every pool, so one pool cannot bypass while another does not. Proven at the predicate level in the gateway contract test: two live turns of one (tenant, harness, model) in two processes, one shared call from process A: A is clean, B is flagged, and B's sender gets the alert row. The live two-process arm was not run. |
| The alert on the wire | Built and proven live (the deterministic K2 arm above). A detected turn's error is `BYPASS`, and an `rt.message` from `arun` goes to the span's senders in thread `arun-bypass-<agent>`, with `reply_to` set to the span start. |
| opencode's key store | Re-graded. Without a key in its environment, opencode in its old home fell back to its free provider, so no key was stored there. |

Stop reasons now include `held`. A daily-cap 402 ends an attempt `held`: it is never counted, the agent is left out of the claim for 10 minutes, and `rt.call.note` is `daily_cap`. A turn-cap 402 ends it `budget`, which counts toward quarantine, and `rt.call.note` is `turn_cap`.

Not rerun for 1.1: the harness move, two agents in one process, and S3.

## Open problems

| Name | Status |
|---|---|
| W1: lost answer after a mid-turn kill | Open, unchanged. A turn retried after a crash may omit a reply its first attempt only acknowledged. Seen on every kill test (v0, v1, 1.0, 1.1 clone). The absence is detectable in the record. It is not repaired. |
| S3: memory does not move | Open, unchanged. A fact an agent held only in a tool result does not move across harnesses. Three candidates, none built. |
| Spend | Partly closed. Spend is now metered and capped for agents in gateway mode (turn cap, daily cap). Two limits stand. Attribution: when two live turns of one tenant, harness and model share a process, their calls are recorded as `shared` and not tied to one turn. Egress: nothing stops a harness process from reaching a model directly. An egress rule on the process is the real containment, and the bypass detector only reports. |
| SSE not built | Open. `resources/subscribe` and the SSE stream are not built. `GET /mcp` returns 405. Additive later. |
| DNS rebinding | Residual. Client `servers` are checked for private hosts at upsert only. Egress policy on the harness process is the real containment. |
| K2 arm | To rerun. The true-bypass arm did not complete because the free provider was down. Rerun `lab/caps_bypass_test.sh` when it is up. |

## Final proof of v1.1.0 from a fresh clone

Run on 2026-11-29 from a fresh clone of the tagged release on a new database.

| proof | result |
|---|---|
| build, 20 unit tests, hub and gateway contract tests, migrate | PASS |
| opencode through the gateway, message in, reply out | PASS, 6 s |
| Codex through the gateway | PASS, 16 s |
| a client MCP server attached to the agent, its tool called with the client's bearer | PASS |
| daily cap holds mail and runs it once raised | PASS |
| a credentialed harness reaching a stub provider is detected and the sender alerted on the wire | PASS |
| a dead runtime's idle Codex process (wrapper and binary) killed by the successor, token revoked | PASS, 12 s |
| kill -9 of the runtime mid-turn, in gateway mode | PASS: retry completed, file written, one reply |
| poison span quarantined, sender alerted, in gateway mode | PASS |
| Claude Code via its ACP adapter, reply through the hub | PASS, 11 s |

Two things in that run looked like failures and were not. The gateway arms recorded opencode's calls as `shared` with no turn attributed, so the per-turn cap did not fire: a second agent's leftover message ran at the same time in the same process. That is the stated limit, exact per-turn metering needs one live turn per process, and an operator who needs exact caps gives such agents their own `pool`. The kill and quarantine arms did not retry or quarantine because their scripts restarted the runtime without `ARUN_GATEWAY`, so the credentialed agent's mail waited, as designed; the scripts now pass it. Rerun with the gateway passed to those scripts: kill -9 (retry completed, file written, one reply, the reply itself lost as the known loss mode), quarantine (three expired attempts, alert to the sender) and Claude Code (11 s, reply "Earth" through its ToolSearch and the hub's send) all passed from the clone. Claude Code had answered in prose without a `send` in one earlier clone run; that is model behaviour of the same class as the lost-reply loss mode.
