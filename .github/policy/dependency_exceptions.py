"""Every exception in deny.toml needs an owner, a reason and an expiry that has not passed."""
from datetime import date
from pathlib import Path
import sys
import tomllib

ROOT = Path(__file__).resolve().parents[2]


def exceptions(deny):
    """(kind, key) pairs: one per license an exception allows, one per ignored advisory."""
    found = set()
    for entry in deny.get("licenses", {}).get("exceptions", []):
        for license in entry["allow"]:
            found.add(("license", f"{entry['crate']} {license}"))
    for entry in deny.get("advisories", {}).get("ignore", []):
        found.add(("advisory", entry if isinstance(entry, str) else entry["id"]))
    return found


def check(deny, registry, today):
    errors = []
    records = {}
    for record in registry.get("exception", []):
        if "advisory" in record:
            key = ("advisory", record["advisory"])
        else:
            key = ("license", f"{record.get('crate')} {record.get('license')}")
        records[key] = record
        missing = [f for f in ("owner", "reason", "expires") if not record.get(f)]
        if missing:
            errors.append(f"{key[1]}: missing {', '.join(missing)}")
        elif not isinstance(record["expires"], date):
            errors.append(f"{key[1]}: expires must be a TOML date")
        elif record["expires"] < today:
            errors.append(f"{key[1]}: expired on {record['expires']}, owner {record['owner']}")
    active = exceptions(deny)
    errors += [f"{key}: {kind} exception in deny.toml has no owner or expiry"
               for kind, key in sorted(active - records.keys())]
    errors += [f"{key}: entry has no matching exception in deny.toml"
               for _, key in sorted(records.keys() - active)]
    return errors


def main(root=ROOT, today=None):
    deny = tomllib.loads((root / "deny.toml").read_text())
    registry = tomllib.loads((root / ".github/policy/dependency-exceptions.toml").read_text())
    errors = check(deny, registry, today or date.today())
    for error in errors:
        print(f"dependency exception: {error}", file=sys.stderr)
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
