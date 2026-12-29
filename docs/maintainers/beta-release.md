# Standalone beta release

Release operates on an exact reviewed source revision. Set the workspace version to an increasing SemVer beta, add the approved distribution license and its LICENSE file, and merge the candidate into staging. Run the target, dependency and lifecycle checks on that revision. Open a release branch and merge the approved PR into main with a merge commit.

In GitHub Actions select Standalone core beta on main and supply the full SHA. Leave publication off for a rehearsal. Each run builds the archive once, records the dependency inventory, checksums and release notes, and verifies the installed bytes on a separate Linux job. To publish, request the publish option and have a second maintainer approve the beta-release environment. The publisher verifies the promoted tree against the tested commit, attests the archive and uploads it as a prerelease. Verify the downloaded files against the recorded checksums. Record the run URL, commit and archive digest.

A core archive does not certify the desktop product. Production qualification and its separate release record belong to poimen-dist. With no previously published beta, perform rollback in an isolated install using two test candidates before the first public promotion. Later rollbacks reinstall the previous verified archive. Preserve release tags and audit history.
