# Keeping agents alive

A harness process costs memory while it is up; a cold start costs time, and a rebuilt session costs tokens (the
charter and the wire's recent history are sent again). Which is cheaper depends on the agent and on the host, so the
choice is a per-agent policy, `keep`, set with the `agent` tool, and one function in the runtime applies it
(`src/lifecycle.rs`, `decide`).

## The policies

| `keep` | The session | Fits |
|---|---|---|
| unset (`default`) | kept warm for `ARUN_KEEP_IDLE_S` seconds after its last turn (default 900) | most agents |
| `turn` | torn down when the turn ends | rare wakes, the least compute |
| `<seconds>` | kept warm that long after its last turn | an agent with a known rhythm |
| `forever` | started at once with no mail, never reaped, started again if its process dies | always-on agents: run and forget |
| `auto` | the default window on a quiet host, 60 seconds when the host is under pressure | swarms on a shared host |

A session is the unit the policy keeps. Agents with the same tenant, pool, harness, model and credential share one
harness process; the process is reaped once no session in it is kept (after a 10 second grace, so a process being set
up is never taken). An agent that needs a process of its own takes a `pool` of its own.

`forever` warms with zero tokens: the runtime spawns the process and opens the session, and sends no prompt. The charter
and history go with the first prompt, as for any new session, and a warm session keeps them for every turn after. The
runtime holding a forever agent's session is recorded on the row (`warm_by`): its mail is claimed there, and a second
runtime on the same database does not warm it again while that one is alive.

## Stop

`agent(name, stop=true)` kills the agent and keeps it down:

- a live turn is fenced within a second: the prompt is cancelled, the harness's acknowledgement awaited (past
  `ARUN_CANCEL_GRACE_S` the process is killed), and the turn ends `stopped`;
- its mail stays `pending`, and a `stopped` turn never counts as an attempt, so nothing is lost or quarantined;
- its session is dropped and its process reaped; nothing is claimed or warmed for it.

`agent(name, stop=false)` brings it back: the waiting mail is answered, and a `forever` agent is warmed again. The
resource `rt://agent/{name}` shows `keep` and `stopped_at`.

`agent(name, withdraw=true)` (1.5) takes a stopped agent's pending mail back unread: each row ends `withdrawn`, and the
answer says how many. It is for a client that hands the same work on another way (to another body, under its own new
send), so nothing is answered twice. It is refused unless the agent is stopped and its last turn has ended.

## The decision

Once a second the runtime reads every session it holds and asks `decide(keep, session, host)`:

- a busy session is kept (a stop fences its turn first, and the next pass drops it);
- a stopped agent's session is dropped;
- otherwise the session is dropped once it has been idle for the policy's window.

`host` is read from `/proc` on each pass: the load average per CPU and the share of memory available. Only `auto`
reads it today. A resource-aware policy (keep a session longer when its rebuild would cost more tokens than its memory
costs the host, kill sooner as memory runs out) is a new arm of `decide`, with no change to the loop that applies it.
