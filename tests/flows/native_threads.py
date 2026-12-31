"""Run real daemon/ACP pipes using offline adapters, an isolated account registry and an operator-reviewed plan."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time

sys.path.insert(0,str(Path(__file__).resolve().parents[1]/"integration"/"terminal_contract"))
from run import HolderClient


def observe_native(call, db_path, workspace, run):
    def canvas_query(workspace, run, op, **fields):
        options = ["--after",str(fields["after"])] if op == "observe" else [fields["agent_name"]]
        return call("pattern",op,run,*options,"--workspace",workspace)
    cursor = 0
    latest = {}
    def wait_for(predicate):
        nonlocal cursor
        end = time.monotonic()+20
        while time.monotonic() < end:
            page = canvas_query(workspace, run, "observe", after=cursor)
            assert page["cursor"] >= cursor
            cursor = page["cursor"]
            for row in page["agents"]:
                latest[row["node_id"]] = row
            if predicate():
                return
            time.sleep(.05)
        raise AssertionError((latest,call("pattern","status",run,"--workspace",workspace)))
    def waiting(node):
        return latest.get(node, {}).get("blocked_reason") == "Permission decision"
    wait_for(lambda: waiting("lead"))
    lead = latest["lead"]
    assert lead["thread"] and lead["attempt"] and lead["role"] == "brain" and lead["pane"] is None
    with sqlite3.connect(db_path) as db:
        request, = db.execute("SELECT uid FROM thread_requests WHERE thread_uid=? AND state='pending'",[lead["thread"]]).fetchone()
    call("thread","answer",lead["thread"],request,"--option","yes")
    wait_for(lambda: not waiting("lead") and waiting("coder"))
    coder = latest["coder"]
    assert coder["thread"] != lead["thread"] and coder["attempt"] != lead["attempt"]
    evidence = canvas_query(workspace,run,"evidence",agent_name=lead["agent_name"])["evidence"]
    assert evidence and all(e["attempt"] == lead["attempt"] and e["turn"] and e["sha256"] for e in evidence), evidence
    with sqlite3.connect(db_path) as db:
        for output in evidence:
            payload, = db.execute("SELECT payload FROM bus_partition_messages WHERE message_uid=?", [output["message"]]).fetchone()
            assert hashlib.sha256(payload.encode()).hexdigest() == output["sha256"]
    other = call("workspace","new")["workspace"]
    denied = call("pattern","evidence",run,lead["agent_name"],"--workspace",other,expect_error=True)
    assert not denied["ok"]
    assert not canvas_query(workspace,run,"evidence",agent_name=coder["agent_name"])["evidence"]
    assert not canvas_query(workspace,run,"evidence",agent_name="unrelated")["evidence"]
    full = canvas_query(workspace,run,"observe",after=0)["agents"]
    assert any(r["thread"] == coder["thread"] and r["attempt"] == coder["attempt"] for r in full)
    call("pattern","stop",run,"--workspace",workspace)
    wait_for(lambda: latest["coder"]["state"] == "cancelled" and latest["coder"]["blocked_reason"] is None)
    with sqlite3.connect(db_path) as db:
        end = time.monotonic()+15
        while time.monotonic()<end and db.execute("SELECT count(*) FROM flow_native_attempts WHERE closed=0").fetchone() != (0,):
            time.sleep(.1)
        assert db.execute("SELECT count(*) FROM flow_native_attempts WHERE closed=0").fetchone() == (0,)
        assert db.execute("SELECT count(*) FROM event_pattern_agents").fetchone() == (0,)
    assert not canvas_query(workspace,run,"evidence",agent_name=coder["agent_name"])["evidence"]
    assert canvas_query(workspace,run,"evidence",agent_name=lead["agent_name"])["evidence"] == evidence
    print(json.dumps({"native_cursor":cursor,"approval_cleared":True,"lead_outputs":len(evidence),"cancelled_attempt":coder["attempt"],"pty_agents":0}))
    return cursor, lead, coder, evidence


def verify(binary, directory, mode):
    root=Path(directory)
    runtime=root/"run"
    project=root/"project"
    conf=root/"config"/"poimen"
    for d in (runtime,project,conf):
        d.mkdir(parents=True,mode=0o700)
    fixtures=Path(__file__).resolve().parents[1]/"fixtures"
    acp=fixtures/"fake-agent"/"acp"
    config=conf/"config.toml"
    config.write_text('schema_version=1\n[flow]\ndemand_driven=true\nmax_turns=5\n')
    with config.open("a") as f:
        for p,backend in [("claude","claude-api-acp"),("codex","codex-acp")]:
            f.write(f'\n[vendors.{p}]\ncommand="{acp}"\nargs=[]\n[vendors.{backend}]\ncommand="{acp}"\nargs=["flow_{p}"]\n[vendors.{backend}.acp_modes]\ndeny="restrict"\nask="ask"\n')
    config.chmod(0o600)
    folder=project/".poimen"/"patterns"
    folder.mkdir(parents=True)
    source = (fixtures/"flows"/"native-review-v3.toml").read_text()
    if mode == "observe":
        (project/".canvas-observe").touch()
    else:
        source = source.replace('id = "coder"', 'id = "coder"\nmax_permission_ceiling = "deny"', 1)
    (folder/"native.toml").write_text(source)
    env=dict(os.environ,HOME=directory,XDG_CONFIG_HOME=str(conf.parent),POIMEN_RUNTIME_DIR=str(runtime))
    parked = mode in ("parked", "parked-cancel")
    gate = root / "hold-checkpoint"
    entered = root / "checkpoint-entered"
    if parked:
        # Hold the Git checkpoint before the first holder can exist. The recovered
        # daemon must leave this accepted turn parked until the operator resumes.
        tool_dir = root / "bin"
        tool_dir.mkdir()
        wrapper = tool_dir / "git"
        wrapper.write_text(f"""#!{sys.executable}
import os, sys, time
from pathlib import Path
gate = Path({str(gate)!r})
if '--path-format=absolute' in sys.argv and gate.exists():
    Path({str(entered)!r}).touch()
    end = time.monotonic() + 12
    while gate.exists() and time.monotonic() < end: time.sleep(.02)
os.execv({shutil.which('git')!r}, ['git', *sys.argv[1:]])
""")
        wrapper.chmod(0o700)
        env["PATH"] = str(tool_dir) + os.pathsep + env["PATH"]
    args=[str(binary),"--runtime-dir",str(runtime)]
    def call(*rest, expect_error=False):
        p=subprocess.run([*args,*rest],env=env,capture_output=True,timeout=12)
        if expect_error:
            assert p.returncode, (rest,p.stdout)
            return json.loads(p.stderr)
        assert not p.returncode,(rest,p.stderr,p.stdout)
        return json.loads(p.stdout)
    daemon=subprocess.Popen(args+["daemon"],env=env)
    run=None
    try:
        end=time.monotonic()+12
        while not (runtime/"daemon.sock").exists():
            assert time.monotonic()<end
            time.sleep(.05)
        workspace=call("workspace","new")["workspace"]
        accounts={}
        for p,billing in [("claude","api_key"),("codex","subscription")]:
            profile=root/(p+"-profile")
            profile.mkdir(mode=0o700)
            accounts[p]=call("account","add",p,p,"--access",billing,"--default","--profile",str(profile))["account"]["id"]
        team={}
        for node,role,provider,ceiling in [("lead","brain","claude","ask"),("coder","coder","codex","ask" if mode == "observe" else "deny"),("review","reviewer","codex","deny")]:
            team[node]=dict(role=role, provider=provider, model="fixture", account_id=accounts[provider],ceiling=ceiling,skills={},worktree=False)
        db_path,=root.rglob("state.db")
        grants=conf/"canvas-bindings.toml"
        grants.write_text(f'[workspace.{workspace}]\ncwd={json.dumps(str(project))}\nceiling="ask"\n[workspace.{workspace}.accounts]\n'+''.join(f'{node}={json.dumps(r["account_id"])}\n' for node,r in team.items()))
        grants.chmod(0o600)
        launch=["pattern","run","native","fixture task","--cwd",str(project),"--workspace",workspace,"--no-worktree"]
        configured = config.read_text()
        # Stock Codex ACP has no Deny mode. Preflight must detect this before starting a run.
        config.write_text(configured.replace('deny="restrict"\n', ''))
        unavailable=call(*launch,expect_error=True)
        assert "unsupported_native_mode" in json.dumps(unavailable), unavailable
        config.write_text(configured + '\n[roles.brain]\nrequired_capabilities=["resume"]\n')
        unavailable=call(*launch,expect_error=True)
        assert any(code in json.dumps(unavailable) for code in ("missing_capability", "vendor_lacks_role_capability")), unavailable
        config.write_text(configured + '\n[roles.brain]\nrequired_capabilities=["structured_output"]\n')
        approved=call(*launch)
        assert approved["preview"] and set(approved["nodes"])==set(team),approved
        invalid=call(*launch,"--confirm","--review","0"*64,expect_error=True)
        assert not invalid["ok"],invalid
        with sqlite3.connect(db_path) as db:
            assert db.execute("SELECT COUNT(*) FROM flow_native_attempts").fetchone()==(0,)
        if parked:
            gate.touch()
        state=call(*launch,"--confirm","--review",approved["review"])
        run=state["run_uid"]
        if mode == "observe":
            cursor, lead, coder, saved = observe_native(call, db_path, workspace, run)
            daemon.terminate()
            daemon.wait(timeout=10)
            daemon = subprocess.Popen(args+["daemon"],env=env)
            end = time.monotonic()+12
            while True:
                try:
                    full = call("pattern","observe",run,"--workspace",workspace)
                    break
                except AssertionError:
                    if time.monotonic()>=end:
                        raise
                    time.sleep(.05)
            restored = next(r for r in full["agents"] if r["node_id"] == "coder")
            assert restored["state"] == "cancelled" and restored["attempt"] == coder["attempt"] and restored["thread"] == coder["thread"]
            assert call("pattern","observe",run,"--after",str(cursor),"--workspace",workspace)["cursor"] >= cursor
            assert call("pattern","evidence",run,lead["agent_name"],"--workspace",workspace)["evidence"] == saved
            assert not call("pattern","evidence",run,coder["agent_name"],"--workspace",workspace)["evidence"]
            with sqlite3.connect(db_path) as db:
                assert db.execute("SELECT COUNT(*) FROM flow_tickets WHERE attempt_uid=?",[coder["attempt"]]).fetchone() == (1,)
                assert db.execute("SELECT COUNT(*) FROM flow_native_attempts WHERE closed=0").fetchone() == (0,)
            return
        end=time.monotonic()+65
        recovered=False
        cancelled=False
        while time.monotonic()<end:
            state=call("pattern","status",run,"--workspace",workspace)
            with sqlite3.connect(db_path) as db:
                acknowledged=db.execute("SELECT COUNT(*) FROM flow_native_turns WHERE phase='applied'").fetchone()[0]
            restart_due = mode=="restart" and acknowledged>0
            cancel_due = mode=="cancel" and bool(state["threads"])
            if (restart_due or cancel_due or (parked and entered.exists())) and not recovered:
                call("pattern","pause",run,"--workspace",workspace)
                daemon.terminate()
                daemon.wait(timeout=10)
                if parked:
                    gate.unlink()
                    with sqlite3.connect(db_path) as db:
                        assert db.execute("SELECT count(*) FROM thread_attempts").fetchone() == (0,)
                        assert db.execute("SELECT count(*) FROM resources WHERE kind='Turn' AND phase='working'").fetchone() == (1,)
                daemon=subprocess.Popen(args+["daemon"],env=env)
                while time.monotonic()<end:
                    try:
                        state=call("pattern","status",run,"--workspace",workspace)
                    except AssertionError:
                        time.sleep(.05)
                        continue
                    break
                assert state["state"]=="paused"
                recovered=True
                action="stop" if mode in ("cancel","parked-cancel") else "resume"
                state=call("pattern",action,run,"--workspace",workspace)
                if action=="stop":
                    cancelled=True
                    break
                continue
            if state["state"]!="running":
                break
            time.sleep(.15)
        if cancelled:
            with sqlite3.connect(db_path) as conn:
                end=time.monotonic()+18
                while time.monotonic()<end and conn.execute("SELECT count(*) FROM flow_native_attempts WHERE closed=0").fetchone()!=(0,):
                    time.sleep(.1)
                assert conn.execute("SELECT count(*) FROM flow_native_attempts WHERE closed=0").fetchone()==(0,)
                if parked:
                    assert conn.execute("SELECT count(*) FROM thread_attempts").fetchone() == (0,)
                    assert conn.execute("SELECT count(*) FROM resources WHERE kind='Turn' AND phase='cancelled'").fetchone() == (1,)
            assert state["state"]=="stopped"
            print(json.dumps({"recovered":recovered,"native_threads":len(state["threads"]),"final_state":"stopped","revived":False}))
            return
        if state["state"]!="done":
            with sqlite3.connect(db_path) as conn:
                diagnostic=conn.execute("SELECT e.seq,e.change FROM thread_events e ORDER BY e.rowid DESC LIMIT 4").fetchall()
            raise AssertionError((state["state"],state["reason"],state["tickets"],diagnostic))
        assert set(state["threads"])==set(team) and not state["agents"],state
        def permissions():
            for name, expected in team.items():
                thread = state["threads"][name]
                access = call("thread", "mode", thread)["access"]
                assert access["ceiling"] == expected["ceiling"], access
                assert access["limited_by"] == "flow", access
                assert call("thread","mode",thread,"full",expect_error=True)["error"]["code"] == "mode_above_ceiling"
                allowed = call("thread", "mode", thread, expected["ceiling"])["access"]
                assert allowed["chosen"] == expected["ceiling"], allowed
        permissions()
        records = [json.loads(line) for path in root.glob("*-profile/observed-grants.jsonl") for line in path.read_text().splitlines()]
        for name, expected in team.items():
            turns = [row for row in records if row["node"] == name]
            assert len(turns) >= (2 if name in ("lead", "coder") else 1), (name, turns)
            assert all(row["ceiling"] == expected["ceiling"] and row["mode"] == {"ask":"ask","deny":"restrict"}[expected["ceiling"]] for row in turns), turns
        if mode == "restart":
            # Simulate the previous schema. Recovery must use the recorded review, not mutable thread modes.
            daemon.terminate()
            daemon.wait(timeout=10)
            with sqlite3.connect(db_path) as conn:
                conn.execute("DROP TABLE flow_chat_grants")
            daemon = subprocess.Popen(args+["daemon"],env=env)
            until = time.monotonic()+12
            while True:
                try:
                    call("pattern","status",run,"--workspace",workspace)
                    break
                except AssertionError:
                    assert time.monotonic()<until
                    time.sleep(.05)
            permissions()
        with sqlite3.connect(db_path) as conn:
            assert conn.execute("SELECT count(*) FROM flow_consultations WHERE state='answered'").fetchone()==(1,)
            summaries=conn.execute("SELECT summary FROM flow_completions ORDER BY summary").fetchall()
            assert sorted(s[0] for s in summaries)==["asked for correction","committed correction","reviewed correction"]
            admitted=conn.execute("SELECT count(*),sum(admitted) FROM flow_chat_limits WHERE model='fixture'").fetchone()
        print(json.dumps({"native_threads":len(state["threads"]),"pty_agents":len(state["agents"]),"admitted_turns":admitted[1],"corrections":1,"recovered":recovered,"final_state":state["state"]}))
    finally:
        if parked:
            gate.unlink(missing_ok=True)
        try:
            if run and daemon.poll() is None:
                call("pattern","stop",run,"--workspace",workspace)
        finally:
            daemon.terminate()
            try:
                daemon.wait(timeout=10)
            except subprocess.TimeoutExpired:
                daemon.kill()
                daemon.wait(timeout=5)
            for session in (runtime/"sessions").glob("s*"):
                try:
                    holder=HolderClient(session,session.name)
                except (OSError,AssertionError):
                    continue
                try:
                    holder.call("terminate")
                except (OSError,EOFError):
                    pass
                finally:
                    holder.close()

if __name__=="__main__":
    with tempfile.TemporaryDirectory(prefix="native-flow-") as directory:
        verify(Path(sys.argv[1]).resolve(),directory,sys.argv[2] if len(sys.argv)>2 else "normal")
