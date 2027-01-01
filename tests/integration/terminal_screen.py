"""Observe cell updates from a real Poimen TUI running in its own controlling PTY."""

from contextlib import contextmanager
import fcntl
import os
import pty
import re
import select
import struct
import subprocess
import termios
import time


class TerminalScreen:
    def __init__(self, master, rows, columns):
        self.master = master
        self.rows = rows
        self.columns = columns
        self.output = bytearray()

    def send(self, keys):
        os.write(self.master, keys)

    def lines(self):
        grid = [[" "] * self.columns for _ in range(self.rows)]
        row = col = 0
        for token in re.finditer(r"\x1b\[([?\d;:]*)([A-Za-z~])|([^\x1b\r\n]+)",
                                 self.output.decode("utf-8", errors="ignore")):
            args, code, text = token.groups()
            if code == "H":
                pos = (args or "1;1").split(";")
                row, col = int(pos[0] or 1)-1, int(pos[-1] or 1)-1
            elif code == "J" and args == "2":
                grid = [[" "] * self.columns for _ in range(self.rows)]
            elif text and 0 <= row < self.rows:
                n = min(len(text), self.columns-col)
                if n > 0:
                    grid[row][col:col+n] = text[:n]
                    col += n
        return ["".join(line).rstrip() for line in grid]

    def expect(self, label):
        deadline = time.monotonic() + 12
        while True:
            lines = self.lines()
            if any(label in line for line in lines):
                return
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise AssertionError((label, "\n".join(lines)))
            if select.select([self.master], [], [], remaining)[0]:
                self.output.extend(os.read(self.master, 16384))


@contextmanager
def terminal_screen(command, cwd, environment, rows=40, columns=140):
    master, slave = pty.openpty()
    try:
        with os.fdopen(slave, "r+b", buffering=0) as terminal:
            fcntl.ioctl(terminal, termios.TIOCSWINSZ, struct.pack("HHHH", rows, columns, 0, 0))
            proc = subprocess.Popen(command, stdin=terminal, stdout=terminal, stderr=terminal,
                                    cwd=cwd, env={**environment, "TERM":"xterm-256color", "SHELL":"/bin/sh"},
                                    start_new_session=True, preexec_fn=lambda: fcntl.ioctl(0, termios.TIOCSCTTY, 0))
        try:
            yield TerminalScreen(master, rows, columns)
        finally:
            proc.terminate()
            proc.wait(timeout=5)
    finally:
        os.close(master)
