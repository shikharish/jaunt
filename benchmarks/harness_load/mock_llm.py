#!/usr/bin/env python3
"""Local fake model server used by the real-harness load test.

It speaks just enough of three wire formats for coding agents to complete one turn:
  * Anthropic Messages      POST .../messages            (Claude Code, Pi, OpenCode)
  * OpenAI Responses        POST .../responses           (Codex)
  * OpenAI Chat Completions POST .../chat/completions

Every request body is saved to LOG_DIR/NNNN-<kind>.json so the test can check exactly
what the real harness would have sent to a model after loading a relay-written session.
No network access, no API keys, no real model.

Usage: mock_llm.py <port> <log_dir> [reply_text]
"""
import itertools
import json
import os
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PORT = int(sys.argv[1])
LOG_DIR = sys.argv[2]
REPLY = sys.argv[3] if len(sys.argv) > 3 else "RELAY_MOCK_REPLY_OK"
os.makedirs(LOG_DIR, exist_ok=True)
_counter = itertools.count(1)
_lock = threading.Lock()


def _save(kind, path, body):
    with _lock:
        n = next(_counter)
    with open(os.path.join(LOG_DIR, f"{n:04d}-{kind}.json"), "w") as f:
        json.dump({"path": path, "kind": kind, "body": body}, f)


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):  # keep stdout quiet
        pass

    # ---- helpers -------------------------------------------------------
    def _json(self, obj, status=200):
        data = json.dumps(obj).encode()
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def _sse(self, events, done_marker=False):
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("cache-control", "no-cache")
        self.send_header("connection", "close")
        self.end_headers()
        for name, payload in events:
            chunk = ""
            if name:
                chunk += f"event: {name}\n"
            chunk += f"data: {json.dumps(payload)}\n\n"
            self.wfile.write(chunk.encode())
            self.wfile.flush()
        if done_marker:
            self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()
        self.close_connection = True

    # ---- verbs ---------------------------------------------------------
    def do_HEAD(self):
        self.send_response(200)
        self.send_header("content-length", "0")
        self.end_headers()

    def do_GET(self):
        p = self.path.split("?")[0]
        if p.endswith("/models"):
            self._json({"object": "list", "data": [{"id": "mock-model", "object": "model", "type": "model",
                                                     "display_name": "Mock", "created_at": "2026-01-01T00:00:00Z"}],
                        "models": [], "has_more": False})
        else:
            self._json({})

    def do_POST(self):
        length = int(self.headers.get("content-length") or 0)
        raw = self.rfile.read(length) if length else b""
        try:
            body = json.loads(raw or b"{}")
        except json.JSONDecodeError:
            body = {"_raw": raw.decode("utf-8", "replace")}
        p = self.path.split("?")[0]

        if p.endswith("/messages/count_tokens"):
            _save("anthropic-count", p, body)
            return self._json({"input_tokens": 1000})
        if p.endswith("/messages"):
            _save("anthropic", p, body)
            return self._anthropic(body)
        if p.endswith("/responses"):
            _save("responses", p, body)
            return self._responses(body)
        if p.endswith("/chat/completions"):
            _save("chat", p, body)
            return self._chat(body)
        _save("other", p, body)
        return self._json({})

    # ---- wire formats --------------------------------------------------
    def _anthropic(self, body):
        model = body.get("model", "mock-model")
        usage = {"input_tokens": 100, "output_tokens": 5, "cache_creation_input_tokens": 0,
                 "cache_read_input_tokens": 0}
        # Schema-capture mode: if the user asks for MOCK_TOOL_CALL and no tool result exists yet,
        # answer with one bash tool call so the harness records a real tool round-trip.
        text = json.dumps(body.get("messages", []))
        if body.get("stream") and "MOCK_TOOL_CALL" in text and "tool_result" not in text:
            tool = os.environ.get("MOCK_TOOL_NAME", "bash")
            args = json.dumps({"command": "echo mock-tool-output", "description": "Echo a marker"})
            return self._sse([
                ("message_start", {"type": "message_start", "message": {
                    "id": "msg_mock_t", "type": "message", "role": "assistant", "model": model, "content": [],
                    "stop_reason": None, "stop_sequence": None, "usage": usage}}),
                ("content_block_start", {"type": "content_block_start", "index": 0, "content_block": {
                    "type": "tool_use", "id": "toolu_mock_1", "name": tool, "input": {}}}),
                ("content_block_delta", {"type": "content_block_delta", "index": 0,
                                         "delta": {"type": "input_json_delta", "partial_json": args}}),
                ("content_block_stop", {"type": "content_block_stop", "index": 0}),
                ("message_delta", {"type": "message_delta", "delta": {"stop_reason": "tool_use",
                                                                     "stop_sequence": None},
                                   "usage": {"output_tokens": 5}}),
                ("message_stop", {"type": "message_stop"}),
            ])
        if not body.get("stream"):
            return self._json({"id": "msg_mock", "type": "message", "role": "assistant", "model": model,
                               "content": [{"type": "text", "text": REPLY}], "stop_reason": "end_turn",
                               "stop_sequence": None, "usage": usage})
        self._sse([
            ("message_start", {"type": "message_start", "message": {
                "id": "msg_mock", "type": "message", "role": "assistant", "model": model, "content": [],
                "stop_reason": None, "stop_sequence": None, "usage": usage}}),
            ("content_block_start", {"type": "content_block_start", "index": 0,
                                     "content_block": {"type": "text", "text": ""}}),
            ("content_block_delta", {"type": "content_block_delta", "index": 0,
                                     "delta": {"type": "text_delta", "text": REPLY}}),
            ("content_block_stop", {"type": "content_block_stop", "index": 0}),
            ("message_delta", {"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_sequence": None},
                               "usage": {"output_tokens": 5}}),
            ("message_stop", {"type": "message_stop"}),
        ])

    def _responses(self, body):
        model = body.get("model", "mock-model")
        text_in = json.dumps(body.get("input", []))
        if "MOCK_TOOL_CALL" in text_in and "function_call_output" not in text_in:
            name = os.environ.get("MOCK_TOOL_NAME", "shell")
            args = os.environ.get("MOCK_TOOL_ARGS") or json.dumps({"command": ["bash", "-lc", "echo mock-tool-output"]})
            call = {"type": "function_call", "id": "fc_mock", "call_id": "call_mock_1", "name": name,
                    "arguments": args, "status": "completed"}
            usage = {"input_tokens": 100, "input_tokens_details": {"cached_tokens": 0}, "output_tokens": 5,
                     "output_tokens_details": {"reasoning_tokens": 0}, "total_tokens": 105}
            resp = {"id": "resp_mock_t", "object": "response", "model": model, "status": "in_progress", "output": []}
            return self._sse([
                ("response.created", {"type": "response.created", "response": resp}),
                ("response.output_item.added", {"type": "response.output_item.added", "output_index": 0, "item": call}),
                ("response.output_item.done", {"type": "response.output_item.done", "output_index": 0, "item": call}),
                ("response.completed", {"type": "response.completed",
                                        "response": dict(resp, status="completed", output=[call], usage=usage)}),
            ])
        item = {"type": "message", "id": "msg_mock", "role": "assistant", "status": "completed",
                "content": [{"type": "output_text", "text": REPLY, "annotations": []}]}
        usage = {"input_tokens": 100, "input_tokens_details": {"cached_tokens": 0}, "output_tokens": 5,
                 "output_tokens_details": {"reasoning_tokens": 0}, "total_tokens": 105}
        resp = {"id": "resp_mock", "object": "response", "model": model, "status": "in_progress", "output": []}
        done = dict(resp, status="completed", output=[item], usage=usage)
        self._sse([
            ("response.created", {"type": "response.created", "response": resp}),
            ("response.output_item.added", {"type": "response.output_item.added", "output_index": 0,
                                            "item": dict(item, status="in_progress", content=[])}),
            ("response.output_text.delta", {"type": "response.output_text.delta", "item_id": "msg_mock",
                                            "output_index": 0, "content_index": 0, "delta": REPLY}),
            ("response.output_item.done", {"type": "response.output_item.done", "output_index": 0, "item": item}),
            ("response.completed", {"type": "response.completed", "response": done}),
        ])

    def _chat(self, body):
        model = body.get("model", "mock-model")
        if not body.get("stream"):
            return self._json({"id": "chat_mock", "object": "chat.completion", "created": 0, "model": model,
                               "choices": [{"index": 0, "message": {"role": "assistant", "content": REPLY},
                                            "finish_reason": "stop"}],
                               "usage": {"prompt_tokens": 100, "completion_tokens": 5, "total_tokens": 105}})
        base = {"id": "chat_mock", "object": "chat.completion.chunk", "created": 0, "model": model}
        self._sse([
            (None, dict(base, choices=[{"index": 0, "delta": {"role": "assistant", "content": REPLY},
                                        "finish_reason": None}])),
            (None, dict(base, choices=[{"index": 0, "delta": {}, "finish_reason": "stop"}],
                        usage={"prompt_tokens": 100, "completion_tokens": 5, "total_tokens": 105})),
        ], done_marker=True)


class Server(ThreadingHTTPServer):
    daemon_threads = True

    def server_bind(self):
        # HTTPServer.server_bind() calls socket.getfqdn(), which can hang for seconds on
        # machines with slow reverse DNS. We only listen on loopback, so skip it.
        import socketserver
        socketserver.TCPServer.server_bind(self)
        self.server_name, self.server_port = "127.0.0.1", self.server_address[1]


if __name__ == "__main__":
    srv = Server(("127.0.0.1", PORT), Handler)
    print(f"mock llm listening on 127.0.0.1:{PORT}", flush=True)
    srv.serve_forever()
