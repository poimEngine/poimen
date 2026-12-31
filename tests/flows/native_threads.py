"""Run real daemon/ACP pipes using offline adapters and a pinned local approval fixture."""
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import time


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
            f.write(f'\n[vendors.{p}]\ncommand="/bin/sh"\nargs=[]\n[vendors.{backend}]\ncommand="{acp}"\nargs=["flow_{p}"]\n[vendors.{backend}.acp_modes]\ndeny="restrict"\nask="ask"\n')
    config.chmod(0o600)
    folder=project/".poimen"/"patterns"
    folder.mkdir(parents=True)
    (folder/"native.toml").write_bytes((fixtures/"flows"/"native-review-v3.toml").read_bytes())
    env=dict(os.environ,HOME=directory,XDG_CONFIG_HOME=str(conf.parent),POIMEN_RUNTIME_DIR=str(runtime))
    args=[str(binary),"--runtime-dir",str(runtime)]
    def call(*rest):
        p=subprocess.run([*args,*rest],env=env,capture_output=True,timeout=12)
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
        for node,role,provider,ceiling in [("lead","brain","claude","ask"),("coder","coder","codex","ask"),("review","reviewer","codex","deny")]:
            team[node]=dict(role=role, provider=provider, model="fixture", account_id=accounts[provider],ceiling=ceiling,skills={},worktree=False)
        db_path,=root.rglob("state.db")
        with sqlite3.connect(db_path,timeout=5) as conn:
            # The bindings suite covers consent. Seed only its saved decision in this isolated database.
            conn.execute("CREATE TABLE native_test_review(review_json TEXT)")
            conn.execute("INSERT INTO native_test_review VALUES(?)",[json.dumps(team)])
            conn.execute("CREATE TRIGGER native_review_fixture AFTER INSERT ON event_pattern_runs BEGIN INSERT INTO event_pattern_bindings(run_uid,review_json) SELECT NEW.run_uid,review_json FROM native_test_review; END")
        state=call("pattern","run","native","fixture task","--cwd",str(project),"--workspace",workspace,"--no-worktree","--confirm")
        run=state["run_uid"]
        end=time.monotonic()+65
        recovered=False
        cancelled=False
        while time.monotonic()<end:
            state=call("pattern","status",run,"--workspace",workspace)
            if mode in ("restart","cancel") and not recovered and state["threads"]:
                call("pattern","pause",run,"--workspace",workspace)
                daemon.terminate()
                daemon.wait(timeout=10)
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
                action="stop" if mode=="cancel" else "resume"
                state=call("pattern",action,run,"--workspace",workspace)
                if mode=="cancel":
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
            assert state["state"]=="stopped"
            print(json.dumps({"recovered":recovered,"native_threads":len(state["threads"]),"final_state":"stopped","revived":False}))
            return
        if state["state"]!="done":
            with sqlite3.connect(db_path) as conn:
                diagnostic=conn.execute("SELECT e.seq,e.change FROM thread_events e ORDER BY e.rowid DESC LIMIT 4").fetchall()
            raise AssertionError((state["state"],state["reason"],state["tickets"],diagnostic))
        assert set(state["threads"])==set(team) and not state["agents"],state
        with sqlite3.connect(db_path) as conn:
            assert conn.execute("SELECT count(*) FROM flow_consultations WHERE state='answered'").fetchone()==(1,)
            summaries=conn.execute("SELECT summary FROM flow_completions ORDER BY summary").fetchall()
            assert sorted(s[0] for s in summaries)==["asked for correction","committed correction","reviewed correction"]
            admitted=conn.execute("SELECT count(*),sum(admitted) FROM flow_chat_limits WHERE model='fixture'").fetchone()
        print(json.dumps({"native_threads":len(state["threads"]),"pty_agents":len(state["agents"]),"admitted_turns":admitted[1],"corrections":1,"recovered":recovered,"final_state":state["state"]}))
    finally:
        if run:
            call("pattern","stop",run,"--workspace",workspace)
        daemon.terminate()
        daemon.wait(timeout=10)

if __name__=="__main__":
    with tempfile.TemporaryDirectory(prefix="native-flow-") as directory:
        verify(Path(sys.argv[1]).resolve(),directory,sys.argv[2] if len(sys.argv)>2 else "normal")
