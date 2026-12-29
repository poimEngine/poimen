"""What the external client listener costs a machine (P60, #334), with real binaries.

Runs a private `poimen daemon` twice: once with `mesh.client_bind` unset and once with it set
and a paired client calling `thread_list` back to back. Each run times the echo of a holder
running `cat` (one byte every 50 ms) and prints the CPU and resident memory of the daemon and
of the client helper, plus the round trip of each client call.

    cargo build --release -p poimen-cli -p poimen-netd
    python3 scripts/measure-clients.py [SECONDS]

The client and the host share one computer and loopback. Linux only (procfs).
"""
import base64, json, os, re, socket, struct, subprocess as sp, sys, tempfile, time
from pathlib import Path

REL = str(Path(__file__).resolve().parent.parent / "target" / "release")
SECS = int(sys.argv[1]) if len(sys.argv) > 1 else 15


def private(path):
    path.mkdir(mode=0o700, parents=True, exist_ok=True)
    os.chmod(path, 0o700)
    return path


def env_for(home):
    return dict(HOME=str(home), XDG_CONFIG_HOME=str(home / "config"), XDG_STATE_HOME=str(home / "state"),
                XDG_RUNTIME_DIR=str(private(home / "rt")), PATH=f"{REL}:/usr/bin:/bin")


def until(f, t=15):
    end = time.time() + t
    while time.time() < end:
        v = f()
        if v:
            return v
        time.sleep(.05)
    raise SystemExit("timeout")


def rss(pid):
    m = re.search(r"VmRSS:\s+(\d+) kB", (Path("/proc") / str(pid) / "status").read_text())
    return int(m.group(1)) // 1024


def ticks(pid):
    f = (Path("/proc") / str(pid) / "stat").read_text().rsplit(")", 1)[1].split()
    return int(f[11]) + int(f[12])


def child(parent, name):
    for p in Path("/proc").glob("[0-9]*"):
        try:
            stat = (p / "stat").read_text().rsplit(")", 1)[1].split()
            if (p / "comm").read_text().strip() == name and int(stat[1]) == parent:
                return int(p.name)
        except Exception:
            pass


class Holder:
    """The terminal whose echo is timed, spoken to over its own protocol."""

    def __init__(self, tmp, env):
        self.dir = tmp / "s1"
        self.proc = sp.Popen([f"{REL}/poimen", "holder", "--session", "s1", "--dir", str(self.dir), "--",
                              "/bin/sh", "-c", "stty raw -echo; printf READY; exec cat"],
                             env=env, stdin=sp.DEVNULL, cwd=tmp)
        until(lambda: (self.dir / "meta.json").exists())
        self.ctl, self.watch = self.connect(), self.connect()
        self.rev = self.call(self.watch, "wait_revision", after=None, timeout_ms=0)["revision"]
        self.seq = 0

    def connect(self):
        k = socket.socket(socket.AF_UNIX)
        k.settimeout(5)
        k.connect(str(self.dir / "holder.sock"))
        c = [k, 0]
        self.call(c, "hello", session="s1", versions=[1], credential=list((self.dir / "holder.auth").read_bytes()))
        return c

    @staticmethod
    def send(c, kind, **a):
        c[1] += 1
        d = json.dumps(dict(id=c[1], type=kind, **a)).encode()
        c[0].sendall(struct.pack(">I", len(d)) + d)

    @staticmethod
    def recv(c):
        def rd(n):
            b = bytearray()
            while len(b) < n:
                p = c[0].recv(n - len(b))
                assert p
                b.extend(p)
            return bytes(b)
        return json.loads(rd(struct.unpack(">I", rd(4))[0]))

    def call(self, c, kind, **a):
        self.send(c, kind, **a)
        return self.recv(c)

    def echo(self):
        self.seq += 1
        self.send(self.watch, "wait_revision", after=self.rev, timeout_ms=5000)
        t = time.perf_counter()
        self.call(self.ctl, "write", input_seq=self.seq, data=base64.b64encode(b"x").decode())
        self.rev = self.recv(self.watch)["revision"]
        return (time.perf_counter() - t) * 1000

    def close(self):
        try:
            self.call(self.ctl, "terminate")
        except Exception:
            pass
        self.proc.terminate()


def stats(xs):
    xs = sorted(xs)
    pct = lambda p: xs[min(len(xs) - 1, int(len(xs) * p))]
    return f"n={len(xs)} p50={pct(.5):.2f}ms p95={pct(.95):.2f}ms max={xs[-1]:.2f}ms"


def run(listen):
    tmp = Path(tempfile.mkdtemp(dir="/tmp", prefix="clients-"))
    env = env_for(tmp)
    cfg = private(tmp / "config" / "poimen") / "config.toml"
    addr = None
    text = "schema_version = 1\n"
    if listen:
        s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        s.bind(("127.0.0.1", 0))
        addr = f"127.0.0.1:{s.getsockname()[1]}"
        s.close()
        text += f'[mesh]\nclient_bind = "{addr}"\n'
    cfg.write_text(text)
    os.chmod(cfg, 0o600)
    log = open(tmp / "daemon.log", "w")
    daemon = sp.Popen([f"{REL}/poimen", "daemon"], env=env, stdout=log, stderr=log, stdin=sp.DEVNULL)
    holder = load = None
    try:
        op = lambda *a: sp.run([f"{REL}/poimen", *a], env=env, capture_output=True, text=True)
        until(lambda: op("workspace", "new").returncode == 0)
        helper = calls = None
        if listen:
            host = until(lambda: json.loads(op("client", "list", "w1").stdout or "{}").get("host"))
            helper = until(lambda: child(daemon.pid, "poimen-net"))
            cenv = env_for(private(tmp / "remote"))
            cl = lambda *a, **k: sp.run([f"{REL}/poimen", "client", *a], env=cenv, capture_output=True, text=True, **k)
            key = cl("id").stdout.strip()
            code = tmp / "code"
            assert op("client", "invite", "w1", key, "observe", "--out", str(code)).returncode == 0
            with open(code) as f:
                assert cl("pair", host, addr, stdin=f).returncode == 0
            # Back-to-back calls for the whole window, each a new process and connection.
            load = sp.Popen([sys.executable, "-c", f"""
import subprocess as sp, time, sys
end = time.time() + {SECS}
while time.time() < end:
    t = time.perf_counter()
    r = sp.run([{REL!r} + "/poimen", "client", "call", {host!r}, {addr!r}, "w1"], input='{{"method":"thread_list"}}',
               env={cenv!r}, capture_output=True, text=True)
    assert r.returncode == 0 and '"error"' not in r.stdout, r.stderr + r.stdout
    print((time.perf_counter() - t) * 1000, flush=True)
"""], stdout=sp.PIPE, text=True)
        holder = Holder(tmp, env)
        pids = [daemon.pid] + ([helper] if helper else [])
        c0 = [ticks(p) for p in pids]
        t0 = time.time()
        lat = []
        while time.time() - t0 < SECS:
            lat.append(holder.echo())
            time.sleep(0.05)
        el = time.time() - t0
        cpu = [(ticks(p) - c) / os.sysconf("SC_CLK_TCK") / el * 100 for p, c in zip(pids, c0)]
        mem = [rss(p) for p in pids]
        line = f"client_bind {'on ' if listen else 'off'}: echo {stats(lat)} | daemon cpu={cpu[0]:.1f}% rss={mem[0]} MiB"
        if listen:
            calls = [float(x) for x in load.communicate()[0].split()]
            assert load.returncode == 0, "a client call failed"
            line += f" | helper cpu={cpu[1]:.1f}% rss={mem[1]} MiB | calls {stats(calls)}"
        else:
            assert child(daemon.pid, "poimen-net") is None, "no helper without client_bind"
            line += " | no helper"
        print(line, flush=True)
    finally:
        if load and load.poll() is None:
            load.kill()
        if holder:
            holder.close()
        daemon.terminate()
        try:
            daemon.wait(5)
        except Exception:
            daemon.kill()
        sp.run(["rm", "-rf", str(tmp)])


run(False)
run(True)
