"""Build or verify one standalone Linux beta from its reviewed Git revision."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import tarfile
import tempfile
import tomllib

BETA = re.compile(r"(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)-beta\.([1-9]\d*)", re.ASCII)
# The musl archive is statically linked and runs on any x86-64 Linux.
TARGETS = ("x86_64-unknown-linux-gnu", "x86_64-unknown-linux-musl")


def beta_key(value):
    match = BETA.fullmatch(value)
    if not match:
        raise ValueError(f"Invalid beta version {value}")
    return tuple(map(int, match.groups()))


def output(*args):
    return subprocess.check_output(args, text=True).strip()


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def build(directory):
    package = tomllib.loads(Path("Cargo.toml").read_text())["workspace"]["package"]
    version = package["version"]
    key = beta_key(version)
    if package["license"] == "LicenseRef-Pending" or not Path("LICENSE").is_file():
        raise ValueError("Choose the distribution license and add LICENSE before packaging")
    tags = [v for v in output("git", "tag", "-l", "v*-beta.*").splitlines() if BETA.fullmatch(v[1:])]
    if any(beta_key(tag[1:]) >= key for tag in tags):
        raise ValueError("The candidate must advance the published beta version")
    revision = output("git", "rev-parse", "HEAD")
    targets = [arg for target in TARGETS for arg in ("--target", target)]
    subprocess.run(["cargo", "build", "--locked", "--release", *targets,
                    "-p", "poimen-cli", "-p", "poimen-netd"], check=True)
    graph = json.loads(output("cargo", "metadata", "--locked", "--format-version", "1"))
    directory.mkdir()
    packages = [{"type": "library", "name": p["name"], "version": p["version"],
                 "bom-ref": p["id"]} for p in graph["packages"]]
    sbom = {"bomFormat": "CycloneDX", "specVersion": "1.5", "version": 1,
            "components": packages, "dependencies": [
                {"ref": n["id"], "dependsOn": sorted(set(n["dependencies"]))}
                for n in graph["resolve"]["nodes"]]}
    (directory / "sbom.cdx.json").write_text(json.dumps(sbom, indent=2) + "\n")
    for target in TARGETS:
        with tarfile.open(directory / archive_name(version, target), "w:gz") as tar:
            for name in ("poimen", "poimen-net"):
                tar.add(Path("target") / target / "release" / name, arcname=name)
            tar.add("LICENSE", arcname="LICENSE")
    previous = max(tags, key=lambda tag: beta_key(tag[1:])) if tags else None
    (directory / "release-notes.md").write_text(output("git", "log", "--format=- %s (%h)",
        f"{previous}..HEAD" if previous else "HEAD") + "\n")
    files = {p.name: digest(p) for p in sorted(directory.iterdir())}
    manifest = {"version": version, "revision": revision, "targets": list(TARGETS), "files": files}
    (directory / "candidate.json").write_text(json.dumps(manifest, indent=2) + "\n")
    (directory / "SHA256SUMS").write_text("".join(f"{digest(p)}  {p.name}\n"
        for p in sorted(directory.iterdir())))
    verify(directory, revision)


def verify(directory, revision):
    manifest = json.loads((directory / "candidate.json").read_text())
    version = manifest["version"]
    beta_key(version)
    if manifest["revision"] != revision or manifest["targets"] != list(TARGETS):
        raise ValueError("Wrong revision or targets")
    if set(manifest["files"]) != expected_files(version):
        raise ValueError("Unexpected release file set")
    for name, expected in manifest["files"].items():
        if digest(directory / name) != expected:
            raise ValueError(f"Digest mismatch for {name}")
    for target in TARGETS:
        verify_archive(directory / archive_name(version, target), version)


def archive_name(version, target):
    return f"poimen-{version}-{target}.tar.gz"


def expected_files(version):
    return {archive_name(version, t) for t in TARGETS} | {"sbom.cdx.json", "release-notes.md"}


def verify_archive(archive, version):
    with tempfile.TemporaryDirectory() as tmp:
        with tarfile.open(archive) as tar:
            entries = tar.getmembers()
            if sorted(t.name for t in entries) != ["LICENSE", "poimen", "poimen-net"] or not all(t.isfile() for t in entries):
                raise ValueError("Invalid archive contents")
            tar.extractall(tmp, filter="data")
        binary = str(Path(tmp) / "poimen")
        if output(binary, "--version") != f"poimen {version}":
            raise ValueError("Installed CLI version mismatch")
        env = dict(os.environ, HOME=tmp, XDG_STATE_HOME=tmp, XDG_CONFIG_HOME=tmp)
        subprocess.run([binary, "mesh", "id"], env=env, timeout=15, check=True, stdout=subprocess.DEVNULL)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("command", choices=["build", "verify"])
    parser.add_argument("directory", type=Path)
    parser.add_argument("--revision")
    args = parser.parse_args()
    if args.command == "build":
        build(args.directory)
    else:
        verify(args.directory, args.revision)
