"""Optional adapter check with a local Claude executable and synthetic data."""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import threading
import time


class Endpoint(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        data = self.rfile.read(int(self.headers.get("content-length", 0)))
        if self.path.split("?")[0] == "/v1/messages":
            system = json.dumps(json.loads(data).get("system"))
            if all(word in system for word in (
                "Agent example, role tester", "poimen agent whoami",
                "poimen-comms/SKILL.md", "write-tests/SKILL.md"
            )):
                self.server.received.set()
        # Terminate before producing any assistant output or executing tools.
        self.send_response(400)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(b'{"type":"error","error":{"type":"invalid_request_error","message":"fixture stop"}}')


def run(binary, root, server):
    cli = shutil.which("claude")
    assert cli, "install the Claude CLI to run this optional integration test"
    env = {
        "PATH": f"{Path(cli).parent}:/usr/bin:/bin",
        "HOME": str(root),
        "XDG_STATE_HOME": str(root / "state"),
        "XDG_CONFIG_HOME": str(root / "config"),
        "CLAUDE_CONFIG_DIR": str(root / "claude"),
        "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1",
        "DISABLE_AUTOUPDATER": "1",
        "ANTHROPIC_API_KEY": "fixture",
        "ANTHROPIC_BASE_URL": f"http://127.0.0.1:{server.server_port}",
        "HTTPS_PROXY": "http://127.0.0.1:1",
        "HTTP_PROXY": "http://127.0.0.1:1",
        "NO_PROXY": "127.0.0.1",
    }
    config = root / "config/poimen/config.toml"
    config.parent.mkdir(parents=True, mode=0o700)
    config.write_text('schema_version = 1\n[vendors.claude]\nargs = ["--bare","--print","--tools",""]\n')
    config.chmod(0o600)
    prefix = [binary, "--runtime-dir", root / "run"]
    with subprocess.Popen([*prefix, "daemon"], env=env, cwd=root,
                          stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as daemon:
        try:
            for _ in range(100):
                if (root / "run/daemon.sock").exists():
                    break
                time.sleep(0.05)
            output = subprocess.check_output(
                [*prefix, "spawn", "tester", "--no-worktree", "--name", "example",
                 "--vendor", "claude", "Synthetic objective"],
                env=env, cwd=root, timeout=10)
            agent = json.loads(output)
            try:
                assert server.received.wait(15), "guide did not reach local endpoint"
                print("Claude CLI delivered role, guide and skills to local endpoint")
            finally:
                subprocess.run([*prefix, "stop", agent["session"]], env=env, cwd=root,
                               stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=10)
        finally:
            daemon.terminate()


if __name__ == "__main__":
    with ThreadingHTTPServer(("127.0.0.1", 0), Endpoint) as server:
        server.received = threading.Event()
        threading.Thread(target=server.serve_forever, daemon=True).start()
        with tempfile.TemporaryDirectory(prefix="poim-") as work:
            run(Path(sys.argv[1]).resolve(), Path(work), server)
        server.shutdown()
