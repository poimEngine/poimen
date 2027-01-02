"""Build or verify one standalone Linux beta from its reviewed Git revision."""
import argparse
import gzip
import io
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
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
    if subprocess.run([sys.executable, "-B", ".github/policy/dependency_exceptions.py"]).returncode:
        raise ValueError("Renew or remove the dependency exceptions listed above before packaging")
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
    epoch = int(output("git", "log", "-1", "--format=%ct"))
    for target in TARGETS:
        package_archive(directory / archive_name(version, target), Path("target") / target / "release",
                        Path("LICENSE"), f"poimen {version} {target} {revision}\n", epoch)
    previous = max(tags, key=lambda tag: beta_key(tag[1:])) if tags else None
    (directory / "release-notes.md").write_text(output("git", "log", "--format=- %s (%h)",
        f"{previous}..HEAD" if previous else "HEAD") + "\n")
    files = {p.name: digest(p) for p in sorted(directory.iterdir())}
    sizes = {p.name: p.stat().st_size for p in sorted(directory.iterdir())}
    manifest = {"version": version, "revision": revision, "targets": list(TARGETS),
                "files": files, "sizes": sizes}
    (directory / "candidate.json").write_text(json.dumps(manifest, indent=2) + "\n")
    (directory / "SHA256SUMS").write_text("".join(f"{digest(p)}  {p.name}\n"
        for p in sorted(directory.iterdir())))
    verify(directory, revision)


def verify(directory, revision):
    manifest = json.loads((directory / "candidate.json").read_text())
    version = manifest["version"]
    beta_key(version)
    if manifest["revision"] != revision or manifest.get("targets") != list(TARGETS):
        raise ValueError("Wrong revision or targets")
    if set(manifest["files"]) != expected_files(version):
        raise ValueError("Unexpected release file set")
    for name, expected in manifest["files"].items():
        if digest(directory / name) != expected:
            raise ValueError(f"Digest mismatch for {name}")
        if (directory / name).stat().st_size != manifest["sizes"][name]:
            raise ValueError(f"Size mismatch for {name}")
    for target in TARGETS:
        verify_archive(directory / archive_name(version, target), version, target, revision)


def archive_name(version, target):
    return f"poimen-{version}-{target}.tar.gz"


def expected_files(version):
    return {archive_name(version, t) for t in TARGETS} | {"sbom.cdx.json", "release-notes.md"}


ENTRIES = ("BUILD", "LICENSE", "poimen", "poimen-net")


def package_archive(archive, binaries, license_file, build_line, epoch):
    """Write a byte-for-byte reproducible archive: fixed order, owner, modes and times."""
    contents = {"BUILD": (build_line.encode(), 0o644), "LICENSE": (license_file.read_bytes(), 0o644)}
    for name in ("poimen", "poimen-net"):
        contents[name] = ((binaries / name).read_bytes(), 0o755)
    with open(archive, "wb") as raw, gzip.GzipFile(fileobj=raw, mode="wb", mtime=epoch, filename="") as gz:
        with tarfile.open(fileobj=gz, mode="w", format=tarfile.PAX_FORMAT) as tar:
            for name in ENTRIES:
                data, mode = contents[name]
                info = tarfile.TarInfo(name)
                info.size, info.mode, info.mtime = len(data), mode, epoch
                tar.addfile(info, io.BytesIO(data))


def is_static_elf(path):
    """True when a 64-bit little-endian ELF has no program interpreter (PT_INTERP)."""
    data = path.read_bytes()
    if data[:6] != b"\x7fELF\x02\x01":
        raise ValueError(f"{path.name} is not a 64-bit little-endian ELF")
    phoff = int.from_bytes(data[32:40], "little")
    phentsize = int.from_bytes(data[54:56], "little")
    phnum = int.from_bytes(data[56:58], "little")
    return all(int.from_bytes(data[phoff + i * phentsize:phoff + i * phentsize + 4], "little") != 3
               for i in range(phnum))


def verify_archive(archive, version, target, revision):
    with tempfile.TemporaryDirectory() as tmp:
        with tarfile.open(archive) as tar:
            entries = tar.getmembers()
            if sorted(t.name for t in entries) != list(ENTRIES) or not all(t.isfile() for t in entries):
                raise ValueError("Invalid archive contents")
            tar.extractall(tmp, filter="data")
        if (Path(tmp) / "BUILD").read_text() != f"poimen {version} {target} {revision}\n":
            raise ValueError("BUILD does not name this version, target and revision")
        if target.endswith("-musl") and not all(is_static_elf(Path(tmp) / n) for n in ("poimen", "poimen-net")):
            raise ValueError("The musl binaries must be statically linked")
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
