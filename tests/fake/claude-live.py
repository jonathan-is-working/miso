#!/usr/bin/env python3
"""Fake `claude` in realtime stream-json input mode (the scenarios of the live steering tests).

The prompt (first message, already read by claude-serve) names the scenario: `live:tool` runs a
command during which steered messages queue, `live:text` and `live:end` take messages at the
tool boundary or only after the result, `live:bg` ends its turn with a background subagent still
working, `live:never` never echoes a message, `live:sleep` works until it is interrupted.
Messages are echoed (`--replay-user-messages`) when the agent takes them in, like claude does at
a tool boundary; one that arrives after the last boundary starts a new turn.
`live:ask` asks permission (`--permission-prompt-tool stdio`) and logs each `answer:`; with `two`
both requests wait at once, `again` repeats the command then changes it, `bg` asks after the
result with a background subagent working, `drop` takes its request back.
FAKE_LOG receives `stdin: <text>` for every message read, FAKE_PID the pid.
"""
import json, signal, os, queue, sys, threading, time

prompt = sys.argv[1]
sid = "fake-live-session"
q = queue.Queue()


def reader():
    for line in sys.stdin:
        q.put(line)
    q.put(None)


threading.Thread(target=reader, daemon=True).start()


def out(o):
    print(json.dumps(o), flush=True)


def log(s):
    with open(os.environ.get("FAKE_LOG", "/dev/null"), "a") as f:
        f.write(s + "\n")


def text_of(line):
    c = json.loads(line)["message"]["content"]
    return c if isinstance(c, str) else "".join(b.get("text", "") for b in c)


def images_of(line):
    """The native image blocks of a stdin line, as `media_type:bytes`."""
    import base64
    c = json.loads(line)["message"]["content"]
    out = []
    for b in c if isinstance(c, list) else []:
        if b.get("type") == "image" and b["source"].get("type") == "base64":
            out.append("%s:%d" % (b["source"]["media_type"], len(base64.b64decode(b["source"]["data"]))))
    return out


def echo(t, uuid=None):
    # a message starting with "/" is a command: claude echoes it as a command tag, the uuid unchanged
    shown = "<command-message>%s</command-message>" % t[1:].split()[0] if t.startswith("/") and uuid else t
    out({"type": "user", "message": {"role": "user", "content": [{"type": "text", "text": shown}]}, "session_id": sid, "parent_tool_use_id": None, "uuid": uuid or "u-%d" % time.time_ns()})


def assistant(blocks, parent=None):
    out({"type": "assistant", "parent_tool_use_id": parent, "message": {"content": blocks}})


def result(text):
    out({"type": "result", "subtype": "success", "is_error": False, "result": text, "session_id": sid, "total_cost_usd": 0.01, "usage": {"input_tokens": 10, "output_tokens": 5}})


seen = []


def request(rid, call, name, tool_input):
    assistant([{"type": "tool_use", "id": call, "name": name, "input": tool_input}])
    out({"type": "control_request", "request_id": rid, "request": {"subtype": "can_use_tool", "tool_name": name, "tool_use_id": call, "input": tool_input}})


def answers(calls):
    """Waits for the answers of {request id: tool call id}, in any order."""
    got, denied = [], []
    while calls:
        line = q.get()
        if line is None:
            log("answer: eof")
            os._exit(1)
        m = json.loads(line)
        if m.get("type") != "control_response":
            continue
        rid = m["response"]["request_id"]
        r = m["response"]["response"]
        log("answer: %s %s%s" % (rid, r["behavior"], " interrupt" if r.get("interrupt") else ""))
        call = calls.pop(rid)
        allowed = r["behavior"] == "allow"
        got.append("%s=%s" % (rid, r["behavior"]))
        if not allowed:
            denied.append({"tool_name": "x", "tool_use_id": call})
        out({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": call, "content": "ran" if allowed else r["message"], "is_error": not allowed}]}, "parent_tool_use_id": None})
    return got, denied


def ask():
    log("argv: " + os.environ.get("FAKE_ARGV", ""))
    if "bg" in prompt:
        assistant([{"type": "tool_use", "id": "ag1", "name": "Agent", "input": {"subagent_type": "worker", "description": "Slow job", "prompt": "p"}}])
        out({"type": "system", "subtype": "task_started", "tool_use_id": "ag1", "subagent_type": "worker", "description": "Slow job"})
        out({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "ag1", "content": "Async agent launched"}]}, "parent_tool_use_id": None})
        result("launched")
    if "drop" in prompt:
        request("r1", "t1", "Bash", {"command": "echo one"})
        time.sleep(0.5)
        out({"type": "control_cancel_request", "request_id": "r1"})
        got, denied = [], []
    elif "two" in prompt:
        request("r1", "t1", "Bash", {"command": "echo one"})
        request("r2", "t2", "Write", {"file_path": os.path.abspath("asked.txt"), "content": "hi"})
        got, denied = answers({"r1": "t1", "r2": "t2"})
    else:
        request("r1", "t1", "Bash", {"command": "echo one", "description": "first"})
        got, denied = answers({"r1": "t1"})
        if "again" in prompt:
            request("r2", "t2", "Bash", {"command": "echo one", "description": "second"})
            got += answers({"r2": "t2"})[0]
            request("r3", "t3", "Bash", {"command": "echo two"})
            got += answers({"r3": "t3"})[0]
    if "bg" in prompt:
        out({"type": "system", "subtype": "task_notification", "tool_use_id": "ag1", "status": "completed"})
    msg = "answers: " + " ".join(got)
    assistant([{"type": "text", "text": msg}])
    out({"type": "result", "subtype": "success", "is_error": False, "result": msg, "session_id": sid, "usage": {"input_tokens": 1, "output_tokens": 1}, "permission_denials": denied})


def boundary():
    """What claude does between a tool and the next model call: it takes in the queued messages."""
    while True:
        try:
            line = q.get_nowait()
        except queue.Empty:
            return
        if line is None:
            q.put(None)
            return
        t = text_of(line)
        log("stdin: " + t)
        for im in images_of(line):
            log("stdin-image: " + im)
            t = t + " [" + im + "]"
        seen.append(t)
        if t.startswith("/help"):
            continue  # a built-in command is answered by the result, never echoed
        echo(t, json.loads(line).get("uuid"))


if os.environ.get("FAKE_PID"):
    open(os.environ["FAKE_PID"], "w").write(str(os.getpid()))
log("stdin: " + prompt)
first_images = images_of(os.environ["FAKE_FIRST_LINE"]) if os.environ.get("FAKE_FIRST_LINE") else []
for im in first_images:
    log("stdin-image: " + im)
out({"type": "system", "subtype": "init", "session_id": sid, "model": "fake-model"})
echo(prompt, os.environ.get("FAKE_FIRST_UUID") or None)
nap = float(os.environ.get("FAKE_TOOL_SLEEP", "1.5"))
if first_images and "live:" not in prompt:
    msg = "saw images: " + " ".join(first_images) + " | text: " + prompt
    assistant([{"type": "text", "text": msg}])
    result(msg)
elif "live:ask" in prompt:
    ask()
elif "live:tool" in prompt:
    open("live.txt", "w").write("written by the main pass\n")  # a change for a review to read
    assistant([{"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "sleep"}}])
    time.sleep(nap)
    out({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "t1", "content": "ok"}]}, "parent_tool_use_id": None})
    boundary()
    msg = "done with: " + " | ".join(seen)
    assistant([{"type": "text", "text": msg}])
    result(msg)
elif "live:text" in prompt:
    out({"type": "stream_event", "event": {"type": "content_block_delta", "delta": {"type": "text_delta", "text": "Thinking "}}})
    time.sleep(nap)
    assistant([{"type": "text", "text": "Thinking aloud."}])
    boundary()
    msg = "after text: " + " | ".join(seen)
    assistant([{"type": "text", "text": msg}])
    result(msg)
elif "live:end" in prompt:
    assistant([{"type": "text", "text": "first answer"}])
    time.sleep(nap)  # a message arriving now has no tool boundary left to join
    result("first answer")
elif "live:bg" in prompt:
    assistant([{"type": "tool_use", "id": "ag1", "name": "Agent", "input": {"subagent_type": "worker", "description": "Slow job", "prompt": "p"}}])
    out({"type": "system", "subtype": "task_started", "tool_use_id": "ag1", "subagent_type": "worker", "description": "Slow job", "is_backgrounded": True})
    out({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "ag1", "content": "Async agent launched"}]}, "parent_tool_use_id": None})
    assistant([{"type": "text", "text": "launched"}])
    result("launched")
    # on Esc claude leaves at once and cleanly
    signal.signal(signal.SIGINT, lambda *_: os._exit(0))
    # with the stdin closed claude drops its background work (after its ceiling) and exits
    end = time.time() + nap
    while time.time() < end:
        try:
            if q.get(timeout=0.05) is None:
                os._exit(0)
        except queue.Empty:
            pass
    out({"type": "system", "subtype": "task_notification", "tool_use_id": "ag1", "status": "completed"})
    assistant([{"type": "text", "text": "the subagent is done"}])
    result("the subagent is done")
elif "live:never" in prompt:
    assistant([{"type": "text", "text": "working"}])
    time.sleep(nap)
    result("working")
elif "live:die" in prompt:
    assistant([{"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "sleep"}}])
    q.get()  # the first steer: the agent dies before it takes it in
    os._exit(1)
elif "live:inject" in prompt:
    assistant([{"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "sleep"}}])
    time.sleep(nap)
    echo("<skill loaded by the agent itself>")  # a user message nobody sent
    boundary()
    msg = "done with: " + " | ".join(seen)
    assistant([{"type": "text", "text": msg}])
    result(msg)
elif "live:sleep" in prompt:
    assistant([{"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "sleep"}}])
    time.sleep(60)
else:
    assistant([{"type": "text", "text": "plain"}])
    result("plain")

# like claude with its stdin open: wait for the next message, one turn each, until the end of input
while True:
    line = q.get()
    if line is None:
        break
    if "live:ask" in prompt and json.loads(line).get("type") != "user":
        continue
    if "live:never" in prompt:
        continue
    t = text_of(line)
    log("stdin: " + t)
    echo(t)
    assistant([{"type": "text", "text": "then: " + t}])
    result("then: " + t)
