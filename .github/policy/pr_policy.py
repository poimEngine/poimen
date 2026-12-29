"""Validate the title, target and release notes of a Poimen pull request."""
import json
import os
from pathlib import Path
import re
import subprocess

TYPES = {
    "feature": "✨ Feature",
    "fix": "🐛 Fix",
    "test": "🧪 Test",
    "ci": "⚙️ CI",
    "docs": "📚 Docs",
    "maintenance": "🔧 Maintenance",
    "release": "🚀 Release",
    "hotfix": "🚑 Hotfix"
}

def classify(title):
    for kind, prefix in TYPES.items():
        if title.startswith(prefix + ": ") and title[len(prefix) + 2:].strip():
            return kind
    raise ValueError("Use the icon, English type and short summary from docs/development/branches.md.")

def check_notes(body):
    body = re.sub(r"<!--.*?-->", "", body, flags=re.S)
    changes = []
    for section in ("Features", "Fixes"):
        parts = re.split(r"^##[ \t]+" + section + r"[ \t]*$", body.replace("\r", ""), flags=re.M)
        if len(parts) != 2:
            raise ValueError(f"Include exactly one ## {section} section.")
        section_text = re.split(r"^#{1,2}\s", parts[1], maxsplit=1, flags=re.M)[0]
        bullets = re.findall(r"^[-*] +(.+?)\s*$", section_text, re.M)
        if not bullets or any(b.strip().lower() in ("todo", "tbd", "...") or b.strip().startswith("<") for b in bullets):
            raise ValueError(f"List shipped changes under {section}, or use '- None'.")
        changes.extend(b for b in bullets if b.strip().lower() != "none")
    if not changes:
        raise ValueError("Describe at least one change reaching production.")

def validate(pr):
    kind = classify(pr["title"])
    target = pr["base"]["ref"]
    if target == "main":
        expected = pr["head"]["ref"].split("/", 1)[0]
        if kind not in ("release", "hotfix") or kind != expected:
            raise ValueError("Use a matching release/* or hotfix/* branch and title for main.")
        check_notes(pr.get("body") or "")
    elif target == "staging":
        if kind == "release":
            raise ValueError("A release PR targets main.")
        def history(*args):
            return subprocess.check_output(["git", "rev-list", *args], text=True).splitlines()
        main = set(history("refs/remotes/origin/main"))
        staging = set(history("--first-parent", pr["base"]["sha"]))
        for commit in history("--first-parent", pr["head"]["sha"]):
            if commit in main:
                return
            if commit in staging:
                break
        raise ValueError("Start the topic branch from main. Merge staging as a second parent to resolve conflicts.")
    else:
        raise ValueError("Open development PRs against staging and promotions against main.")

if __name__ == "__main__":
    try:
        validate(json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_text())["pull_request"])
    except ValueError as error:
        raise SystemExit(str(error))
