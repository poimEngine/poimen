#!/usr/bin/env python3
"""Real managed PTYs, authenticated daemon and an MCP client using stdio."""
import concurrent.futures
import json
import os
import sqlite3
from pathlib import Path
import subprocess as sp
import sys
import tempfile
import time
import traceback


def worker():
    directory = Path.home() / os.environ["POIMEN_AGENT_NAME"]
    directory.mkdir()
    binary = os.environ["TEST_BINARY"]
    # The session belongs to this worker even if every ambient claim disagrees.
    os.environ.update(POIMEN_PANE_ID="w2:p1", POIMEN_WORKSPACE_ID="w2",
                      POIMEN_ROLE="brain", POIMEN_AGENT_NAME="lead",
                      POIMEN_PERMISSION_CEILING="full", POIMEN_CAN_SPAWN="1")
    with sp.Popen([binary, "mcp"], text=True, stdin=sp.PIPE, stdout=sp.PIPE) as client:
        seq = 0

        def rpc(method, params, notify=False):
            nonlocal seq
            seq += 1
            query = dict(jsonrpc="2.0", method=method, params=params)
            if not notify:
                query["id"] = seq
            print(json.dumps(query), file=client.stdin, flush=True)
            if not notify:
                response = json.loads(client.stdout.readline())
                assert response["id"] == seq, response
                return response

        init = rpc("initialize", dict(protocolVersion="2025-06-18", capabilities={},
                                      clientInfo=dict(name="poimen-test", version="1")))
        assert "tools" in init["result"]["capabilities"], init
        rpc("notifications/initialized", {}, notify=True)
        tools = rpc("tools/list", {})["result"]["tools"]
        assert len(tools) == 12 and all(t["name"].startswith("poimen_") for t in tools)
        (directory / "ready").touch()
        while True:
            if not (directory / "request").exists():
                time.sleep(.01)
                continue
            mode, op, args = json.loads((directory / "request").read_text())
            (directory / "request").unlink()
            if mode == "mcp":
                reply = rpc("tools/call", dict(name="poimen_" + op, arguments=args))
                if "error" in reply:
                    result = {"rpc_error": reply["error"]["code"]}
                else:
                    result = reply["result"]["structuredContent"]
                    assert bool(reply["result"].get("isError")) == ("code" in result), reply
            else:
                cmd = [binary, "agent", "coord", op]
                for k, v in args.items():
                    cmd.append("--" + k.replace("_", "-"))
                    if v is not True:
                        cmd.append(str(v))
                if mode == "raw":
                    cmd = [binary, "start", "--", "/bin/true"]
                proc = sp.run(cmd, capture_output=True, timeout=10)
                if mode == "raw":
                    result = {"denied": proc.returncode != 0}
                elif proc.returncode:
                    result = json.loads(proc.stderr)["error"]
                else:
                    result = json.loads(proc.stdout)["data"]
            (directory / "temp").write_text(json.dumps(result))
            (directory / "temp").rename(directory / "reply")


def check(binary, root):
    runtime = root / "run"
    env = dict(HOME=str(root), XDG_CONFIG_HOME=str(root / "config"),
               XDG_STATE_HOME=str(root / "state"), PATH="/usr/bin:/bin",
               TEST_BINARY=str(binary), SHELL="/bin/sh")
    prefix = [binary, "--runtime-dir", runtime]
    fixture = str(Path(__file__).resolve())
    log = (root / "log").open("a")

    def cli(*args):
        return json.loads(sp.check_output([*prefix, *args], env=env, cwd=root, timeout=10))

    def start():
        process = sp.Popen([*prefix, "daemon"], env=env, cwd=root, stdout=log, stderr=log)
        for _ in range(150):
            if sp.run([*prefix, "list"], env=env, cwd=root, capture_output=True, timeout=4).returncode == 0:
                return process
            time.sleep(.03)
        process.kill()
        raise RuntimeError("daemon not ready")

    def await_file(path):
        for _ in range(800):
            if path.exists():
                return
            time.sleep(.01)
        raise TimeoutError(str(path))

    def call(actor, mode, action, **args):
        directory = root / actor
        (directory / "writing").write_text(json.dumps([mode, action, args]))
        (directory / "writing").rename(directory / "request")
        path = directory / "reply"
        await_file(path)
        result = json.loads(path.read_text())
        path.unlink()
        return result

    daemon = start()
    sessions = []
    try:
        for actor, role in (("lead", "brain"), ("worker", "tester")):
            info = cli("spawn", role, "--vendor", "simulator", "--command", fixture,
                       "--name", actor, "--no-worktree")
            sessions.append(info["session"])
            await_file(root / actor / "ready")
        foreign = cli("workspace", "new")["workspace"]
        outsider = cli("spawn", "tester", "--vendor", "simulator", "--name", "outside",
                       "--workspace", foreign, "--no-worktree")
        sessions.append(outsider["session"])
        for mode in ["mcp", "cli"]:
            identity = call("worker", mode, "identity")
            assert identity["name"] == "worker" and not identity["can_spawn"], identity
            assert identity["workspace"] != foreign
            denied = call("worker", mode, "delegate", role="tester", name="bad", task="secret-marker")
            assert denied["code"] == "permission_denied", denied
            for target in ("outside", outsider["pane"]):
                denied = call("lead", mode, "send", target=target, kind="brief", payload="secret-marker")
                assert denied["code"] == "permission_denied", denied
            assert call("lead", mode, "read", target=outsider["pane"], key="k")["code"] == "permission_denied"
            assert call("worker", mode, "capacity")["slots"] == 0
            peers = call("lead", mode, "list")["agents"]
            assert {a["name"] for a in peers} == {"lead", "worker"}
        assert call("worker", "mcp", "identity", pane="w1:p1")["rpc_error"] == -32602
        assert call("worker", "raw", "create")["denied"]
        msg = call("lead", "cli", "send", target="worker", kind="brief", payload="prepare")
        inbox = call("worker", "mcp", "inbox", unread=True)
        assert inbox["messages"][0]["id"] == msg["message"]["id"]
        call("worker", "mcp", "ack", message_id=msg["message"]["id"])
        assert not call("worker", "cli", "inbox", unread=True)["messages"]
        sent = call("worker", "mcp", "deliver", target="lead", key="early", payload="answer")
        daemon.kill()
        daemon.wait(timeout=5)
        daemon = start()
        replay = call("worker", "cli", "deliver", target="lead", key="early", payload="answer")
        assert replay["message_id"] == sent["message_id"]
        conflict = call("worker", "cli", "deliver", target="lead", key="early", payload="different")
        assert conflict["code"] == "idempotency_conflict", conflict
        early = call("lead", "cli", "wait", target="worker", key="early")
        assert early["wait"]["status"] == "resolved" and early["payload"] == "answer", early
        assert early == call("lead", "mcp", "read", target="worker", key="early")
        assert early == call("lead", "mcp", "wait", target="worker", key="early")
        pending = call("lead", "mcp", "wait", target="worker", key="pending")
        assert pending["wait"]["status"] == "pending"
        wait_id = pending["wait"]["id"]
        assert call("worker", "cli", "cancel", wait_id=wait_id)["code"] == "permission_denied"
        call("lead", "cli", "cancel", wait_id=wait_id)
        canceled = call("worker", "mcp", "deliver", target="lead", key="pending", payload="late")
        assert canceled["wait"]["status"] == "canceled", canceled
        with concurrent.futures.ThreadPoolExecutor() as pool:
            future = pool.submit(call, "lead", "mcp", "wait", target="worker", key="later", timeout_ms=3000)
            time.sleep(.25)
            call("worker", "cli", "deliver", target="lead", key="later", payload="final")
            assert future.result()["wait"]["status"] == "resolved"
        assert len(call("lead", "cli", "waits")["waits"]) == 3
        assert call("worker", "mcp", "delegate", role="tester", name="bad", task="no")["code"] == "permission_denied"
        assert call("lead", "cli", "capacity")["slots"] == 3
        for mode, name in (("mcp", "one"), ("cli", "two")):
            child = call("lead", mode, "delegate", role="tester", name=name, task="review")
            assert child["depth"] == 1 and not child["can_spawn"], child
            sessions.append(child["session"])
            assert child["pane"].startswith(identity["workspace"] + ":")
        assert call("lead", "mcp", "capacity")["slots"] == 1
        third = call("lead", "mcp", "delegate", role="tester", name="three", task="review")
        sessions.append(third["session"])
        assert call("lead", "cli", "capacity")["slots"] == 0
        assert call("lead", "cli", "delegate", role="tester", name="four", task="no")["code"] == "resource_capacity"
        assert len(cli("agent", "list")["agents"]) == 6
        db = next((root / "state").rglob("state.db"))
        with sqlite3.connect(f"file:{db}?mode=ro", uri=True) as conn:
            rows = conn.execute("SELECT * FROM coordination_denials").fetchall()
            assert rows and "secret-marker" not in repr(rows)
            assert conn.execute("SELECT count(*) FROM agent_messages WHERE payload='answer'").fetchone()[0] == 1
        audit = (root / "log").read_text()
        assert "denied operation=coordination" in audit and "secret-marker" not in audit
        print("PASS local agent identity, delegated PTYs, CLI/MCP parity, restart, inbox and results")
    except Exception:
        for path in root.glob("*/failure"):
            print(path.read_text(), file=sys.stderr)
        print((root / "log").read_text()[-1500:], file=sys.stderr)
        raise
    finally:
        for session in sessions:
            sp.run([*prefix, "stop", session], env=env, cwd=root, timeout=10, capture_output=True)
        daemon.terminate()
        daemon.wait(timeout=5)
        log.close()


if __name__ == "__main__":
    if len(sys.argv) == 1:
        name = os.environ["POIMEN_AGENT_NAME"]
        try:
            worker()
        except Exception:
            (Path.home() / name / "failure").write_text(traceback.format_exc())
            raise
    else:
        with tempfile.TemporaryDirectory(prefix="pmcp-") as directory:
            check(Path(sys.argv[1]).resolve(), Path(directory))
