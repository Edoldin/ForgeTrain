# Changelog

ForgeTrain follows [semantic versioning](https://semver.org). Within 0.x, minor versions may add
configuration keys but existing `ForgeTrain.toml` files keep working.

## Unreleased

- **Helper computers** (`forgetrain helpers invite` here, `forgetrain join` there): other computers of yours run the
  checks you choose (`validation.helper_commands`), without agents or accounts. What fails there is run again here
  before it counts.
- **Overview** of the whole server: what runs and on which computer, what needs you, and the state of every project,
  agent account and computer. The dashboard opens with it (also `GET /api/overview`).
- **What runs, and where**: the overview, the Work tab and the row of each task and train say what is being done, with
  which command or agent, for how long, and on the server, a helper or the cloud (`running` in `GET /api/status`).
- The dashboard separates **ForgeTrain** (overview, projects, *ForgeTrain settings*) from the **project** (work, chat,
  *Project settings*), with links to each section of the settings, which are grouped by subject.
- *ForgeTrain settings* shows CPU, memory and disk of every helper, and what each computer, the server included, was
  used for today and in the last 7 and 30 days.

## 0.4.0 - 2026-12-25

- **New look**: the dashboard opens with a signal board of the line from backlog to landed, with the tasks at
  each station; clicking one lists only its tasks. Tasks show their state as a semaphore, and trains as wagons.
- **Easier from a phone**: navigation and *New task* at the bottom, shorter task cards with the rest under
  *Details*, one-line banners, a full-screen new task form, a folded chat composer, and Back closes dialogs and
  returns to the previous tab. The dashboard can be added to the home screen.
- **Phone notifications** through [ntfy](https://ntfy.sh): failures, work ready to land and paused queues, set up in
  *Settings* and linking to the task. Off by default; works with an ntfy server of your own.
- **Judge of finished work** (`validation.judge`): a read-only agent checks that a task does what was asked before a
  train takes it. It only reports by default, which adds one run per task (at most $0.30); `enforce` has the work
  fixed, and `off` turns it off.
- **Weakened tests** (`validation.test_guard`): work that removes or skips tests, drops assertions or changes the checks
  is pointed out, without spending tokens.
- **Delicate changes** (`validation.risk`): migrations, credentials, authentication, CI, dependencies, the project's checks
  and the like are pointed out on finished work, without spending tokens. By default nothing else changes; with
  `"approve"` such work never lands before you approve it, whatever is automatic.
- **Questions from the agent** (`agent.questions`, on by default): an agent that needs a decision of yours asks instead
  of failing. The task keeps its work, waits for your answer (*Answer* in the dashboard, `forgetrain task answer`) and
  goes on in the same session where the agent CLI can resume one. Your phone is notified.
- **Messages to a working agent**: tell it something while it works (*Message* in the dashboard, `forgetrain task
  message`), without losing its work or an attempt. Claude Code reads it in the middle of its run; other agents
  go on with it in the same session or in their next run.
- Claude Code agents with `permissions = "edit"` (the default) may run the task checks, which ForgeTrain runs on their
  work anyway: they no longer work blind.
- **Rules learned from failures** (`agent.learn_rules`, on by default): reviews and the judge may propose a rule that
  would have prevented a failure, at no extra run. It reaches agents only once you accept it, in the dashboard or with
  `forgetrain rules`.
- **Improve a request first**: a read-only agent proposes a clearer text for a task, with acceptance criteria that can be
  checked and what it assumed. You edit, use or discard it (*Improve* and *Improve it first* in the dashboard,
  `forgetrain task refine`).
- **Processes** (`[[agent.process]]`): draw how a task gets done as a graph of steps (plan, work, checks, reviews that
  run at the same time, your approval), each process with its own agent, model, budget, permissions and instructions.
  What the reviews find goes back to the agent in one go. Tasks choose one by name, by label or by default; without
  processes nothing changes. *Settings > Processes* in the dashboard, `forgetrain processes`.
- **Read and comment on the changes** (*Changes* on a task, or before you approve or land it): see what a task changed file
  by file, also on a phone, tap lines to comment on them and send it all to the agent, which corrects the work before it
  is checked and judged again. Also `forgetrain task diff` and `forgetrain task fix`.
- **Hidden scenarios**: examples of what the finished program must do, which the agent doing the task never sees. Another
  agent tries them on the real program and shows what it saw; what fails goes back to be corrected. Write them, or accept
  those an agent proposes (*Scenarios* on the task, `forgetrain task scenarios`). Without any, nothing changes.
- Tasks that need attention are listed first by default. Stopping a running agent asks first, and landing names
  the tasks it lands.
- Fixed: the *Add task* row covered the title while typing on a phone, and the chat had almost no room in
  landscape.
- **Sandbox** (`agent.sandbox`): agents and checks can run in a sandbox of the operating system that hides your
  credentials and lets them write only to their worktree, for tasks imported from tickets or for all. Linux
  (bubblewrap) and, untested, macOS. Off by default; the network stays open.
- **Pull requests are followed** (`integration.pr_fixes`, with `land = "pr"`): failed checks are fixed by an agent on the
  pull request's branch and pushed once the train checks passed, at most 3 times; comments are shown with *Fix this*.
  Comments of people who cannot write to the repository never reach an agent. `"ask"` turns the automatic fixes off.
- **Settings edited by hand**: the dashboard and `forgetrain status` say when `ForgeTrain.toml` is not what the server
  uses, and `forgetrain reload` (or *Apply*) applies it without a restart.
- Stopping an agent also ends the commands it runs in process groups of their own, and what it leaves running in
  its worktree when it finishes is ended.
- The dashboard needs far less data, also on a slow connection: answers are compressed. One late answer is no longer
  reported as an error.
- `scheduler.avoid_overlap = false` also applies to tasks picked at the same moment.
- `forgetrain --version` names the commit in builds that are not a release (`0.4.0+5346cd9`).
- **Codex cloud next to Claude** (`agent.cloud_provider`, or a task label `cloud:codex` / `cloud:claude`): cloud tasks
  can use another provider's cloud than the agent that runs on this machine.
- Codex usage read from its last session puts each window where it belongs (some plans have a single 30-day one) and
  ignores readings of other meters. `forgetrain account list` says when the long window is not a weekly one.

## 0.3.0 - 2026-11-29

Less supervision and fewer tokens: validated work can land by itself, failures are reviewed and resumed
instead of redone, and the dashboard gains Chat and Projects, working from a phone as well as a desktop.

### Agents, accounts and usage
- **GitHub Copilot CLI provider** (`provider = "copilot"`): install button, version in `doctor`, headless
  runs with tool permissions from `agent.permissions`, model selection, AI credits as cost, token counts,
  premium requests in the task log, requeue on another account when the quota runs out, several accounts
  (own `COPILOT_HOME` or a GitHub token), reuse of the GitHub login, device-code login from the dashboard
  and the monthly quota read without spending tokens.
- **Antigravity CLI** (`provider = "antigravity"`, binary `agy`), the replacement of Gemini CLI for personal
  Google accounts: headless runs with JSON output, token counting, usage-limit and no-change handling,
  several accounts, API key accounts (`GEMINI_API_KEY`) and an *Install* button.
- **Web login of agent accounts**: log `claude`, `codex`, `grok` and `antigravity` accounts in from the
  dashboard, also from a phone: it shows the login link and one-time code and takes a pasted code back.
  It is the default for new logins; the command to run on the server remains as a fallback.
- Grok accounts can have their own login (`GROK_HOME`). API keys of new `grok` and `antigravity` accounts
  are stored in owner-only files. The current Grok login now needs `~/.grok/auth.json` (or `XAI_API_KEY`)
  to count as logged in.
- **Live usage without spending tokens**: Codex limits come from `codex app-server`
  (`account/rateLimits/read`, what `/status` shows), falling back to the last session's figures with their
  age; Grok's from `grok usage --json` when available. The logins the installed CLIs already have appear as
  *Current login* accounts (`current-<provider>`) and are used in account picking without
  `forgetrain account add`. Usage bars per model (provider windows, else ForgeTrain's ledger), a periodic
  background check (`accounts.usage_refresh_minutes`, default 5) and after every run, a *refresh* button
  per account, and a **Usage** button in the top bar showing the fullest window.

### Landing, reviews and failure recovery
- **Automatic landing**: `integration.land = "push"` fast-forwards the target branch with each accepted
  train (never forced; a train whose target moved is rebuilt and checked again), `"pr"` opens a pull
  request and waits until it is merged or closed (`integration.auto_merge` merges it once checks pass).
  Trains go `passed`/`partial` → `landing` → `landed`, tasks become `merged` only then, and landed branches
  are deleted by default. The default, `"manual"`, behaves as before;
  `push_candidates = true` only ever pushes the candidate branches, and `doctor` says so.
- **Reviews before redoing** (`integration.review`, on by default): when a task fails or a train rejects it,
  a cheap read-only agent (`integration.review_model`, `integration.review_budget_usd`, 0.3) decides to fix
  the existing work with a short targeted prompt, repair the conflict, redo it with notes, run the failed
  check again, give up or close it as `no_change`. At most 2 reviews per task, within its budget; without
  a usable answer nothing changes. `task show` and the dashboard show the cost of reviews and fixes.
- **Warm retries**: when the task checks fail at the end of a run, the same agent session is resumed with the
  failing check's output, up to `agent.fix_rounds` (2) times per attempt within the task budget, while the
  prompt cache is warm; a run stopped by the time limit or its budget is continued instead of started cold,
  also by the next attempt once the budget is raised (Claude Code, Codex, Grok, Antigravity, OpenCode). The
  cost a resumed Claude session reports again is counted once.
- **Integration repairs**: a train check that fails only when a task is combined with other work is repaired by
  an agent on the integration tip, with the failing output, and validated with that check
  (`integration.combined_repair`; the review chooses it, and it is automatic with reviews off).
- A failed conflict repair gets a **second one** with a mid-tier model (`integration.mid_model`,
  `second_repair_budget_usd` = 2); a redo after it **ports** the previous work's diff instead of starting
  again. Repair prompts no longer ask to run the checks.
- **Dashboard buttons for maintenance**: *Retry* picks the way that fits the failure (with a menu for
  keeping the branch, from scratch or re-integrating), *Retry all failed* and *Re-integrate all conflicts*
  act on the listed tasks, trains get a *Land* button with manual landing, and Settings can *Clean merged
  branches* after saying how many. A task with unmet dependencies shows what it is waiting for instead of a
  *Queue* button. New: `forgetrain task reintegrate` (no agent: rebases a branch that failed for an
  external reason, such as a merge conflict), `task retry --all-failed`,
  `forgetrain train land <id>`, `forgetrain clean --merged-branches [--dry-run]` and the matching API
  endpoints.
- **Edit a task's title and description** after creating it: `forgetrain task edit ID --title ...
  --description ...` (or `--description-file FILE`), the `edit` action of the MCP
  `forgetrain_task_action` tool and an **Edit** button on the task in the dashboard. Allowed for backlog,
  ready, failed, cancelled and running tasks (a running task uses the change in its next attempt); the
  history records the old title.

### Token savers and scheduling
- Automatic savers, each a setting that is on by default: no new agent runs while more than
  `integration.max_unlanded` (10) tasks wait to land (dashboard banner with **Land**); rejections for a merge
  conflict only, or for a check that passes with the task alone, are **re-integrated** without an agent
  before any review (`integration.auto_reintegrate`); files that keep conflicting by additions only are
  suggested for `union_files` in `doctor` and Settings, with **Add** (`suggest_union_files`); a dashboard
  banner at the daily budget raises or removes the cap (`agent.budget_banner`); a retry of a branch started
  without its dependencies' work starts from scratch, keeping the commits in `forgetrain/prev-<id>`
  (`scheduler.fresh_on_stale_start`); ready tasks behind a failed or cancelled dependency go back to the
  backlog (`scheduler.skip_blocked`).
- The scheduler now **holds** a task overlapping a running or unlanded one instead of only reordering it,
  until that one fails or lands or for `scheduler.overlap_max_wait_minutes` (120), and shows why it waits.
- The next attempt, repair or review gets the last 120 lines of the failing check's output.
- Prompts ask only for guidance the agent CLI does not load itself (README only if needed) and for quiet,
  single check runs. Task logs record each attempt's prompt size and tokens.
- No agent starts without the work of its dependencies: its branch is rebased or started again from the
  integration tip, or the task waits.
- Trains start as soon as a task is completed and take the whole queue, up to `integration.max_batch` (10;
  `batch_size`, its former name, is still read).
- **Models by attempt type**: `[[agent.route]]` rules take `attempts` (`first`, `warm_fix`, `repair`, `port`,
  `redo`) to choose the model of each kind of run.

### Automatic model choice
- **`agent.model = "auto"`** picks a simple, standard or hard model (`[agent.tiers.<provider>]`, with
  defaults) from the task's complexity: from labels and length, from the split triage, or from the same cheap
  call that classifies where it runs. Complexity is editable (`task edit --complexity`, dashboard, MCP).
- It follows the usage left (`agent.auto_low_quota_pct`, `agent.auto_surplus_pct`; hard tasks wait below
  `agent.auto_floor_pct`), goes a tier up after failed checks or a review's `redo`, and records success and
  cost per complexity and model (`doctor`, Settings), with suggestions for tiers that keep failing.

### Chat
- **Conversations** with an agent about a project, stored in its database: create, rename, pin, archive,
  delete, fork from a message, regenerate and stop. Each continues its CLI session (Claude Code, Codex and
  others where possible), also after a restart; answers stream to the browser as Server-Sent Events.
- Read-only in the project root with the ForgeTrain MCP tools (Claude Code, Codex); **allow edits** moves a
  conversation to its own worktree and branch. New setting `chat.max_budget_usd`; chat spending counts in the
  daily budget. API: `/api/chats` and below.
- A **Chat** tab next to Work: conversations grouped by date with search, pin, rename, archive and delete
  (a drawer on phones and tablets); answers stream in as markdown (code with copy, tables, lists; no external
  libraries), with collapsible tool calls linking to the tasks they touched, and model and cost per answer.
- Stop, regenerate, edit and resend the last message, fork from any message; a model picker, **Plan mode**
  (read-only, default) or **Allow edits** with a warning, and files attached by path. Links:
  `#chat/<id>` and `#work/task/<id>`. Drafts and scroll position survive reloads.
- API: `GET /api/files?q=` suggests project files; `regenerate` takes `{content}` to change the message first.
- **Artifacts**: the agent writes versioned documents, plans, specs, HTML previews, Mermaid/SVG diagrams and
  snippets (`artifact_write`), shown in a side panel with history, copy and download. Previews run no script and
  load nothing from the network. **Save to repo** writes one through a task, without an agent.
- **Actions with confirmation**: in a chat, creating tasks or an epic, changing tasks, importing tickets,
  changing settings (with the `ForgeTrain.toml` diff) and starting a train are only proposed; they apply when
  you confirm the card, and the conversation lists them with links. Chat tools no longer change tasks at once.
- **Plan this** on a task or a message, then **Create tasks from plan**.
- API: `/api/chats/plan`, `/api/chats/{id}/artifacts/...`, `/api/chats/{id}/actions/...`;
  `forgetrain mcp --chat <id>`.

### Projects
- A **Projects** tab lists the repositories and opens, **detaches**, re-attaches or removes them (files are
  never deleted); a **New project** wizard takes an existing folder, clones a git URL or creates an empty
  repository, proposes `ForgeTrain.toml` like `init` in the settings form, optionally ignores
  `.forgetrain/` and sets up GitHub issues, and serves it. Folders are limited to the home directory.
- API: `POST /api/projects` with `source` or `name`, `DELETE /api/projects/{name}`, `GET /api/fs/dirs`.
  A project stopped with `forgetrain stop` stays listed as detached.

### Remote access and server
- **Remote access from the Settings tab**: listen on this computer only, all interfaces, the detected
  Tailscale address or a custom one, and generate or rotate the API token, with the access addresses, QR
  codes drawn locally and a *Copy token* button. The token is stored in the per-user ForgeTrain directory
  (owner-only) and used by the CLI and the server when neither `server.token` nor `FORGETRAIN_TOKEN` is
  set. A **Restart server** button applies the changes: restarting now reads the configuration, listen
  address and token anew instead of reusing the old address (and falls back to it if the new one fails).
- `forgetrain remote enable [--tailscale|--all]` and `forgetrain token show|rotate` set up headless
  servers, printing the address and a terminal QR code.
- `forgetrain serve` detaches by itself when no server runs and its output is not a terminal, printing the
  log path; `--foreground` keeps it attached. Re-run `forgetrain service install` to update an installed
  systemd unit (older units keep working).
- Saved settings **apply to the running project** without stopping its agents. Only a new provider or
  permissions (or base, target or `work_dir`) reload it, which `POST /api/settings` refuses while work runs
  unless `?confirm=true`; the dashboard asks.

### Dashboard
- **Responsive layouts** for phones (600px and narrower, e.g. over Tailscale), tablets (601-1024px), desktops
  and wide screens (1600px and up), without horizontal page scrolling on any tab.
- Phones get a compact header with a menu, task cards with wrapped actions, row menus as bottom sheets,
  full-screen dialogs and primary buttons that stay in reach; the chat's conversation list is a drawer on
  phones and tablets, and the composer stays above the keyboard.
- Usage, accounts, agent CLIs and server resources flow into columns; wide screens show project settings in
  two columns; tablets show the task id beside its title.
- Touch: 44px targets, no zoom when typing on iOS, and tooltips open only from their info icon and close with
  a tap outside; reduced motion is respected and notched screens keep their safe areas.
- On phones, Tasks, Trains and Activity are separate views. The status count tiles are gone: **the status
  filters show the counts**.
- Dashboard: **one token dialog** instead of a prompt per request, with polling paused meanwhile;
  actions (Queue, Retry, Cancel, Land, Re-integrate, Run train) show a **pending** button that cannot post
  twice; a **notice stack** where errors stay until dismissed, with a banner when every account is out of
  usage; each section shows its own loading and error state with **Retry**.
- Dashboard: **Edit** changes priority, dependencies, model, budget, labels and parent too, asking before
  changes are discarded; the new-task form has a priority; the account providers come from the server.
  `POST /api/tasks/{id}/edit` takes those fields, applied all together or not at all.
- Dashboard: polls update only the table cells that changed (selection and focus stay), rows have fewer tab
  stops, control borders have more contrast and screen readers hear changes of state only.
- Lighter polling: unchanged API answers are an empty `304` (`ETag`), logs are fetched incrementally
  (`?offset=`) and the settings every 15 seconds.
- Every task says **why it is not running** (dashboard, `task list`/`show`, MCP, `status` with `PAUSED:`
  lines and resume times); tasks behind a failed dependency show as **blocked** with *Retry dependency*.
- **Failures explained**: their kind, a one-line cause, the end of the failing check and the recommended
  action in the task row; the Activity feed has readable labels.
- `forgetrain init` asks **how to land** (`--land`); the dashboard keeps a "N tasks validated, not on main"
  strip with **Land now** / **Always land**, and lists integrable tasks by default.
- The dashboard edits the **task and train check lists**, target branch and base, `conflict_retries`,
  `agent.instructions`, the **`[[agent.route]]` rules** and a new **Connectors** card (GitHub issues import,
  labels, `import_as`, reported events, Test), keeping the file's comments and applying without a restart
  (a new base or target branch reloads the project).

### Changed
- **One set of names** in the dashboard, CLI output and docs: `completed` reads *checked*, `integrable`
  *validated (not landed)*, `merged` *landed*, `no_change` *nothing to do*, a `partial` train *passed, N
  rejected*; the actions are *Re-validate without agent*, *Close as not needed* and (failed tasks) *Close*;
  *epic*, *attempts*, *Runs on*, *target branch*, and the *Options* tab is now **Settings**. API, database,
  connector values and command names are unchanged (`task revalidate` is also accepted).
- `integration.push` is now **`push_candidates`** (the old name is still read).
- `task add` now **queues** the task, like MCP and the dashboard; `--backlog` holds it (use it for epics).
- **`task retry` chooses by the failure** (CLI, MCP, API) and prints `chosen: ...`; the former plain retry
  is `--keep-branch` / `retry-keep-branch` (`--smart` is still accepted).

### Fixed
- Dashboard: the *Land*, *Retry all failed* and *Re-integrate all conflicts* buttons work.
- Usage limits are recognized only in the agent CLI's own errors, with each provider's wording: a failing
  test that prints "429", "quota" or "rate limit" no longer parks the account and requeues the task.
- Deferred and interrupted runs (no account available, usage limit, shutdown, restart) no longer count as
  attempts or conflict repairs, and their reason is no longer given to the next attempt as how the previous
  one ended.
- Claude runs that are killed or time out are charged an estimated cost, so task and daily budgets count
  them. Claude now runs with `--output-format stream-json --verbose`, which also streams its progress to the
  task log.
- What a failed, timed-out or out-of-budget run left uncommitted is committed (as work in progress) also
  with reviews off, so the next attempt can continue from it.
- A retry or targeted fix that changes nothing no longer completes on the earlier commits and goes back to
  the train to be rejected again: the attempt must change something or answer `FORGETRAIN: NO_CHANGE`.
- Conflict repairs are no longer held back by `scheduler.avoid_overlap`.
- ForgeTrain is no longer killed (`SIGPIPE`) when an agent or `gh` exits without reading its input.
- The end-to-end tests kill every server they started, also when a test fails.

### Upgrading from 0.2
- Existing `ForgeTrain.toml` files keep working; `integration.push` and `batch_size` are still read.
- `forgetrain task add` queues the task: add `--backlog` to hold it.
- `forgetrain task retry` chooses how to retry; use `--keep-branch` for the former behaviour.
- Reviews and the automatic token savers are on by default. Reviews and integration repairs run extra,
  budgeted agents; with more than `integration.max_unlanded` (10) tasks waiting to land, no new agent starts.
- Logins of installed agent CLIs are now used as *Current login* accounts, and usage is checked
  periodically. The current Grok login needs `~/.grok/auth.json` (or `XAI_API_KEY`).
- `forgetrain serve` detaches when its output is not a terminal: process supervisors need `--foreground`.
  Re-run `forgetrain service install` to update an installed systemd unit.
- Landing stays `manual` unless you set `integration.land`.

## 0.2.0 - 2026-11-28

Makes the pipeline work for large projects (slow test suites, remote-first workflows) without workarounds.

### Added
- **Ticket connectors** (`[[connectors]]`): import tickets as tasks, report progress back, and deliver
  candidates as pull/merge requests (`integration.delivery`). There is one small language-agnostic protocol
  (JSON over stdin/stdout, [docs/connectors.md](docs/connectors.md)) and several connectors can be active
  at once. Built-in: `github` (Issues + PRs via `gh`) and `files` (Markdown tickets in a folder). Examples:
  a complete Python template and a Jira Cloud connector. Imports are de-duplicated per ticket; reports go
  through a persistent outbox with retries and backoff.
- `forgetrain import`, `forgetrain connector list|test|status` (`test -- CMD` checks a connector before it
  is configured), connector checks in `doctor`, `POST /api/import`, MCP tool `forgetrain_import_tickets`,
  ticket links and an import button in the dashboard. Release archives include the protocol spec and the
  example connectors.
- **One server for several repositories**: `forgetrain serve [--detach]` joins the server that is already
  running instead of starting another one. Each repository keeps its own config, queue, scheduler, runner
  lock and state. The dashboard has one tab per repository (`?project=NAME`), the API takes `?project=`
  or `X-ForgeTrain-Project` (default: the first repository), and `GET/POST /api/projects` lists or adds
  repositories. `forgetrain stop` detaches the current repository, `forgetrain stop --all` stops the
  server, and `forgetrain projects` lists what it serves. The server remembers its repositories across
  restarts. Its address, registry and log live in a per-user folder (`FORGETRAIN_HOME` overrides it).
- `forgetrain projects --json` prints the served repositories as JSON (`[]` when no server is running).
- **Self-update**: `forgetrain update [--check]` and an *Update to vX* button in the dashboard header
  install the latest GitHub release. The archive is checked against `SHA256SUMS`, and the new binary must
  run before it replaces the current one. Then the server restarts on it with all its repositories, and
  running agents are requeued. A systemd service is restarted by systemd. On platforms without prebuilt
  binaries, it points to `cargo install`.
- **Agent accounts**: several accounts per provider (`forgetrain account`, dashboard panel *Agent
  accounts*). Each run uses the enabled account with the most usage left. Claude Code and Codex report
  their 5-hour and weekly usage live (Claude's OAuth usage endpoint, Codex session rate limits); for
  other providers, tokens are counted per run against a weekly allowance. An account that hits a usage
  limit is paused until its window resets and the task is requeued on another one. When all are used up,
  tasks wait. Accounts live in the per-user ForgeTrain folder and are shared by every repository.
- **More agents**: `provider = "gemini"` (Gemini CLI), `"grok"` (xAI Grok Build) and `"opencode"`
  (OpenCode; free models without an account, picked automatically when no model is set). Token usage is
  read from each CLI's JSON output. `forgetrain provider list|install` and an *Install* button in the
  dashboard (free providers are marked).
- **Agent permission presets**: `agent.permissions = "edit" | "auto" | "full"`, mapped to each provider's flags.
  `doctor` explains the effective permissions.
- **Project prompt text**: `agent.instructions` and `agent.prompt_file`. The prompt lists the task checks
  and tells the agent not to run the full train suite, even if repository guidance says so.
- **Models per task**: `agent.model`, `[[agent.route]]` rules by label (e.g. `mechanical → haiku`), and
  `task add/edit --model`. Imported tickets keep their labels. The chosen model replaces any `--model` in
  `extra_args`; agents also get `FORGETRAIN_MODEL`.
- **Budgets and cost tracking**: real cost per attempt from the agent's JSON result (Claude Code now runs
  with `--output-format json`). Budget per task over all attempts (`--budget`, route or
  `agent.max_budget_usd`), passed to Claude Code as `--max-budget-usd`; no attempt starts once it is spent.
  `agent.daily_budget_usd` pauses new attempts. Spend is shown in `status`, `task list`, `task show` and
  the dashboard.
- **GitHub account linking** (hub-wide): `forgetrain github status|login|token|logout`,
  `/api/github` and a *GitHub* section in the Options tab. Link with the `gh` browser login (the one-time
  code is shown in the dashboard) or paste a token (validated, stored readable by you only and passed to
  child processes as `GH_TOKEN`); install `gh` from there if it is missing. `doctor` reports the link, and
  the `github` connector and pushes ask you to link GitHub instead of failing with raw `gh` errors.
- **Local or cloud execution** (`agent.default_execution`, `local` by default): tasks can run in Claude Code
  on the web or Codex cloud (needs a GitHub remote), and ForgeTrain brings the result into the task branch
  for the usual checks and trains. Triage, or a cheap step at task start, keeps tasks that need this machine
  (local binaries, hardware, local tools, files or credentials) local; `--execution local|cloud|auto`, MCP
  and the dashboard set it per task. Without a usable cloud CLI the task runs locally with a
  `cloud_fallback` event, and `doctor` says why.
- **Checks per stage**: `validation.task` (every task, keep it fast) and `validation.train` (once per
  integration candidate). `validation.commands` remains the default for both. Every check receives
  `FORGETRAIN_STAGE=task|train|isolation`.
- **Flaky checks**: `validation.flaky_retries` re-runs a failing check before blaming a task.
- **Remote base**: `project.base` (e.g. `"origin/main"`) is the ref tasks and trains start from, and
  `project.fetch` fetches it first. `init` picks `origin/<branch>` when it exists. `doctor` warns when the
  local branch lags behind its upstream or has commits the base does not.
- **Chained trains** (`integration.chain`, on by default): a new train is stacked on the previous accepted
  candidate until that candidate lands, so automatic trains no longer conflict with unmerged ones.
  `forgetrain train --no-chain` opts out; `forgetrain train --drop <id>` discards a candidate and its stack.
- **`merged` task status and landing detection**: tasks are marked merged once their changes are in the
  base (merge, squash, rebase or cherry-pick; `forgetrain sync`, also periodic in the server). Trains
  whose tasks all landed become `landed`. Completed tasks already present in the base are not integrated again.
- **Isolation strategies**: `integration.isolation = "bisect" | "linear" | "parallel" | "none"` (bisect by
  default; `parallel` tests tasks alone side by side, `isolation_workers`). Only the train check that failed
  is re-run while looking for culprits (or the cheaper `integration.isolation_checks`) and the others run
  once on the accepted set. Results are memoised, and conflicts are attributed without running any check.
- **Conflicts are retried, not just rejected**: new tasks start on top of the newest unlanded candidate,
  and a task rejected for a merge conflict is requeued on top of it. If it is redone from scratch
  (`integration.conflict_retries`, default 1), the agent is told why it is running again.
- **Fewer redone tasks**: train merges reuse `rerere` resolutions (shared by all trains), fall back to
  rebasing a copy of the task branch, and merge the new `integration.union_files` patterns with
  `merge=union` (also in `/api/settings`). A task that only conflicts with earlier tasks of its batch is
  deferred to a later train instead of rejected. A task redone after a conflict keeps its previous work in
  `forgetrain/prev-<id>`, and the agent is told which files conflicted.
- **Conflict repair** (`integration.conflict_repair`, on by default): a task that conflicts with the base
  is no longer redone right away. Its next run (phase "repair") merges its work into the integration tip
  and a cheap agent (`integration.repair_model`, `integration.repair_budget_usd`) resolves only the
  conflict markers, with a short prompt. The history shows e.g. "repaired conflict ($0.12)". If the repair
  fails, the task is redone from scratch as `conflict_retries` allows.
- `integration.delete_merged_branches = true` (off by default) deletes `forgetrain/task-<id>` and
  `forgetrain/train-<id>` branches once they landed in the base, also on the remote when pushing.
  `forgetrain doctor` shows the setting.
- **Epics and dependencies**: `task add/edit --parent` and `--depends-on` (API and `forgetrain_add_task`:
  `parent_id`, `depends_on`). A ready task waits until its dependencies are `integrable`, `merged` or
  `no_change`. A task with subtasks is never run; it has a `derived_status` (including `blocked`) and
  `progress` counts, and reports its ticket as those change (`merged` once every subtask landed). Cycles
  are refused. `task show` and `task list` show the hierarchy. Connectors receive `task.parent_id`.
- **Splitting tasks**: `forgetrain task split ID [--ready]` (`POST /api/tasks/{id}/split`, MCP
  `forgetrain_split_task`, "Split" in the dashboard) runs the agent read-only on the integration tip and
  creates one subtask per open point, with dependencies; points already done are recorded instead. With
  `agent.retriage = true`, subtasks first verify their point is still open on the current base.
- **Epics from tickets**: connectors may return an optional `parent` ticket id. The `github` connector
  fills it from sub-issues or `- [ ] #n` checklists, ticks the epic's boxes as subtasks land (closing it
  with `close_on_merged` only once all of them are closed) and, with `create_subissues = true`, creates
  sub-issues for subtasks added to an imported issue.
- **Conflict-aware scheduling** (`scheduler.avoid_overlap`, on by default): every task records the files its
  branch changed (shown in `task show`, the API and the dashboard). The server starts other ready tasks
  before one expected to touch the same files (paths named in its title or description, files of its earlier
  attempts and of its sibling subtasks) as a running task or a finished one that has not landed, and logs a
  `waiting` event; with nothing else to run, it starts anyway. When a train lands, the branches of completed
  tasks are rebased onto the new base without an agent, if that applies cleanly.
- **Queue order and priorities**: tickets are imported oldest first (connectors may send `created_at`; the
  github connector does), and `priority_labels` on a connector turns labels such as `prio:P0` into task
  priorities. `task add/edit --priority N`, `priority` in `POST /api/tasks`.
- **`no_change` task status**: an agent that finds the task already done (e.g. solved on the base) ends
  with `FORGETRAIN: NO_CHANGE <reason>`. The task then closes as `no_change` with that reason instead of
  failing, is not retried, and the `no_change` event is reported to its ticket. `forgetrain task resolve ID
  [--reason]` does the same by hand. Without the marker, "no change" is still a failure, and the error now
  quotes the agent's final message.
- **Options tab in the dashboard** (`#options`): agent accounts, agent CLIs, server status with version
  and updates, and the project and server settings (`max_parallel`, agent, budgets, integration options...) in a form
  grouped by section. Changes (also `GET`/`POST /api/settings`) are written to `ForgeTrain.toml` keeping
  its comments, and the project is reloaded without restarting the server. The Work tab shows tasks,
  epics, trains and activity.
- **Epics in the dashboard**: subtasks are nested below their epic in a collapsible row (remembered per
  epic) with a progress bar, counters and the derived status; a blocked epic shows and filters like a
  failed one. Waiting tasks show `waits for <id>`, and the new task form has `Parent` and `Depends on`.
- **Contextual help in the dashboard**: tooltips (hover, keyboard focus or tap; Esc closes them) explain
  task and train statuses, epic progress, priority, tries, cost, account usage windows and how an account
  is picked, server resources and, behind a `?`, every setting. A *Status legend* link in the task list
  collects the status explanations. Setting descriptions come from the config documentation and are
  returned as `help` by `GET /api/settings`.
- Dashboard: task filter bar (status toggles, search over id, title, labels and ticket, sorting). By
  default it shows backlog, ready, running and failed tasks, most urgent first; **Reset** restores that
  view. Filters are kept in the URL and remembered per project; a status counter shows only that status.
- **Server resources**: `GET /api/system` and a *Server* panel in the dashboard show CPU, memory, swap,
  disk space and worktrees size per repository, and what each running task uses, to help size
  `max_parallel`.
- API: `POST /api/trains/{id}/drop`, `POST /api/sync`. Dashboard: merged column, train states, drop button.

### Changed
- `forgetrain serve` joins the server already running for your user instead of starting another one,
  and `forgetrain stop` stops serving only the current repository (`--all` stops the server).
- Ready tasks, and completed tasks waiting for a train, are taken by priority, then by age.
- Finished tasks' worktrees are removed automatically (`project.keep_worktrees`, default
  `failed`; branches are kept). `project.env` sets environment for agents and checks, e.g. a shared
  `CARGO_TARGET_DIR` or `RUSTC_WRAPPER = "sccache"`.
- `forgetrain task cancel` also closes a failed task so it is not retried (the failure reason is kept).
- `create_pr = true` now delivers through the built-in github connector (same behaviour; PR bodies link
  imported GitHub issues with `Closes #n`).
- Train failure handling: conflicts are rejected first, then the train checks run once on the whole batch.
- Task worktrees start from the resolved base commit instead of the local target branch.
- Dashboard: a live/offline indicator shows when data is stale. Status counters are keyboard-accessible
  filters, the new-task form is collapsible with labelled fields, secondary actions (retry from scratch,
  close, mark as no change) live in a per-task menu, and on phones tasks become cards with every action
  reachable.

### Fixed
- Dashboard: auto-refresh can no longer stall (requests time out after 8 s, never pile up, and API
  responses are `no-store`), and it recovers on its own.
- Dashboard: a refresh only re-renders what changed, so focus and open menus survive it.

### Upgrading from 0.1
No change is required. To replace common 0.1 workarounds:
- a script that switched checks by working directory → `validation.task` / `validation.train`;
- `target_branch = "origin/main"` → `target_branch = "main"` plus `base = "origin/main"`;
- `auto_train = false` to avoid stale bases → keep `chain = true` and turn `auto_train` back on;
- `args = ["-p", "--permission-mode", "auto", ...]` → `permissions = "auto"`;
- "do not run the full test suite" in every task → handled by the prompt, or `agent.instructions`.

## 0.1.0

First release: CLI and server (scheduler, dashboard, HTTP API), git worktree per task, hard timeouts and
cancellation, crash recovery, integration trains with failure isolation, MCP server, autostart, Linux and
Windows binaries and installers.
