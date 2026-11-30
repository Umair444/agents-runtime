# Watching a turn

*1.6.* A turn can be watched as it is written, through MCP itself: subscribe to an agent's turns, and the hub tells you
whenever the record of one changes; then read it. There is no stream of its own and no event vocabulary of the
runtime's: what you read is the record, and a step is the harness's own ACP update.

```text
initialize                                  -> Mcp-Session-Id: s_…
GET  /mcp   (Mcp-Session-Id, client token)  -> text/event-stream, held open
POST resources/subscribe {"uri": "rt://agent/probe/turns"}
     … the stream says notifications/resources/updated {"uri": "rt://turn/42"}
POST resources/read {"uri": "rt://turn/42?after=3"}   -> the turn, its steps from seq 3 on
```

`lab/watch.py` does exactly this in 60 lines of standard-library Python:

```bash
python3 lab/watch.py 127.0.0.1:8471 "$CLIENT_TOKEN" probe
```

**What a read shows.** `rt://turn/{id}` is the turn (`agent`, `thread`, `live`, `stop_reason`, …) and its steps. A
`response` step is the agent's words so far (written through every 250 ms while it speaks). A `tool` step is one
tool call: `content` is its name, `update` is the harness's ACP `tool_call` with every `tool_call_update` merged in,
so `update.rawInput` is its arguments and `update.status` goes `pending` → `in_progress` → `completed` or `failed`.
Pass `after` = the last `seq` you hold: that step may have grown.

**How live it is.** As live as the harness. Text arrives in the bursts the harness sends. Tool arguments arrive when
the harness sends them: measured 11-30, claude-agent-acp 0.113 refines a tool call's `rawInput` each time a top-level
argument completes (a long `body` appears whole, not letter by letter). A harness that streams finer is shown
finer, with nothing changed here.

**Who may watch.** Client tokens, within their tenant: watching is reading, and a turn is readable by every client of
its tenant. Agent session tokens cannot subscribe.

**How it travels.** The record rings its own doorbell: a trigger on `rt.turn` and `rt.step` sends `NOTIFY rt_turn
{tenant, agent, turn}` on every write that changes a turn's read, from whichever runtime or path wrote it, at commit.
Each hub `LISTEN`s once and rings the sessions watching that turn. The payload carries no content, so its size is
never a limit and nothing is lost that a read cannot recover.

**Want AG-UI, or another UI protocol?** Map in the client: a `response` step's growth is text content, a `tool` step
is a tool call (start, arguments, result), a turn's begin and end are a run's. The runtime stays out of UI
vocabularies.
