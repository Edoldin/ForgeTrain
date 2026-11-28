#!/usr/bin/env python3
"""ForgeTrain connector for Jira Cloud (protocol 1). Example: adapt it to your workflow, then run
`forgetrain connector test jira` against your instance before enabling it.

Credentials come from the environment, never from ForgeTrain.toml:
    JIRA_URL        https://your-company.atlassian.net
    JIRA_EMAIL      you@your-company.com
    JIRA_API_TOKEN  https://id.atlassian.com/manage-profile/security/api-tokens

    # ForgeTrain.toml
    [[connectors]]
    name = "jira"
    command = ["python3", "examples/connectors/jira_connector.py"]
    import_as = "backlog"
    report = ["started", "integrable", "merged", "failed"]
    [connectors.options]
    jql = "project = IMP AND labels = agent AND statusCategory = 'To Do'"
    max_results = 50
    transitions = { started = "In Progress", integrable = "In Review", merged = "Done" }

On Windows use command = ["python", "examples/connectors/jira_connector.py"] (or "py").
Standard library only. Uses the Jira Cloud REST API v3 (/rest/api/3/search/jql, issue comments and
transitions).
"""

import base64
import json
import os
import re
import sys
import urllib.error
import urllib.request

PROTOCOL = 1
KEY = re.compile(r"^[A-Z][A-Z0-9_]+-\d+$")


class Jira:
    def __init__(self, options):
        self.base = (options.get("url") or os.environ.get("JIRA_URL", "")).rstrip("/")
        email = os.environ.get("JIRA_EMAIL", "")
        token = os.environ.get("JIRA_API_TOKEN", "")
        if not (self.base and email and token):
            raise RuntimeError("set JIRA_URL, JIRA_EMAIL and JIRA_API_TOKEN in the environment")
        self.auth = "Basic " + base64.b64encode(("%s:%s" % (email, token)).encode()).decode()

    def request(self, method, path, body=None):
        data = json.dumps(body).encode() if body is not None else None
        req = urllib.request.Request(self.base + path, data=data, method=method)
        req.add_header("Authorization", self.auth)
        req.add_header("Accept", "application/json")
        if data is not None:
            req.add_header("Content-Type", "application/json")
        try:
            with urllib.request.urlopen(req, timeout=60) as r:
                text = r.read().decode() or "{}"
                return json.loads(text)
        except urllib.error.HTTPError as e:
            raise RuntimeError("Jira %s %s -> HTTP %s: %s" % (method, path, e.code, e.read().decode()[:300]))


def adf_to_text(node):
    """Flatten Atlassian Document Format (issue descriptions) to plain text."""
    if node is None:
        return ""
    if isinstance(node, str):
        return node
    if node.get("type") == "text":
        return node.get("text", "")
    parts = [adf_to_text(c) for c in node.get("content", [])]
    sep = "\n" if node.get("type") in ("doc", "bulletList", "orderedList") else ""
    text = sep.join(parts)
    if node.get("type") in ("paragraph", "heading", "listItem", "codeBlock"):
        text += "\n"
    return text


def adf(text):
    return {"type": "doc", "version": 1,
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": text}]}]}


def list_tickets(options):
    jql = options.get("jql")
    if not jql:
        raise ValueError("options.jql is required")
    jira = Jira(options)
    body = {"jql": jql, "maxResults": int(options.get("max_results", 50)),
            "fields": ["summary", "description", "labels"]}
    found = jira.request("POST", "/rest/api/3/search/jql", body)
    return [
        {
            "id": issue["key"],
            "title": issue["fields"].get("summary") or issue["key"],
            "body": adf_to_text(issue["fields"].get("description")).strip(),
            "url": "%s/browse/%s" % (jira.base, issue["key"]),
            "labels": issue["fields"].get("labels") or [],
        }
        for issue in found.get("issues", [])
    ]


def update(options, ticket, event, message, dry_run):
    key = str(ticket["id"])
    if not KEY.match(key):
        raise ValueError("%r is not a Jira issue key" % key)
    jira = Jira(options)
    if dry_run:
        jira.request("GET", "/rest/api/3/issue/%s?fields=summary" % key)  # read-only existence check
        return
    # Resolve the transition first: if it is not available, fail before posting anything, so a
    # retried report does not leave duplicate comments.
    transition = None
    wanted = (options.get("transitions") or {}).get(event)
    if wanted:
        available = jira.request("GET", "/rest/api/3/issue/%s/transitions" % key).get("transitions", [])
        match = [t for t in available if t["name"].lower() == wanted.lower()]
        if not match:
            names = ", ".join(t["name"] for t in available) or "none"
            raise RuntimeError("transition %r not available for %s (available: %s)" % (wanted, key, names))
        transition = match[0]["id"]
    jira.request("POST", "/rest/api/3/issue/%s/comment" % key, {"body": adf(message)})
    if transition:
        jira.request("POST", "/rest/api/3/issue/%s/transitions" % key, {"transition": {"id": transition}})


def handle(req):
    op = req.get("op")
    options = req.get("options") or {}
    if op == "capabilities":
        return {"protocol": PROTOCOL, "ops": ["list", "update"]}
    if op == "list":
        return {"tickets": list_tickets(options)}
    if op == "update":
        update(options, req["ticket"], req["event"], req.get("message", ""), bool(req.get("dry_run")))
        return {"ok": True}
    raise ValueError("unsupported op %r" % op)


def main():
    try:
        req = json.loads(sys.stdin.read())
        if req.get("protocol") != PROTOCOL:
            raise ValueError("unsupported protocol %r" % req.get("protocol"))
        resp = handle(req)
    except Exception as e:
        resp = {"error": "%s: %s" % (type(e).__name__, e)}
    sys.stdout.write(json.dumps(resp) + "\n")


if __name__ == "__main__":
    main()
