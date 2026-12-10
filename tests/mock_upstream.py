#!/usr/bin/env python3
"""A stand-in provider that reports back what the gateway actually sent.

The gateway's whole job is what it adds to a request (the credential, the version header,
the tags) and what it passes through (status codes, bodies). A mock that answered "ok"
would test neither, so this one echoes the received headers and body as JSON.

usage: mock_upstream.py <port>

Paths behave like the real provider's:
  POST /v1/chat/completions   echo, or the status in `?status=N`
  POST /v1/messages           echo, Anthropic style
  GET  /v1/models             a small model list
Everything is recorded in <port>.last_request as JSON for assertions.
"""
import json
import os
import sys
from http.server import BaseHTTPRequestHandler, HTTPServer

port = int(sys.argv[1])
# Where to write the record; the tests point this at their own scratch directory.
record_dir = os.environ.get("MOCK_RECORD_DIR", ".")


def record_path():
    return os.path.join(record_dir, f"{port}.last_request")


def read_request_body(handler):
    """Read the body whether the client used Content-Length or chunked encoding.

    MoonBit's HTTP client sends non-empty bodies with `Transfer-Encoding: chunked`
    (there is no Content-Length to read), so a mock that only honours Content-Length
    would see an empty body and silently pass. This decodes both.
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
        return b"".join(chunks).decode("utf-8")
    length = int(handler.headers.get("content-length") or 0)
    if length <= 0:
        return ""
    return handler.rfile.read(length).decode("utf-8")


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def _echo(self, status=200):
        body = read_request_body(self)
        record = {
            "method": self.command,
            "path": self.path,
            "authorization": self.headers.get("authorization"),
            "x_api_key": self.headers.get("x-api-key"),
            "anthropic_version": self.headers.get("anthropic-version"),
            "content_type": self.headers.get("content-type"),
            "body": body,
        }
        payload = json.dumps(record).encode()
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)
        with open(record_path(), "w", encoding="utf-8") as f:
            f.write(json.dumps(record))

    def do_POST(self):
        if "status=" in self.path:
            code = int(self.path.split("status=", 1)[1].split("&")[0])
            self._echo(status=code)
        else:
            self._echo()

    def do_GET(self):
        if self.path.startswith("/v1/models"):
            payload = json.dumps(
                {
                    "data": [
                        {
                            "id": "mock-model",
                            "context_length": 8192,
                            "pricing": {"prompt": "0.000001", "completion": "0.000002"},
                        }
                    ]
                }
            ).encode()
            self.send_response(200)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)
            with open(record_path(), "w", encoding="utf-8") as f:
                f.write(
                    json.dumps(
                        {
                            "method": "GET",
                            "path": self.path,
                            "authorization": self.headers.get("authorization"),
                            "x_api_key": self.headers.get("x-api-key"),
                        }
                    )
                )
        else:
            self._echo()

    def log_message(self, *args):
        pass


HTTPServer(("127.0.0.1", port), Handler).serve_forever()
