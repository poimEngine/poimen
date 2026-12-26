"""A model on this machine for both APIs. It does what the last message of the user says:
`run WORDS` asks for that command, `write NAME` for a new file, `plan` writes a plan and
shows it, and anything else gets a text. After its tools it says that it is done."""
import itertools
import json
import re
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


NUMBER = itertools.count(1)


def order(messages):
    """The last order of the user and how many tools already ended for it."""
    found, used = "", 0
    for m in messages:
        content = m.get("content") or []
        blocks = [{"text": content}] if isinstance(content, str) else content
        for b in [m, *blocks]:
            if b.get("type") == "tool_result" or b.get("type", "").endswith("call_output"):
                used += 1
            elif m.get("role") == "user":
                for line in b.get("text", "").splitlines():
                    if line.startswith("ORDER "):
                        found, used = line[6:].strip(), 0
    return found, used


class Model(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def reply(self, body, kind="application/json", status=200):
        self.send_response(status)
        self.send_header("content-type", kind)
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_HEAD(self):
        self.reply(b"")

    def do_GET(self):
        self.reply(b'{"data":[],"models":[]}')

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers.get("content-length", 0))) or b"{}")
        path = self.path.split("?")[0]
        if path.endswith("/count_tokens"):
            return self.reply(b'{"input_tokens":10}')
        names = [t.get("name") for t in body.get("tools", [])]
        claude = path.endswith("/messages")
        if not claude and not path.endswith("/responses"):
            return self.reply(b"{}")
        what, used = order(body["messages"] if claude else body["input"])
        self.server.seen.append({"path": path, "order": what, "used": used, "tools": names, "body": json.dumps(body)})
        # Without tools it only writes a title or a summary.
        if not names:
            what = ""
        if what == "plan" and used < 2:
            path = re.search(r"/[^\s\"\\]+/plans/[^\s\"\\]+\.md", json.dumps(body))
            what = f"write {path.group()}" if path and not used else what
        elif used:
            what = ""
        make = claude_events if claude else codex_events
        events = make(body.get("model"), what, names)
        out = "".join(f"event: {e['type']}\ndata: {json.dumps(e)}\n\n" for e in events)
        self.reply(out.encode(), "text/event-stream")


def claude_events(model, what, _):
    verb, _, rest = what.partition(" ")
    tool = {
        "run": ("Bash", {"command": rest, "description": "Run it"}),
        "write": ("Write", {"file_path": rest, "content": "made by the agent\n"}),
        "plan": ("ExitPlanMode", {}),
    }.get(verb)
    use = {"input_tokens": 10, "output_tokens": 5}
    block, delta = {"type": "text", "text": ""}, {"type": "text_delta", "text": "Done."}
    if tool:
        block = {"type": "tool_use", "id": f"toolu_{next(NUMBER)}", "name": tool[0], "input": {}}
        delta = {"type": "input_json_delta", "partial_json": json.dumps(tool[1])}
    message = {"id": f"msg_{next(NUMBER)}", "type": "message", "role": "assistant", "model": model, "content": [],
               "stop_reason": None, "stop_sequence": None, "usage": use}
    end = {"stop_reason": "tool_use" if tool else "end_turn", "stop_sequence": None}
    return [
        {"type": "message_start", "message": message},
        {"type": "content_block_start", "index": 0, "content_block": block},
        {"type": "content_block_delta", "index": 0, "delta": delta},
        {"type": "content_block_stop", "index": 0},
        {"type": "message_delta", "delta": end, "usage": use},
        {"type": "message_stop"},
    ]


def codex_events(_, what, names):
    verb, _, rest = what.partition(" ")
    call = f"call_{next(NUMBER)}"
    if verb == "write":
        patch = f"*** Begin Patch\n*** Add File: {rest}\n+made by the agent\n*** End Patch\n"
        if "apply_patch" in names:
            item = {"type": "custom_tool_call", "id": "ctc_1", "call_id": call, "name": "apply_patch", "input": patch}
        else:
            verb, rest = "run", f"apply_patch <<'EOF'\n{patch}EOF"
    if verb == "run":
        name = next(n for n in ("exec_command", "shell_command", "shell") if n in names)
        args = {"cmd" if name == "exec_command" else "command": ["sh", "-c", rest] if name == "shell" else rest}
        # With full access nobody can be asked, and Codex refuses to try.
        if not rest.startswith(("apply_patch", "sleep")) and "full-" not in rest and "before" not in rest:
            args |= {"sandbox_permissions": "require_escalated", "justification": "run it"}
        item = {"type": "function_call", "id": "fc_1", "call_id": call, "name": name, "arguments": json.dumps(args)}
    elif verb != "write":
        item = {"type": "message", "id": f"m_{next(NUMBER)}", "role": "assistant", "content": [{"type": "output_text", "text": "Done."}]}
    use = {"input_tokens": 10, "input_tokens_details": {"cached_tokens": 0}, "output_tokens": 5,
           "output_tokens_details": {"reasoning_tokens": 0}, "total_tokens": 15}
    return [
        {"type": "response.created", "response": {"id": "r_1"}},
        {"type": "response.output_item.done", "output_index": 0, "item": item},
        {"type": "response.completed", "response": {"id": "r_1", "usage": use, "output": [item]}},
    ]


def serve():
    server = ThreadingHTTPServer(("127.0.0.1", 0), Model)
    server.daemon_threads = True
    server.seen = []
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server
