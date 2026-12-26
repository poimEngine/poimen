"""tap.py LOG COMMAND...: run it and note each line, with who said it, in LOG."""
import subprocess
import sys
import threading

log = open(sys.argv[1], "ab", buffering=0)
child = subprocess.Popen(sys.argv[2:], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)


def carry(who, source, target):
    for line in iter(source.readline, b""):
        log.write(who + line)
        target.write(line)
        target.flush()
    target.close()


threading.Thread(target=carry, args=(b"poimen ", sys.stdin.buffer, child.stdin), daemon=True).start()
carry(b"agent ", child.stdout, sys.stdout.buffer)
sys.exit(child.wait())
