"""Offline #609 acceptance test. Pass the path of the built poimen executable."""
import base64
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[3] / "tests/integration"))
from terminal_screen import terminal_screen

BIN = Path(sys.argv[1]).resolve()
FIXTURE = Path(__file__).resolve().parents[3] / "tests/fixtures/flows/bound-team.toml"
FAKE = r"""#!/usr/bin/env python3
import json, os, pathlib, subprocess, sys, time
assert "OPENAI_API_KEY" not in os.environ and "ANTHROPIC_API_KEY" not in os.environ
if sys.argv[1:] == ["app-server"] or pathlib.Path(sys.argv[0]).name == "claude-agent-acp":
    codex = sys.argv[1:] == ["app-server"]
    profile = pathlib.Path(os.environ["CODEX_HOME" if codex else "CLAUDE_CONFIG_DIR"])
    assert profile.parent == pathlib.Path(os.environ["HOME"])
    for line in sys.stdin:
        req = json.loads(line)
        method = req["method"]
        if method == "initialized":
            continue
        with (profile / "discovery.log").open("a") as log:
            log.write(method + "\n")
        responses = {
            "initialize": {"protocolVersion": 1, "agentCapabilities": {"auth": {"status": {}}, "sessionCapabilities": {"options": {}}}},
            "auth/status": {"state": "authenticated", "accounts": [
                {"active": True, "_meta": {"claudeCode": {"kind": "api_key"}}}]},
            "account/read": {"account": {"email":"canary-only@example.test", "password":"fixture-password-609", "type": "apiKey" if (profile / "wrong-billing").exists() else "chatgpt"}},
            "model/list": {"data": [{"model": "codex-fixture-2"}, {"model": "hidden", "hidden": True}]},
            "session/options": {"models": {"availableModels": [{"modelId": "claude-fixture-1"}]}},
        }
        print(json.dumps({"id": req["id"], "result": responses[method]}), flush=True)
    sys.exit(0)
role = os.environ["POIMEN_ROLE"]
identity = subprocess.run(["poimen","agent","coord","identity"], capture_output=True, text=True, timeout=5)
denied = subprocess.run(["poimen", "agent", "coord", "fleet"], capture_output=True, text=True, timeout=5)
out = {"denied_status": denied.returncode, "denied_error": denied.stderr, "args":sys.argv[1:], "scope":json.loads(identity.stdout)["data"],
       "profile":os.environ.get("CODEX_HOME") or os.environ.get("CLAUDE_CONFIG_DIR"),
       "bundle":os.environ["POIMEN_SKILLS_DIR"]}
pathlib.Path(os.environ["HOME"],role+".json").write_text(json.dumps(out))
time.sleep(30)
"""


def run(root):
    project, config, runtime, bin_dir = [root / n for n in ("project", "config", "run", "bin")]
    settings = config / "poimen"
    patterns = project / ".poimen/patterns"
    for path in (patterns, settings, runtime, bin_dir):
        path.mkdir(mode=0o700, parents=True)
    (bin_dir / "poimen").symlink_to(BIN)
    for provider in ("claude", "codex", "claude-agent-acp"):
        fake = bin_dir / provider
        fake.write_text(FAKE)
        fake.chmod(0o700)
    env = dict(HOME=str(root), PATH=f"{bin_dir}:{os.environ['PATH']}",
               XDG_CONFIG_HOME=str(config), XDG_STATE_HOME=str(root / "state"),
               XDG_RUNTIME_DIR=str(runtime), TERM="xterm", OPENAI_API_KEY="fixture-token-609",
               ANTHROPIC_API_KEY="fixture-token-609")
    pattern = patterns / "team.toml"
    pattern.write_bytes(FIXTURE.read_bytes())
    accounts = []
    for provider in ("claude", "codex"):
        profile = root / f"private-profile-{provider}"
        profile.mkdir(mode=0o700)
        account_id = f"local-only-{provider}"
        accounts.append(f'[[account]]\nid="{account_id}"\nprovider="{provider}"\nalias="{provider}"\n'
                        f'access="{("api_key" if provider == "claude" else "subscription")}"\ndefault=true\nprofile="{profile}"\n')
    (settings / "accounts.toml").write_text("schema_version=1\n" + "\n".join(accounts))

    def cli(*args, error=None):
        proc = subprocess.run([BIN, "--runtime-dir", runtime, *args], cwd=project, env=env,
                              capture_output=True, text=True, timeout=40)
        if error:
            assert proc.returncode and error in proc.stderr, (args, proc.stdout, proc.stderr)
            return
        assert proc.returncode == 0, (args, proc.stdout, proc.stderr)
        return json.loads(proc.stdout)

    daemon = subprocess.Popen([BIN, "--runtime-dir", runtime, "daemon"], env=env,
                              stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL)
    try:
        for _ in range(200):
            if (runtime / "daemon.sock").exists():
                break
            time.sleep(.025)
        ws = cli("workspace", "new")["workspace"]
        action = ["pattern", "run", "team", "Review the patch", "--workspace", ws, "--no-worktree"]
        cli(*action, error="host_unauthorized")
        grant = settings / "canvas-bindings.toml"
        grant.write_text(f'[workspace."{ws}"]\ncwd="{project}"\nceiling="edit"\n'
                         f'[workspace."{ws}".accounts]\nreview="missing"\n'
                         f'[workspace."{ws}".model_aliases.claude]\n"Planning model"="claude-fixture-1"\n'
                         f'[workspace."{ws}".model_aliases.codex]\n"Coding model"="codex-fixture-2"\n')
        cli(*action, error="account_not_found")
        grant.write_text(grant.read_text().replace('review="missing"', 'review="codex"'))
        original = pattern.read_text()
        for old, new, why in [
            ("Planning model", "Unknown model", "model_unavailable"),
            ('billing = "api_key"', 'billing = "subscription"', "billing_mismatch"),
            ("Coding model", "hidden", "model_unavailable"),
            ("plan-tasks", "missing-skill", "missing_skill"),
            ('"instructions"', '"resume"', "missing_capability"),
        ]:
            pattern.write_text(original.replace(old, new))
            cli(*action, error=why)
        pattern.write_text(original)
        cli(*action, "--command", "/bin/false", error="reviewed provider")
        marker = root / "private-profile-codex/wrong-billing"
        marker.touch()
        cli(*action, error="account_login_required")
        marker.unlink()
        codex_log = root / "private-profile-codex/discovery.log"
        codex_log.write_text("")
        review = cli(*action)
        assert codex_log.read_text().splitlines() == ["initialize", "account/read", "model/list"]
        assert (root / "private-profile-claude/discovery.log").read_text().endswith("auth/status\nsession/options\n")
        assert review["preview"] and cli("pattern", "runs", "--workspace", ws)["runs"] == []
        assert not list(root.glob("*.json"))
        private_details = ("fixture-token-609", "fixture-password-609", "canary-only@example.test", "private-profile-codex", "private-profile-claude")
        assert all(value not in json.dumps(review) for value in private_details)
        nodes = review["nodes"]
        assert nodes["lead"]["model"] == "claude-fixture-1"
        assert nodes["implement"]["ceiling"] == "edit" and nodes["review"]["ceiling"] == "deny"
        assert any("lead (claude) -> implement (codex)" in row for row in nodes["implement"]["inputs"])
        # A skill with the same name and changed content invalidates prior consent.
        skill_dir = project / ".poimen/skills/write-tests"
        skill_dir.mkdir(parents=True)
        skill = skill_dir / "SKILL.md"
        skill.write_text("---\nname: write-tests\ndescription: Local testing policy\n---\nCheck edge cases.\n")
        cli(*action, "--confirm", "--review", review["review"], error="Review the current plan")
        assert cli(*action)["nodes"]["implement"]["skills"]["write-tests"] != nodes["implement"]["skills"]["write-tests"]
        skill.unlink()
        skill_dir.rmdir()
        cli(*action, "--confirm", error="Review the current plan")
        grant.write_text(grant.read_text().replace('ceiling="edit"', 'ceiling="deny"'))
        cli(*action, "--confirm", "--review", review["review"], error="Review the current plan")
        narrow = cli(*action)
        assert narrow["nodes"]["implement"]["ceiling"] == "deny"
        grant.write_text(grant.read_text().replace('ceiling="deny"', 'ceiling="edit"'))
        config_file = settings / "config.toml"
        config_file.write_text("schema_version=1\n[threads]\npermission_ceiling='ask'\n")
        assert cli(*action)["nodes"]["implement"]["ceiling"] == "deny"
        config_file.unlink()
        assert cli("pattern", "runs", "--workspace", ws)["runs"] == []
        # Review the same project bindings in the application and invalidate consent before Enter.
        with terminal_screen([BIN, "--runtime-dir", runtime, "tui", "--ascii"], project, env, rows=80) as screen:
            screen.expect("Workspaces")
            screen.send(b"\x1c:pattern run team Review the patch\r")
            screen.expect("Backlog task")
            screen.send(b"\x13")
            screen.expect("Review flow launch")
            screen.expect("claude-fixture-1")
            screen.expect("local-only-codex")
            assert all(value.encode() not in screen.output for value in private_details)
            before_grant = grant.read_text()
            grant.write_text(before_grant.replace('ceiling="edit"', 'ceiling="deny"'))
            try:
                screen.send(b"\r")
                screen.expect("binding_review_required")
                assert cli("pattern", "runs", "--workspace", ws)["runs"] == []
            finally:
                grant.write_text(before_grant)
        started = cli(*action, "--confirm", "--review", review["review"])
        try:
            assert started["bindings"] == nodes and len(started["agents"]) == 3
            for role, node in [("brain", "lead"), ("coder", "implement"), ("reviewer", "review")]:
                trace = root / (role + ".json")
                for _ in range(200):
                    if trace.exists():
                        break
                    time.sleep(.025)
                observed = json.loads(trace.read_text())
                expected = nodes[node]
                assert observed["scope"]["permission_ceiling"] == expected["ceiling"]
                assert observed["scope"]["can_spawn"] is False
                assert observed["profile"] == str(root / ("private-profile-" + expected["provider"]))
                assert observed["denied_status"] != 0 and "reviewed binding" in observed["denied_error"], observed
                args = observed["args"]
                assert args[args.index("--model") + 1] == expected["model"]
                if role == "brain":
                    assert args[args.index("--tools") + 1] == "Read,Glob,Grep"
                else:
                    assert "--ignore-user-config" in args and "--ignore-rules" in args
                    assert args[args.index("--sandbox") + 1] == ("workspace-write" if role == "coder" else "read-only")
                delivered = json.loads((Path(observed["bundle"]) / "delivery.json").read_text())
                assert {s["name"]: s["sha256"] for s in delivered["skills"]} == expected["skills"]
        finally:
            cli("pattern", "stop", started["run_uid"], "--workspace", ws)

        # A queued ticket must enforce the same host binding when it becomes eligible.
        config_file.write_text("schema_version=1\n[flow]\ndemand_driven=true\n")
        cli(*action, "--confirm", "--review", review["review"], error="Review the current plan")
        queued = cli(*action)
        assert queued["schedule"] == "on_demand"
        run_id = cli(*action, "--confirm", "--review", queued["review"])["run_uid"]
        def wait_status(predicate):
            end = time.monotonic() + 15
            while time.monotonic() < end:
                status = cli("pattern", "status", run_id, "--workspace", ws)
                if predicate(status):
                    return status
                time.sleep(.05)
            raise AssertionError(status)
        try:
            lead = wait_status(lambda status: any(t["state"] == "started" for t in status["tickets"]))
            assert [a["node_id"] for a in lead["agents"]] == ["lead"]
            grant.write_text(grant.read_text().replace('ceiling="edit"', 'ceiling="deny"'))
            cli("topic", "publish", "approved-plan", "--workspace", ws, "--run", run_id, "reviewed plan")
            stalled = wait_status(lambda status: status["state"] == "stalled")
            assert "changed after confirmation" in stalled["reason"] and len(stalled["agents"]) == 1, stalled
            assert stalled["bindings"] == queued["nodes"]
        finally:
            cli("pattern", "stop", run_id, "--workspace", ws)

        # Start the immutable library revision, pin its source and replay a lost receipt.
        grant.write_text(grant.read_text().replace('ceiling="deny"', 'ceiling="edit"'))
        library = ["library", ws, "--project", str(project)]
        # The destination derives cross-provider disclosures from compiled v3 ports.
        graph = FIXTURE.with_name("relationships-v3.toml").read_text()
        for role in ("brain", "coder", "tester", "reviewer"):
            vendor, model = ("claude", "Planning model") if role == "brain" else ("codex", "Coding model")
            graph = graph.replace(f'role = "{role}"', f'role = "{role}"\nvendor = "{vendor}"\nmodel = "{model}"\nrequires = {{}}')
        # The v3 reviewer requires a deny mode on the offline native backend.
        with config_file.open("a") as config:
            config.write("""
[vendors.codex-acp]
command="codex"
acp_mode="restrict"
[vendors.codex-acp.acp_modes]
deny="restrict"
ask="read-only"
edit="workspace-write"
""")
        relational_file = root / "relational.toml"
        relational_file.write_text(graph)
        relation = cli(*library, "save", "relational-team", str(relational_file))
        import uuid
        preview = cli(*library, "start", relation["id"], relation["revision"], str(uuid.uuid4()),
                      str(project), "graph-1", "Review routes")
        assert "nodes" in preview["plan"], preview["plan"].get("diagnostic")
        routes = preview["plan"]["nodes"]["coder"]["inputs"]
        assert any("lead (claude) -> coder (codex)" in row and "brief" in row and "task" in row and
                   "json:brief/v1" in row for row in routes), routes
        saved = cli(*library, "save", "library-team", str(pattern))
        launch = [*library, "start", saved["id"], saved["revision"], str(uuid.uuid4()),
                  str(project), "input-1", "Review the patch"]
        draft = cli(*launch)
        assert draft["result"] == "binding_review" and draft["plan"]["preview"], draft
        assert draft["plan"]["task"]["source"]["revision"] == saved["revision"]
        receipt = cli(*launch, "--review", draft["plan"]["review"])
        try:
            assert receipt["result"] == "started" and receipt == cli(*launch, "--review", draft["plan"]["review"])
            snap = cli("pattern", "status", receipt["uid"], "--workspace", ws)
            assert snap["bindings"] == draft["plan"]["nodes"] and snap["origin"]["revision"] == saved["revision"]
        finally:
            cli("pattern", "stop", receipt["uid"], "--workspace", ws)

        # Exercise real catalog export and reviewed import, then inspect the decoded mesh append payload.
        # The mesh lane carries ArtifactChunk base64 of the portable revision's source.
        for extension in ("json", "toml"):
            export = root / ("export." + extension)
            cli("catalog", "export", "pattern", "team", str(export))
            raw = export.read_bytes()
            if len(sys.argv) == 3:
                # Optional fixture handoff for the sibling mesh store integration test.
                (Path(sys.argv[2]) / export.name).write_bytes(raw)
            wire = {"op": "append", "id": "6a17edcd-a1d9-4ce2-afab-fbdcfa04fb82", "offset": 0,
                    "data": base64.b64encode(raw).decode()}
            decoded = base64.b64decode(json.loads(json.dumps(wire))["data"], validate=True)
            assert decoded == raw
            for secret in (*[value.encode() for value in private_details], b"local-only-", b"account_id"):
                assert secret not in decoded
            args = ["catalog", "import", "pattern", "imported-" + extension, str(export), "--project"]
            cli(*args, "--accept", cli(*args)["receipt"])
            imported = cli("pattern", "show", "@imported-" + extension)["pattern"]["flow"]
            assert imported["nodes"][0]["requires"] == {"billing": "api_key", "capabilities": ["launch", "instructions"], "skills": ["plan-tasks"]}
        bad = json.loads((root / "export.json").read_text())
        for field, value in [("account_id", "local-only-codex"), ("profile", "/private/profile"),
                             ("token", "fixture-token-609")]:
            bad["nodes"][0]["requires"][field] = value
            (root / "bad.json").write_text(json.dumps(bad))
            cli("catalog", "import", "pattern", "invalid", str(root / "bad.json"), error=field)
            del bad["nodes"][0]["requires"][field]
        print("PASS: offline three-agent review, dependency failures, stale consent, native argv, "
              "daemon scopes, skill pins, JSON/TOML import/export and decoded mesh payload")
    finally:
        daemon.terminate()
        daemon.wait(timeout=10)


with tempfile.TemporaryDirectory(prefix="p609-") as directory:
    run(Path(directory))
