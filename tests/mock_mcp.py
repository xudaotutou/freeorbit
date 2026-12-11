#!/usr/bin/env python3
"""A stand-in MCP server (Streamable HTTP, JSON responses) for offline tests.

Phase 1 forwards one JSON-RPC `tools/call` per POST and returns the upstream body
unchanged, so what needs pinning is:
  * the body the gateway actually sent (jsonrpc/method/params.name/params.arguments),
  * the credential the gateway added (Authorization, or a custom header),
  * the headers the transport promises (content-type, accept),
  * what an upstream failure looks like to the caller.
A mock that answered "ok" would test none of them, so this one echoes the received
request as JSON and records it for the test to assert on.

usage: mock_mcp.py <port> [record-dir]

Paths:
  /ok    (or anything else) a JSON-RPC result
  /fail                    401 + JSON-RPC error, for error mapping
  /slow                    200 after ~2 s, for the client-side timeout test
Recorded in <record-dir>/<port>.last_request as JSON:
  {method, path, headers, body}
"""
import json
import os
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

port = int(sys.argv[1])
record_dir = sys.argv[2] if len(sys.argv) > 2 else os.environ.get("MOCK_MCP_RECORD_DIR", ".")


def record_path():
    return os.path.join(record_dir, f"{port}.last_request")


def read_body(handler):
    """Read the request body whether it arrived with Content-Length or chunked.

    MoonBit's HTTP client sends non-empty bodies with `Transfer-Encoding: chunked`, so
    reading only Content-Length would silently see an empty body and pass a test that
    proves nothing.
    """
    if handler.headers.get("transfer-encoding", "").lower() == "chunked":
        chunks = []
        while True:
            line = handler.rfile.readline().strip()
            if not line:
                continue
            size = int(line.split(b";")[0], 16)
            if size == 0:
                handler.rfile.readline()  # trailing CRLF after the last chunk
                break
            chunks.append(handler.rfile.read(size))
            handler.rfile.read(2)  # CRLF after each chunk
        return b"".join(chunks).decode("utf-8", "replace")
    length = int(handler.headers.get("content-length") or 0)
    if length <= 0:
        return ""
    return handler.rfile.read(length).decode("utf-8", "replace")


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):  # keep the test output clean
        pass

    def _respond(self, status, payload):
        data = json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self):
        body = read_body(self)
        headers = {key.lower(): value for key, value in self.headers.items()}
        record = {
            "method": self.command,
            "path": self.path,
            "headers": headers,
            "body": body,
        }
        with open(record_path(), "w", encoding="utf-8") as f:
            f.write(json.dumps(record))

        request = {}
        try:
            request = json.loads(body) if body else {}
        except json.JSONDecodeError:
            pass
        request_id = request.get("id")
        tool = (request.get("params") or {}).get("name", "unknown")

        if self.path.startswith("/fail"):
            self._respond(
                401,
                {
                    "jsonrpc": "2.0",
                    "id": request_id,
                    "error": {"code": -32000, "message": "mock MCP server says no"},
                },
            )
            return
        if self.path.startswith("/slow"):
            time.sleep(2)
        self._respond(
            200,
            {
                "jsonrpc": "2.0",
                "id": request_id,
                "result": {
                    "content": [{"type": "text", "text": f"mock-mcp: {tool} answered"}],
                    "isError": False,
                },
            },
        )


def main():
    server = ThreadingHTTPServer(("127.0.0.1", port), Handler)
    server.daemon_threads = True
    server.serve_forever()


if __name__ == "__main__":
    main()
