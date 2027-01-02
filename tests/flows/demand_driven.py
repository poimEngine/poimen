"""Exercise the installed executable, real holders, durable bus leases and daemon restart."""

import json
import os
from pathlib import Path
import signal
import shlex
import subprocess
import sys
import tempfile
import time
import uuid


def verify(binary, directory, relational=False, library=False):
    root = Path(directory)
    runtime = root / "run"
    config = root / "config"
    project = root / "project"
    patterns = project / ".poimen" / "patterns"
    for path in (runtime, config / "poimen", patterns):
        path.mkdir(parents=True, mode=0o700)
    settings = config / "poimen" / "config.toml"
    settings.write_text("schema_version = 1\n[flow]\ndemand_driven = true\n")
    if library:
        with settings.open("a") as out:
            for vendor in ("claude","codex","gemini"):
                out.write(f'\n[vendors.{vendor}]\ncommand = "/bin/sh"\nargs = []\n')
    settings.chmod(0o600)
    (patterns / "leased.toml").write_text('''version = 2
kind = "orchestrator-worker"
coordinator = "lead"
[[topics]]
name = "work"
[[topics]]
name = "results"
[[nodes]]
id = "lead"
role = "brain"
start = true
publishes = ["work"]
consumes = ["results"]
[[nodes]]
id = "worker"
role = "coder"
replicas = 2
publishes = ["results"]
consumes = ["work"]
''')
    env = dict(os.environ, HOME=directory, XDG_CONFIG_HOME=str(config), POIMEN_RUNTIME_DIR=str(runtime))
    args = [str(binary), "--runtime-dir", str(runtime)]

    def call(*command):
        p = subprocess.run(args + list(command), env=env, capture_output=True, timeout=12)
        if p.returncode:
            raise RuntimeError((command, p.stdout.decode(), p.stderr.decode()))
        return json.loads(p.stdout)

    def wait(get, accept):
        end = time.monotonic() + 18
        last = None
        while time.monotonic() < end:
            try:
                last = get()
            except RuntimeError as error:
                last = str(error)
            else:
                if accept(last):
                    return last
            time.sleep(0.1)
        raise AssertionError(last)

    def boot():
        process = subprocess.Popen(args + ["daemon"], env=env)
        try:
            wait(lambda: call("workspace", "list"), lambda _: process.poll() is None)
        except BaseException:
            process.terminate()
            process.wait(timeout=10)
            raise
        return process

    daemon = boot()
    ws = None
    run = None
    try:
        ws = call("workspace", "new")["workspace"]
        if library:
            for vendor in ("claude","codex","gemini"):
                subprocess.run(args + ["account","add",vendor,vendor,"--default"],env=env,check=True,capture_output=True)
            src = Path(__file__).resolve().parents[1] / "fixtures" / "flows" / "relationships-v3.toml"
            lib = ["library",ws,"--project",str(project)]
            saved = call(*lib,"save","review",str(src))
            entry = saved
            request = str(uuid.uuid4())
            start = [*lib,"start",entry["id"],entry["revision"],request,str(project),"input-v1","test review"]
            receipt = call(*start)
            run = receipt["uid"]
            assert run == request and receipt["generation"] == 1 and receipt["resource_version"] > 0
            status = call("pattern","status",run,"--workspace",ws)
            assert status["origin"] == {"pattern_id":entry["id"],"revision":entry["revision"],"input_revision":"input-v1"}
            call(*lib,"delete",entry["id"],entry["revision"])
            daemon.terminate()
            daemon.wait(timeout=10)
            daemon=boot()
            assert call(*start) == receipt
            different = subprocess.run(args + [*start[:-1],"changed goal"],env=env,capture_output=True)
            assert different.returncode and b"conflict" in different.stdout + different.stderr, different
            assert sum(r["run_uid"]==request for r in call("pattern","runs","--workspace",ws)["runs"]) == 1
            print(json.dumps({"library_start":run,"stable_receipt":True,"source_revision":entry["revision"],"source_deleted":True,"recovered":True}))
            return
        if relational:
            source = Path(__file__).resolve().parents[1] / "fixtures" / "flows" / "relationships-v3.toml"
            (patterns / "review.toml").write_bytes(source.read_bytes())
            launched = call("pattern", "run", "review", "review offline", "--workspace", ws, "--cwd", str(project), "--no-worktree", "--command", "/bin/sh", "--confirm")
            run = launched["run_uid"]
            status = lambda: call("pattern", "status", run, "--workspace", ws)
            live = lambda node: wait(status, lambda s: any(a["node_id"] == node for a in s["agents"]))
            def coord(node, *command, ok=True):
                pane = next(a["pane"] for a in live(node)["agents"] if a["node_id"] == node)
                result = root / str(uuid.uuid4())
                invocation = shlex.join(args + ["agent", "coord", *command])
                line = f"{invocation} > {result}.json 2>&1; echo $? > {result}.exit"
                p = subprocess.run(args + ["pane","run",pane,line],env=env,capture_output=True,timeout=12)
                assert p.returncode == 0, p.stderr
                wait(lambda: result.with_suffix(".exit").is_file() and result.with_suffix(".exit").read_text().strip(), bool)
                rc = int(result.with_suffix(".exit").read_text())
                out = result.with_suffix(".json").read_text()
                assert (rc == 0) == ok, (node,command,rc,out)
                return out
            routes = launched["routes"]
            def route(src, dst, kind):
                return next(r for r in routes if r["source"]["node"]==src and r["destination"]==dst and r["kind"]==kind)
            def emit(r, value, *, actor=None, message=None, reply=None, ok=True, fmt=None):
                event = str(uuid.uuid4()) if message is None else message
                payload = json.dumps({"format":fmt or r["source"]["format"],"value":value})
                coord(actor or r["source"]["node"], "topic-publish","--topic",r["topic"],"--message-uid",event,
                      "--payload",payload,*(["--key",reply] if reply else []),ok=ok)
                return event
            assert len(live("lead")["agents"]) == 1
            (patterns / "review.toml").unlink()
            brief = route("lead","coder","delegation")
            emit(brief, {"task":"fixture"},fmt="unknown",ok=False)
            emit(brief, {"task":"fixture"})
            live("coder")
            assert all(a["node_id"]!="review" for a in status()["agents"])
            emit(route("lead","tester","feed"), {"test":True})
            live("tester")
            question = route("coder","tester","request")
            reply = route("tester","coder","reply")
            first = emit(question, "please check the correction")
            emit(reply, {"ok": True},reply=str(uuid.uuid4()),ok=False)
            emit(reply, {"ok": True},reply=first)
            emit(reply, {"ok": True},reply=first,ok=False)
            patch = route("coder","review","feed")
            emit(patch,str(uuid.uuid4()),actor="tester",ok=False)
            emit(patch,str(uuid.uuid4()))
            assert all(a["node_id"]!="review" for a in status()["agents"])
            emit(route("coder","lead","report"),str(uuid.uuid4()))
            coord("coder","report-done","--summary","corrected patch")
            coord("lead","report-done","--summary","early",ok=False)
            event = str(uuid.uuid4())
            for _ in range(2):
                emit(route("tester","review","feed"),{"ok":True},message=event)
            assert len(live("review")["tickets"]) == 4
            coord("tester","report-done","--summary","tested")
            coord("review","report-done","--summary","approved")
            coord("lead","report-done","--summary","completed the review")
            assert status()["state"] == "done"
            print(json.dumps({"format_version":3,"nodes":4,"initial_holders":1,"correlated_corrections":1,
                              "source_removed":True,"final_state":"done"}))
            return
        initial = call("pattern", "run", "leased", "offline fixture", "--workspace", ws,
                       "--cwd", str(project), "--no-worktree", "--command", "/bin/sh", "--confirm")
        run = initial["run_uid"]
        scope = ["--workspace", ws]
        status = lambda: call("pattern", "status", run, *scope)
        lead = wait(status, lambda s: sum(t["state"] == "started" for t in s["tickets"]) == 1)
        assert lead["schedule"] == "on_demand" and len(lead["agents"]) == 1, lead
        assert sum(t["state"] == "dormant" for t in lead["tickets"]) == 2, lead
        stable = {t["attempt_uid"] for t in lead["tickets"]}
        call("pattern", "pause", run, *scope)
        message = str(uuid.uuid4())
        for _ in range(2):
            call("topic", "publish", "work", *scope, "--run", run, "--message-uid", message, "build")
        assert len(status()["agents"]) == 1
        daemon.send_signal(signal.SIGTERM)
        daemon.wait(timeout=10)
        daemon = boot()
        assert status()["state"] == "paused"
        initial_settings = settings.read_text()
        settings.write_text(initial_settings + "max_concurrent = 1\n")
        call("pattern", "resume", run, *scope)
        queued = wait(status, lambda s: any(t.get("reason") == "flow concurrency ceiling reached" for t in s["tickets"]))
        assert len(queued["agents"]) == 1
        settings.write_text(initial_settings)
        active = wait(status, lambda s: sum(t["state"] == "started" for t in s["tickets"]) == 2)
        assert len(active["agents"]) == 2 and {t["attempt_uid"] for t in active["tickets"]} == stable, active
        stopped = call("pattern", "stop", run, *scope)
        assert stopped["state"] == "stopped" and len(stopped["agents"]) == 2, stopped
        assert sum(t["state"] == "cancelled" for t in stopped["tickets"]) == 1, stopped
        print(json.dumps({"registered_tickets": len(stable), "initial_holders": 1,
                          "holders_after_duplicate_delivery": len(active["agents"]),
                          "recovered": True, "final_state": stopped["state"]}))
    finally:
        if run and daemon.poll() is None:
            call("pattern", "stop", run, "--workspace", ws)
        if daemon.poll() is None:
            daemon.terminate()
            daemon.wait(timeout=10)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="flow-") as directory:
        verify(Path(sys.argv[1]).resolve(), directory, "--relations" in sys.argv[2:], "--library" in sys.argv[2:])
