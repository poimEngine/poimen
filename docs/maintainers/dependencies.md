# Dependency review for the beta

The **Rust dependency policy** check runs on pull requests to `staging` and `main` and on every push to `staging`. It installs cargo-deny 0.22.2 from the release archive, verifies the archive's SHA-256, and runs these steps in order:

1. **Fetch RustSec advisory database.** If this step fails, the advisory data is missing. It is not a vulnerability: rerun the job. `deny.toml` also rejects a database older than seven days (`maximum-db-staleness`), so a stale local copy fails the check and never passes silently.
2. **Check advisories, sources and licenses** against the committed lockfile (`--locked --offline`).
3. **Check exception owners, expiry and the offline license fixture.** `.github/policy/fixtures/deny/` holds a crate with a `GPL-3.0-only` dependency. The real `deny.toml` must reject it without network access.

To reproduce the check locally:

```sh
cargo deny fetch db
cargo deny --locked --offline check advisories sources licenses
REQUIRE_CARGO_DENY=1 python3 -B -m unittest discover -s .github/policy -p test_dependency_exceptions.py
```

## Exceptions

Each license exception and each ignored advisory in `deny.toml` needs an entry in `.github/policy/dependency-exceptions.toml` with the crate and license, or the advisory ID, plus a reason, an owner and an `expires` date. `python3 -B .github/policy/dependency_exceptions.py` fails in these cases:

- an exception has no entry;
- an entry is missing its owner, reason or date;
- the date has passed;
- an entry is left over after its exception was removed.

The check runs in the dependency policy and in `scripts/release/candidate.py`. An expired exception therefore blocks both pull requests and packaging.

| Crate | Exception | Owner | Expires |
|---|---|---|---|
| `async_io_stream@0.3.3` | Unlicense | Rivaldito | 2027-06-30 |
| `pharos@0.5.3` | Unlicense | Rivaldito | 2027-06-30 |
| `ws_stream_wasm@0.7.5` | Unlicense | Rivaldito | 2027-06-30 |

All three are transitive WebAssembly dependencies of the iroh browser transport. To renew an exception, change `expires` in a reviewed pull request and say what was checked. To drop one, remove it from `deny.toml` and from the registry in the same change. There is no advisory exception for the SQLite update.

Review any new dependency license against the distribution policy before expanding the allowed set.

## Distribution license

The workspace still declares `LicenseRef-Pending`. `scripts/release/candidate.py` refuses to package while it does, or while `LICENSE` is missing. The maintainers must choose the product license and add its text before the first candidate.
