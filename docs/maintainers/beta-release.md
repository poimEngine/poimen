# Standalone beta release

Release operates on an exact reviewed source revision. Set the workspace version to an increasing SemVer beta, add the approved distribution license and its LICENSE file, and merge the candidate into staging. Run the target, dependency and lifecycle checks on that revision. Open a release branch and merge the approved PR into main with a merge commit.

In GitHub Actions select Standalone core beta on main and supply the full SHA. Leave publication off for a rehearsal. Each run builds one archive per Linux target once (`x86_64-unknown-linux-gnu` and the statically linked `x86_64-unknown-linux-musl`), records the dependency inventory, checksums and release notes, and verifies the installed bytes on a separate Linux job. To publish, request the publish option and have a second maintainer approve the beta-release environment. The publisher verifies the promoted tree against the tested commit, attests the archives and uploads them as a prerelease. Verify the downloaded files against the recorded checksums. Record the run URL, commit and archive digests. Each archive holds `poimen`, `poimen-net`, `LICENSE` and a `BUILD` line with version, target and commit; the manifest records the digest and size of every file. The archives are packed reproducibly (fixed order, owner, modes and the commit time), so two builds of the same binaries give the same bytes; what can still vary is the compiled binaries themselves, which depend on the pinned toolchain and the build path. The musl binaries must be statically linked or verification fails.

A core archive does not certify the desktop product. Production qualification and its separate release record belong to poimen-dist. With no previously published beta, perform rollback in an isolated install using two test candidates before the first public promotion. Later rollbacks reinstall the previous verified archive. Preserve release tags and audit history.

## Install smoke test (#52)

The `install-smoke` job installs each archive in a clean container, Ubuntu 24.04 for GNU and Alpine 3.23 for musl, with no Cargo checkout. `tests/release/install/smoke.py` uses only the Python standard library. It checks the digest in `SHA256SUMS`, the x86-64 architecture, `ldd` for GNU and static linking for musl, and `poimen --version` against `BUILD`. It then exercises these steps:

- the TUI at 80×24 in a real PTY;
- a local shell (`start`, `list`, `inspect`, `stop`);
- a turn of the offline fake ACP provider, cancelled with `thread stop`;
- a daemon killed with `SIGKILL` while a holder keeps its shell, then found again by the next daemon;
- a clean uninstall.

The test fails on a missing dynamic library, the wrong architecture or digest, a missing archive entry, or any process left under the install. Publication waits for this job.

The provider runs in a holder, like a terminal, and lives until its thread is closed. Quitting the TUI detaches, so the shell it opened keeps running until it is stopped.

To run it locally with Docker:

```sh
tests/release/install/run.sh                                   # build both targets in Docker and test them
tests/release/install/run.sh poimen-*-gnu.tar.gz poimen-*-musl.tar.gz   # test existing archives
```

Without arguments, the script builds the binaries in `rust:<toolchain>` and `rust:<toolchain>-alpine`. It packs them with `candidate.package_archive`, the same function as the release, using a placeholder `LICENSE`. Those archives are for this test only. A real candidate still needs the distribution license.
