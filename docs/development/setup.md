# Development Setup

This guide describes how to set up a clean Linux development environment for Poimen,
using either the Nix flake development shell or standard system packages plus `rustup`.

## Development Toolchain vs. Declared MSRV

Poimen intentionally distinguishes two compiler versions:

| Version | File | Value | Role |
| --- | --- | --- | --- |
| **Development toolchain** | `rust-toolchain.toml` | `1.96.1` (`minimal` profile + `rustfmt`, `clippy`) | Exact compiler, formatter, and linter used in local development and CI for reproducible diagnostics and formatting. |
| **Minimum Supported Rust Version (MSRV)** | `Cargo.toml` (`[workspace.package].rust-version`) | `1.96` | Minimum minor Rust release accepted by Cargo when building Poimen; older compilers fail fast with a clear error. |

CI enforces that the pinned development toolchain matches the declared MSRV minor series
(`docs/development/support.md`). Raise both together in a single reviewed change when
updating the Rust baseline.

---

## Option 1: Reproducible Nix Development Shell (Linux)

Prerequisites: Nix with flakes enabled (`experimental-features = nix-command flakes`).

1. Enter the development shell from the repository root:

   ```bash
   nix develop
   ```

   `flake.nix` reads `rust-toolchain.toml` via `rust-overlay` so `rustc`, `cargo`,
   `rustfmt`, and `clippy` match the pinned `1.96.1` toolchain automatically, together with
   the minimal native build tools (`gcc`, `pkg-config`, `musl`, `git`, `python3`).

   > **Note on `flake.lock`:** Run `nix flake lock` (or `nix flake update`) in an
   > environment with Nix installed when pinning or refreshing flake inputs.

2. Verify the pinned version and locked workspace check:

   ```bash
   rustc --version
   cargo check --workspace --locked
   ```

---

## Option 2: Non-Nix Linux Prerequisites

Install only the native packages needed for the shipped Linux targets
(`x86_64-unknown-linux-gnu` and `x86_64-unknown-linux-musl`) and repository verification scripts:

### Debian / Ubuntu

```bash
sudo apt-get update
sudo apt-get install -y build-essential pkg-config git python3 musl-tools
```

### Fedora / RHEL

```bash
sudo dnf install -y gcc make pkgconf-pkg-config git python3 musl-gcc
```

### Arch Linux

```bash
sudo pacman -S --needed base-devel pkgconf git python musl
```

### Rust toolchain via `rustup`

1. Install `rustup` from [https://rustup.rs](https://rustup.rs).
2. From the repository root, `rustup` automatically activates the exact channel and
   components pinned in `rust-toolchain.toml`:

   ```bash
   rustup show active-toolchain
   rustc --version
   ```

3. (Optional) To cross-build the static `musl` binary tested in CI:

   ```bash
   rustup target add x86_64-unknown-linux-musl
   ```

---

## Fresh-Checkout Verification

Run these commands from the repository root in either environment (`nix develop` or
non-Nix Linux):

```bash
rustc --version
cargo check --workspace --locked
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
python3 scripts/check-deps.py
```
