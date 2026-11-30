#!/usr/bin/env python3
"""A model-free ACP harness for the dispatcher's own tests (lab/threads_test.sh): stdlib only, zero spend.

session/prompt: echoes the `tag=<x>` words of the prompt, and the `conv` its session/new `_meta` named (a harness
spec's session_meta, `{thread}` templated by the runtime), as an agent_message_chunk, then works for `sleep=<s>` seconds
(default 0), one tool_call step every half second. Sessions run at once (a thread each), as a real harness's do.
_session/steering (claude-agent-acp 0.113's contract, advertised in initialize's _meta.steering.supported): into a
running prompt it is `injected`, and the prompt says `steered: <tags>`; an idle session answers `promptRequired`.
session/cancel ends the session's prompt `cancelled`. STUB_STEERING=0 in its env: a harness without steering."""
import json
import os
import re
import sys
import threading
import time
import uuid

out = threading.Lock()
lk = threading.Lock()   # a follow-up and a prompt's end never interleave: one taken is one answered
live = {}   # session id -> {"steered": [texts], "cancel": bool}
conv = {}   # session id -> the conversation its session/new _meta named


def write(msg):
    with out:
        sys.stdout.write(json.dumps(msg) + "\n")
        sys.stdout.flush()


def update(sid, u):
    write({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": sid, "update": u}})


def text_of(params):
    return "".join(b.get("text", "") for b in params.get("prompt", []) if b.get("type") == "text")


def tags(text):
    return " ".join(re.findall(r"tag=(\S+)", text))


def prompt(rid, sid, text):
    st = live[sid] = {"steered": [], "cancel": False}
    update(sid, {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": f"tags: {tags(text)} conv={conv.get(sid, '')}"}})
    m = re.search(r"sleep=(\d+(?:\.\d+)?)", text)
    end, n = time.time() + (float(m.group(1)) if m else 0), 0
    while time.time() < end and not st["cancel"]:
        while st["steered"]:
            update(sid, {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": f"steered: {tags(st['steered'].pop(0))}"}})
        n += 1
        update(sid, {"sessionUpdate": "tool_call", "toolCallId": f"t{n}", "title": f"work {n}", "status": "completed"})
        time.sleep(0.5)
    with lk:
        while st["steered"]:   # a follow-up taken in the last instant is still answered by this turn
            update(sid, {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": f"steered: {tags(st['steered'].pop(0))}"}})
        del live[sid]
    write({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "cancelled" if st["cancel"] else "end_turn"}})


for line in sys.stdin:
    try:
        msg = json.loads(line)
    except ValueError:
        continue
    method, params, rid = msg.get("method"), msg.get("params") or {}, msg.get("id")
    if method == "initialize":
        steer = os.environ.get("STUB_STEERING", "1") != "0"
        write({"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": 1, "agentCapabilities": {"loadSession": False},
                                                         "_meta": {"steering": {"supported": steer}}}})
    elif method == "session/new":
        sid = uuid.uuid4().hex
        conv[sid] = str((params.get("_meta") or {}).get("conv", ""))
        write({"jsonrpc": "2.0", "id": rid, "result": {"sessionId": sid}})
    elif method == "session/prompt":
        threading.Thread(target=prompt, args=(rid, params["sessionId"], text_of(params)), daemon=True).start()
    elif method == "_session/steering":
        with lk:
            st = live.get(params.get("sessionId"))
            if st is not None:
                st["steered"].append(text_of(params))
        write({"jsonrpc": "2.0", "id": rid, "result": {"outcome": "promptRequired" if st is None else "injected"}})
    elif method == "session/cancel":
        if params.get("sessionId") in live:
            live[params["sessionId"]]["cancel"] = True
    elif rid is not None:
        write({"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": f"{method}: not in the stub"}})
