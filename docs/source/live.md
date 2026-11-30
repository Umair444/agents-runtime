# The live view

*1.5.* A turn can be watched as it is written. `GET /agui` on the hub streams the caller's agents' turns as
[AG-UI](https://docs.ag-ui.com) events over server-sent events, so a UI can draw an answer token by token and a tool
call as it starts and ends.

```bash
curl -N -H "Authorization: Bearer $CLIENT_TOKEN" http://127.0.0.1:8471/agui            # every agent you own
curl -N -H "Authorization: Bearer $CLIENT_TOKEN" "http://127.0.0.1:8471/agui?agent=a,b"  # only these
```

Each `data:` line is one event. Every event carries `threadId` (the thread of the mail that woke the turn), `runId`
(the turn id) and `agent`:

| event | when |
|---|---|
| `RUN_STARTED` | the turn began |
| `TEXT_MESSAGE_START` · `TEXT_MESSAGE_CONTENT` (`delta`) · `TEXT_MESSAGE_END` | the agent's words; deltas leave at most every 100 ms |
| `TOOL_CALL_START` (`toolCallName`) · `TOOL_CALL_ARGS` (`delta`) · `TOOL_CALL_END` · `TOOL_CALL_RESULT` (`content`) | a tool call |
| `RUN_FINISHED` | the stream of this turn is over; its outcome is on the record (`rt://turn/{id}`) |
| `CUSTOM` `lagged` | events were missed (a slow reader, a reconnect, an event too large): read the record |

**Who sees what.** Client tokens only, and only the agents that client owns (`rt.agent.client`). An operator-made
agent (no client) has no live view.

**It is not the record.** Nothing here is stored. The record (`rt.turn`, `rt.step`) is written as before and is the
truth; the live view is the doorbell with the words in it. Arguments and results are cut to 4000 bytes.

**How it travels.** The runtime running the turn sends each event as a Postgres `NOTIFY` on `rt_agui`; every hub
`LISTEN`s once and fans out. So a turn on any runtime reaches a client on any hub. `NOTIFY` is database-wide: give
arun its own database, and let no other role connect to it.
