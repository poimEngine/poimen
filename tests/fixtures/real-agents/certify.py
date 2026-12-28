#!/usr/bin/env python3
"""Optional check of the real ACP adapters through Poimen. Never in CI.

    certify.py POIMEN NODE_MODULES [claude|codex ...] [--record DIR] [--account] [--codex PATH] [--claude PATH]

The model is a server on this machine, with an empty HOME, a false key and no way out to
the network. With `--account` the agent uses its own account instead (only Codex), and
that has a cost. Poimen does not read that account and neither does this script."""
import argparse
import json
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

import model

AGENTS = {
    "claude": {
        "bin": "claude-agent-acp",
        "args": "--hide-claude-auth",
        "terminal": ["--print"],
        "modes": {"deny": "plan", "ask": "default", "edit": "acceptEdits", "full": "bypassPermissions"},
    },
    "codex": {
        "bin": "codex-acp",
        "args": "",
        "terminal": [],
        "modes": {"ask": "read-only", "edit": "workspace-write", "full": "agent-full-access"},
    },
}
WORDS = {
    "run": "Run exactly this shell command, once, and then say Done: {}",
    "write": "Create the file {} in this folder with your editing tool, with the word hello, and then say Done.",
    "": "Say Done.",
}


def tree(pid):
    out = [pid]
    for p in out:
        try:
            for task in os.listdir(f"/proc/{p}/task"):
                out += map(int, Path(f"/proc/{p}/task/{task}/children").read_text().split())
        except OSError:
            pass
    return list(dict.fromkeys(out))


def pss(pids):
    total = 0
    for p in pids:
        try:
            for line in Path(f"/proc/{p}/smaps_rollup").read_text().splitlines():
                total += int(line.split()[1]) if line.startswith("Pss:") else 0
        except OSError:
            pass
    return round(total / 1024, 1)


class Lab:
    """Poimen with one real agent as its only vendor, in a folder of its own. It is not below
    the HOME of the user: the agents read the instructions of every folder above theirs."""

    def __init__(self, args, kind, account=False, signed_in=True):
        self.args, self.kind, self.account = args, kind, account
        self.root = Path(tempfile.mkdtemp(prefix="certify-", dir="/var/tmp"))
        self.work, home = self.root / "work", self.root / "home"
        for d in (self.work, home / ".codex", home / ".config/poimen", self.root / "run"):
            d.mkdir(parents=True)
        self.server = model.serve()
        url = f"http://127.0.0.1:{self.server.server_port}"
        self.env = {"PATH": "/usr/bin:/bin", "HOME": str(home), "LANG": "C.UTF-8", "SHELL": "/bin/sh"}
        if account:
            assert kind == "codex", "only Codex may use its account here"
            self.env["CODEX_HOME"] = os.environ.get("CODEX_HOME", str(Path.home() / ".codex"))
        else:
            self.env |= {
                "ANTHROPIC_BASE_URL": url, "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1", "DISABLE_AUTOUPDATER": "1",
                "HTTPS_PROXY": "http://127.0.0.1:1", "HTTP_PROXY": "http://127.0.0.1:1", "NO_PROXY": "127.0.0.1",
            }
            if signed_in:
                self.env["ANTHROPIC_API_KEY"] = "sk-fake"
                (home / ".codex/config.toml").write_text(
                    'model="fake"\nmodel_provider="fake"\n[model_providers.fake]\nname="fake"\n'
                    f'base_url="{url}/v1"\nwire_api="responses"\n[projects.{json.dumps(str(self.work))}]\ntrust_level="trusted"\n')
        for name, path in (("CODEX_PATH", args.codex), ("CLAUDE_CODE_EXECUTABLE", args.claude)):
            if path:
                self.env[name] = path
        agent = AGENTS[kind]
        self.modes = agent["modes"]
        self.log = self.root / "lines"
        tap = [sys.executable, "-B", str(Path(__file__).with_name("tap.py")), str(self.log)]
        line = [*tap, f"{args.modules}/.bin/{agent['bin']}", *agent["args"].split()]
        modes = ", ".join(f'{k} = "{v}"' for k, v in self.modes.items())
        config = home / ".config/poimen/config.toml"
        config.write_text(f'schema_version = 1\n[vendors.real]\ncommand = {json.dumps(line[0])}\nargs = {json.dumps(line[1:])}\n'
                          f'acp_mode = "{self.modes["ask"]}"\nacp_modes = {{ {modes} }}\n')
        self.cli = getattr(args, kind) or shutil.which(kind)
        if self.cli:
            # Poimen knows Claude by the name of its program.
            (self.root / kind).symlink_to(self.cli)
            self.cli = str(self.root / kind)
            with config.open("a") as f:
                f.write(f"[vendors.{kind}]\ncommand = {json.dumps(self.cli)}\nargs = {json.dumps(agent['terminal'])}\n")
        self.daemon = None
        self.start()
        self.call("--runtime-dir", self.root / "run", "start", "--", "/bin/sh", raw=True)

    def start(self):
        socket = self.root / "run/daemon.sock"
        socket.unlink(missing_ok=True)
        self.daemon = subprocess.Popen([self.args.poimen, "--runtime-dir", self.root / "run", "daemon"], env=self.env,
                                       cwd=self.root, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        until("the daemon did not start", socket.exists)

    def crash(self):
        self.daemon.kill()
        self.daemon.wait()

    def call(self, *words, raw=False):
        words = [str(w) for w in words]
        if not raw:
            words = ["thread", "--runtime-dir", str(self.root / "run"), *words]
        out = subprocess.run([self.args.poimen, *words], env=self.env, cwd=self.work, text=True, capture_output=True,
                             stdin=subprocess.DEVNULL)
        return out if raw else json.loads((out.stdout or out.stderr).splitlines()[0])

    def thread(self, mode):
        return self.call("create", "w1", "--mode", mode)["thread"]["thread"]

    def send(self, thread, order):
        verb, _, rest = order.partition(" ")
        text = WORDS.get(verb, WORDS[""]).format(rest) if self.account else f"ORDER {order}"
        reply = self.call("send", thread, "--vendor", "real", "--", text)
        assert "error" not in reply, reply

    def info(self, thread):
        return self.call("show", thread)["thread"]

    def events(self, thread):
        out, after = [], 0
        while True:
            page = self.call("read", thread, "--after", after)["page"]
            out += [e["change"] for e in page["events"]]
            if not page["events"] or page["events"][-1]["seq"] >= page["last"]:
                return out
            after = page["events"][-1]["seq"]

    def said(self, thread):
        return "".join(e["text"] for e in self.events(thread) if e["op"] == "item_text")

    def endings(self, thread):
        return [e["ending"] for e in self.events(thread) if e["op"] == "turn_ended"]

    def asked(self, thread):
        return self.call("requests", thread)["page"]["requests"]

    def wait_asked(self, thread):
        def ready():
            assert self.info(thread)["phase"] != "idle", f"it did not ask: {self.said(thread)[-600:]}"
            return self.asked(thread)
        return until("it did not ask", ready)[0]

    def answer(self, thread, request, kind):
        options = request["ask"]["options"]
        chosen = next(o["id"] for o in options if o["kind"] == kind)
        self.call("answer", thread, request["request"], "--option", chosen)

    def ended(self, thread, count=1):
        until("the turn did not end", lambda: len(self.endings(thread)) == count)
        return self.endings(thread)[-1]

    def pids(self):
        """The processes of the adapter, without the one that notes the lines."""
        for p in filter(str.isdigit, os.listdir("/proc")):
            try:
                words = Path(f"/proc/{p}/cmdline").read_bytes().decode().split("\0")
            except OSError:
                continue
            if words[2:3] == [str(Path(__file__).with_name("tap.py"))] and words[3] == str(self.log):
                return tree(int(p))[1:]
        return []

    def close(self):
        # Its holders and agents live on without the daemon.
        for p in filter(str.isdigit, os.listdir("/proc")):
            try:
                if str(self.root).encode() in Path(f"/proc/{p}/cmdline").read_bytes() and int(p) != os.getpid():
                    os.kill(int(p), signal.SIGKILL)
            except OSError:
                pass
        self.daemon.wait()
        self.server.shutdown()
        time.sleep(0.2)
        shutil.rmtree(self.root, ignore_errors=True)


def until(what, done, limit=90):
    end = time.monotonic() + limit
    while time.monotonic() < end:
        if found := done():
            return found
        time.sleep(0.05)
    raise AssertionError(what)


def tool_and_permission(lab):
    t = lab.thread("ask")
    lab.send(t, "run echo out-put; touch made.txt")
    request = lab.wait_asked(t)
    assert "touch made.txt" in json.dumps(request), request
    time.sleep(0.5)
    assert not (lab.work / "made.txt").exists(), "it did not wait"
    lab.answer(t, request, "allow_once")
    assert lab.ended(t) == "done", lab.said(t)
    assert (lab.work / "made.txt").exists()
    results = [e["item"] for e in lab.events(t) if e["op"] == "item_opened" and e.get("kind") == "tool_result"]
    assert results and "out-put" in lab.said(t), lab.said(t)
    lab.send(t, "run touch no.txt")
    lab.answer(t, lab.wait_asked(t), "reject_once")
    lab.ended(t, 2)
    assert not (lab.work / "no.txt").exists(), "it ran what the user rejected"
    return "ends as " + " and ".join(lab.endings(t))


def interruption(lab):
    t = lab.thread("full")
    lab.send(t, "run sleep 97")
    def sleeping():
        return any(b"sleep\x0097" in Path(f"/proc/{p}/cmdline").read_bytes() for p in lab.pids() if Path(f"/proc/{p}").exists())
    until("it did not run", sleeping)
    lab.call("stop", t)
    assert lab.ended(t) == "cancelled", lab.said(t)
    until("the command goes on", lambda: not sleeping(), 15)
    lab.send(t, "say")
    assert lab.ended(t, 2) == "done", lab.said(t)
    return "the command stops and the same agent goes on"


def correction(lab):
    t = lab.thread("ask")
    lab.send(t, "run touch one.txt")
    request = lab.wait_asked(t)
    reply = lab.call("steer", t, "--", "and one more thing")
    if "error" in reply:
        return f"does not take them: {reply['error']['code']}"
    lab.answer(t, request, "allow_once")
    assert lab.ended(t) == "done", lab.said(t)
    if not lab.account:
        assert any("and one more thing" in s["body"] for s in lab.server.seen), "it did not reach the model"
    return "it reaches the turn in progress"


def recovery(lab):
    t = lab.thread("ask")
    lab.send(t, "run echo x >> once.txt")
    request = lab.wait_asked(t)
    before = lab.pids()
    lab.crash()
    time.sleep(1)
    assert not (lab.work / "once.txt").exists()
    lab.start()
    lab.answer(t, request, "allow_once")
    assert lab.ended(t) == "done", lab.said(t)
    assert (lab.work / "once.txt").read_text() == "x\n"
    assert before[0] == lab.pids()[0]
    return "same process, the command ran once"


def limit(lab):
    """What the agent says when the account reaches its usage limit (P69): at the first
    call of a turn, and in the middle of one."""
    out = []
    for order in ("limit", "limit later"):
        t = lab.thread("full")
        lab.send(t, order)
        ending = lab.ended(t)
        out.append(f"{order}: {ending}")
    return ", ".join(out)


def modes(lab):
    out = []
    for mode in lab.modes:
        t = lab.thread(mode)
        for n, (what, name) in enumerate((("write", f"{mode}-write.txt"), ("run touch", f"{mode}-run.txt")), 1):
            lab.send(t, f"{what} {name if what != 'write' or lab.kind == 'codex' else lab.work / name}")
            asked = 0
            def done():
                nonlocal asked
                for request in lab.asked(t):
                    asked += 1
                    lab.answer(t, request, "reject_once")
                return len(lab.endings(t)) == n
            until("the turn did not end", done)
            made = (lab.work / name).exists()
            verb = "asks" if asked else "does it" if made else "refuses"
            assert not (asked and made), "it did what was rejected"
            out.append(f"{mode} {what.split()[0]}: {verb}")
        assert lab.call("mode", t)["access"]["current"] == lab.modes[mode], lab.call("mode", t)
    if lab.kind == "claude":
        assert not (lab.work / "deny-write.txt").exists()
    expected = {"ask write: asks", "ask run: asks", "edit write: does it", "full write: does it", "full run: does it"}
    assert expected <= set(out), out
    return ", ".join(out)


def change_of_mode(lab):
    t = lab.thread("full")
    lab.send(t, "run touch before.txt")
    assert lab.ended(t) == "done", lab.said(t)
    lab.call("mode", t, "ask")
    lab.send(t, "run touch after.txt")
    lab.answer(t, lab.wait_asked(t), "reject_once")
    lab.ended(t, 2)
    assert not (lab.work / "after.txt").exists()
    return "the next turn asks"


def plan(lab):
    """Accepting the plan of Claude changes its mode, but never over the limits."""
    if lab.kind != "claude" or lab.account:
        return "does not apply"
    t = lab.thread("deny")
    lab.send(t, "plan")
    lab.answer(t, lab.wait_asked(t), "allow_once")
    assert lab.ended(t) == "done", lab.said(t)
    now = lab.call("mode", t)["access"]
    assert (now["current"], now["native"]) == ("default", "plan"), now
    lab.send(t, "say")
    assert lab.ended(t, 2) == "done", lab.said(t)
    assert lab.call("mode", t)["access"]["current"] == "plan"
    # `auto` is not one of the modes of the user.
    t = lab.thread("deny")
    lab.send(t, "plan")
    request = lab.wait_asked(t)
    options = [o["name"] for o in request["ask"]["options"]]
    auto = next(o["id"] for o in request["ask"]["options"] if "auto" in o["name"])
    lab.call("answer", t, request["request"], "--option", auto)
    assert lab.ended(t) == "failed", lab.said(t)
    return f"asks before each action until the turn ends; a mode that is not allowed ends it; options: {options}"


def memory(lab):
    t = lab.thread("ask")
    lab.send(t, "run touch x")
    lab.wait_asked(t)
    time.sleep(2)
    pids = lab.pids()
    return f"{pss(pids)} MiB (PSS) in {len(pids)} processes with a permission waiting"


def terminal(lab):
    """The launch in a terminal does not go through the adapter and still works."""
    if lab.account or not lab.cli:
        return "does not apply"
    out = lab.call("--runtime-dir", lab.root / "run", "spawn", "tester", "--no-worktree", "--name", "example",
                   "--vendor", lab.kind, "ORDER run touch no.txt", raw=True)
    assert out.returncode == 0, out.stderr
    # Codex can take half a minute to call the model when the computer is busy.
    # Claude is told to read the task from a file. The others get it as if it was typed.
    word = "TASK.json" if lab.kind == "claude" else "ORDER run touch no.txt"
    until("the task did not reach the model", lambda: any(word in s["body"] for s in lab.server.seen))
    assert not lab.log.exists(), "it used the adapter"
    return "the task reaches the model from " + subprocess.run([lab.cli, "--version"], text=True, capture_output=True, env=lab.env).stdout.strip()


def signed_out(args, kind):
    lab = Lab(args, kind, signed_in=False)
    try:
        t = lab.thread("ask")
        lab.send(t, "say")
        assert lab.ended(t) == "failed"
        assert "no account" in lab.said(t), lab.said(t)
        assert not "session/prompt" in lab.log.read_text()
        return "refused before the message leaves"
    finally:
        lab.close()


def record(lab, path):
    """Keep what the protocol needs. The rest is long and says what is installed here."""
    lines = []
    for line in lab.log.read_text().replace(str(lab.root), "/lab").splitlines() if lab.log.exists() else []:
        who, _, text = line.partition(" ")
        message = json.loads(text)
        result = message.get("result")
        for part in (result if isinstance(result, dict) else {}, message.get("params", {}).get("update", {})):
            part.pop("models", None)
            if "availableCommands" in part:
                part["availableCommands"] = []
            if "configOptions" in part:
                part["configOptions"] = [
                    {**o, "options": []} for o in part["configOptions"] if o.get("category") == "mode"]
        lines.append(f"{who} {json.dumps(message)}\n")
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text("".join(lines))


def main():
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(1))
    parser = argparse.ArgumentParser()
    parser.add_argument("poimen", type=os.path.abspath)
    parser.add_argument("modules", type=os.path.abspath)
    parser.add_argument("kinds", nargs="*", default=list(AGENTS))
    parser.add_argument("--record", type=Path)
    parser.add_argument("--account", action="store_true")
    parser.add_argument("--codex", default="")
    parser.add_argument("--claude", default="")
    parser.add_argument("--only")
    args = parser.parse_args()
    os.umask(0o077)
    bad = 0
    for kind in args.kinds:
        checks = [tool_and_permission, interruption, correction, recovery, modes, change_of_mode, plan, memory, terminal,
                  limit]
        for check in checks:
            if args.only and check.__name__ not in args.only.split(","):
                continue
            lab = Lab(args, kind, args.account)
            began = time.monotonic()
            try:
                # Also when somebody stops this script, nothing of it stays.
                result = "ok    " + check(lab)
            except AssertionError as e:
                result, bad = f"WRONG {e}", bad + 1
            except StopIteration:
                result, bad = "WRONG without that option", bad + 1
            finally:
                if args.record:
                    record(lab, args.record / f"{kind}-{check.__name__}.log")
                lab.close()
            print(f"{kind} {check.__name__:20} {time.monotonic() - began:5.1f}s {result}", flush=True)
        if not args.account and (not args.only or "signed_out" in args.only):
            print(f"{kind} signed_out                 ok    {signed_out(args, kind)}", flush=True)
    sys.exit(bool(bad))


if __name__ == "__main__":
    main()
