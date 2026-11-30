#!/usr/bin/env python3
"""A model provider that answers every chat completion with one fixed reply and a usage block. Zero cost, no network.
For the bypass arm: a harness pointed here produces model output that the gateway never saw. Listens on 127.0.0.1:8490.
A second argument is a status every POST answers with instead (`429`: a refusing provider, for the fallback arm), or
`drop`: a streaming answer that starts and then breaks (the connection closes short of its promised length)."""
import json, sys
from http.server import BaseHTTPRequestHandler, HTTPServer

class H(BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_POST(self):
        n = int(self.headers.get("content-length", 0)); body = json.loads(self.rfile.read(n) or b"{}")
        if DROP and body.get("stream"):
            first = 'data: {"id":"stub","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"role":"assistant","content":"part"},"finish_reason":null}]}\n\n'
            self.send_response(200); self.send_header("Content-Type", "text/event-stream"); self.send_header("Content-Length", "100000"); self.end_headers()
            self.wfile.write(first.encode()); self.wfile.flush(); self.close_connection = True; return
        if REFUSE:
            out = json.dumps({"error": {"message": "stub refuses", "code": REFUSE}})
            self.send_response(REFUSE); self.send_header("Content-Type", "application/json"); self.send_header("Content-Length", str(len(out))); self.end_headers(); self.wfile.write(out.encode()); return
        if body.get("stream"):
            chunks = [{"id": "stub", "object": "chat.completion.chunk", "choices": [{"index": 0, "delta": {"role": "assistant", "content": "stub"}, "finish_reason": None}]},
                      {"id": "stub", "object": "chat.completion.chunk", "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 7, "completion_tokens": 1, "total_tokens": 8}}]
            out = "".join(f"data: {json.dumps(c)}\n\n" for c in chunks) + "data: [DONE]\n\n"
            self.send_response(200); self.send_header("Content-Type", "text/event-stream"); self.send_header("Content-Length", str(len(out))); self.end_headers(); self.wfile.write(out.encode())
        else:
            out = json.dumps({"id": "stub", "object": "chat.completion", "model": body.get("model", "stub"), "choices": [{"index": 0, "message": {"role": "assistant", "content": "stub"}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 7, "completion_tokens": 1, "total_tokens": 8}})
            self.send_response(200); self.send_header("Content-Type", "application/json"); self.send_header("Content-Length", str(len(out))); self.end_headers(); self.wfile.write(out.encode())
    def do_GET(self):
        out = json.dumps({"object": "list", "data": [{"id": "stub", "object": "model"}]})
        self.send_response(200); self.send_header("Content-Type", "application/json"); self.send_header("Content-Length", str(len(out))); self.end_headers(); self.wfile.write(out.encode())

DROP = len(sys.argv) > 2 and sys.argv[2] == "drop"
REFUSE = int(sys.argv[2]) if len(sys.argv) > 2 and sys.argv[2].isdigit() else 0
HTTPServer(("127.0.0.1", int(sys.argv[1]) if len(sys.argv) > 1 else 8490), H).serve_forever()
