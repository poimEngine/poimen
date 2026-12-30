"""Exercise the Actions entry point against in-memory GitHub responses."""
from copy import deepcopy
from pathlib import Path
import json
import os
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import resolved_issues as policy


REPO = "poimEngine/project"
BODY = "Why this matters. Related #50.\r\n\r\nCloses #2\r\nCloses #3\r\n\r\n## Fixes\r\n- None"
HTML = ('<p dir="auto">Why this matters. Related #50.</p>\n'
        '<p dir="auto"><span class="issue-keyword">Closes</span> <a href="/issues/2">#2</a><br>\n'
        'Closes <a href="/issues/3">#3</a></p><h2>Fixes</h2><ul><li>None</li></ul>')


class IssuePolicy(unittest.TestCase):
    def setUp(self):
        self.pr = dict(number=8, body=BODY, bodyHTML=HTML, state="OPEN",
                       repository=dict(nameWithOwner=REPO), headRefOid="head", baseRefName="staging",
                       mergedAt=None, lastEditedAt=None, mergeCommit=None,
                       closingIssuesReferences=dict(totalCount=0, nodes=[]))
        self.event = dict(repository=dict(full_name=REPO), number=8,
                          pull_request=dict(body=BODY, base=dict(ref="staging"),
                                            head=dict(sha="head", repo=dict(full_name="fork/project"))))
        self.issues = {i: dict(id=str(i), number=i, state="OPEN", stateReason=None,
                               repository=dict(nameWithOwner=REPO), timelineItems=dict(nodes=[]))
                       for i in (2, 3)}
        self.closed = []
        mock = patch.object(policy, "graphql", side_effect=self.api)
        self.graphql = mock.start()
        self.addCleanup(mock.stop)

    def api(self, query, **args):
        if "mutation" in query:
            self.assertIn("closeIssue", query)
            item = self.issues[int(args["id"])]
            self.assertEqual(item["state"], "OPEN")
            self.closed.append(item["number"])
            item.update(state="CLOSED", stateReason="COMPLETED")
            return dict(closeIssue=dict(issue=dict(id=item["id"], state="CLOSED")))
        self.assertEqual(args["owner"] + "/" + args["name"], REPO)
        if "associatedPullRequests" in query:
            return dict(repository=dict(object=deepcopy(self.commit)))
        if "pullRequest(" in query:
            return dict(repository=dict(pullRequest=deepcopy(self.pr)))
        self.assertIn("issue(number:", query)
        return dict(repository=dict(issue=deepcopy(self.issues.get(args["key"]))))

    def merge(self, base="staging"):
        self.pr.update(state="MERGED", mergedAt="2026-01-01T10:00:00Z",
                       mergeCommit=dict(oid="merge"), baseRefName=base)
        self.commit = dict(oid="merge", associatedPullRequests=dict(nodes=[self.pr]),
                           parents=dict(totalCount=2, nodes=[dict(oid="old"), dict(oid="head")]))
        self.push = dict(repository=dict(full_name=REPO), before="old", after="merge",
                         ref="refs/heads/" + base, forced=False, created=False, deleted=False)

    def validate(self):
        policy.run("pull_request", REPO, self.event)
        self.assertEqual(self.closed, [])

    def complete(self):
        policy.run("push", REPO, self.push)

    def test_fork_multiple_prose_release_notes(self):
        self.validate()
        self.pr["baseRefName"] = self.event["pull_request"]["base"]["ref"] = "main"
        self.issues[2].update(state="CLOSED", stateReason="COMPLETED")
        self.validate()

    def test_no_missing_malformed_or_multiple_syntaxes(self):
        for body in ("", "#2", "Closes #", "Closes #0", "Closes #01", "closes #2",
                     "Closes #2, #3", "Closes #2\nCloses #2", "Closes #2 trailing",
                     "Closes #2\nFixes: other/repo#7", "Closes #2\n<!-- RESOLVED #3 -->",
                     "Closes #2\nCloses https://github.com/other/repo/issues/7",
                     "Closes #2\n> Closes #3", "Closes #2\nCloses #-3",
                     "Closes #2\nCloses #3; echo fail", "Closes #2\n\nFIXES:\n#3",
                     "\n".join(f"Closes #{i}" for i in range(1, 12))):
            with self.subTest(body=body), self.assertRaises(ValueError):
                policy.references(dict(self.pr, body=body, bodyHTML="<p>Closes #2</p>"), REPO)

    def test_examples_cannot_add_closures(self):
        for start, end, html in [
            ("~~~", "~~~", "<pre><code>Closes #3</code></pre>"),
            ("```md", "```", "<pre><code>Closes #3</code></pre>"),
            ("<!--", "-->", ""), ("<details>", "</details>", "<details><p>Closes #3</p></details>"),
            ("<blockquote>", "</blockquote>", "<blockquote><p>Closes #3</p></blockquote>"),
        ]:
            with self.subTest(start=start), self.assertRaises(ValueError):
                policy.references(dict(self.pr, body=f"Closes #2\n\n{start}\nCloses #3\n{end}",
                                       bodyHTML="<p>Closes #2</p>" + html), REPO)

    def test_native_links_must_match(self):
        self.pr["closingIssuesReferences"] = dict(totalCount=1, nodes=[
            dict(number=2, repository=dict(nameWithOwner="other/repo"))])
        with self.assertRaises(ValueError):
            self.validate()

    def test_edited_and_stale_events(self):
        for key, value in (("body", "Closes #3"), ("headRefOid", "new"), ("state", "CLOSED"),
                           ("baseRefName", "main"), ("number", 9)):
            with self.subTest(key=key), patch.dict(self.pr, {key: value}), self.assertRaises(ValueError):
                self.validate()
        self.pr.update(body="Closes #3", bodyHTML="<p>Closes #3</p>")
        self.event["pull_request"]["body"] = "Closes #3"
        self.validate()

    def test_completed_only_for_promotion(self):
        self.issues[2].update(state="CLOSED", stateReason="COMPLETED")
        with self.assertRaises(ValueError):
            self.validate()
        self.issues[2].update(stateReason="NOT_PLANNED")
        self.merge("main")
        with self.assertRaises(ValueError):
            self.complete()
        self.assertEqual(self.closed, [])

    def test_non_default_merge_then_replay(self):
        self.merge("main")
        self.complete()
        self.complete()
        self.assertEqual(self.closed, [2, 3])

    def test_native_closure_and_earlier_edit(self):
        self.merge()
        self.pr["lastEditedAt"] = "2026-01-01T09:59:59Z"
        self.issues[3].update(state="CLOSED", stateReason="COMPLETED")
        self.complete()
        self.assertEqual(self.closed, [2])

    def test_missing_pr_transferred_or_api_failure_before_first_write(self):
        self.merge()
        for invalid in (None, dict(self.issues[3], number=4),
                        dict(self.issues[3], repository=dict(nameWithOwner="other/project"))):
            with patch.dict(self.issues, {3: invalid}), self.assertRaises(ValueError):
                self.complete()
        self.graphql.side_effect = RuntimeError("unavailable")
        with self.assertRaises(RuntimeError):
            self.complete()
        self.assertEqual(self.closed, [])

    def test_unmerged_stale_unrelated_or_edited(self):
        self.merge()
        for key, value in (("state", "CLOSED"), ("mergedAt", None), ("baseRefName", "main"),
                           ("mergeCommit", dict(oid="old")), ("headRefOid", "other"),
                           ("repository", dict(nameWithOwner="foreign/project")),
                           ("lastEditedAt", self.pr["mergedAt"]), ("lastEditedAt", "2026-01-02T00:00:00Z")):
            with self.subTest(key=key), patch.dict(self.pr, {key: value}), self.assertRaises(ValueError):
                self.complete()
        for key, value in (("forced", True), ("ref", "refs/heads/topic"), ("before", "other")):
            with patch.dict(self.push, {key: value}), self.assertRaises(ValueError):
                self.complete()
        self.commit["associatedPullRequests"]["nodes"] = []
        with self.assertRaises(ValueError):
            self.complete()
        self.assertEqual(self.closed, [])

    def test_retry_after_partial_api_failure(self):
        self.merge()

        def fail_second(query, **args):
            if args.get("id") == "3":
                raise ValueError("GitHub temporarily unavailable")
            return self.api(query, **args)

        self.graphql.side_effect = fail_second
        with self.assertRaises(ValueError):
            self.complete()
        self.assertEqual(self.closed, [2])
        self.graphql.side_effect = self.api
        self.complete()
        self.assertEqual(self.closed, [2, 3])

    def test_reopened_after_merge(self):
        self.merge()
        self.issues[2]["timelineItems"]["nodes"].append(dict(createdAt="2026-01-02T00:00:00Z"))
        with self.assertRaises(ValueError):
            self.complete()
        self.assertEqual(self.closed, [])

    def test_workflow_trust_and_pin(self):
        directory = Path(__file__).resolve().parent
        workflow = (directory.parent / "workflows/resolved-issues.yml").read_text()
        blob = subprocess.check_output(["git", "hash-object", directory / "resolved_issues.py"], text=True)
        self.assertIn("BOOTSTRAP: " + blob, workflow)
        selector = workflow.split('          case ', 1)[1].split("esac", 1)[0]
        self.event.update(action="synchronize", before="previous-head")
        self.event["pull_request"]["base"]["sha"] = "base"
        with tempfile.NamedTemporaryFile(mode="w") as fixture:
            json.dump(self.event, fixture)
            fixture.flush()
            actual = subprocess.check_output(
                ["bash", "-ec", "case " + selector + 'esac; echo "$PRIOR"'],
                env=dict(os.environ, GITHUB_EVENT_NAME="pull_request", GITHUB_EVENT_PATH=fixture.name),
                text=True)
        self.assertEqual(actual.strip(), "base")
        self.assertNotIn("pull_request_target", workflow)
        self.assertNotIn("actions/checkout", workflow)
        self.assertEqual(workflow.count("issues: write"), 1)
        self.assertNotIn(": write", workflow.split("  complete:")[0])
