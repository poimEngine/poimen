"""Check live PR metadata and complete local issues for a verified branch merge."""
from datetime import datetime
from html.parser import HTMLParser
import json
import os
from pathlib import Path
import re
import subprocess


LINE = re.compile(r"Closes #([1-9][0-9]{0,9})")
# Reject other GitHub closing forms even alongside a valid line. Ordinary
# references, release headings and prose such as "fixes a regression" are fine.
DIRECTIVE = re.compile(
    r"\b(?:close[sd]?|fix(?:es|ed)?|resolve[sd]?)\b"
    r"[\s:*_`~>\[()\\-]*(?:#|[\w.-]+/[\w.-]+#|https?://|GH-[0-9])", re.I
)
PULL = """
  number state baseRefName headRefOid mergedAt lastEditedAt body bodyHTML
  repository { nameWithOwner }
  mergeCommit { oid }
  closingIssuesReferences(first:11, userLinkedOnly:false) {
    totalCount nodes { number repository { nameWithOwner } }
  }
"""


class Paragraphs(HTMLParser):
    """Read top-level paragraph text only, never examples in code, lists or quotes."""
    def __init__(self):
        super().__init__()
        self.stack = []
        self.text = []

    def handle_starttag(self, tag, attrs):
        if tag == "br":
            self.text.append("\n")
        elif tag not in ("hr", "img", "input", "wbr", "source", "area", "col", "track"):
            self.stack.append(tag)

    def handle_endtag(self, tag):
        if tag in self.stack:
            while self.stack.pop() != tag:
                pass
        if tag == "p":
            self.text.append("\n")

    def handle_data(self, data):
        if self.stack in (["p"], ["p", "a"], ["p", "span"]):
            self.text.append(data)


def references(pr, repo):
    body = pr["body"].replace("\r\n", "\n")
    numbers = []
    remaining = []
    for line in body.split("\n"):
        hit = LINE.fullmatch(line)
        if hit:
            numbers.append(int(hit[1]))
        else:
            remaining.append(line)
    if not 1 <= len(numbers) <= 10 or len(set(numbers)) != len(numbers):
        raise ValueError("Use one to ten distinct 'Closes #N' lines for local issues.")
    if DIRECTIVE.search("\n".join(remaining)):
        raise ValueError("Remove malformed, quoted, hidden or external closing directives.")
    rendered = Paragraphs()
    rendered.feed(pr["bodyHTML"])
    rendered.close()
    visible = [int(m[1]) for line in "".join(rendered.text).splitlines()
               if (m := LINE.fullmatch(line))]
    if numbers != visible:
        raise ValueError("Use plain closing lines outside examples, code, comments and quotes.")
    linked = pr["closingIssuesReferences"]
    if linked["totalCount"] != len(linked["nodes"]) or any(
        item["repository"]["nameWithOwner"] != repo or item["number"] not in numbers
        for item in linked["nodes"]
    ):
        raise ValueError("Remove extra GitHub closing links from this PR.")
    return numbers


def graphql(query, **variables):
    result = subprocess.run(
        ["gh", "api", "graphql", "--input", "-"],
        input=json.dumps({"query": query, "variables": variables}),
        text=True, capture_output=True, timeout=30,
    )
    if result.returncode or (response := json.loads(result.stdout)).get("errors"):
        raise ValueError("GitHub API request failed. Verify access and retry.")
    return response["data"]


def read(repo, fields, **variables):
    owner, name = repo.split("/")
    # Only internal field selections are interpolated. Metadata is always data.
    query = 'query($owner:String!, $name:String!, $key:' + (
        'GitObjectID!' if isinstance(variables["key"], str) else 'Int!'
    ) + '){ repository(owner:$owner,name:$name){' + fields + '} }'
    return graphql(query, owner=owner, name=name, **variables)["repository"]


def merged_pr(repo, event):
    ref = event["ref"]
    if ref not in ("refs/heads/staging", "refs/heads/main") or any(
        event[key] for key in ("created", "deleted", "forced")
    ):
        raise ValueError("Unexpected branch update.")
    sha = event["after"]
    commit = read(repo, """
        object(oid:$key) { ... on Commit {
          oid parents(first:2) { totalCount nodes { oid } }
          associatedPullRequests(first:10) { nodes { """ + PULL + """ } }
        } }
    """, key=sha)["object"]
    candidates = [pr for pr in commit["associatedPullRequests"]["nodes"]
                  if pr["state"] == "MERGED" and pr["mergedAt"]
                  and pr["repository"]["nameWithOwner"] == repo
                  and "refs/heads/" + pr["baseRefName"] == ref
                  and pr["mergeCommit"] and pr["mergeCommit"]["oid"] == sha]
    if commit["oid"] != sha or len(candidates) != 1:
        raise ValueError("Expected one merged PR for this exact repository, branch and push.")
    pr = candidates[0]
    parents = commit["parents"]
    if parents["totalCount"] != 2 or [p["oid"] for p in parents["nodes"]] != [
        event["before"], pr["headRefOid"]
    ]:
        raise ValueError("Expected a merge commit with the prior base and PR head as parents.")
    if pr["lastEditedAt"] and datetime.fromisoformat(pr["lastEditedAt"]) >= datetime.fromisoformat(pr["mergedAt"]):
        raise ValueError("PR edited at or after merge. Inspect the original description manually.")
    return pr


def open_pr(repo, event):
    snapshot = event["pull_request"]
    pr = read(repo, "pullRequest(number:$key) {" + PULL + "}", key=event["number"])["pullRequest"]
    if (pr["state"] != "OPEN" or pr["number"] != event["number"]
            or pr["repository"]["nameWithOwner"] != repo
            or pr["baseRefName"] not in ("staging", "main")
            or pr["baseRefName"] != snapshot["base"]["ref"]
            or pr["headRefOid"] != snapshot["head"]["sha"]
            or pr["body"] != (snapshot["body"] or "")):
        raise ValueError("Stale PR event. Check the latest description, head and target.")
    return pr


def issue(repo, number):
    item = read(repo, """
        issue(number:$key) {
          id number state stateReason repository { nameWithOwner }
          timelineItems(last:1,itemTypes:[REOPENED_EVENT]) {
            nodes { ... on ReopenedEvent { createdAt } }
          }
        }
    """, key=number)["issue"]
    if not item or item["number"] != number or item["repository"]["nameWithOwner"] != repo:
        raise ValueError(f"#{number} must be an issue in this repository, not a PR or transfer.")
    if item["state"] not in ("OPEN", "CLOSED") or (
        item["state"] == "CLOSED" and item["stateReason"] in ("NOT_PLANNED", "DUPLICATE")
    ):
        raise ValueError(f"#{number} is not an active or completed issue.")
    return item


def run(kind, repo, event):
    if event["repository"]["full_name"] != repo:
        raise ValueError("Repository mismatch.")
    if kind == "pull_request":
        pr = open_pr(repo, event)
    elif kind == "push":
        pr = merged_pr(repo, event)
    else:
        raise ValueError("Unsupported event.")
    # Resolve the entire set before any write. GitHub's issue field excludes PRs.
    issues = [issue(repo, n) for n in references(pr, repo)]
    if kind == "pull_request":
        if pr["baseRefName"] == "staging" and any(i["state"] != "OPEN" for i in issues):
            raise ValueError("Development PRs must resolve open issues.")
        if open_pr(repo, event) != pr:
            raise ValueError("PR changed during validation.")
        print(f"Verified {len(issues)} issue(s) for PR #{pr['number']}.")
        return

    for original in issues:
        number = original["number"]
        if original["state"] == "CLOSED":
            print(f"#{number} already closed.")
            continue
        current = issue(repo, number)
        if current["id"] != original["id"] or current["state"] != "OPEN":
            raise ValueError(f"#{number} changed during verification. Retry the merge run.")
        if any(datetime.fromisoformat(node["createdAt"]) >= datetime.fromisoformat(pr["mergedAt"])
               for node in current["timelineItems"]["nodes"]):
            raise ValueError(f"#{number} was reopened after merge. Leave it for manual review.")
        result = graphql("""
            mutation($id:ID!) {
              closeIssue(input:{issueId:$id, stateReason:COMPLETED}) {
                issue { id state }
              }
            }
        """, id=current["id"])["closeIssue"]["issue"]
        if result != {"id": current["id"], "state": "CLOSED"}:
            raise ValueError(f"Could not confirm closure for #{number}.")
        print(f"Closed #{number} via merged PR #{pr['number']}.")


if __name__ == "__main__":
    try:
        run(os.environ["GITHUB_EVENT_NAME"], os.environ["GITHUB_REPOSITORY"],
            json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_text()))
    except ValueError as error:
        raise SystemExit(str(error))
