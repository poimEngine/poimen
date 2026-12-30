# Supported toolchain and targets

- **Rust:** `rust-toolchain.toml` pins the development toolchain (1.96.1). The workspace declares the same minor version as its minimum supported Rust (`rust-version = "1.96"` in `Cargo.toml`), so Cargo refuses an older compiler with a clear error. CI's `checks` job fails if the two drift apart. Raise both together in one reviewed change.
- **Targets:** `Linux targets` (`.github/workflows/targets.yml`) builds the shipped binaries for `x86_64-unknown-linux-gnu` and `x86_64-unknown-linux-musl` and runs `poimen --version` on each. Job names stay `Linux build (<target>)` when the matrix grows.
- **Features:** the same workflow tests `poimen-net` with no default features and with `iroh`.
- **macOS arm64:** CI runs the whole workspace there too, as a non-required job.
