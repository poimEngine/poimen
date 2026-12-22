#!/usr/bin/env python3
"""Offline managed agent. The only route to a result is the operator's answer."""
import json
import os
from pathlib import Path
import subprocess as sp
import time
import uuid

home = Path(os.environ["HOME"])
workspace = os.environ["POIMEN_WORKSPACE_ID"]


def run(*args, ok=True, data=""):
    p = sp.run([os.environ["TEST_BINARY"], *args], input=data, text=True,
               capture_output=True, timeout=6)
    if ok != (p.returncode == 0):
        raise RuntimeError([args, p.returncode, p.stdout, p.stderr])
    return json.loads(p.stdout if ok else p.stderr)


def main():
    key = str(uuid.uuid4())
    key = key[:14] + "7" + key[15:]
    ask = ("work", "ask", "--request-id", key, "--", "Which baseline?")
    receipt = run(*ask)
    assert receipt == run(*ask)
    assert key == receipt["question_uid"]
    run("work", "ask", "--", "Second?", ok=False)
    run("pattern", "submit", data="{}", ok=False)
    run("work", "answer", workspace, key, "--", "self-answer", ok=False)
    (home / "asked").write_text(key)
    for _ in range(50):
        try:
            q = run("work", "question", workspace, key, "--wait-ms", "1200")["question"]
        except RuntimeError:
            # There can be a short window without a daemon during rediscovery.
            time.sleep(.1)
            continue
        if q["phase"] == "satisfied":
            run("pattern", "submit", data=json.dumps({"baseline": q["answer"]}))
            return
        assert q["phase"] == "waiting"
        time.sleep(.1)
    raise TimeoutError("no answer")


try:
    main()
except Exception as error:
    (home / "failed").write_text(repr(error))
    raise
