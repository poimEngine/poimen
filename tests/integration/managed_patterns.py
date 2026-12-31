#!/usr/bin/env python3
"""Exercise the actual daemon, capacity gate, PTYs and v2 client offline."""
from contextlib import closing
import fcntl
import json
import os
import pty
import re
import select
import struct
import termios
from pathlib import Path
import sqlite3
import subprocess as sp
import sys
import tempfile
import time
import unittest

BINARY = os.path.abspath(sys.argv.pop())
FLOW = Path(__file__).resolve().parents[1] / "fixtures/flows/review.toml"
RID = "01990502-0000-7000-8000-000000000033"
# A process with a real pane, no network and no model. Gate publication and
# exit separately. The test only reads SQLite, never injects a result there.
PROVIDER = r"""#!/usr/bin/env python3
import json, os, subprocess as sp, time
from pathlib import Path
home = Path(os.environ["HOME"])
bundle = Path(os.environ["POIMEN_SKILLS_DIR"])
job = json.loads((bundle/"FLOW.json").read_text())
node = job["node"]
def call(*args, data="", ok=True):
    result = sp.run([os.environ["TEST_BINARY"],"pattern",*args],input=data,text=True,capture_output=True,timeout=8)
    if ok != (result.returncode == 0):
        raise RuntimeError([args,result.stderr,result.stdout])
    return json.loads(result.stdout if ok else result.stderr)
def wait(name):
    for _ in range(1200):
        if (home/name).exists():
            return
        time.sleep(.025)
    raise RuntimeError(name)
try:
    with (home/(node+".pids")).open("a") as out:
        print(os.getpid(), file=out)
    (home/(node+".json")).write_text(json.dumps(dict(job,directory=bundle.name)))
    if (home/"ask").exists():
        for i in [1,1,2,3]:
            call("consult","ref-"+str(i),"--request-id",f"01990502-0000-7000-8000-0000000000{i:02}")
        call("consult","fourth",ok=False)
        (home/"limited").touch()
        wait("exit")
    if (home/"missing").exists():
        raise SystemExit(0)
    wait(node+".go")
    # Data in a different bundle never grants the right to publish as a peer.
    if node=="checks" and (home/"patch.json").exists():
        other=json.loads((home/"patch.json").read_text())
        old=os.environ["POIMEN_SKILLS_DIR"]
        os.environ["POIMEN_SKILLS_DIR"]=str(bundle.parent/other["directory"])
        try:
            denied=call("submit",data="stolen",ok=False)
            assert denied["error"]["code"]=="stale_attempt", denied
        finally:
            os.environ["POIMEN_SKILLS_DIR"]=old
    call("cancel","w1",job["run_uid"],ok=False)
    if job["format"]=="json":
        call("submit",data="not valid",ok=False)
    value = json.dumps({"node":node,"inputs":sorted(job["inputs"])}) if job["format"]=="json" else "actual patch"
    first=call("submit",data=value)
    assert first==call("submit",data=value)
    call("submit",data="{}",ok=False)
    (home/(node+".sent")).touch()
    wait(node+".exit")
except Exception as e:
    (home/"failed").write_text(repr(e))
    raise
"""


class Managed(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(dir=os.path.realpath("/tmp"), prefix="pm-")
        self.addCleanup(tmp.cleanup)
        home = self.home = Path(tmp.name)
        self.env = dict(HOME=str(home), PATH=str(home)+":"+os.defpath,
                        XDG_STATE_HOME=str(home/"data"), XDG_RUNTIME_DIR=str(home/"run"),
                        XDG_CONFIG_HOME=str(home/"config"), TEST_BINARY=BINARY,
                        POIMEN_MEMORY_BUDGET_MIB="2048", POIMEN_ADMISSION_LOG="1")
        self.db = home/"data/poimen/state.db"
        self.cfg = home/"config/poimen/config.toml"
        self.cfg.parent.mkdir(parents=True, mode=0o700)
        self.configure("claude")
        (home/"python3").symlink_to(sys.executable)
        fixture = home/"claude"
        fixture.write_text(PROVIDER)
        fixture.chmod(0o700)
        self.daemon = None
        self.addCleanup(self.cleanup)
        self.boot()
        self.assertEqual(self.cli("workspace","new")["workspace"], "w1")

    def configure(self, provider):
        self.cfg.write_text("schema_version=1\n"+"".join(
            f'[roles.{role}]\nvendor="{provider}"\nworktree=false\nfallback=[]\n'
            for role in ["brain","coder","tester","reviewer","architect","researcher","auditor","docs"]))
        self.cfg.chmod(0o600)

    def cli(self, *args, ok=True):
        p = sp.run([BINARY,*args], cwd=self.home, env=self.env, text=True, capture_output=True, timeout=10)
        self.assertEqual(p.returncode == 0, ok, (args,p.stdout,p.stderr))
        return json.loads(p.stdout if ok else p.stderr)

    def rows(self, sql):
        with closing(sqlite3.connect(self.db,timeout=1)) as db:
            return db.execute(sql).fetchall()

    def until(self, condition, seconds=24):
        end = time.monotonic()+seconds
        while time.monotonic()<end:
            if (self.home/"failed").exists():
                self.fail((self.home/"failed").read_text())
            if condition():
                return
            time.sleep(.05)
        self.fail(((self.home/"daemon.log").read_text()[-900:],
                   self.rows("SELECT kind,phase,name FROM resources"),
                   self.rows("SELECT session_id,state FROM session_attempts")))

    def boot(self):
        if self.daemon is not None:
            self.daemon.kill()
            self.daemon.wait(timeout=5)
        with (self.home/"daemon.log").open("a") as log:
            self.daemon=sp.Popen([BINARY,"daemon"], cwd=self.home,env=self.env,stdout=log,stderr=log)
        self.until(lambda: sp.run([BINARY,"list"],env=self.env,capture_output=True,timeout=5).returncode==0)

    def cleanup(self):
        if self.daemon is None:
            return
        try:
            if self.daemon.poll() is None and self.db.exists():
                for (n,) in self.rows("SELECT session_id FROM session_attempts WHERE state='running'"):
                    sp.run([BINARY,"stop",f"s{n}"],env=self.env,capture_output=True,timeout=8)
        finally:
            self.daemon.kill()
            self.daemon.wait(timeout=5)

    def launch(self,goal="Revisar el cambio",ok=True):
        return self.cli("pattern","start",str(FLOW),"--workspace","w1","--revision","abc",
                        "--request-id",RID,"--",goal,ok=ok)

    def phase(self):
        return self.cli("pattern","status","w1",RID)["phase"]

    def touch(self,*names):
        for name in names:
            (self.home/name).touch()

    def test_operator_disconnect_answer_replay_and_privacy(self):
        fixture=FLOW.parents[1]/"work"
        (self.home/"claude").write_bytes((fixture/"operator.py").read_bytes())
        uid=self.cli("work","submit",str(fixture/"prompt.toml"),"--workspace","w1",
                     "--revision","abc","--","Compare samples")["uid"]
        pending=self.cli("work","wait","w1",uid,"--timeout-ms","8000")
        self.assertEqual(pending["goal"],"Compare samples")
        self.until(lambda:(self.home/"asked").exists() and (self.home/"asked").read_text())  # created, then written: wait for the content
        q=(self.home/"asked").read_text()
        self.assertEqual(pending["pending"],[q])
        self.assertFalse(pending["timed_out"])
        before=self.rows("SELECT attempt_uid,child_pid FROM session_attempts")
        self.boot()
        self.until(lambda:self.cli("work","show","w1",uid)["pending"]==[q])
        waiting=self.cli("work","question","w1",q,"--wait-ms","10")["question"]
        self.assertEqual((waiting["text"],waiting["phase"]),("Which baseline?","waiting"))
        peer = """import os,subprocess,sys,json
from pathlib import Path
p = subprocess.run([os.environ['TEST_BINARY'],'work','question','w1',sys.argv[1]],capture_output=True)
Path(os.environ['HOME'],'peer').write_text(json.loads(p.stderr)['error']['code'])
"""
        sp.run([BINARY,"start","--workspace","w1","--","/usr/bin/python3","-c",peer,q],
               cwd=self.home,env=self.env,check=True,capture_output=True,timeout=8)
        self.until(lambda:(self.home/"peer").exists() and (self.home/"peer").read_text())  # created, then written: wait for the content
        self.assertEqual((self.home/"peer").read_text(),"forbidden")
        self.cli("workspace","new")
        self.cli("work","question","w2",q,ok=False)
        self.cli("work","answer","w2",q,"--","other",ok=False)
        answer=("work","answer","w1",q,"--request-id",RID,"--","private value")
        self.assertEqual(self.cli(*answer),self.cli(*answer))
        self.cli("work","answer","w1",q,"--","overwrite",ok=False)
        self.assertEqual(self.cli("work","wait","w1",uid,"--timeout-ms","8000")["phase"],"done")
        self.assertEqual(self.cli("work","show","w1",uid)["answered"],[q])
        result=self.cli("work","result","w1",uid,"decide")
        self.assertEqual(json.loads(result["payload"]),{"baseline":"private value"})
        self.assertEqual(self.rows("SELECT attempt_uid,child_pid FROM session_attempts WHERE attempt_uid IN (SELECT attempt_uid FROM pattern_questions)"),before)
        self.assertFalse(self.rows("SELECT 1 FROM resources WHERE document LIKE '%private value%' OR document LIKE '%Which baseline?%'"))
        self.assertEqual(self.rows("SELECT COUNT(*) FROM pattern_questions"),[(1,)])
        self.assertEqual(self.rows("SELECT COUNT(*) FROM event_log WHERE entity='pattern_questions'"),[(2,)])
        self.boot()
        self.assertEqual(self.cli("work","result","w1",uid,"decide"),result)

    def test_cancel_pending_question(self):
        fixture=FLOW.parents[1]/"work"
        (self.home/"claude").write_bytes((fixture/"operator.py").read_bytes())
        uid=self.cli("work","submit",str(fixture/"prompt.toml"),"--workspace","w1",
                     "--revision","abc","--","Compare samples")["uid"]
        self.until(lambda:(self.home/"asked").exists() and (self.home/"asked").read_text())  # created, then written: wait for the content
        q=(self.home/"asked").read_text()
        self.cli("work","cancel","w1",uid)
        self.cli("work","answer","w1",q,"--","late",ok=False)
        self.assertEqual(self.cli("work","question","w1",q)["question"]["phase"],"cancelled")
        self.assertEqual(self.cli("work","wait","w1",uid,"--timeout-ms","8000")["phase"],"cancelled")
        self.cli("work","result","w1",uid,"decide",ok=False)

    def test_simulator_finishes_without_network(self):
        self.configure("simulator")
        self.assertEqual(self.launch()["uid"], RID)
        self.until(lambda:self.phase()=="done")
        value=self.cli("pattern","output","w1",RID,"review")
        self.assertEqual(json.loads(value["payload"])["inputs"],["code","tests"])
        self.assertEqual(self.rows("SELECT count(*) FROM session_attempts WHERE state='released'"),[(4,)])

    def saved_review_flow(self):
        self.configure("simulator")
        path = self.home / ".poimen/patterns/journey.toml"
        path.parent.mkdir(parents=True, mode=0o700)
        path.write_bytes(FLOW.read_bytes())
        path.chmod(0o600)
        return self.cli("task", "new", "Check the login flow", "--workspace", "w1")["uid"]

    def test_reviewed_cli_pins_the_source_and_rejects_changed_bindings(self):
        task = self.saved_review_flow()
        args = ["pattern", "start", "@journey", "--workspace", "w1", "--revision", "input42",
                "--request-id", RID, "--task", task]
        first = self.cli(*args, "--preview", "--")
        self.assertEqual((first["cwd"], first["task_uid"]), (str(self.home), task))
        self.assertEqual(len(first["nodes"]), 4)
        self.assertFalse(self.rows("SELECT 1 FROM session_attempts"))
        self.configure("claude")
        self.cli(*args, "--source-revision", first["revision"], "--review", first["review"], "--", ok=False)
        self.assertFalse(self.rows("SELECT 1 FROM session_attempts"))
        self.configure("simulator")
        confirmed = [*args, "--source-revision", first["revision"], "--review", first["review"], "--"]
        receipt = self.cli(*confirmed)
        self.assertEqual(self.cli(*confirmed), receipt)
        self.until(lambda: self.phase() == "done")
        self.assertEqual(self.rows("SELECT owner,revision FROM flow_pins"), [(RID, first["revision"])])
        self.assertEqual(self.rows("SELECT json_extract(document, '$.spec.pattern.backlog_task') FROM resources WHERE kind='Run'"), [(task,)])
        self.assertEqual(json.loads(self.cli("pattern", "output", "w1", RID, "review")["payload"])["inputs"], ["code", "tests"])

    def test_tui_palette_reviews_backlog_task_before_launching_graph(self):
        task = self.saved_review_flow()
        other = self.home / "other"
        other.mkdir()
        # Start the TUI outside the project, as when reattaching from another shell.
        sp.run([BINARY, "start", "--workspace", "w1", "--", sys.executable, "-c", "import time; time.sleep(90)"],
               check=True, capture_output=True, cwd=self.home, env=self.env, timeout=10)
        master, slave = pty.openpty()
        with os.fdopen(master, "r+b", buffering=0) as tty:
            with os.fdopen(slave, "r+b", buffering=0) as terminal:
                fcntl.ioctl(terminal, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 140, 0, 0))
                proc = sp.Popen([BINARY, "tui", "--ascii"], stdin=terminal, stdout=terminal,
                                stderr=terminal, env={**self.env, "TERM":"xterm-256color", "SHELL":"/bin/sh"}, cwd=other,
                                start_new_session=True, preexec_fn=lambda: fcntl.ioctl(0, termios.TIOCSCTTY, 0))
            try:
                data = b""
                def expect(label):
                    nonlocal data
                    deadline = time.monotonic() + 8
                    # Ratatui redraws only the cells that changed between frames.
                    rows = [""] * 40
                    while True:
                        row = col = 0
                        grid = [[" "] * 140 for _ in rows]
                        for token in re.finditer(r"\x1b\[([?\d;:]*)([A-Za-z~])|([^\x1b\r\n]+)", data.decode("utf-8", errors="ignore")):
                            args, code, text = token.groups()
                            if code == "H":
                                pos = (args or "1;1").split(";")
                                row, col = int(pos[0] or 1)-1, int(pos[-1] or 1)-1
                            elif code == "J" and args == "2":
                                grid = [[" "] * 140 for _ in rows]
                            elif text and 0 <= row < len(grid):
                                n = min(len(text), 140-col)
                                if n > 0:
                                    grid[row][col:col+n] = text[:n]
                                    col += n
                        rows = ["".join(r) for r in grid]
                        if any(label.decode() in line for line in rows):
                            return
                        remaining = deadline - time.monotonic()
                        self.assertGreater(remaining, 0, (label, "\n".join(r.rstrip() for r in rows)))
                        if select.select([tty], [], [], remaining)[0]:
                            data += os.read(tty.fileno(), 8192)
                expect(b"Workspaces")
                tty.write(b"\x1c:pattern run journey\r")
                expect(b"Backlog task")
                tty.write(b"\x1b[C\x13")
                expect(b"Review flow launch")
                self.assertFalse(self.rows("SELECT 1 FROM flow_pins"))
                tty.write(b"\x1b")
                expect(b"Launch cancelled")
                self.assertFalse(self.rows("SELECT 1 FROM flow_pins"))
                tty.write(b"r")
                expect(b"Backlog task")
                tty.write(b"\x1b[C\x13")
                expect(b"Review flow launch")
                tty.write(b"\r")
                self.until(lambda: bool(self.rows("SELECT owner FROM flow_pins")))
                run, = self.rows("SELECT owner FROM flow_pins")[0]
                self.until(lambda: self.cli("pattern", "status", "w1", run)["phase"] == "done")
                self.assertEqual(self.rows("SELECT json_extract(document, '$.spec.pattern.backlog_task') FROM resources WHERE kind='Run'"), [(task,)])
                output = self.cli("pattern", "output", "w1", run, "review")["payload"]
                self.assertEqual(json.loads(output)["inputs"], ["code", "tests"])
            finally:
                proc.terminate()
                proc.wait(timeout=5)

    def test_simulator_runs_hierarchy_blackboard_proposal_selection_and_shepherd_recipes(self):
        self.configure("simulator")
        templates = [
            ("@hierarchy", "verify", ["build"]),
            ("@blackboard-dag", "decision", ["board"]),
            ("@proposal-selection", "implement", ["select"]),
            ("@tests-first", "verify", ["green", "red"]),
            ("@independent-tests", "audit", ["run"]),
            ("@mutation-testing-dag", "report", ["survivors"]),
        ]
        for idx, (template, terminal_node, expected_inputs) in enumerate(templates, start=1):
            rid = f"01990502-0000-7000-8000-0000000001{idx:02}"
            res = self.cli(
                "pattern", "start", template,
                "--workspace", "w1", "--revision", "rev-sim",
                "--request-id", rid, "--", f"Simulate {template}"
            )
            self.assertEqual(res["uid"], rid)
            self.until(lambda r=rid: self.cli("pattern", "status", "w1", r)["phase"] == "done", seconds=30)
            out = self.cli("pattern", "output", "w1", rid, terminal_node)
            payload = json.loads(out["payload"])
            self.assertEqual(payload["inputs"], expected_inputs, (template, payload))
        # Real Flow v2 event-driven patterns also plan cleanly.
        for v2_pat in ("@orchestrator-worker", "@hierarchical", "@blackboard", "@market", "@agentcoder", "@self-debug"):
            planned = self.cli("pattern", "plan", v2_pat, "--revision", "rev-v2", "--", f"Plan {v2_pat}")
            self.assertTrue(planned["preview"])
            self.assertEqual(planned["compiled"]["frozen"]["flow"]["version"], 2)

    def test_bounded_timeout_and_extra_permissions_are_enforced(self):
        extra = FLOW.parent / "extra-permissions.json"
        self.cli("pattern", "plan", str(extra), "--revision", "abc", "--", "Bad", ok=False)
        self.cli(
            "pattern", "start", str(extra),
            "--workspace", "w1", "--revision", "abc",
            "--request-id", "01990502-0000-7000-8000-000000000201", "--", "Bad",
            ok=False,
        )
        self.assertFalse(self.rows("SELECT 1 FROM session_attempts"))

        # Bounded failure by timeout + max_attempts=1: process sleeps without submitting.
        bounded = FLOW.parent / "bounded-timeout.toml"
        rid = "01990502-0000-7000-8000-000000000202"
        self.cli(
            "pattern", "start", str(bounded),
            "--workspace", "w1", "--revision", "abc",
            "--request-id", rid, "--", "Must timeout cleanly",
        )
        self.until(lambda: self.cli("pattern", "status", "w1", rid)["phase"] == "error", seconds=20)
        self.assertEqual(self.rows("SELECT count(*) FROM session_attempts"), [(1,)])
        self.assertEqual(self.rows("SELECT state FROM session_attempts"), [("released",)])

    def test_catalog_replacement_preserves_active_attempt(self):
        def apply(*args):
            review=self.cli("catalog",*args)
            self.assertEqual(review["status"],"waiting")
            saved=self.cli("catalog",*args,"--accept",review["receipt"])
            self.assertEqual(saved["status"],"saved")

        apply("import","pattern","team",str(FLOW))
        self.assertFalse(self.rows("SELECT 1 FROM session_attempts"))
        self.cli("pattern","start","@team","--workspace","w1","--revision","abc",
                 "--request-id",RID,"--","Review")
        sql="SELECT attempt_uid,child_pid FROM session_attempts WHERE state='running'"
        self.until(lambda:(self.home/"plan.json").exists() and len(self.rows(sql))==1)
        identity=self.rows(sql)
        directory=json.loads((self.home/"plan.json").read_text())["directory"]
        bundle=next((self.home/"run").rglob(directory))
        def frozen():
            return {f.name:f.read_bytes() for f in bundle.rglob("*") if f.is_file()}
        before=frozen()
        self.assertIn("FLOW.json",before)
        self.assertIn("delivery.json",before)
        apply("copy","pattern","tests-first","team")
        apply("copy","skill","debug","plan-tasks")
        self.assertEqual(self.rows(sql),identity)
        self.assertEqual(frozen(),before)
        self.assertEqual(self.rows("SELECT count(*) FROM session_attempts"),[(1,)])
        self.touch("plan.go")
        self.until(lambda:(self.home/"plan.sent").exists())
        self.cli("pattern","cancel","w1",RID)
        self.until(lambda:self.phase()=="cancelled")

    def test_interrupt_first_child_before_it_submits(self):
        self.launch()
        # The provider can be visible before the daemon confirms its PID.
        # Interrupt at that boundary, without waiting for a running receipt.
        started = self.home/"plan.pids"
        deadline = time.monotonic()+12
        while not started.exists():
            self.assertLess(time.monotonic(),deadline)
            time.sleep(.002)
        self.boot()
        self.until(lambda:self.rows("SELECT state FROM session_attempts")==[("running",)])
        pid, = started.read_text().splitlines()
        self.assertEqual(self.rows("SELECT child_pid FROM session_attempts"),[(int(pid),)])
        self.assertEqual(self.launch()["uid"],RID)
        self.cli("pattern","cancel","w1",RID)
        self.until(lambda:self.phase()=="cancelled")
        self.assertEqual(started.read_text().splitlines(),[pid])

    def test_capacity_restart_and_changed_role(self):
        self.env["POIMEN_MEMORY_BUDGET_MIB"]="0"
        self.boot()
        self.launch()
        self.until(lambda:self.cli("pattern","status","w1",RID)["reason"]=="capacity")
        attempts=self.rows("SELECT uid FROM resources WHERE kind='Attempt'")
        self.assertEqual(len(attempts),1)
        self.assertFalse(self.rows("SELECT 1 FROM session_attempts"))
        self.env["POIMEN_MEMORY_BUDGET_MIB"]="2048"
        self.configure("simulator")
        self.boot()
        self.until(lambda:self.cli("pattern","status","w1",RID)["reason"]=="operator")
        self.assertFalse(self.rows("SELECT 1 FROM session_attempts"))
        self.configure("claude")
        self.cli("pattern","resume","w1",RID)
        self.until(lambda:(self.home/"plan.json").exists())
        self.assertEqual(self.rows("SELECT attempt_uid FROM session_attempts"),attempts)
        self.cli("pattern","cancel","w1",RID)
        self.until(lambda:self.phase()=="cancelled")

    def test_crash_replay_and_join(self):
        receipt=self.launch()
        self.assertEqual(receipt["uid"],RID)
        self.touch("plan.go","plan.exit")
        self.until(lambda:all((self.home/(n+".json")).exists() for n in ["checks","patch"]))
        self.until(lambda:self.rows("SELECT count(*) FROM session_attempts WHERE state='running'")==[(2,)])
        before=self.rows("SELECT attempt_uid,child_pid FROM session_attempts WHERE state='running' ORDER BY 1")
        self.assertEqual(len(before),2)
        self.boot()
        self.assertEqual(self.launch(),receipt)
        self.assertEqual(self.launch("different",ok=False)["error"]["code"],"idempotency_conflict")
        self.assertEqual(before,self.rows("SELECT attempt_uid,child_pid FROM session_attempts WHERE state='running' ORDER BY 1"))
        self.touch("checks.go","patch.go","patch.exit")
        self.until(lambda:(self.home/"checks.sent").exists() and
                   self.rows("SELECT count(*) FROM resources WHERE kind='Result'")==[(2,)])
        self.assertFalse((self.home/"review.json").exists())
        self.cli("pattern","output","w1",RID,"checks",ok=False)
        self.boot()
        self.touch("checks.exit","review.go","review.exit")
        self.until(lambda:self.phase()=="done")
        review=json.loads((self.home/"review.json").read_text())
        self.assertEqual(review["inputs"]["code"]["payload"],"actual patch")
        self.assertEqual(json.loads(review["inputs"]["tests"]["payload"])["node"],"checks")
        self.assertEqual(self.rows("SELECT count(*) FROM session_attempts"),[(4,)])
        for name in ["plan","patch","checks","review"]:
            self.assertEqual(len((self.home/(name+".pids")).read_text().splitlines()),1)
        self.assertEqual(self.rows("SELECT count(*) FROM agent_policies p JOIN resources a ON a.uid=p.attempt WHERE a.kind='Attempt' AND a.phase='done'"),[(4,)])
        self.cli("workspace","new")
        self.cli("pattern","output","w2",RID,"review",ok=False)

    def test_consultation_limit_and_cancel(self):
        self.touch("ask")
        self.launch()
        self.until(lambda:(self.home/"limited").exists())
        self.boot()
        self.assertEqual(self.cli("pattern","status","w1",RID)["reason"],"consultation_limit")
        self.assertEqual(self.rows("SELECT count(*) FROM resources WHERE kind='Consultation'"),[(3,)])
        self.cli("pattern","cancel","w1",RID)
        self.until(lambda:self.phase()=="cancelled")
        self.assertEqual(self.rows("SELECT state FROM session_attempts"),[("released",)])

    def test_no_evidence_needs_an_explicit_retry(self):
        self.touch("missing")
        self.launch()
        self.until(lambda:self.rows("SELECT phase FROM resources WHERE kind='Attempt'")==[("error",)])
        self.assertEqual(self.cli("pattern","status","w1",RID)["reason"],"evidence")
        self.boot()
        (self.home/"missing").unlink()
        self.assertEqual(self.phase(),"waiting")
        self.touch("plan.go","plan.exit")
        self.cli("pattern","resume","w1",RID)
        self.until(lambda:(self.home/"checks.json").exists())
        self.cli("pattern","cancel","w1",RID)
        self.until(lambda:self.phase()=="cancelled")
        self.assertEqual(len((self.home/"plan.pids").read_text().splitlines()),2)


if __name__=="__main__":
    unittest.main()
