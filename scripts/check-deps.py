#!/usr/bin/env python3
"""Reject workspace dependency edges and PTY crates outside the allowed layout (docs/architecture/workspace.md)."""
import json, subprocess, sys

ALLOWED = {  # crate -> workspace crates it may depend on
    "domain": set(),
    "providers": {"domain"},
    "local": {"protocol"},
    "protocol": {"domain"},
    "config": {"domain", "providers"},
    "vt": set(),
    "sdk": {"local", "domain", "protocol"},
    "holder": {"local", "domain", "protocol", "vt"},
    "daemon": {"providers", "local", "domain", "protocol", "config", "sdk"},
    "tui": {"local", "domain", "protocol", "config", "daemon", "sdk", "vt"},
    "mcp": {"protocol", "sdk"},
    "net": set(),  # async transport island: only the network helper (`netd`) links it
    "netd": {"net", "protocol", "daemon", "domain", "local", "sdk"},  # the network helper binary; the rest are dev-dependencies for its tests
    "cli": {"mcp", "local", "domain", "protocol", "config", "daemon", "holder", "tui", "sdk"},
}
TEST_EDGES = {("cli", "vt")}  # real terminal decoding in CLI end-to-end tests
PTY_CRATES = {"portable-pty", "nix", "libc", "rustix"}  # libc supplies local credentials and configuration file flags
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
        if d["name"].startswith("poimen-") and dep not in ALLOWED[name] and not (d["kind"] == "dev" and (name, dep) in TEST_EDGES):
            errors.append(f"{p['name']} -> {d['name']}: edge not allowed")
        # The gallery uses Linux inotify. Reject process, PTY or other extra features.
        if (name == "tui" and d["name"] == "rustix" and d["target"] == 'cfg(target_os = "linux")'
                and d["features"] == ["fs"] and d["kind"] is None):
            continue
        if d["name"] in PTY_CRATES and name != PTY_OWNER and (name, d["name"]) not in {("local", "libc"), ("config", "libc")}:
            errors.append(f"{p['name']} -> {d['name']}: only poimen-{PTY_OWNER} may depend on PTY or OS process crates")
print("\n".join(errors) or "dependency layout ok")
sys.exit(1 if errors else 0)
