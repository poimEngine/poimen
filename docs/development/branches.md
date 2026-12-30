# Branches and pull requests

Identify each [resolved issue](resolved-issues.md) on a plain `Closes #N` line in the description of every development and promotion PR.

`main` is the production baseline. Start each topic from the current `origin/main`, even when GitHub opens the repository on `staging`. Target `staging` when opening the PR.

```sh
git fetch origin
git switch -c feature/session-search origin/main
git push -u origin HEAD
gh pr create --base staging --title '✨ Feature: Search saved sessions'
```

Use a short English title that names the outcome. Choose one type and its icon. On public repositories the trusted classifier reads open PR metadata after branch validation, on daily reconciliation or on manual dispatch. The label workflow maintains one type and one target label while preserving team labels.

| Title prefix | Label | When to use it |
| --- | --- | --- |
| ✨ Feature: | `type: feature` | User-facing capability |
| 🐛 Fix: | `type: fix` | Correct existing behavior |
| 🧪 Test: | `type: test` | Tests or benchmark coverage |
| ⚙️ CI: | `type: ci` | Build, verification or delivery |
| 📚 Docs: | `type: docs` | Documentation or design decisions |
| 🔧 Maintenance: | `type: maintenance` | Dependency updates or internal upkeep |
| 🚀 Release: | `type: release` | Promote a tested staging revision |
| 🚑 Hotfix: | `type: hotfix` | Urgent correction to a shipped beta |

A topic can merge the latest `origin/staging` as a second parent to resolve an integration conflict. The branch check follows its first parents to the first production or staging integration commit. Git records ancestry, so two branches created at the same commit are indistinguishable. Use a merge commit for integration to preserve the commits tested. A developer reviews production promotions independently of the author and the most recent pusher.

## Qualify a release

1. Review the tests on the actual staging merge SHA. Each push runs the repository suite. A red staging run blocks promotion. Private dependency tests need the read-only policy credential and an environment restricted to protected staging. Publishing remains a separate action.
2. Create `release/<version>` at the tested staging SHA. For an urgent correction use `hotfix/<name>` based on the released beta and include the current main tip. Merge the correction into staging, then create the hotfix promotion branch at the resulting green staging commit so the evidence identifies the exact revision.
3. Open the PR against `main` with a matching title. List each feature and fix in English under the two headings below. Put `- None` in an empty section. Include maintenance or delivery improvements in the appropriate section. Link the relevant PRs and staging run so a reviewer can compare the summary with the actual delta against main.
4. For core, Lowmem and desktop, add `Product candidate: <full distribution SHA>` on its own line. Distribution uses its promotion head. Qualify the exact component tuple with the installed product before approval.
5. Merge the reviewed promotion, then synchronize the production history back into staging through a PR. Keep beta tags immutable. Roll back with a reviewed revert through the same flow.

```markdown
## Features
- Search saved sessions by project (#123).

## Fixes
- Preserve terminal scroll position after reconnecting (#124).
```
