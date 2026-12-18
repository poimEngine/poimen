#!/usr/bin/env python3
"""Reject workspace dependency edges and PTY crates outside the allowed layout (docs/architecture/workspace.md)."""
import json, subprocess, sys

ALLOWED = {  # crate -> workspace crates it may depend on
    "domain": set(),
    "protocol": {"domain"},
    "config": {"domain"},
    "vt": set(),
    "sdk": {"domain", "protocol"},
    "holder": {"domain", "protocol", "vt"},
    "daemon": {"domain", "protocol", "config", "sdk"},
    "tui": {"domain", "protocol", "config", "daemon", "sdk"},
    "cli": {"domain", "protocol", "config", "daemon", "holder", "tui", "sdk"},
}
PTY_CRATES = {"portable-pty", "nix", "libc", "rustix"}  # only the holder may use these
PTY_OWNER = "holder"

meta = json.loads(subprocess.check_output(["cargo", "metadata", "--locked", "--format-version", "1"]))
errors = []
for p in meta["packages"]:
    if not p["name"].startswith("poimen-") or p["source"] is not None:
        continue
    name = p["name"].removeprefix("poimen-")
    if name not in ALLOWED:
        errors.append(f"{p['name']}: not in the allowed layout; add it to scripts/check-deps.py and the docs")
        continue
    for d in p["dependencies"]:
        dep = d["name"].removeprefix("poimen-")
        if d["name"].startswith("poimen-") and dep not in ALLOWED[name]:
            errors.append(f"{p['name']} -> {d['name']}: edge not allowed")
        if d["name"] in PTY_CRATES and name != PTY_OWNER:
            errors.append(f"{p['name']} -> {d['name']}: only poimen-{PTY_OWNER} may depend on PTY or OS process crates")
print("\n".join(errors) or "dependency layout ok")
sys.exit(1 if errors else 0)
