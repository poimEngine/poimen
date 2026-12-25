"""What a flood of handshakes from strangers costs a machine (#239), with real binaries.

Starts a private `poimen daemon` with the network on, a holder running `cat` (the terminal whose
echo is timed) and, in turns, an idle window, floods from the `flood` test tool and an idle window
again. Prints, per window, the echo latency of the terminal and the CPU of the daemon and of the
network helper as a share of one core.

    cargo build --release -p poimen-cli -p poimen-netd
    cargo test --release -p poimen-net --features iroh --test flood --no-run
    python3 scripts/measure-flood.py target/release/deps/flood-<hash>

The attacker and the machine share one computer, so the numbers include the contention between
them; the several "sources" are loopback addresses 127.0.1.x. Linux only (procfs and `ss`).
"""
import base64, json, os, re, socket, struct, subprocess as sp, sys, tempfile, time, statistics
from pathlib import Path
REL = str(Path(__file__).resolve().parent.parent / "target" / "release")
FLOOD = sys.argv[1]
tmp = Path(tempfile.mkdtemp(dir="/tmp", prefix="flood-"))
rt = tmp / "rt"; rt.mkdir(mode=0o700)
(tmp / "config").mkdir(mode=0o700); (tmp / "config/poimen").mkdir(mode=0o700); os.chmod(tmp / "config", 0o700); os.chmod(tmp / "config/poimen", 0o700)
(tmp / "config/poimen/config.toml").write_text('schema_version = 1\n[mesh]\nenabled = true\n'); os.chmod(tmp / "config/poimen/config.toml", 0o600)
env = dict(HOME=str(tmp), XDG_CONFIG_HOME=str(tmp / "config"), XDG_STATE_HOME=str(tmp / "state"),
           XDG_RUNTIME_DIR=str(rt), PATH=f"{REL}:/usr/bin:/bin")
log = open(tmp / "daemon.log", "w")
daemon = sp.Popen([f"{REL}/poimen", "daemon"], env=env, stdout=log, stderr=log, stdin=sp.DEVNULL)
def until(f, t=15):
    end = time.time() + t
    while time.time() < end:
        v = f()
        if v: return v
        time.sleep(.05)
    print("timeout; log:", (tmp / "daemon.log").read_text()[-600:]); sp.run(["pkill","-P",str(daemon.pid)]); daemon.kill(); raise SystemExit(1)
peer = until(lambda: (m := re.search(r"peer id (\w{64})", (tmp / "daemon.log").read_text())) and m.group(1))
def child(name):
    for p in Path("/proc").glob("[0-9]*"):
        try:
            if (p / "comm").read_text().strip() == name and int((p / "stat").read_text().rsplit(")", 1)[1].split()[1]) == daemon.pid:
                return int(p.name)
        except Exception: pass
helper = until(lambda: child("poimen-net"))
port = until(lambda: next((int(l.split()[3].rsplit(":", 1)[1]) for l in sp.run(["ss", "-ulnp"], capture_output=True, text=True).stdout.splitlines() if f"pid={helper}," in l and "0.0.0.0" in l or (f"pid={helper}," in l and "[::]" in l)), None))
print("daemon", daemon.pid, "helper", helper, "udp port", port)

# A terminal whose echo we time: a real holder running `cat`.
hd = tmp / "s1"
holder = sp.Popen([f"{REL}/poimen", "holder", "--session", "s1", "--dir", str(hd), "--", "/bin/sh", "-c", "stty raw -echo; printf READY; exec cat"],
                  env=env, stdin=sp.DEVNULL, cwd=tmp)
until(lambda: (hd / "meta.json").exists())
class C:
    def __init__(s):
        s.k = socket.socket(socket.AF_UNIX); s.k.settimeout(5); s.k.connect(str(hd / "holder.sock")); s.n = 0
        s.call("hello", session="s1", versions=[1], credential=list((hd / "holder.auth").read_bytes()))
    def send(s, kind, **a):
        s.n += 1; d = json.dumps(dict(id=s.n, type=kind, **a)).encode(); s.k.sendall(struct.pack(">I", len(d)) + d)
    def recv(s):
        def rd(n):
            b = bytearray()
            while len(b) < n:
                p = s.k.recv(n - len(b)); assert p; b.extend(p)
            return bytes(b)
        return json.loads(rd(struct.unpack(">I", rd(4))[0]))
    def call(s, kind, **a):
        s.send(kind, **a); return s.recv()
ctl, watch = C(), C()
rev = watch.call("wait_revision", after=None, timeout_ms=0)["revision"]
seq = 0
def echo_once():
    global rev, seq
    seq += 1
    watch.send("wait_revision", after=rev, timeout_ms=5000)
    t = time.perf_counter()
    ctl.call("write", input_seq=seq, data=base64.b64encode(b"x").decode())
    rev = watch.recv()["revision"]
    return (time.perf_counter() - t) * 1000
def ticks(pid):
    f = (Path("/proc") / str(pid) / "stat").read_text().rsplit(")", 1)[1].split()
    return int(f[11]) + int(f[12])
HZ = os.sysconf("SC_CLK_TCK")
def window(label, secs, flood_env=None):
    fl = None
    if flood_env:
        fl = sp.Popen([FLOOD, "--ignored", "--nocapture", "--exact", "flood_handshakes_from_strangers"],
                      env=dict(os.environ, FLOOD_TARGET=f"127.0.0.1:{port}", FLOOD_ID=peer, FLOOD_SECS=str(secs), **flood_env),
                      stdout=sp.PIPE, stderr=sp.STDOUT, text=True)
        time.sleep(1.0)  # let the generator bind and start
    c0 = (ticks(daemon.pid), ticks(helper)); t0 = time.time(); lat = []
    while time.time() - t0 < secs - (1 if fl else 0):
        lat.append(echo_once()); time.sleep(0.05)
    el = time.time() - t0
    c1 = (ticks(daemon.pid), ticks(helper))
    out = ""
    if fl: out = [l for l in fl.communicate()[0].splitlines() if l.startswith("flood:")]
    lat.sort()
    pct = lambda p: lat[min(len(lat) - 1, int(len(lat) * p))]
    print(f"{label}: echo n={len(lat)} p50={pct(.5):.2f}ms p95={pct(.95):.2f}ms max={lat[-1]:.2f}ms | cpu daemon={(c1[0]-c0[0])/HZ/el*100:.1f}% helper={(c1[1]-c0[1])/HZ/el*100:.1f}% (of one core) {out}")
try:
    window("idle          ", 10)
    window("idle (again)  ", 10)
    window("flood 1000/s, 1 source ", 12, dict(FLOOD_RATE="1000", FLOOD_SOURCES="1"))
    window("flood 1000/s, 50 sources", 12, dict(FLOOD_RATE="1000", FLOOD_SOURCES="50"))
    window("idle after    ", 10)
    st = (Path("/proc") / str(helper) / "status").read_text()
    print("helper", re.search(r"VmRSS:\s+(\d+ kB)", st).group(1), "| daemon", re.search(r"VmRSS:\s+(\d+ kB)", (Path('/proc')/str(daemon.pid)/'status').read_text()).group(1))
finally:
    try: ctl.call("terminate")
    except Exception: pass
    holder.terminate(); daemon.terminate()
    try: daemon.wait(5)
    except Exception: daemon.kill()
    sp.run(["rm", "-rf", str(tmp)])
