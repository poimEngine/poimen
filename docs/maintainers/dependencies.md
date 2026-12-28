# Dependency review for the beta

The pull request check reads the committed lockfile and fetches RustSec data. A failure to update the database requires a retry with a fresh advisory database. Review any new dependency license against the distribution policy before expanding the allowed set. Record advisory exceptions in a reviewed change with a reason, owner and expiry. The workspace still declares `LicenseRef-Pending`. Candidate publication must wait for the maintainers to choose the product license and include its text.

The proposed baseline limits Unlicense to the three exact WebAssembly dependency versions listed in deny.toml. Review those entries before merging the policy. There is no advisory exception for the SQLite update.
