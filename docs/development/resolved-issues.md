# Issues resolved by a pull request

For every development PR to `staging` and every promotion or hotfix to `main`,
write **Closes #N** on a plain line in the description. Replace N with an
actual issue number from this repository. Use one line per issue, up to ten
distinct issues. Place the lines anywhere outside examples, lists, quotes,
HTML, comments and code. Keep prose, evidence and release notes in their own
paragraphs. Do not leave the template placeholder in the description.

Link dependencies with ordinary references. Reserve the closing keyword for
work fully delivered by this PR. Avoid alternative closing keywords, extra
sidebar links and closing instructions in titles or commits. A reviewer
must compare each issue's acceptance checks with the diff and evidence.
Development needs open issues. A promotion may repeat completed issues.
Keep all existing title, branch history, Features, Fixes, Product candidate,
test and independent review requirements.

## Verification and recovery

The **Resolved issue references** check reads current metadata and compares
the head, base branch and description with the PR event. It checks GitHub's
rendered paragraphs against the raw lines and looks up each local issue.
Editing the description triggers another run. Wait for the current run
before merging. Forks use the same check without access to write permissions.

Use a merge commit, as required by the branch flow. GitHub can close linked
issues on the default branch. The **Complete issues from merged PR** job on
each staging or main push verifies the exact merge SHA, both parents, target
and merged PR through GitHub. It revalidates the full list and completes
remaining open issues. It never runs on PR closure without a merge.
A later description edit or a deliberate reopen requires manual inspection.
If an API call fails, inspect the original merge and rerun that push job.
Already completed issues are skipped. A retry cannot roll back an earlier
successful write.

Run `python3 -B -m unittest discover -s .github/policy` and
`actionlint .github/workflows/resolved-issues.yml` from the repository root.
The workflow loads the helper from the base commit by Git blob ID. For bases
without the file, including the first rollout, it uses the pinned blob in
the workflow. Update that pin with `git hash-object .github/policy/resolved_issues.py`
when changing the policy. Review workflow and helper changes together.
