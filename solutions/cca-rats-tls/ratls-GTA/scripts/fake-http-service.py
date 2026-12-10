#!/usr/bin/env python3
"""Local HTTP fixture for exercising RATLS proxying; never calls a real AI API."""
import argparse
import json
import time
import threading
from collections import Counter
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlsplit


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    counts = Counter()
    counts_lock = threading.Lock()

    def log_message(self, *_):
        pass  # Do not print request paths, headers, or bodies.

    def handle_request(self):
        size = int(self.headers.get("Content-Length", "0"))
        if not 0 <= size <= 1024 * 1024:
            self.reply(413, {"error": "body_too_large"})
            return
        body = self.rfile.read(size)
        path = urlsplit(self.path).path
        if path == "/stats":
            with self.counts_lock:
                counts = dict(self.counts)
            self.reply(200, {"counts": counts, "total": sum(counts.values())})
            return
        # Only count known fixture routes; do not retain arbitrary request paths.
        label = path if path in {"/health", "/slow", "/large", "/drop", "/invalid-response", "/status/500", "/redirect", "/v1/chat/completions"} else ("/echo" if path.startswith("/echo") else "other")
        with self.counts_lock:
            self.counts[label] += 1
        if path == "/large":
            self.reply(200, {"body": "x" * (2 * 1024 * 1024)})
        elif path == "/drop":
            self.close_connection = True
        elif path == "/invalid-response":
            self.wfile.write(b"not an HTTP response\r\n\r\n")
            self.close_connection = True
        elif path == "/status/500":
            self.reply(500, {"error": "fake_internal_error"})
        elif path == "/redirect":
            self.reply(302, {"status": "redirect"}, [("Location", "/health")])
        elif path == "/health":
            self.reply(200, {"status": "ok", "service": "ratls-fake"})
        elif path == "/echo" or path.startswith("/echo/"):
            self.reply(200, {"method": self.command, "uri": self.path,
                             "content_type": self.headers.get("Content-Type"),
                             "test_header": self.headers.get("X-Test"),
                             "body": body.decode("utf-8", errors="replace")})
        elif path == "/v1/chat/completions":
            self.reply(200, {"id": "fake-chat-1", "object": "chat.completion",
                             "model": "fake", "choices": [{"index": 0,
                             "message": {"role": "assistant", "content": "fake service reached through RATLS"},
                             "finish_reason": "stop"}]})
        elif path == "/slow":
            time.sleep(5)
            self.reply(200, {"status": "delayed"})
        else:
            self.reply(404, {"error": "not_found", "uri": self.path})

    def reply(self, status, value, headers=()):
        body = json.dumps(value, ensure_ascii=False).encode()
        try:
            self.send_response(status)
            self.send_header("Content-Type", "application/json; charset=utf-8")
            self.send_header("X-Fake-Service", "ratls-test")
            self.send_header("Content-Length", str(len(body)))
            for name, value in headers:
                self.send_header(name, value)
            self.end_headers()
            if self.command != "HEAD":
                self.wfile.write(body)
        except (BrokenPipeError, ConnectionResetError):
            pass  # A timeout test intentionally closes the connection.

    do_GET = do_POST = do_PUT = do_PATCH = do_DELETE = do_OPTIONS = do_HEAD = handle_request


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--listen", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=18080)
    args = parser.parse_args()
    ThreadingHTTPServer((args.listen, args.port), Handler).serve_forever()
