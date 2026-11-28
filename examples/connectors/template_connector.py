#!/usr/bin/env python3
"""ForgeTrain connector template (protocol 1). Copy this file and replace the three marked
functions with calls to your tracker (Jira, Linear, Redmine, an internal API...).

As shipped it is fully working against a local JSON file, so you can try the whole flow first:

    # ForgeTrain.toml
    [[connectors]]
    name = "mytracker"
    command = ["python3", "examples/connectors/template_connector.py"]
    import_as = "ready"
    options = { file = "tickets.json" }

    # tickets.json
    [{"id": "T-1", "title": "Add a --json flag", "body": "Details...", "status": "open"}]

Check it with:   forgetrain connector test mytracker

Protocol summary (full spec: docs/connectors.md):
  * ForgeTrain runs the command once per request, writes ONE JSON object to stdin, and reads ONE
    JSON object from stdout. Anything printed to stderr is only used for error messages.
  * Every request has: protocol (1), op, name (connector name), repo (repository path) and
    options (the `options` table from ForgeTrain.toml).
  * Errors: print {"error": "message"} (exit code 0 or not, both are fine).
  * Requests with "dry_run": true must validate their input and change nothing.

Only the Python standard library is used, so it runs anywhere Python 3.8+ does (Linux, Windows).
"""

import json
import os
import sys

PROTOCOL = 1


# --------------------------------------------------------------------------- replace these

def fetch_tickets(options, repo):
    """Return the tickets ForgeTrain should turn into tasks.

    Each ticket: {"id": str, "title": str, "body": str, "url": str | None, "labels": [str],
    "created_at": "RFC 3339 date" | None, "parent": str | None}.
    "parent" (optional) is the id of the epic ticket this one is part of: ForgeTrain imports it as a
    subtask, and the epic is never handed to an agent itself.
    Return only tickets that are ready for an agent (e.g. filtered by label or status): ForgeTrain
    never imports the same id twice, so returning old tickets again is harmless.
    """
    store = _load(options, repo)
    return [
        {
            "id": str(t["id"]),
            "title": t["title"],
            "body": t.get("body", ""),
            "url": t.get("url"),
            "labels": t.get("labels", []),
            "created_at": t.get("created_at"),  # optional (RFC 3339): imports go oldest first
            "parent": t.get("parent"),  # optional: id of the epic ticket
        }
        for t in store["tickets"]
        if t.get("status", "open") == "open"
    ]


def report_progress(options, repo, ticket, event, message, task, dry_run):
    """React to a task event: comment on the ticket, move it on a board, close it...

    event is one of: started, completed, integrable, merged, failed, cancelled.
    message is a ready-to-post human sentence; task has id, title, status, branch, attempts,
    last_error and train. ticket.parent, if present, is the id of the epic ticket. Raise an exception to report an error (ForgeTrain retries later).
    """
    store = _load(options, repo)
    match = [t for t in store["tickets"] if str(t["id"]) == str(ticket["id"])]
    if not match:
        raise ValueError("unknown ticket %s" % ticket["id"])
    if dry_run:
        return
    t = match[0]
    t.setdefault("history", []).append(
        {"event": event, "message": message, "task": task.get("id"), "parent": ticket.get("parent")})
    if event == "merged":
        t["status"] = "done"
    _save(options, repo, store)


def open_review(options, repo, request):
    """Optional: open a pull/merge request for a validated candidate branch (integration.delivery).

    request has branch, base, remote, title, body, train and tasks (each with its ticket, if any).
    The branch is already pushed to `remote`. Return the review URL (or None).
    Delete this function and "deliver" from capabilities() if your connector only handles tickets.
    """
    if request.get("dry_run"):
        return None
    store = _load(options, repo)
    url = "file://%s#%s" % (options.get("file", "tickets.json"), request["branch"])
    store["deliveries"].append({"branch": request["branch"], "base": request["base"], "title": request["title"],
                                "tickets": [t["ticket"]["id"] for t in request["tasks"] if t.get("ticket")]})
    _save(options, repo, store)
    return url


def capabilities():
    return ["list", "update", "deliver"]


# --------------------------------------------------------------------------- local JSON storage

def _path(options, repo):
    p = options.get("file", "tickets.json")
    return p if os.path.isabs(p) else os.path.join(repo, p)


def _load(options, repo):
    path = _path(options, repo)
    if not os.path.exists(path):
        raise FileNotFoundError("tickets file %s not found" % path)
    with open(path, encoding="utf-8") as f:
        data = json.load(f)
    if isinstance(data, list):  # a plain list of tickets is accepted too
        data = {"tickets": data}
    data.setdefault("tickets", [])
    data.setdefault("deliveries", [])
    return data


def _save(options, repo, data):
    path = _path(options, repo)
    tmp = path + ".tmp"
    with open(tmp, "w", encoding="utf-8") as f:
        json.dump(data, f, indent=2)
    os.replace(tmp, path)


# --------------------------------------------------------------------------- protocol plumbing

def handle(req):
    op = req.get("op")
    options = req.get("options") or {}
    repo = req.get("repo") or "."
    if op == "capabilities":
        return {"protocol": PROTOCOL, "ops": capabilities()}
    if op == "list":
        return {"tickets": fetch_tickets(options, repo)}
    if op == "update":
        report_progress(options, repo, req["ticket"], req["event"], req.get("message", ""),
                        req.get("task") or {}, bool(req.get("dry_run")))
        return {"ok": True}
    if op == "deliver":
        return {"url": open_review(options, repo, req)}
    raise ValueError("unsupported op %r" % op)


def main():
    try:
        req = json.loads(sys.stdin.read())
        if req.get("protocol") != PROTOCOL:
            raise ValueError("unsupported protocol %r" % req.get("protocol"))
        resp = handle(req)
    except Exception as e:  # report every failure as a protocol error
        resp = {"error": "%s: %s" % (type(e).__name__, e)}
    sys.stdout.write(json.dumps(resp))
    sys.stdout.write("\n")


if __name__ == "__main__":
    main()
