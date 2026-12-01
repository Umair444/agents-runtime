# Turn lifecycle

A turn is one prompt to one agent, covering all the mail that was pending for that agent when the turn was claimed. This page describes it as `src/dispatch.rs` implements it. The tables are in `sql/rt.sql`. The tools an agent calls during a turn are in {doc}`contract`. The harness processes are in {doc}`harnesses`.

## Overview

```text
 rt.message (status='pending')          arun run: dispatcher, one tick per ARUN_POLL_MS
        |                                      |
        |   partial index rt_message_inbox     v
        +------------------------>  0. self-orphan sweep   (my open leases with no task -> 'infra')
                                     1. orphan sweep        (leases of dead owners -> 'expired')
                                     2. claim (one transaction, up to the free slots)
                                          |            \
                                          |             attempts >= ARUN_MAX_ATTEMPTS
                                          |             -> 'quarantined', span marked delivered
                                          v
                                  INSERT rt.turn (ended_at IS NULL)  <-- the lease
                                          |
                     +--------------------+--------------------+
                     v                    v                    v
                heartbeat           collector (steps)     session/prompt
             every lease/3         rt.step, guarded      to the harness (ACP)
                     |                    |                    |
        fence: "ended elsewhere" /        |                    |
        "lease expired" / "budget"        |                    |
                     |                    |                    v
                     v                    |          stopReason from the harness
        session/cancel, wait              |                    |
        ARUN_CANCEL_GRACE_S,              |                    v
        else kill the group               +---->  close: ONE transaction
                     |                            end lease + tokens + mark span delivered
                     v                            (zero rows ended = fenced = nothing written)
        turn ends 'expired' or 'budget'
        (span stays pending: retry)
```

## The poll

The dispatcher wakes every `ARUN_POLL_MS` (default 100). Each tick does the three sweeps below, then tries to claim. If no slot is free (`ARUN_SLOTS`, default 4), it claims nothing.

The claim starts from the partial index `rt_message_inbox` on `rt.message (tenant, to_agent, id) WHERE status = 'pending'`. Only agents that have pending mail are read.

## The claim

One transaction runs this query:

1. Group pending mail per `(tenant, to_agent)`, taking `min(id)` as `lo` and `max(id)` as `hi`.
2. Join to `rt.agent` on tenant and name. Mail for a name with no agent row is not claimed by the dispatcher.
3. Keep agents with no `rt.turn` row where `ended_at IS NULL`.
4. Keep agents with no `rt.turn` row where `stop_reason = 'infra'` and `ended_at` is within the last 30 seconds.
5. Keep agents with no `rt.turn` row where `stop_reason = 'held'` and `ended_at` is within the last 10 minutes.
6. `ORDER BY lo` (the oldest pending message first), `LIMIT` the free slots, `FOR UPDATE OF a SKIP LOCKED`.

For each row the dispatcher checks that this runtime can serve the agent. Two cases are skipped, and the mail waits:

- The agent's harness is not configured here. Another runtime that shares the database may have it.
- The agent has a credential, but this runtime has no gateway or the harness has no gateway mapping (see {doc}`gateway`).

Each case is logged once per `(tenant, agent, harness)` for the first, and once per `(tenant, agent, harness, credential)` for the second, for the life of the runtime. It is not logged again on every poll. The dispatcher then counts attempts, and either quarantines the span or inserts an `rt.turn` row and starts the turn.

### The span

`from_msg_id` is `lo` and `to_msg_id` is `hi`. All mail pending at claim time becomes one turn. The turn reads the rows with `id BETWEEN lo AND hi` and `status = 'pending'`, ascending. Mail that arrives after the claim waits for the next turn.

### Attempts

Failures are counted per `(tenant, agent, from_msg_id)` over the earlier turns with the same span start. The oldest pending id stays fixed while attempts fail, so the counts keep growing even when new mail widens `hi`.

| `stop_reason` of the earlier turn | Weight |
|---|---|
| `expired`, `error`, `timeout`, `budget` | one attempt each |
| `infra` | counted apart from attempts: the span is given up at 3 × `ARUN_MAX_ATTEMPTS` of them |
| `held` | never counted |

A budget stop counts as an attempt. A span retried after a budget stop would burn up to the cap again on every retry, so a capped span must end in quarantine.

When a turn fails, the dispatcher reads the turn's `rt.call` rows with `status = 402`, and the `note` decides the stop reason, whatever else went wrong. A `turn_cap` refusal ends the turn as `budget`, which counts. The `error` text gets `; the gateway refused <n> call(s): turn token cap` appended. A `daily_cap` refusal (the credential's daily cap, state outside the span) ends it as `held`, which never counts. The `error` text gets `; the gateway refused <n> call(s): the credential's daily cap; the mail waits` appended. The agent is not claimed again for 10 minutes, so healthy mail is not quarantined for a credential's bad day. If both occurred, `turn_cap` wins. This applies only to a turn that failed. See {doc}`gateway`.

### Quarantine

When the attempt count reaches `ARUN_MAX_ATTEMPTS` (default 3), or the `infra` count reaches 3 × `ARUN_MAX_ATTEMPTS`, the dispatcher does not run the span again. In the same transaction it:

- inserts a closed `rt.turn` row with `stop_reason = 'quarantined'` and `error = '<n> failed attempts on messages <lo>..<hi>'`, where `<n>` is the attempts plus the `infra` count;
- sets the pending rows in `lo..hi` to `status = 'delivered'` and merges `{"quarantined": <turn id>}` into `delivery`;
- sends one message from `arun` to each sender of those rows (except `arun`), on thread `arun-quarantine-<agent>`, with `reply_to = lo`. The body begins `QUARANTINED:` and names the message ids.

Nobody answered a quarantined message. The marks say so. The agent keeps waking on later mail.

## Conversations (1.7)

An agent with `threads` > 1 (`agent(threads=n)`, 1..64) runs a turn per thread of its mail, up to `n` at once, each in
its own harness session with its own hub token (`rt.session`). The claim groups pending mail by `(tenant, agent,
thread)`, thread-less mail being one more conversation, and skips a conversation that already has a live turn or an
agent already at `n`. An agent's one-conversation turn (thread NULL) and its threads' turns never run at once: a raised
`threads` takes effect once the one-conversation turn ends, and a lowered one once the threads' turns end. `rt.turn.thread` names the conversation, so every step of a turn belongs to exactly one thread.
A fresh session's history is its own thread's only. Charter, memory and workspace are shared. Without `threads` (or
`threads = 1`) an agent is one conversation for all its mail, as before 1.7, and only such an agent is warmed by
`keep = forever`; an agent that runs its threads apart opens each conversation's session on its first turn. A harness
spec's `session_meta` may name the conversation with `{thread}` ("" for an agent's one conversation), e.g. into the
session's env, so the harness's own hooks know which thread their work belongs to.

Mail that arrives for a conversation whose turn is running is put into that turn when the harness takes a follow-up
mid-turn (it advertises `_meta.steering.supported`, as claude-agent-acp does, and serves `_session/steering`). The
dispatcher's tick (its own connection, one query while such turns run) hands each running turn its conversation's
pending mail that no live turn was given; the turn puts it in, and on `injected` the mail is given to the turn.

A turn delivers exactly the mail GIVEN to it (`rt.message.given_to`): its inbox at the claim and every follow-up put in
mid-turn, never an id range, so an id that commits after a higher one was handed out is still handed, not skipped. Mail
given to a live turn is no other turn's; mail given to a turn that ended without delivering it (fenced, failed) is free
again. One case is at-least-once: the harness took a follow-up (`injected`) but the database write that gives it to the
turn failed; the mail stays pending and the next turn sees it again (the runtime's log says so). A harness without steering, or a turn already ending, leaves the
mail for the next turn.

## The lease

The `rt.turn` row with `ended_at IS NULL` is the lease. The unique index `rt_turn_live` on `(tenant, agent) WHERE ended_at IS NULL` allows one live lease per agent, so two runtimes cannot both claim the same agent.

The row starts with `lease_until = now() + ARUN_LEASE_S` (default 60) and `owner` set to this runtime instance. A lease whose `lease_until` has passed is still live until its owner ends it (see fences) or the orphan sweep ends it.

### Heartbeat

A task beats every `ARUN_LEASE_S / 3`. One `UPDATE` sets `heartbeat_at = now()`. It moves `lease_until` to `least(now() + lease, started_at + ARUN_MAX_TURN_S)` only when:

- the harness produced at least one ACP update since the last beat, or
- the harness is configured with `streams: false` (then every beat extends).

A send through the hub also extends the lease, by the same formula, inside the send transaction. A silent harness does not extend its own lease. No beat extends past `started_at + ARUN_MAX_TURN_S` (default 900).

### Fences

The beat statement returns whether `lease_until` is already behind the clock, and the turn's `spent` (tokens the gateway attributed to the turn, 0 if none). It ends the beat loop with one of three verdicts:

| Verdict | Cause |
|---|---|
| `ended elsewhere` | The update matched no live row. Something else ended the lease. |
| `lease expired` | `lease_until < now()` after the beat. |
| `budget` | Streamed usage (`input + output`) exceeded the agent's `turn_token_cap`, checked every 250 ms. Or the beat found `rt.turn.spent` above that cap: the gateway's count, checked on each DB beat. |

A database error on a beat is not a fence. The next beat decides.

On a fence the owner sends `session/cancel` and waits `ARUN_CANCEL_GRACE_S` (default 20) for the harness to answer the prompt. If it does not, the harness process is killed with its group. The turn ends with `stop_reason = 'budget'` for a budget fence, otherwise `expired`. The `error` text records the verdict and `cancel acknowledged` or `cancel not acknowledged: harness killed`.

While its owner is alive, only the owner ends an expired lease, and only after the cancel is acknowledged or the process is killed. A dead owner's lease is ended by the orphan sweep below. No second turn overlaps the first on a session.

### Backstop

The prompt call also has a timeout of `ARUN_MAX_TURN_S + ARUN_LEASE_S`. If it fires, the owner cancels in the same way and ends the turn with `stop_reason = 'timeout'`.

## Orphans

Each runtime writes `rt.runtime.heartbeat_at` for its own `id` before its first tick, then every `ARUN_ORPHAN_S / 5` (`ARUN_ORPHAN_S` defaults to 15).

**Orphan sweep.** Every tick, any runtime ends each open lease whose `owner` is another id and has no `rt.runtime` row with `heartbeat_at` newer than `ARUN_ORPHAN_S`. First it kills the harness process group recorded on the turn (`harness_pgid`). It does so when `/proc/<pgid>` is absent, or when the process start time still equals `harness_start`. Then it sets `ended_at`, `stop_reason = 'expired'`, `error = 'owner gone'`. That counts as an attempt.

**Process sweep.** In the same tick, any runtime also reads `rt.proc`, which lists every harness process group a runtime spawned. For each row whose `owner` has no `rt.runtime` heartbeat newer than `ARUN_ORPHAN_S`, with a lease or without, it kills the group under the same `/proc` and start-time rule. It then sets `revoked_at` on that group's open rows in `rt.gateway_token` and deletes the `rt.proc` row. This reaches idle processes, which hold no lease. It also ends a gateway-mode process that would otherwise keep a live token.

**Self-orphan sweep.** Each tick, before the other two, a runtime compares its own open leases with the tasks it holds. A lease whose task is gone (a panic, or a close failure whose recovery update also failed) ends as `infra` with `error = 'task gone (self-orphan sweep)'`. `infra` is not the message's fault, so it is not an attempt. It does hold the agent off for 30 seconds.

**PDEATHSIG.** Each harness is spawned in its own session (`setsid`) with `PR_SET_PDEATHSIG` set to `SIGKILL`. If the runtime dies, the kernel kills the harness, so no prompt keeps running. The signal reaches only the direct child. The harness's tool children can survive. The successor's orphan sweep kills the whole group.

:::{note}
A tool that calls `setsid` itself leaves the process group and survives the sweep. Only a cgroup would contain it. This is not built.
:::

## Stop reasons

`held` also ends a turn whose harness failed for the account, not the mail: a usage or rate limit, an overloaded provider, a failed sign-in, billing (claude-agent-acp's `errorKind`). It never counts as an attempt; the span is retried after the hold.

`stopped`: the agent was stopped (`agent(stop=true)`) while the turn ran. Its mail stays pending, it never counts as an attempt, and nothing is claimed for the agent until it is started again. See {doc}`keep`.


The comment on `rt.turn.stop_reason` in `sql/rt.sql` lists ten values. The column has no check constraint.

| Value | Meaning | Counts as an attempt |
|---|---|---|
| `end_turn` | The harness finished the prompt. | no (the span is delivered) |
| `max_tokens` | The harness stopped at its token limit. | no (the span is delivered) |
| `cancelled` | The harness answered the prompt as cancelled. | no (the span is delivered) |
| `expired` | A fence other than budget, or an orphan sweep. | yes |
| `budget` | The `turn_token_cap` fence, or a turn that saw a gateway 402. | yes |
| `held` | A failed turn whose gateway refusals were a credential's daily cap. The agent is not claimed for 10 minutes. | no |
| `error` | Reserved in the schema. The dispatcher in this tree does not write it. | yes |
| `timeout` | The backstop fired. | yes |
| `infra` | A database, spawn or harness failure, or a self-orphan sweep. | counted apart: 3 × `ARUN_MAX_ATTEMPTS` of them quarantine the span |
| `quarantined` | The span reached `ARUN_MAX_ATTEMPTS` attempts, or 3 × `ARUN_MAX_ATTEMPTS` `infra` failures, and was consumed unanswered. | not applicable |

The first three values are the `stopReason` the harness returned, stored as given. Any other `stopReason` a harness returns is stored as given too, and its span is delivered. A harness that returns none is stored as `unknown`.

A turn ending in `expired`, `budget`, `held`, `timeout` or `infra` leaves its span pending. The next tick claims it again, with a possibly wider `hi`.

## The close

When the prompt returns, the collector flushes. Then one transaction does two things:

1. `UPDATE rt.turn SET ended_at = now(), stop_reason, tokens_in, tokens_out, tokens_cached, session_id WHERE id = $1 AND ended_at IS NULL`.
2. `UPDATE rt.message SET status = 'delivered', delivered_at = now()` for the agent's pending rows in `lo..hi`.

Tokens are NULL when the harness reported no usage.

If step 1 updates zero rows, the lease ended under the turn. The transaction rolls back and the close writes nothing. The session is dropped and the span stays pending.

If the close itself fails, the dispatcher ends the lease as `infra` with `error` starting `close failed:`. The span stays pending.

Steps are not part of the close. They are written while the turn runs, into `rt.step`. Every step insert and update is guarded by `EXISTS (SELECT 1 FROM rt.turn WHERE id = $1 AND ended_at IS NULL)`, so a fenced turn writes no more steps. Text chunks become one `response` row per segment, flushed at most every 250 ms. A tool call becomes a `tool` row, and later updates merge into its `update` column.

## Retry

After a failed turn the agent's session is dropped, so the retry starts a new session. It runs in the same harness process, or in a new one if the old process was killed or exited. A new session is built from the prompt in `rebuild.rs`: the charter, the memory, the last 40 wire messages (ids below the span start) with this agent in either direction, then the pending span. The `send` token is minted again when a session is created. A session that is kept after a successful turn gets only the pending span on its next turn.

A retry may overlap sends its earlier attempt already made. The dispatcher reads `rt.sent` for earlier turns of the same agent whose span overlaps this one. If there are any, it appends to the prompt a block that shows them as the agent's own past tool calls:

```text
<your_previous_actions note="this turn was interrupted and resumed; these tool calls of yours already happened and were delivered">
send(to="...", thread="...", body="...") -> delivered
</your_previous_actions>
Continue from there: do what is still undone and send what is still owed.
```

The block is not an instruction. In the design bench, telling the model not to resend failed in 2 of 2 runs (it resent). Telling it a send was done made it stop in 1 of 1. Hence the format. These are samples of two and one. The effect of the block itself is not measured.

### The hub belt

The hub does not trust the model to read the block. For each `send`, it finds the messages that earlier attempts on an overlapping span sent to the same `(to, thread)`. The first n sends of the retry to that pair, where n is the number of earlier messages, are absorbed. The tool returns the earlier message id as if it were new. No new message row is written, and the lease is not extended. Send n+1 goes through. A send with no `thread` gets the thread `arun-<agent>-<from_msg_id>`, so retries of one span collide by construction.

### The send cap

The hub also cuts a send storm. Before it writes a message, it counts the rows in `rt.sent` for this turn attempt. If the count has reached `ARUN_TURN_SEND_CAP` (default 32), the send is refused with `this turn has sent <n> messages, its limit; end the turn`. The cap is per attempt: a retry is a new turn and starts at zero. An absorbed send is decided before the cap check, so the cap never refuses it, though it does add a row to `rt.sent` that later sends count.

## Guarantees and loss modes

Guaranteed:

- One live lease per agent (`rt_turn_live`).
- A turn that lost its lease writes no steps, no sends and no delivery marks.
- A span is marked delivered only by a close that still held the lease, or by quarantine.
- A quarantined message carries `delivery.quarantined`, and its sender is told.
- No duplicate reply per span by the belt: a retry's first n sends to a `(to, thread)` that earlier attempts already sent n times are absorbed. A retry that sends more than n times gets the extra sends through.
- A runtime killed mid-turn leaves no harness prompt running. Its lease is ended, and its process groups are killed and their gateway tokens revoked, by a live runtime's sweep once the dead runtime's heartbeat is older than `ARUN_ORPHAN_S`. The kill test measured 13 s and 15 s after the kill with `ARUN_ORPHAN_S=15`. If no runtime is live, nothing ends the lease. The self-orphan sweep covers a task that vanished inside a live runtime.

Loss modes, stated as limits:

- **W1, a lost answer.** If an attempt dies after it has sent a receipt but before the answer, the retry may be absorbed on that send and then end in prose. The answer is never sent, and nothing notices. A receipt and an answer look the same to the belt. The kill test (`lab/kill_test.sh`) reproduced this. It is not fixed. A non-model check, "acked but not answered" at close, is not built.
- **The belt matches on `(to, thread)` only.** A retry that sends to a different thread is not absorbed.
- **Work done by tools is not rolled back.** A retry reruns the turn from the rebuilt prompt. Side effects of the first attempt, such as files written, remain.
- **A fact held only in a tool result** is lost when a session is rebuilt. Only the wire history is replayed.
- **A looping harness** is stopped by the ceiling, or by `turn_token_cap`. The cap needs usage updates while the turn runs. A harness that reports usage once at the end of the turn does not trip it. Both harnesses measured in the design notes did this, so the cap did not fire in those runs.
- **Quarantine consumes mail.** The agent never sees a quarantined span. Its senders get the alert message.
- **Gateway budget stops are bounded by one call.** The gateway checks the cap before each call, so a turn can overshoot the cap by the size of one call.
- **Process-group containment** is limited to processes that stay in the group.
