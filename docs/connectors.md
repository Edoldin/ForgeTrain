# ForgeTrain connectors (protocol 1)

Connectors link ForgeTrain to the outside world:

- **Ticket sources** (GitHub Issues, Jira, Linear, GitLab, a folder of files...) provide tickets that
  become tasks, and receive progress reports: started, validated, landed, failed... (event values `integrable`, `merged`)
- **Delivery targets** (GitHub pull requests, GitLab merge requests, Gitea...) open a review for each
  validated candidate branch.

One connector can do both. A connector is **any program** that reads one JSON request on stdin and
writes one JSON response on stdout. You can write it in any language, without rebuilding ForgeTrain, and
it works the same on Linux and Windows.

## Configuration

```toml
[[connectors]]
name = "issues"                    # letters, digits, - and _; stored with every imported task
builtin = "github"                 # built-in connector: "github" or "files"
# command = ["python3", "tools/jira_connector.py"]   # ...or your own program (relative to the repo)
import = true                      # use it as a ticket source (default true)
import_as = "backlog"              # "backlog": review imported tasks first; "ready": run them right away
poll_minutes = 5                   # server: how often to look for new tickets
report = ["started", "completed", "integrable", "merged", "no_change", "failed", "cancelled"]  # events sent back
timeout_seconds = 120              # per request; the process tree is killed after it
priority_labels = ["prio:P0", "prio:P1", "prio:P2"]   # optional: label -> priority (most urgent first)
options = { labels = ["forgetrain"] }   # free-form, passed to the connector verbatim

[integration]
delivery = "issues"                # connector that opens pull/merge requests (implies push)
```

Several `[[connectors]]` tables can be active at once. For example, tickets can come from Jira and from
GitHub while reviews are delivered to GitLab.

Keep secrets such as API tokens in environment variables, not in `ForgeTrain.toml`. Connectors inherit the
environment of the ForgeTrain process.

## Commands

| | |
|---|---|
| `forgetrain import [--connector NAME]` | Import new tickets now (the server also polls every `poll_minutes`) |
| `forgetrain connector list` | Configured connectors, their capabilities and roles |
| `forgetrain connector test NAME` | Check a configured connector against this protocol (dry runs only) |
| `forgetrain connector test [--options JSON] -- CMD...` | Check a program before configuring it |
| `forgetrain connector status` | Pending reports and recent failures |

`forgetrain doctor` also checks every configured connector.

## Protocol

ForgeTrain starts the command once per request, with the repository root as its working directory and
`FORGETRAIN_REPO` set. It writes one JSON object to stdin and closes it. It then reads one JSON object
from stdout. Anything on stderr is only used in error messages.

Every request contains:

| field | |
|---|---|
| `protocol` | `1` |
| `op` | `capabilities`, `list`, `update` or `deliver` |
| `name` | the connector's `name` in `ForgeTrain.toml` |
| `repo` | absolute path of the repository |
| `options` | the connector's `options` table |

**Errors:** respond `{"error": "human readable message"}`. A non-zero exit code without a JSON body is
also treated as an error. Failed reports are retried with exponential backoff (1, 2, 4... minutes, 8
attempts) and never block tasks or trains.

**Dry runs:** `update` and `deliver` requests may contain `"dry_run": true`. The connector must then
validate the request (credentials, ids) and change nothing. `forgetrain connector test` relies on this.

### `capabilities`

```json
{"protocol": 1, "op": "capabilities", ...}
→ {"protocol": 1, "ops": ["list", "update", "deliver"]}
```

List only the operations you implement. `capabilities` must not need network access.

### `list`

Return the tickets that are ready to become tasks.

```json
→ {"tickets": [
    {"id": "123", "title": "Add a --json flag", "body": "Markdown details", "url": "https://...", "labels": ["cli"]}
  ]}
```

`id` (a string or number) and `title` are required. Optional `created_at` (RFC 3339): when every ticket
has it, they are imported oldest first, so the queue follows the order they were filed in. Tasks run in
queue order: by priority first (`priority_labels` of the connector maps ticket labels to priorities,
most urgent first), then by creation. ForgeTrain never imports the same `(connector, id)`
twice, so returning already-imported tickets is harmless. Filter by label, status or query in the
connector, using `options`. The task description is the body plus a `Ticket: <url>` line.

Optional `parent` (a ticket id, string or number): this ticket is part of that one, an *epic*. ForgeTrain
makes its task a subtask of the epic's task, whether the epic is in the same response or was imported
earlier (an unknown parent is ignored). An epic is never run by an agent: its status follows its subtasks.
With `import_as = "ready"`, a new epic becomes ready once its subtasks are linked, so return an epic
together with at least one of them. Relations are applied when either ticket is first imported, so later
changes made in ForgeTrain are kept; a relation that cannot be applied (a cycle, or an epic whose own work
is already under way) is logged as a `link_failed` event.

### `update`

Sent when a task created from one of your tickets reaches an event listed in `report`.

```json
{"op": "update",
 "ticket": {"id": "123", "url": "https://..."},
 "event": "integrable",
 "message": "ForgeTrain: integrated into candidate branch `forgetrain/train-1a2b3c4d` ...",
 "task": {"id": "9f8e7d6c", "title": "...", "status": "integrable", "branch": "forgetrain/task-9f8e7d6c",
          "attempts": 1, "last_error": null, "train": "1a2b3c4d",
          "ticket": {"connector": "issues", "id": "123", "url": "https://..."}},
 "dry_run": false}
→ {"ok": true}
```

| event | when |
|---|---|
| `started` | an agent starts working on the task (each attempt) |
| `completed` | the change passed the task checks |
| `integrable` | it is part of a candidate that passed the train checks |
| `merged` | its changes landed in the target branch |
| `no_change` | nothing to do: the agent found it already solved, or a user resolved it (`task.last_error` holds the reason) |
| `failed` | the attempt failed or a train rejected it (`task.last_error` says why) |
| `cancelled` | the task was cancelled |

A task with subtasks (an epic) is never run; its events follow the status derived from the subtasks:
`started` (work began), `integrable` (all integrated or needing no change), `merged` (all landed or needing
no change), `failed` (blocked by a failed or cancelled subtask) and `cancelled` (the epic was cancelled).
`task.status` then holds the derived status, which can be `blocked`. `task.parent_id` is the ForgeTrain id
of a subtask's epic, or null.

`ticket.parent` (optional) is the ticket id of the task's epic, when it was imported from this connector
too.

With `options = { create_subissues = true }`, adding a subtask without a ticket under an imported epic also
sends the event `split` (regardless of `report`): `ticket` is the epic's, `task` is the new subtask and
includes its `description`. Create a ticket for it and answer
`{"ok": true, "ticket": {"id": "124", "url": "https://..."}}`; the subtask then reports to that ticket.
Connectors without the option never receive it.

`message` is a ready-to-post sentence. Post it as a comment, or use `event` to move the ticket on a
board, close it, add labels...

### `deliver`

Sent after a train passes when this connector is `integration.delivery`. The branch has already been
pushed to `remote`.

```json
{"op": "deliver",
 "branch": "forgetrain/train-1a2b3c4d", "base": "main", "remote": "origin",
 "title": "ForgeTrain train 1a2b3c4d: 2 tasks", "body": "Integration candidate ...",
 "train": {"id": "1a2b3c4d", "parent": null},
 "tasks": [{"id": "9f8e7d6c", "title": "...", "ticket": {"connector": "issues", "id": "123", "url": "..."}}],
 "dry_run": false}
→ {"url": "https://github.com/org/repo/pull/42"}
```

`train.parent` is set when the candidate is stacked on an earlier, unmerged candidate.

## Built-in connectors

### `github`: Issues and pull requests through the GitHub CLI

Uses `gh`, so authentication, GitHub Enterprise and proxies follow your `gh` setup (`gh auth login`) or the
account linked in ForgeTrain (`forgetrain github`, or *GitHub* in the dashboard's ForgeTrain settings).

| option | default | |
|---|---|---|
| `labels` | `[]` | only issues with all these labels |
| `state` | `"open"` | `open`, `closed` or `all` |
| `search` | | GitHub search query, e.g. `"no:assignee sort:created-asc"` |
| `limit` | `50` | |
| `repo` | current repository | `owner/name` |
| `close_on_merged` | `false` | close the issue when the task lands (PRs it delivers already say `Closes #n`) |
| `draft` | `false` | open pull requests as drafts |
| `create_subissues` | `false` | when you add subtasks to an imported issue, create their issues (`Part of #N`) and link them as sub-issues (or as checklist entries where that fails) |

Reports are posted as issue comments.

**Epics.** An issue with GitHub sub-issues, or with checklist lines such as `- [ ] #12` / `- [x] #12` in its
body, is an epic. The listed issues it contains are imported as its subtasks (native sub-issues win over
checklists). An epic none of whose subtasks matches the listing (`labels`, `state`, `limit`...) is not
imported until one does, so that no agent works on an epic. When a subtask lands or needs no change, its box
is ticked in the epic's body and the epic gets a comment. With `close_on_merged`, an epic is closed only
once all its sub-issues and checklist entries are closed.

### `files`: a folder of Markdown tickets

Needs nothing external, which makes it a good way to try the flow or to keep tickets in the repository.

| option | default | |
|---|---|---|
| `dir` | `"tickets"` | folder relative to the repository root |

Each `<dir>/<id>.md` is a ticket: the first `# ` heading is the title and the rest is the body. Progress is
written to `<dir>/.forgetrain-status.json`. When a task lands, its file moves to `<dir>/done/`.

## Writing your own

1. Copy [`examples/connectors/template_connector.py`](../examples/connectors/template_connector.py).
   It is a complete, working connector backed by a local JSON file. Replace `fetch_tickets`,
   `report_progress` and (optionally) `open_review` with calls to your tracker.
   [`jira_connector.py`](../examples/connectors/jira_connector.py) is a real-world example for Jira Cloud.
2. Run `forgetrain connector test -- python3 my_connector.py`, adding `--options '{"key": "value"}'` if
   it needs options, until every line says `ok`.
3. Add a `[[connectors]]` table, then run `forgetrain connector test <name>`, `forgetrain import`, and
   check the result with `forgetrain task list`.

Handy for debugging by hand:

```sh
echo '{"protocol":1,"op":"list","name":"x","repo":".","options":{}}' | python3 my_connector.py
```

Compatibility: protocol 1 only gains optional fields. A breaking change would use `protocol: 2`, and
connectors should reject protocols they do not know.
