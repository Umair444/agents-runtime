#!/usr/bin/env python3
"""Watch an agent's turns as they are written, the way any MCP client would (stdlib only; a reference, not a tool).

  python3 lab/watch.py 127.0.0.1:8471 <client token> <agent> [--once]

initialize -> Mcp-Session-Id; GET /mcp with it opens the session's stream; resources/subscribe rt://agent/<agent>/turns.
Each notifications/resources/updated names a turn: read rt://turn/<id>?after=<last seq seen> (the last step may have
grown) and print one JSON line. --once: stop after the first turn that ends.
"""
import http.client
import json
import sys

hub, token, agent = sys.argv[1:4]
once = "--once" in sys.argv
host, port = hub.rsplit(":", 1)


def post(method, params, sid=None):
    c = http.client.HTTPConnection(host, int(port), timeout=10)
    h = {"Content-Type": "application/json", "Authorization": f"Bearer {token}"}
    if sid:
        h["Mcp-Session-Id"] = sid
    c.request("POST", "/mcp", json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}), h)
    r = c.getresponse()
    return r, json.loads(r.read() or b"null")


r, _ = post("initialize", {})
sid = r.getheader("Mcp-Session-Id")
c = http.client.HTTPConnection(host, int(port))
c.request("GET", "/mcp", headers={"Authorization": f"Bearer {token}", "Mcp-Session-Id": sid})
stream = c.getresponse()
_, v = post("resources/subscribe", {"uri": f"rt://agent/{agent}/turns"}, sid)
print(json.dumps({"stream": stream.status, "subscribed": v.get("result") == {}, "error": v.get("error")}), flush=True)
if stream.status != 200 or "error" in v:
    sys.exit(1)
seen = {}
while line := stream.fp.readline():
    if not line.startswith(b"data: "):
        continue
    uri = json.loads(line[6:])["params"]["uri"]
    if not uri.startswith("rt://turn/"):  # a re-ring after a reconnect names the subscription: look at the newest turn
        _, v = post("resources/read", {"uri": f"{uri}?limit=1"})
        turns = json.loads(v["result"]["contents"][0]["text"])["turns"]
        if not turns:
            continue
        uri = f"rt://turn/{turns[0]['id']}"
    _, v = post("resources/read", {"uri": f"{uri}?after={seen.get(uri, 0)}"})
    t = json.loads(v["result"]["contents"][0]["text"])
    if t["steps"]:
        seen[uri] = t["steps"][-1]["seq"]
    print(json.dumps({"turn": t["id"], "live": t["live"], "thread": t.get("thread"),
                      "steps": [{k: s[k] for k in ("seq", "kind", "content")} for s in t["steps"]]}), flush=True)
    if once and not t["live"]:
        break
