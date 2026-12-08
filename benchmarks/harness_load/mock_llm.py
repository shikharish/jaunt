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


STRICT = os.environ.get("MOCK_STRICT", "1") == "1"
# Replay mode: MOCK_SCRIPT points to a JSON list of steps [{"text": str, "tool": {"name", "input"}}, ...].
# The step to play is the number of tool results already in the request, so a real CLI executes each
# scripted tool call for real and writes a genuine native session. Requests without tools get plain text.
SCRIPT = json.load(open(os.environ["MOCK_SCRIPT"])) if os.environ.get("MOCK_SCRIPT") else None


def script_step(n_results):
    return SCRIPT[min(n_results, len(SCRIPT) - 1)]


def validate_anthropic(body):
    """Structural rules the real Messages API enforces with a 400 (subset that matters for resumed history)."""
    v = []
    msgs = body.get("messages") or []
    if not msgs:
        v.append("no messages")
        return v
    if msgs[0].get("role") != "user":
        v.append("first message is not from the user")
    for i, m in enumerate(msgs):
        role = m.get("role")
        if role not in ("user", "assistant", "system"):  # 2026 API accepts mid-conversation system messages
            v.append(f"messages.{i}: invalid role {role!r}")
        content = m.get("content")
        blocks = [{"type": "text", "text": content}] if isinstance(content, str) else (content or [])
        if not blocks and role != "system" and not (i == len(msgs) - 1 and role == "assistant"):
            v.append(f"messages.{i}: empty content")
        for b in blocks:
            t = b.get("type")
            if t == "text" and not str(b.get("text", "")).strip():
                v.append(f"messages.{i}: text content blocks must contain non-whitespace text")
            if t == "thinking" and not b.get("signature"):
                v.append(f"messages.{i}: thinking block without signature")
            if t == "tool_use" and (not b.get("id") or not b.get("name") or not isinstance(b.get("input"), dict)):
                v.append(f"messages.{i}: malformed tool_use")
            if t == "tool_use" and role != "assistant":
                v.append(f"messages.{i}: tool_use outside an assistant message")
            if t == "tool_result" and role != "user":
                v.append(f"messages.{i}: tool_result outside a user message")
        # pairing: every tool_use must be answered in the next message, every tool_result must answer the previous one
        if role == "assistant":
            uses = [b.get("id") for b in blocks if b.get("type") == "tool_use"]
            if uses:
                nxt = msgs[i + 1] if i + 1 < len(msgs) else None
                nb = (nxt or {}).get("content") or []
                nb = [] if isinstance(nb, str) else nb
                answered = {b.get("tool_use_id") for b in nb if b.get("type") == "tool_result"}
                missing = [u for u in uses if u not in answered]
                if nxt is not None and missing:
                    v.append(f"messages.{i}: tool_use ids without tool_result immediately after: {len(missing)}")
        if role == "user":
            results = [b.get("tool_use_id") for b in blocks if b.get("type") == "tool_result"]
            if results:
                prev = msgs[i - 1] if i > 0 else {}
                pb = prev.get("content") or []
                pb = [] if isinstance(pb, str) else pb
                ids = {b.get("id") for b in pb if b.get("type") == "tool_use"} if prev.get("role") == "assistant" else set()
                orphans = [r for r in results if r not in ids]
                if orphans:
                    v.append(f"messages.{i}: tool_result without matching tool_use in previous message: {len(orphans)}")
    return v


def validate_responses(body):
    """Structural rules of the OpenAI Responses API for resumed input items."""
    v = []
    items = body.get("input") or []
    if isinstance(items, str):
        return v
    calls = set()
    for i, it in enumerate(items):
        t = it.get("type", "message")
        if t == "function_call":
            if not it.get("call_id") or not it.get("name") or not isinstance(it.get("arguments"), str):
                v.append(f"input.{i}: malformed function_call")
            calls.add(it.get("call_id"))
        elif t == "function_call_output":
            if it.get("call_id") not in calls:
                v.append(f"input.{i}: function_call_output without a preceding function_call")
            if not isinstance(it.get("output"), (str, list)):
                v.append(f"input.{i}: function_call_output.output must be a string or list")
        elif t == "message":
            role = it.get("role")
            for c in it.get("content") or []:
                ct = c.get("type")
                if role == "assistant" and ct not in ("output_text", "refusal"):
                    v.append(f"input.{i}: assistant content type {ct!r}")
                if role in ("user", "developer", "system") and ct not in ("input_text", "input_image", "input_file"):
                    v.append(f"input.{i}: {role} content type {ct!r}")
    return v


def _save(kind, path, body, violations=None):
    with _lock:
        n = next(_counter)
    with open(os.path.join(LOG_DIR, f"{n:04d}-{kind}.json"), "w") as f:
        json.dump({"path": path, "kind": kind, "body": body, "violations": violations or []}, f)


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
            viol = validate_anthropic(body)
            _save("anthropic", p, body, viol)
            if viol and STRICT:
                return self._json({"type": "error", "error": {"type": "invalid_request_error",
                                                             "message": "; ".join(viol[:3])}}, status=400)
            return self._anthropic(body)
        if p.endswith("/responses"):
            viol = validate_responses(body)
            _save("responses", p, body, viol)
            if viol and STRICT:
                return self._json({"error": {"type": "invalid_request_error", "message": "; ".join(viol[:3])}},
                                  status=400)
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
        if SCRIPT is not None and body.get("stream") and body.get("tools"):
            step = script_step(json.dumps(body.get("messages", [])).count('"tool_result"'))
            blocks, events = [], []
            idx = 0
            events.append(("message_start", {"type": "message_start", "message": {
                "id": "msg_s", "type": "message", "role": "assistant", "model": model, "content": [],
                "stop_reason": None, "stop_sequence": None, "usage": usage}}))
            if step.get("text"):
                events += [("content_block_start", {"type": "content_block_start", "index": idx,
                                                    "content_block": {"type": "text", "text": ""}}),
                           ("content_block_delta", {"type": "content_block_delta", "index": idx,
                                                    "delta": {"type": "text_delta", "text": step["text"]}}),
                           ("content_block_stop", {"type": "content_block_stop", "index": idx})]
                idx += 1
            tool = step.get("tool")
            if tool:
                events += [("content_block_start", {"type": "content_block_start", "index": idx, "content_block": {
                    "type": "tool_use", "id": f"toolu_s{idx}_{len(json.dumps(body))}", "name": tool["name"], "input": {}}}),
                           ("content_block_delta", {"type": "content_block_delta", "index": idx, "delta": {
                               "type": "input_json_delta", "partial_json": json.dumps(tool["input"])}}),
                           ("content_block_stop", {"type": "content_block_stop", "index": idx})]
            events += [("message_delta", {"type": "message_delta", "delta": {
                "stop_reason": "tool_use" if tool else "end_turn", "stop_sequence": None}, "usage": {"output_tokens": 5}}),
                       ("message_stop", {"type": "message_stop"})]
            return self._sse(events)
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
        if SCRIPT is not None and body.get("tools"):
            step = script_step(text_in.count('"function_call_output"'))
            usage = {"input_tokens": 100, "input_tokens_details": {"cached_tokens": 0}, "output_tokens": 5,
                     "output_tokens_details": {"reasoning_tokens": 0}, "total_tokens": 105}
            items = []
            if step.get("text"):
                items.append({"type": "message", "id": "msg_s", "role": "assistant", "status": "completed",
                              "content": [{"type": "output_text", "text": step["text"], "annotations": []}]})
            if step.get("tool"):
                items.append({"type": "function_call", "id": f"fc_s{len(text_in)}", "call_id": f"call_s{len(text_in)}",
                              "name": step["tool"]["name"], "arguments": json.dumps(step["tool"]["input"]),
                              "status": "completed"})
            resp = {"id": "resp_s", "object": "response", "model": model, "status": "in_progress", "output": []}
            ev = [("response.created", {"type": "response.created", "response": resp})]
            for k, it in enumerate(items):
                ev.append(("response.output_item.added", {"type": "response.output_item.added", "output_index": k, "item": it}))
                ev.append(("response.output_item.done", {"type": "response.output_item.done", "output_index": k, "item": it}))
            ev.append(("response.completed", {"type": "response.completed",
                                              "response": dict(resp, status="completed", output=items, usage=usage)}))
            return self._sse(ev)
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
