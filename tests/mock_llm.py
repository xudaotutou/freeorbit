#!/usr/bin/env python3
"""A tiny OpenAI-compatible endpoint for offline tests.

It serves scripted assistant replies from a JSON-lines file so the *real* transport path
(ureq, HTTP, JSON decoding, usage accounting) is exercised without a model or a key.

usage: mock_llm.py <port> <replies.jsonl> [usage_in,usage_out,usage_cached]
Each reply line is the raw assistant content. A line may be prefixed with "@status=429 "
to answer with that HTTP status instead, which is how the error path is tested.
"""
import json
import sys
from http.server import BaseHTTPRequestHandler, HTTPServer

port = int(sys.argv[1])
replies_path = sys.argv[2]
usage = (120, 30, 0)
if len(sys.argv) > 3:
    usage = tuple(int(x) for x in sys.argv[3].split(","))

with open(replies_path, encoding="utf-8") as f:
    replies = [line.rstrip("\n") for line in f if line.strip()]

state = {"next": 0, "requests": 0}


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):  # keep the test output clean
        pass

    def do_POST(self):
        length = int(self.headers.get("content-length") or 0)
        body = self.rfile.read(length)
        state["requests"] += 1
        try:
            request = json.loads(body)
            # A request must carry the transcript the guest built.
            messages = request.get("messages")
            assert isinstance(messages, list) and messages
            state["last_messages"] = len(messages)
            # A log of what the guest actually sent, for the test to assert on.
            with open(replies_path + ".requests", "a", encoding="utf-8") as log:
                roles = ",".join(m.get("role", "?") for m in messages)
                log.write(f"{len(messages)}\t{roles}\n")
        except Exception as exc:  # noqa: BLE001
            self._send(400, {"error": f"bad request body: {exc}"})
            return

        if state["next"] >= len(replies):
            self._send(500, {"error": "the scripted replies ran out"})
            return
        reply = replies[state["next"]]
        state["next"] += 1

        if reply.startswith("@status="):
            status = int(reply.split("=", 1)[1].split(" ", 1)[0])
            self._send(status, {"error": {"message": "scripted failure", "type": "test"}})
            return

        self._send(200, {
            "id": "chatcmpl-test",
            "object": "chat.completion",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": reply},
                         "finish_reason": "stop"}],
            "usage": {
                "prompt_tokens": usage[0],
                "completion_tokens": usage[1],
                "total_tokens": usage[0] + usage[1],
                "prompt_tokens_details": {"cached_tokens": usage[2]},
            },
        })

    def _send(self, status, payload):
        data = json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


if __name__ == "__main__":
    server = HTTPServer(("127.0.0.1", port), Handler)
    # Serve exactly len(replies) requests plus a little slack, then exit on its own.
    for _ in range(len(replies) + 1):
        server.handle_request()
