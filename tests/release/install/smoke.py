"""Install one beta archive without Cargo and exercise its lifecycle. Standard library only.

python3 -B smoke.py ARCHIVE --fake-agent tests/fixtures/fake-agent/acp [--sums SHA256SUMS]
Run it inside a clean GNU or musl system: run.sh does that with Docker.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import pty
import select
import shutil
import signal
import struct
import subprocess
import sys
import tarfile
import tempfile
import termios
import time
import fcntl

ENTRIES = ["BUILD", "LICENSE", "poimen", "poimen-net"]


def step(name):
    print(f"[smoke] {name}", flush=True)


def until(check, what, timeout=30):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if check():
            return
        time.sleep(0.1)
    raise AssertionError(f"timed out waiting for {what}")


def elf(path):
    """(machine, has_interpreter) of a 64-bit little-endian ELF."""
    data = path.read_bytes()
    assert data[:6] == b"\x7fELF\x02\x01", f"{path.name} is not a 64-bit little-endian ELF"
    machine = int.from_bytes(data[18:20], "little")
    phoff = int.from_bytes(data[32:40], "little")
    size, count = int.from_bytes(data[54:56], "little"), int.from_bytes(data[56:58], "little")
    interp = any(int.from_bytes(data[phoff + i * size:phoff + i * size + 4], "little") == 3
                 for i in range(count))
    return machine, interp


def leftovers(root):
    """Processes whose command line or executable lives under the test root."""
    found = []
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit() or int(entry.name) == os.getpid():
            continue
        try:
            cmd = (entry / "cmdline").read_bytes().replace(b"\0", b" ").decode(errors="replace")
            exe = os.readlink(entry / "exe")
        except OSError:
            continue
        if root in cmd or exe.startswith(root):
            found.append(f"{entry.name} {cmd.strip()}")
    return found


class Install:
    def __init__(self, archive, fake_agent, root):
        self.root = Path(root)
        self.prefix = self.root / "prefix"
        self.home = self.root / "home"
        self.bin = self.prefix / "bin" / "poimen"
        self.fake_agent = fake_agent
        self.env = dict(HOME=str(self.home), XDG_CONFIG_HOME=str(self.home / ".config"),
                        XDG_STATE_HOME=str(self.home / ".local/state"), TERM="xterm-256color",
                        PATH=f"{self.prefix / 'bin'}:/usr/local/bin:/usr/bin:/bin", SHELL="/bin/sh",
                        LANG="C.UTF-8")
        self.daemon = None
        self.install(archive)

    def install(self, archive):
        with tarfile.open(archive) as tar:
            members = tar.getmembers()
            names = sorted(m.name for m in members)
            assert names == ENTRIES and all(m.isfile() for m in members), \
                f"archive holds {names}, expected the files {ENTRIES}"
            (self.prefix / "bin").mkdir(parents=True)
            tar.extractall(self.prefix / "bin", filter="data")
        config = self.home / ".config/poimen/config.toml"
        config.parent.mkdir(parents=True, mode=0o700)
        config.write_text(f'schema_version = 1\n[vendors.cancel]\ncommand = "{self.fake_agent}"\n'
                          'args = ["cancel"]\nacp_mode = "ask"\n')
        config.chmod(0o600)

    def cli(self, *args, check=True):
        run = subprocess.run([str(self.bin), "--runtime-dir", str(self.root / "run"), *args],
                             env=self.env, capture_output=True, text=True, timeout=30,
                             stdin=subprocess.DEVNULL, cwd=self.home)
        if check:
            assert run.returncode == 0, f"poimen {' '.join(args)}: {run.stderr.strip()}"
        return run.stdout

    def start_daemon(self):
        self.daemon = subprocess.Popen([str(self.bin), "--runtime-dir", str(self.root / "run"), "daemon"],
                                       env=self.env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                       stdin=subprocess.DEVNULL, cwd=self.home)
        # A killed daemon leaves its socket file behind: wait for an answer, not for the file.
        until(lambda: self.daemon.poll() is None and self.answers(), "the daemon to answer")

    def answers(self):
        return subprocess.run([str(self.bin), "--runtime-dir", str(self.root / "run"), "list"],
                              env=self.env, capture_output=True, timeout=10).returncode == 0

    def stop_daemon(self, sig=signal.SIGTERM):
        self.daemon.send_signal(sig)
        self.daemon.wait(timeout=20)


def stop_session(install, session):
    """Stop one session and wait until its holder has reported and exited."""
    install.cli("stop", session)
    holder = f"holder --session {session} "
    until(lambda: not [p for p in leftovers(str(install.root)) if holder in p + " "],
          f"the holder of {session} to exit")


def check_binaries(prefix, target):
    for name in ("poimen", "poimen-net"):
        machine, interp = elf(prefix / name)
        assert machine == 62, f"{name} is not x86-64 (e_machine {machine})"
        if target == "musl":
            assert not interp, f"{name} must be statically linked"
        else:
            ldd = subprocess.run(["ldd", str(prefix / name)], capture_output=True, text=True)
            assert ldd.returncode == 0 and "not found" not in ldd.stdout, ldd.stdout + ldd.stderr


def tui(install):
    """Draw the TUI at 80x24 in a real PTY, then leave with Ctrl+\\ q."""
    pid, fd = pty.fork()
    if pid == 0:
        os.chdir(install.home)
        os.execve(str(install.bin), [str(install.bin), "--runtime-dir", str(install.root / "run"),
                                     "tui", "--ascii"], install.env)
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
    seen = b""

    def read_until(text, timeout=20):
        nonlocal seen
        end = time.monotonic() + timeout
        while text not in seen:
            assert time.monotonic() < end, f"TUI never showed {text!r}: {seen[-400:]!r}"
            if select.select([fd], [], [], 0.2)[0]:
                try:
                    seen += os.read(fd, 65536)
                except OSError:
                    break

    read_until(b"Workspaces")
    os.write(fd, b"\x1c")
    read_until(b"NAV")
    os.write(fd, b"q")
    end = time.monotonic() + 10
    while time.monotonic() < end:
        done, status = os.waitpid(pid, os.WNOHANG)
        if done:
            assert os.waitstatus_to_exitcode(status) == 0, f"TUI exit {status}"
            break
        if select.select([fd], [], [], 0.1)[0]:
            try:
                os.read(fd, 65536)
            except OSError:
                pass
    else:
        os.kill(pid, signal.SIGKILL)
        raise AssertionError("the TUI did not quit")
    os.close(fd)


def provider_cancel(install):
    """A fake ACP provider turn is cancelled, and closing its thread ends the process."""
    work = install.home / "work"
    work.mkdir()
    made = json.loads(install.cli("thread", "create", "w1", "--cwd", str(work)))
    thread = made["thread"]["thread"]
    install.cli("thread", "send", thread, "--vendor", "cancel", "--", "work")
    until(lambda: "working" in install.cli("thread", "read", thread), "the provider to start")
    install.cli("thread", "stop", thread)
    until(lambda: json.loads(install.cli("thread", "show", thread))["thread"]["phase"] == "idle",
          "the turn to stop")
    assert "cancelled" in install.cli("thread", "read", thread), "the turn was not cancelled"
    # The provider lives in a holder, like a terminal, until its thread is closed.
    install.cli("thread", "close", thread)
    until(lambda: not leftovers(f"{install.fake_agent} cancel"), "the provider to exit")


def restart_with_holder(install):
    """The daemon dies, the holder keeps the shell, and a new daemon finds it again."""
    started = install.cli("start", "--", "/bin/sh")
    session = started.split()[0]
    pid = int(started.split("pid ")[1].split(",")[0])
    install.stop_daemon(signal.SIGKILL)
    os.kill(pid, 0)
    install.start_daemon()
    until(lambda: any(line.split()[:2] == [session, "running"]
                      for line in install.cli("list").splitlines()), "the session after restart")
    install.cli("inspect", session)
    stop_session(install, session)
    assert not os.path.exists(f"/proc/{pid}"), "the shell survived its session"


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("archive", type=Path)
    parser.add_argument("--fake-agent", required=True, type=Path)
    parser.add_argument("--sums", type=Path)
    args = parser.parse_args()
    archive = args.archive.resolve()
    target = "musl" if archive.name.endswith("-musl.tar.gz") else "gnu"
    if args.sums:
        step("digest")
        sums = dict(reversed(line.split(None, 1)) for line in args.sums.read_text().splitlines())
        digest = hashlib.sha256(archive.read_bytes()).hexdigest()
        assert sums.get(archive.name) == digest, f"wrong digest for {archive.name}"
    with tempfile.TemporaryDirectory(prefix="poimen-smoke-") as root:
        root = os.path.realpath(root)
        install = Install(archive, str(args.fake_agent.resolve()), root)
        try:
            step(f"binaries ({target})")
            check_binaries(install.prefix / "bin", target)
            step("version")
            build = (install.prefix / "bin/BUILD").read_text().split()
            assert install.cli("--version").strip() == f"poimen {build[1]}", build
            install.start_daemon()
            step("local shell")
            session = install.cli("start", "--", "/bin/sh").split()[0]
            assert session in install.cli("list")
            install.cli("inspect", session)
            stop_session(install, session)
            step("tui 80x24")
            tui(install)
            # Quitting the TUI detaches: the shell it opened keeps running until it is stopped.
            for line in install.cli("list").splitlines()[1:]:
                if line.split()[1] == "running":
                    stop_session(install, line.split()[0])
            step("fake provider cancellation")
            provider_cancel(install)
            step("daemon restart with the holder running")
            restart_with_holder(install)
            step("uninstall")
            install.stop_daemon()
            until(lambda: not leftovers(root), f"no processes under {root}: {leftovers(root)}")
            shutil.rmtree(install.prefix)
            assert not install.prefix.exists()
        finally:
            for line in leftovers(root):
                os.kill(int(line.split()[0]), signal.SIGKILL)
    step(f"PASS {archive.name}")


if __name__ == "__main__":
    try:
        main()
    except AssertionError as error:
        sys.exit(f"[smoke] FAIL: {error}")
