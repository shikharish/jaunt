#!/usr/bin/env python3
"""Write a large Pi-format session (JSONL) of about N megabytes: repeated read/run/edit cycles with
big tool outputs, a failing build near the end, and a final message with a decision and a TODO.
Usage: gen_session.py <out.jsonl> <megabytes>"""
import json, sys, uuid, random
out, mb = sys.argv[1], float(sys.argv[2])
target = int(mb * 1024 * 1024)
random.seed(7)
sid = str(uuid.uuid4())
w = open(out, "w")
n = 0
def put(obj):
    global n
    s = json.dumps(obj)
    w.write(s + "\n")
    n += len(s) + 1
put({"type": "session", "version": 3, "id": sid, "timestamp": "2026-12-08T00:00:00.000Z", "cwd": "/repo"})
put({"type": "message", "id": "u0", "message": {"role": "user", "content": [{"type": "text", "text":
    "Refactor the scheduler in src/sched.rs to a lock-free queue. Constraint: keep the public API unchanged."}]}})
code = "".join(f"{i:5d}: fn handler_{i}(ctx: &Ctx) -> Result<()> {{ ctx.run({i}).map_err(Error::from) }}\n" for i in range(400))
k = 0
while n < target - 200_000:
    k += 1
    cid = f"c{k}"
    put({"type": "message", "id": f"a{k}", "message": {"role": "assistant", "content": [
        {"type": "text", "text": f"Reading part {k} of the scheduler."},
        {"type": "toolCall", "id": cid, "name": "read", "arguments": {"path": f"src/mod_{k % 97}.rs"}}],
        "usage": {"input": 100, "output": 20, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 120,
                  "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}}, "stopReason": "toolUse"}})
    put({"type": "message", "id": f"r{k}", "message": {"role": "toolResult", "toolCallId": cid, "toolName": "read",
        "content": [{"type": "text", "text": code}], "isError": False}})
put({"type": "message", "id": "af", "message": {"role": "assistant", "content": [
    {"type": "text", "text": "Decision: use a Michael-Scott queue with epoch reclamation. Building now."},
    {"type": "toolCall", "id": "cb", "name": "bash", "arguments": {"command": "cargo build 2>&1 | tail -20"}}],
    "usage": {"input": 1, "output": 1, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 2,
              "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}}, "stopReason": "toolUse"}})
put({"type": "message", "id": "rf", "message": {"role": "toolResult", "toolCallId": "cb", "toolName": "bash", "content": [
    {"type": "text", "text": "error[E0599]: no method named `pop_front` found for struct `MsQueue` in src/sched.rs:88\nerror: could not compile `sched`\nCommand exited with code 101"}], "isError": True}})
put({"type": "message", "id": "al", "message": {"role": "assistant", "content": [{"type": "text", "text":
    "TODO: replace pop_front with try_pop in src/sched.rs, then re-run cargo build."}],
    "usage": {"input": 1, "output": 1, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 2,
              "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}}, "stopReason": "stop"}})
w.close()
print(out, n // (1024 * 1024), "MB,", k, "read cycles")
