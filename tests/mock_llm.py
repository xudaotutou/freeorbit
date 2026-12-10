#!/usr/bin/env python3
"""A tiny OpenAI-compatible endpoint for offline tests.

It serves scripted assistant replies from a JSON-lines file so the *real* transport path
(ureq, HTTP, JSON decoding, usage accounting) is exercised without a model or a key.

It also answers `GET /v1/models`, because the host asks for the model's context window before
the first call; without it, the host would fall back to a fixed default.

usage: mock_llm.py <port> <replies.jsonl> [usage_in,usage_out,usage_cached]
Each reply line is the raw assistant content. A line may be prefixed with `@key=<task>` to
join the script for that exact task; each key has its own cursor. The key may contain spaces
(it ends at the payload, which starts with `{`), and it is compared **exactly** with the
request's task -- the first user message. Substring matching would be a trap: a parent task
like "spawn a child" contains the word "child". That is what
makes parent/sub-agent tests deterministic -- without it, two agents interleaving requests
consume one shared script and get each other's replies.

Prefixes:
  @status=429 [retry-after=N]   answer with that status (and header), for retry tests
  @finish=length                answer with finish_reason "length" (a truncated reply)
  @anthropic                    answer in the Anthropic Messages shape instead of Chat
                                Completions (the same flag applies per reply)
The last request body is written to <replies>.last_request for assertions.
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
    raw = [line.rstrip("\n") for line in f if line.strip()]

# Group by key: "@key=child rest-of-line" joins the "child" script.
scripts = {}
for line in raw:
    key = "default"
    if line.startswith("@key="):
        body = line[len("@key="):]
        # The payload is JSON; the key is everything before the first " {".
        cut = body.find(" {")
        if cut >= 0:
            key = body[:cut].strip()
            line = body[cut + 1 :]
        else:
            key = body.strip()
            line = "{}"
    scripts.setdefault(key, []).append(line)

state = {"next": {}, "requests": 0, "key": "default"}


def read_body(handler):
    """Read the request body, whether it arrived with Content-Length or chunked.

    The MoonBit gateway forwards non-empty bodies with `Transfer-Encoding: chunked`, so a
    mock that only honours Content-Length would see an empty body and answer 400.
    """
    if handler.headers.get("transfer-encoding", "").lower() == "chunked":
        chunks = []
        while True:
            line = handler.rfile.readline().strip()
            if not line:
                continue
            size = int(line.split(b";")[0], 16)
            if size == 0:
                handler.rfile.readline()
                break
            chunks.append(handler.rfile.read(size))
            handler.rfile.read(2)
        return b"".join(chunks)
    length = int(handler.headers.get("content-length") or 0)
    return handler.rfile.read(length) if length > 0 else b""


class Handler(BaseHTTPRequestHandler):
    state = state

    def log_message(self, *args):  # keep the test output clean
        pass

    def do_GET(self):
        if self.path.rstrip("/").endswith("/models"):
            self._send(200, {
                "data": [{
                    "id": "mock-model",
                    "context_length": 100000,
                    "pricing": {"prompt": "0", "completion": "0"},
                }]
            })
        else:
            self._send(404, {"error": {"message": "not found"}})

    def do_POST(self):
        body = read_body(self)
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
            with open(replies_path + ".last_request", "w", encoding="utf-8") as f:
                json.dump(request, f)
            # Pick the script by the TASK -- the first user message -- not the whole
            # transcript: a parent's transcript soon contains its child's task text too.
            task = ""
            for message in messages:
                if message.get("role") == "user":
                    content = message.get("content")
                    task = content if isinstance(content, str) else json.dumps(content)
                    break
            chosen = "default"
            normalized = task.strip()
            if normalized in scripts:
                chosen = normalized
            state["key"] = chosen
        except Exception as exc:  # noqa: BLE001
            self._send(400, {"error": f"bad request body: {exc}"})
            return

        key = state["key"]
        script = scripts.get(key) or scripts["default"]
        cursor = state["next"].get(key, 0)
        if cursor >= len(script):
            self._send(500, {"error": f"the scripted replies for {key!r} ran out"})
            return
        reply = script[cursor]
        state["next"][key] = cursor + 1

        if reply.startswith("@status="):
            rest = reply.split("=", 1)[1]
            status = int(rest.split(" ", 1)[0])
            headers = {}
            if "retry-after=" in rest:
                headers["retry-after"] = rest.split("retry-after=", 1)[1].split()[0]
            if "overflow" in rest:
                body = {"error": {"message": "This model's maximum context length is 10 tokens"}}
            else:
                body = {"error": {"message": "scripted failure", "type": "test"}}
            self._send(status, body, headers)
            return

        finish = "length" if reply.startswith("@finish=length") else "stop"
        if finish == "length":
            reply = reply.split(" ", 1)[1] if " " in reply else reply
        anthropic = self.path.rstrip("/").endswith("/messages")
        if anthropic:
            self._send(200, {
                "id": "msg_test",
                "type": "message",
                "role": "assistant",
                "content": [{"type": "text", "text": reply}],
                "stop_reason": "max_tokens" if finish == "length" else "end_turn",
                "usage": {
                    "input_tokens": usage[0],
                    "output_tokens": usage[1],
                    "cache_read_input_tokens": usage[2],
                },
            })
            return
        self._send(200, {
            "id": "chatcmpl-test",
            "object": "chat.completion",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": reply},
                         "finish_reason": finish}],
            "usage": {
                "prompt_tokens": usage[0],
                "completion_tokens": usage[1],
                "total_tokens": usage[0] + usage[1],
                "prompt_tokens_details": {"cached_tokens": usage[2]},
            },
        })

    def _send(self, status, payload, headers=None):
        data = json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        for k, v in (headers or {}).items():
            self.send_header(k, str(v))
        self.end_headers()
        self.wfile.write(data)


if __name__ == "__main__":
    server = HTTPServer(("127.0.0.1", port), Handler)
    # Serve until killed: the test controls how many replies exist, and a startup probe or a
    # /models lookup must not eat a reply.
    while True:
        server.handle_request()
