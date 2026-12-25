---
name: forgetrain
description: Queue coding tasks for autonomous agents with ForgeTrain, which runs each task in an isolated git worktree, validates it and integrates passing work into a reviewed candidate branch. Use when the user wants to delegate several independent changes, run agents in parallel/background, or asks about ForgeTrain tasks, trains or its dashboard.
---

# ForgeTrain

ForgeTrain is a local server that executes coding tasks with an agent CLI (Claude Code, Codex, Gemini
CLI, Antigravity CLI, Grok Build, OpenCode, GitHub Copilot CLI or a custom one), one git worktree per task, validates each result with the project's test commands and merges
passing tasks into a candidate branch (`forgetrain/train-*`). It modifies the target branch only when
`integration.land` is `push` or `pr` (see Results); the default is `manual`.

## 1. Make sure it is installed

Run `forgetrain --version`. If the command is missing, install it:

- Linux: `curl -fsSL https://github.com/Edoldin/ForgeTrain/releases/latest/download/install.sh | sh`
- Windows (PowerShell): `irm https://github.com/Edoldin/ForgeTrain/releases/latest/download/install.ps1 | iex`

Ask the user before installing software.

## 2. Initialize the repository (once)

From the repository root:

```sh
forgetrain init      # writes ForgeTrain.toml, auto-detects the test command
                     # ask the user how to land; --land manual|push|pr (default manual without a terminal)
forgetrain doctor    # must report "Everything looks good"
```

Review `ForgeTrain.toml` with the user. These settings decide whether agent work is accepted:
- `[validation].task`: fast checks for every task. `[validation].train`: the full suite, run once per batch.
- `[project].base`: usually `origin/main`, so tasks start from up-to-date code.
- `[agent].permissions`: `edit` (files only), `auto` (may run tests and tools) or `full`.

## 3. Prefer the MCP tools

If the `forgetrain_*` tools are available, use them. Otherwise suggest registering the MCP server:

```sh
claude mcp add forgetrain -- forgetrain mcp
```

Tools: `forgetrain_status`, `forgetrain_add_task`, `forgetrain_list_tasks`, `forgetrain_show_task`,
`forgetrain_task_diff` (what a task changed; `path` for one file),
`forgetrain_task_action` (ready, backlog, retry, retry-keep-branch, retry-fresh, retry-dependency, reintegrate, budget with `max_budget_usd`, message with `message` (to the agent of a running task, only what the user wants told), cancel, resolve, edit with `title`/`description`, execution-local/cloud/auto), `forgetrain_split_task`,
`forgetrain_import_tickets`, `forgetrain_list_trains`, `forgetrain_start_server`.

`retry` picks what fits the failure (re-validate without an agent, keep the branch or start fresh) and
answers `chosen: ...`. Tasks say why they are not running (`waiting_reason`; `blocked` ones list
`blocked_by`) and, when failed, `failure` (kind, one-line cause, end of the failing check, recommended
action). `forgetrain_status` lists `paused` with the time each pause ends. Added tasks are queued unless
`ready` is false.

## 4. CLI equivalents

```sh
forgetrain task add "Title" -d "Self-contained description with acceptance criteria"  # queued; --backlog holds it
forgetrain serve --detach      # scheduler + dashboard in the background (joins the running server if any;
                               # without a terminal plain `serve` detaches too, --foreground keeps it attached)
forgetrain open                # dashboard in the browser
forgetrain status
forgetrain task show <id>      # history and last error
forgetrain task log <id>       # full agent + validation log
forgetrain task retry <id> [--keep-branch|--fresh]   # without a flag: whatever fits the failure
forgetrain task resolve <id> --reason "..."   # Close as not needed: the task needs no change
forgetrain trains              # integration results and candidate branches
forgetrain train --drop <id>   # discard a candidate the user will not merge
forgetrain sync                # mark landed tasks as landed (`merged`) and land waiting trains
forgetrain stop                # stop serving this repository; --all stops the server
forgetrain projects            # repositories served by the running server
forgetrain remote enable       # remote access from a shell: --tailscale|--all, --restart (user's decision)
forgetrain token show          # prints the secret token and a login QR: only the user should run it
forgetrain account list        # agent accounts and how much weekly usage each has left
forgetrain account add NAME --provider claude   # then: forgetrain account login NAME
                               # providers: claude, codex, antigravity (agy), gemini, grok, copilot
forgetrain provider list       # agent CLIs (opencode has free models, no account needed)
forgetrain provider install opencode
forgetrain update --check      # newer release? without --check: install it (the server restarts)
forgetrain github status       # GitHub link, needed for issues and pull requests
```

## In the ForgeTrain chat

When these tools are present (`artifact_write`, `forgetrain_create_tasks`...), you are answering in a ForgeTrain
chat conversation:

- Put documents, plans, specs, HTML previews, Mermaid/SVG diagrams and longer snippets in artifacts
  (`artifact_write`, kind `markdown|plan|spec|html|mermaid|svg|code`); writing the same title adds a version, so
  pass the whole content. `artifact_read` reads them. HTML previews run no script and load nothing external.
- Every tool that changes the project only **proposes** an action. Say what you proposed and that the user has to
  confirm it; never report it as done until it is listed as applied.
- To turn a plan into work, call `forgetrain_create_tasks` once: an `epic`, `tasks` with a `key` each and
  `depends_on` naming those keys, and `artifact` naming the plan.
- `forgetrain_change_settings` (`{"changes": {"table.key": value}}`) and `forgetrain_start_train` are proposals
  too. To put an artifact in the repository, the user presses **Save to repo**.

## GitHub

If a GitHub feature fails with "GitHub is not linked", ask the user to link it: *GitHub* in the dashboard's
Settings tab, `forgetrain github login` (they enter a one-time code in the browser) or
`forgetrain github token` (they provide the token; never ask them to paste it into the chat).

## Logging accounts in

If an account `needs login`, the user can do it from any device: *Settings* tab, *Agent accounts*, *Log in
through the web* (claude, codex, grok, antigravity, copilot). `forgetrain account login NAME` does it in a terminal
on the server. Logins and API keys are the user's: never ask them to paste codes, tokens or keys into the
chat. Gemini CLI no longer serves free personal Google accounts; use the `antigravity` provider.

## Remote access

To use ForgeTrain from a phone or another computer, the user does it in the dashboard's Settings tab,
*Remote access*: generate a token, choose where to listen (this computer, all interfaces, Tailscale or
custom) and *Restart server* (running tasks are requeued). Nothing to put in `.bashrc` or the config: the CLI
reads the stored token by itself. On a headless server the user can run `forgetrain remote enable` and
`forgetrain token show|rotate` instead. Exposing the server and rotating the token are the user's decisions; never
read the token file or ask them to paste the token into the chat.

## Automatic model choice

With `agent.model = "auto"` ForgeTrain picks each task's model from its complexity (simple | standard | hard),
the usage left and earlier failures; the task's `--model` and `[[agent.route]]` rules still win. If you know a
task is harder or easier than it reads, set it with `forgetrain task edit ID --complexity hard` (MCP: action
`edit`, `complexity`). A ready hard task showing `waits for quota` starts when the account's usage resets; do
not downgrade it without asking. `forgetrain doctor` shows success and cost per complexity and model.

## Settings

The dashboard's Settings tab (`#options`) manages agent accounts and CLIs, GitHub, updates, connectors (GitHub
issues import, with a Test button) and the project and server settings (check lists, target branch, prompt
instructions, `[[agent.route]]` rules...), which it writes to `ForgeTrain.toml`. Ask the user before changing settings, installing
agent CLIs or updating ForgeTrain (an update restarts the server and requeues running tasks).

## Tickets

If `[[connectors]]` are configured, tasks can come from the tracker: `forgetrain import` (or the
`forgetrain_import_tickets` MCP tool), and progress is reported back automatically. The `github` connector
imports sub-issues and issue checklists as epics. To connect a new
tracker, copy `examples/connectors/template_connector.py` (protocol in `docs/connectors.md`) and check it
with `forgetrain connector test -- python3 my_connector.py`.

## Writing good tasks

- One reviewable change per task. Tasks run in parallel: when one needs another's change, say so with
  `--depends-on ID` (MCP `depends_on`). Group the parts of a large piece of work under an epic with
  `--parent ID` (`parent_id`); the epic itself is never run, and its status follows its subtasks. Add
  the epic with `--backlog` (`ready: false`), so nothing runs it before it has subtasks.
- To break a large task into subtasks automatically: `forgetrain task split <id>` (MCP
  `forgetrain_split_task`). A read-only agent creates them in the backlog (`--ready` queues them).
- The agent only sees the title and description: include file paths, expected behaviour and how to verify it.
- The scheduler (`scheduler.avoid_overlap`) holds tasks expected to touch the same files as running or
  unlanded work (up to `scheduler.overlap_max_wait_minutes`), so name the file paths in the description. A task that still conflicts in a train is deferred to a later
  train (conflict with the same batch) or rejected and requeued: an agent first repairs only the conflict
  markers (`integration.conflict_repair`, then once more with a stronger model), else the task's work is
  ported to the current code (`integration.conflict_retries`).

## Local or cloud

Tasks run on this computer unless `agent.default_execution = "cloud"` (Claude Code on the web or Codex
cloud; needs a GitHub remote, and `agent.cloud_environment` for Codex). Set `execution` (`--execution`,
MCP `execution`) to `local` for a task that needs this machine (local binaries or game files, Windows,
GPU or other hardware, local MCP tools, files outside the repository, local services or credentials), or
`cloud` to send one there; leave it out to let ForgeTrain classify it. `forgetrain doctor` says whether
the cloud is usable; otherwise tasks run locally with a `cloud_fallback` event. Cancelling a cloud task
only stops waiting: neither CLI can cancel the session, and neither reports its cost.

## Results

Use these names when talking to the user (API, `--status` and connector values in code): `completed` =
checked, `integrable` = validated (not landed), `merged` = landed, `no_change` = nothing to do, train
`partial` = passed, N rejected.

- `integrable` (validated, not landed): part of a passing candidate branch. Review/merge that branch (or the PR, when `create_pr = true`).
  Later trains stack on an unmerged candidate, so merging the newest candidate merges the whole stack.
  With `[integration] land = "push"` (fast-forward the target, never forced) or `"pr"` (pull request,
  optionally `auto_merge = true`) ForgeTrain lands it itself: the train shows `landing`, then `landed`.
  `push_candidates = true` (formerly `push`) alone only pushes the candidate branches; it never updates the target branch.
- `merged` (landed): its changes are in the target branch.
- `no_change` (nothing to do): the agent found nothing to do (e.g. already solved on the base); `last_error` holds its reason.
  Not retried. Tasks that ask to "check first whether it is already solved" end this way instead of failing.
- `failed`: see `last_error` and the log; retry, rewrite, or close it (`task cancel`, or `task resolve` when
  the change turned out to be unnecessary).
