#!/usr/bin/env bash
# Build local GNU and musl archives the way the release packages them, then run smoke.py
# in clean Ubuntu (GNU) and Alpine (musl) containers. Needs Docker; no Cargo inside the tests.
# The archives carry a placeholder LICENSE: real candidates still need the distribution license.
# Pass existing archives to skip the build: run.sh poimen-*-gnu.tar.gz poimen-*-musl.tar.gz
set -euo pipefail
repo=$(cd "$(dirname "$0")/../../.." && pwd)
out="$repo/target/smoke"
toolchain=$(sed -n 's/^channel = "\(.*\)"/\1/p' "$repo/rust-toolchain.toml")
uid="$(id -u):$(id -g)"

build() { # image target dir setup
  docker run --rm --user "$uid" -e HOME=/tmp -e CARGO_HOME=/src/target/smoke-cargo \
    -e CARGO_TARGET_DIR="/src/target/$3" -v "$repo:/src" -w /src "$1" \
    sh -c "$4 cargo build --locked --release --target $2 -p poimen-cli -p poimen-netd"
}

if [ $# -eq 0 ]; then
  mkdir -p "$out"
  build "rust:$toolchain" x86_64-unknown-linux-gnu smoke-gnu ""
  # Alpine needs a C toolchain for bundled SQLite; install it as root once, then build as the user.
  docker build -q -t poimen-smoke-musl - >/dev/null <<DOCKER
FROM rust:$toolchain-alpine
RUN apk add --no-cache build-base cmake perl linux-headers
DOCKER
  build poimen-smoke-musl x86_64-unknown-linux-musl smoke-musl ""
  rev=$(git -C "$repo" rev-parse HEAD)
  version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$repo/Cargo.toml" | head -1)
  python3 -B - "$repo" "$out" "$rev" "$version" <<'PY'
import importlib.util, pathlib, sys
repo, out, rev, version = sys.argv[1:]
spec = importlib.util.spec_from_file_location("candidate", f"{repo}/scripts/release/candidate.py")
candidate = importlib.util.module_from_spec(spec); spec.loader.exec_module(candidate)
license = pathlib.Path(out, "LICENSE.placeholder")
license.write_text("Placeholder for the local smoke test. Not a distribution license.\n")
for target, kind in (("x86_64-unknown-linux-gnu", "gnu"), ("x86_64-unknown-linux-musl", "musl")):
    candidate.package_archive(pathlib.Path(out, candidate.archive_name(version, target)),
                              pathlib.Path(repo, "target", f"smoke-{kind}", target, "release"),
                              license, f"poimen {version} {target} {rev}\n", 0)
PY
  (cd "$out" && sha256sum poimen-*.tar.gz > SHA256SUMS)
  set -- "$out"/poimen-*-gnu.tar.gz "$out"/poimen-*-musl.tar.gz
fi

for archive in "$@"; do
  dir=$(cd "$(dirname "$archive")" && pwd)
  case "$archive" in
    *-musl.tar.gz) image=alpine:3.23 setup="apk add --no-cache python3 >/dev/null" ;;
    *) image=ubuntu:24.04 setup="apt-get update -qq && apt-get install -y -qq --no-install-recommends python3 >/dev/null" ;;
  esac
  sums=()
  [ -f "$dir/SHA256SUMS" ] && sums=(--sums /archives/SHA256SUMS)
  docker run --rm -v "$dir:/archives:ro" -v "$repo/tests:/tests:ro" "$image" sh -c \
    "$setup && python3 -B /tests/release/install/smoke.py /archives/$(basename "$archive") \
     --fake-agent /tests/fixtures/fake-agent/acp ${sums[*]}"
done
