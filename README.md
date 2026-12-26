# ForgeTrain

**From backlog to integrated software, autonomously.**

ForgeTrain is a local server that runs AI coding agents (Claude Code, Codex, Antigravity CLI, GitHub Copilot CLI, or any CLI) on a queue of
tasks. Each task gets its own git worktree, the result is validated with your project's own test
commands, and passing work is combined into a validated **candidate branch** by an *integration train*.
Tasks that break the build are isolated and rejected one by one. By default your target branch is never
touched; with [`integration.land`](#landing) ForgeTrain also lands the validated candidates in it.

Agents write the code. ForgeTrain runs the engineering process.

- Single self-contained binary for **Linux** and **Windows** (no runtime, no database server)
- Dashboard + HTTP API (`forgetrain serve`)
- MCP server (`forgetrain mcp`) so your agent can queue and inspect tasks from a conversation
- Ticket connectors: import from GitHub Issues, Jira, a folder of Markdown files or your own tracker,
  report progress back, open PRs/MRs. Write a connector once, in any language
- Parallel agents with hard timeouts, cancellation and crash recovery
- Model per task (or by label), spending limits per task and per day, real cost tracking
- Autostart at login (systemd user service on Linux, Startup entry on Windows)

## Install

**Linux (x86_64)**

```sh
curl -fsSL https://github.com/Edoldin/ForgeTrain/releases/latest/download/install.sh | sh
```

**Windows (x86_64, PowerShell, no admin needed)**

```powershell
irm https://github.com/Edoldin/ForgeTrain/releases/latest/download/install.ps1 | iex
```

Or download `forgetrain-linux-x86_64.tar.gz` / `forgetrain-windows-x86_64.zip` from
[Releases](https://github.com/Edoldin/ForgeTrain/releases), extract it and run the included
`install.sh` / `install.ps1`, or just put the binary on your PATH. The Linux binary is statically
linked (any distribution); the Windows binary needs no Visual C++ runtime.

Requirements: `git`, and an agent CLI that is installed and logged in, for example
[Claude Code](https://docs.anthropic.com/en/docs/claude-code) (`npm install -g @anthropic-ai/claude-code`)
or [Codex](https://github.com/openai/codex).

From source, pinned to a release: `cargo install --git https://github.com/Edoldin/ForgeTrain --tag v0.4.0`.

**Updating.** `forgetrain update` installs the latest release (`--check` only reports whether there is
one); the dashboard shows an *Update to vX* button. The archive is verified against the release's
`SHA256SUMS`, the new binary must run before it replaces the current one, and a running server restarts on
it with all its repositories, requeuing running agents. On platforms without prebuilt binaries, use
`cargo install`.

## Quick start

Inside the git repository you want agents to work on:

```sh
forgetrain init                 # creates ForgeTrain.toml, detects your test command
forgetrain doctor               # checks git, agent CLI and validation setup
forgetrain serve --detach       # scheduler + dashboard in the background
forgetrain open                 # http://127.0.0.1:7878/

forgetrain task add "Add a --json flag to the export command" \
  -d "Print the export as JSON when --json is passed. Add a test."   # queued; --backlog to hold it
```

On a terminal, `init` asks how validated work should reach your branch: you land it (`manual`), ForgeTrain
pushes it (`push`) or it opens pull requests (`pr`); `--land` answers in a script, which otherwise gets
`manual`. See [Landing](#landing).

The server picks up ready tasks, runs up to `max_parallel` agents, validates each result, and when
work is available starts an integration train. Review the resulting `forgetrain/train-*` branch (or the PR,
if `create_pr = true`) and merge it like any other contribution, or set `integration.land` to have
ForgeTrain [do that](#landing).

To start the server automatically when you log in: `forgetrain service install`.

When no server is running and its output is not a terminal (a script, an agent, CI), `forgetrain serve`
detaches by itself, as with `--detach`, and prints where the log is. Use `--foreground` to keep it attached,
for example under a process supervisor or as a container's main process (`forgetrain service install`
already does).

The dashboard has two places, each with its own tabs and its own settings:

- **ForgeTrain**, what is common to every project. **Overview** says at a glance what runs and on which computer,
  what needs you, how each project, account and computer is doing. **Projects** adds and removes repositories.
  **ForgeTrain settings** (`#forge`) has the AI providers and usage (agent accounts and CLIs), GitHub,
  [helper computers](#helper-computers), [remote access](#remote-access), phone notifications, and the server and
  its updates.
- **The project** chosen in the header. **Work** shows its tasks, epics, integration trains and recent activity,
  **Chat** its conversations, and **Project settings** (`#options`) what is in its `ForgeTrain.toml` (check lists,
  target branch, budgets, prompt instructions, [model routing](#configuration) rules...), its processes, learned
  rules and connectors.

On a phone the bar at the bottom has the tabs of one place, and a button to go to the other one. The **Usage**
button in the top bar shows the fullest usage window (e.g. *Claude 68% wk*) and opens the accounts.

**What runs, and where.** The overview, the top of the Work tab and the row of each task or train say what is being
done at this moment (working, checking and with which command, judging, solving a conflict...), for how long, and
where: this server, a helper computer or the cloud of the agent.

Project settings apply to the running project at once (parallel agents, budgets, scheduler,
integration, usage...) without touching its agents. Only a change of provider or permissions (or, if you
edited the file, of the base, target branch or `work_dir`) reloads the project; the dashboard asks first
while agents run.

**The board.** The top of the Work tab draws the line a task travels (backlog, ready, running, checked,
validated, landed) with how many tasks stand at each station, and the failed, unneeded and cancelled ones on a
siding. Click a station to list only its tasks, and again to go back. Each task shows its state as a signal,
its title and why it is there; **Details** has its description, branch, files, attempts, cost and model.
Tasks that need attention are listed first; *Filter* combines several statuses.

**Any screen size.** The dashboard adapts to phones (600px and narrower), tablets, desktops and wide screens
(1600px and up) without scrolling the page sideways. Phones get the navigation and the *New task* button at the
bottom, within reach of the thumb, task cards, row menus as bottom sheets, full-screen dialogs that the Back
button closes, and 44px touch targets; on phones and tablets the chat's conversation list is a drawer. The
browser's *Add to Home Screen* opens it like an app (it may ask for the token once more). To open it from a phone, set up [remote access](#remote-access).

**Why isn't it running?** The dashboard row, `task list`, `task show` and the MCP tools say it for every
task: a dependency that is not done, or failed (the task shows as **blocked**, with *Retry dependency*), an
overlapping task, a pause with the time it ends (daily budget, all accounts out of usage, too much work
waiting to land), no free agent slot, being split or
improved, or [your decision](#improving-a-request-first) on its improved text. `status` prints those pauses as `PAUSED:` lines.

A failed task shows what kind of failure it was (agent error, task check, broke the train checks, fails
only combined with other work, merge conflict, budget, timeout or usage limit), the cause in one line, the
last 20 lines of the failing check (under *Details*) and a button with the recommended action.

**One server for all your repositories.** Run `forgetrain serve --detach` in another repository and it
joins the server that is already running, under the same address. Every repository keeps its own
`ForgeTrain.toml`, queue, agents, worktrees and state. The dashboard switches between repositories in its
header, and `forgetrain projects` lists them. `forgetrain stop` stops serving the current repository only, and the server exits
when none is left. `forgetrain stop --all` stops everything. The server remembers its repositories and
serves them all again the next time it starts, so a single `forgetrain service install` is enough. The
server's address, list of repositories and log live in a per-user folder (`~/.local/state/forgetrain`,
`%LOCALAPPDATA%\forgetrain` on Windows, or `FORGETRAIN_HOME`).

**Projects without the terminal.** The dashboard's **Projects** tab lists the repositories (task counts,
folder, agent, last activity) and can open one, **detach** it (stop serving it; its running tasks are
requeued), **re-attach** it or **remove** it from the list. None of this deletes files. A detached repository
stays detached when the server restarts; one stopped with `forgetrain stop` while others are served counts as
detached too. The only repository served cannot be detached there.

**New project** takes a repository in one of three ways:

- an **existing folder** of the server (the path autocompletes),
- a **git URL** cloned into a new or empty folder (private GitHub repositories use the
  [linked account](#github-account); SSH URLs need a key that works without a prompt),
- a **new empty repository** (`git init` and a first commit).

It then detects the checks, target branch and base like `forgetrain init`, and shows the `ForgeTrain.toml` in
the settings form. Saving writes the file, adds `.forgetrain/` to `.gitignore` if you leave that checked, sets
up the [GitHub issues connector](#tickets-and-connectors) if you want it, and serves the project. A clone or
new repository stays on disk if you cancel. All folders, including local repositories to clone, must be inside
the home directory of the user running the server. A repository that already has a `ForgeTrain.toml` keeps it:
read it first, because its checks and connectors run commands on the server.

## Remote access

To use the dashboard from a phone or another computer, open **Remote access** in the dashboard's *ForgeTrain settings*
tab on the server's computer. No file or environment variable needs editing:

1. **Generate token**. Every device then needs it.
2. Choose where to listen: *This computer only* (`127.0.0.1`), *All interfaces* (`0.0.0.0`), *Tailscale*
   (offered when `tailscale ip -4` reports an address; `FORGETRAIN_TAILSCALE` names another executable) or
   a *custom* address, and **Save address**. An address this computer cannot listen on is refused.
3. **Restart server**. It reads the configuration, address and token anew, with all its repositories
   (running agents are requeued). If the new address fails then, it listens on the previous one.

The section lists the addresses to open, with a QR code (drawn locally) for those other devices can reach.
A logged-in dashboard also has **Copy token** and **QR with token**, which logs a phone in by scanning it;
show that code to nobody else. **Rotate token** replaces the token at the next restart: the old one stops
working and other devices are asked for the new one.

The token is kept as `api-token` in the per-user ForgeTrain directory, readable by your user only (mode
0600; a user-only ACL on Windows). The CLI and the server use it by themselves when neither
`FORGETRAIN_TOKEN` nor `server.token` is set; those two take precedence and are managed outside the
dashboard. The chosen address is kept next to it in `remote.json` and takes precedence over `server.bind`
(`serve --bind` wins when starting a server). To go back, choose *This computer only*; deleting those files
while the server is stopped removes the token and the choice.

**Headless servers.** The same from a shell on the server:

```sh
forgetrain remote enable                # Tailscale if detected; --all for every interface
forgetrain token show                   # the token, the addresses and a QR code that logs in
forgetrain token rotate                 # a new token
```

They print the addresses, a login link and its QR code in the terminal. A running server applies the change
when it restarts: add `--restart` (running agents are requeued).

The server speaks plain HTTP: reach it over a network you trust or an encrypted one such as Tailscale.

## Phone notifications

ForgeTrain can tell your phone when something needs you, through the free [ntfy](https://ntfy.sh) app
(Android and iPhone). In the dashboard's *ForgeTrain settings*, under **Phone notifications**:

1. Tick *Notify my phone* and **Save**. ForgeTrain makes up a topic that nobody can guess.
2. Install the ntfy app and subscribe to that topic (**Copy topic**, or its QR code).
3. **Send a test**.

You choose what is notified: [questions from an agent](#questions-from-the-agent) and
[pull requests](#following-pull-requests) that wait for you (a comment, or it gave up fixing), failures (a task, or a train that cannot land), work that the
[judge](#judging-finished-work) finds lacking, work ready to land or a pull
request ready to merge, pauses (budget, usage limits, too much waiting to land) and, off by default, landed
work and [improved texts](#improving-a-request-first) or [scenarios](#hidden-scenarios) to review. What happens at the same time arrives as one notification, and a lasting pause is notified once.
Tapping one opens the task or project in the dashboard, if the phone can reach it (see
[remote access](#remote-access)).

Notifications pass through `ntfy.sh`, and whoever knows the topic can read them. Untick *Include project and
task names* to send only how many tasks failed or are ready, or set the address (and access token) of your
[own ntfy server](https://docs.ntfy.sh/install/). **New topic** replaces a topic that leaked.

The settings cover every project of the server and are kept in `notify.json` in the per-user ForgeTrain
directory, readable by your user only: never in `ForgeTrain.toml`, which is committed. Only a running server
(`forgetrain serve`) sends notifications; what cannot be delivered is tried five times.

## Helper computers

Other computers of yours can run the checks, usually what loads a computer most, so that this one is free for
the agents:

1. Open this server to your network (see [remote access](#remote-access)).
2. In the dashboard's *ForgeTrain settings*, under **Helper computers**, press *Add a computer* (or run
   `forgetrain helpers invite`). It gives a command that works once, for 15 minutes.
3. Run that command, `forgetrain join <address> <code>`, on the other computer, which needs ForgeTrain, git and
   whatever your checks use. It helps for as long as it runs; `forgetrain join` alone goes on later, and
   `--jobs 2` runs two checks at a time.
4. Choose what may run there, in the project's settings or in `ForgeTrain.toml`:

```toml
[validation]
helper_commands = ["cargo test*"]    # "*" stands for anything; empty: no check leaves this computer
helper_env = []                      # names of the project.env variables sent with them
```

A check goes to a helper that has nothing to do, and runs here when there is none.

- **A helper cannot make work fail.** If a check fails there, or a later one here, every check runs again on
  this computer, and only that counts. If a helper is lost, its check runs here.
- **It can let work pass.** Leave out checks that skip themselves where something is missing (a game, a device, a
  service), unless the helper has it.
- **What it gets**: the repository's committed history, the command and the variables you name. No agent, account
  or API token. Whoever controls a helper can read that code and say that a check passed, so use your own computers.
- **What it runs**: the commands of the server, as your user and without a [sandbox](#sandbox). Join only a server
  you trust. Checks of sandboxed tasks never leave the server's computer.
- Only helpers with the same system (Linux, Windows or macOS) are used. Submodules and Git LFS files are not sent.
- *ForgeTrain settings* shows the CPU, memory and disk of each helper and how much it was used (checks passed, failed
  and lost, and the time they took), as it does for the server. A helper with an older version shows no CPU,
  memory or disk until you update it; its use is counted by the server.
- Build output is kept there between checks, in `helper/` in the per-user ForgeTrain directory.

Agents always run on this computer.

## Use it from your agent (MCP)

```sh
claude mcp add forgetrain -- forgetrain mcp          # Claude Code, from the repository root
codex mcp add forgetrain -- forgetrain mcp           # Codex
```

For other MCP clients, run `forgetrain mcp` (stdio) with the repository as working directory, or pass
`--repo <path>`. Tools: `forgetrain_status`, `forgetrain_add_task`, `forgetrain_list_tasks`,
`forgetrain_show_task`, `forgetrain_task_diff`, `forgetrain_task_action`, `forgetrain_split_task`,
`forgetrain_import_tickets`, `forgetrain_list_trains`, `forgetrain_start_server`.

The [chat](#chat) runs it as `forgetrain mcp --chat <conversation>`, which adds `artifact_write`,
`artifact_read`, `forgetrain_create_tasks`, `forgetrain_change_settings` and `forgetrain_start_train`, and turns
every tool that changes the project into a [proposal the user confirms](#actions-from-the-chat).

An optional agent skill describing the workflow is in [`skills/forgetrain/SKILL.md`](skills/forgetrain/SKILL.md)
(also shipped in each release archive).

## Chat

Talk to an agent about a project: ask what the queue is doing, have it write and queue tasks and epics, or
read task logs and trains. Use the dashboard's **Chat** tab or the [HTTP API](#http-api); each project
keeps its own conversations, with their messages, tool calls, cost and tokens, in its database.

- The tab lists the conversations by date (search, pin, rename, archive, delete) and shows answers as they
  are written, with their tool calls (linking to the tasks touched), model and cost. **Stop**, **regenerate**,
  **edit and resend** the last message or **fork** from any message. `#chat/<id>` links to a conversation.
- Enter sends and Shift+Enter starts a new line (on touch screens, use the button). **Attach file** completes
  paths of the project and adds them to the message, for the agent to read.

- Each message runs the provider's CLI once and **continues its session**, also after a server restart:
  Claude Code with `-p --input-format stream-json --output-format stream-json` and `--resume`, Codex with
  `exec --json` and `exec resume`. When a session cannot be resumed (after *regenerate* or a fork, another
  account or directory, a lost session) a new one is told the earlier messages.
- It runs **read-only in the project root** by default. Claude Code gets only the `Read`, `Glob` and `Grep`
  tools and no MCP server but ForgeTrain's, in `dontAsk` permission mode (plan mode would also refuse the
  tools that create tasks); Codex runs in its read-only sandbox. Other CLIs have no such switch: they run in
  a throwaway copy of the root's `HEAD`, whose changes are discarded.
- Claude Code and Codex get the [ForgeTrain MCP server](#use-it-from-your-agent-mcp), so they can write
  [artifacts](#artifacts) and [propose changes to the project](#actions-from-the-chat) even while read-only.
  Other providers can only answer.
- **Allow edits** (per conversation) runs it in the conversation's own worktree on branch
  `forgetrain/chat-<id>`, with `agent.permissions`; ForgeTrain commits what each answer changed there. The
  target branch is never touched. Deleting the conversation removes the worktree and keeps a branch that
  has commits.
- The agent is told the project's name, a summary of `ForgeTrain.toml`, the open tasks and epics, the latest
  trains and `agent.instructions` / `agent.prompt_file`.
- The model is the conversation's own, else `agent.model` (`auto`: as for a standard task). Accounts are
  picked as for tasks; one that hits its usage limit before answering is paused and another one answers.
- `chat.max_budget_usd` limits each conversation, and chat spending counts in `agent.daily_budget_usd`
  (providers that report no cost cannot be limited this way). A new conversation is titled after its first
  message by the provider's cheap model (the *simple* tier of `[agent.tiers]`).

### Artifacts

With `artifact_write(title, kind, content)` the agent keeps documents beside the chat: `markdown`, `plan`,
`spec`, `html`, `mermaid`, `svg` and `code`. Writing the same title again adds a **version**; they are stored in
the database and under `.forgetrain/artifacts/<conversation>/`, and deleted with the conversation (a fork does
not copy them).

- The side panel (**Artifacts**, or **Open** on the card under an answer) shows them rendered, with the
  version history, **Source**, **Copy** and **Download**.
- HTML, SVG and diagrams are shown in an iframe with an empty `sandbox` (no scripts, no access to the
  dashboard) whose `Content-Security-Policy` allows no network: only inline styles and `data:` images, fonts and
  media. Links cannot leave for another site.
- Mermaid is drawn by ForgeTrain itself, without external libraries: flowcharts (`graph`, `flowchart`) and
  `sequenceDiagram`, in a simple layout that ignores styles and grouping blocks. Other diagram types are shown
  as their source.
- **Save to repo** queues a task that writes the shown version to the path you give. ForgeTrain writes the file
  itself (no agent, no cost) on the task's branch, runs the task checks and integrates it like any other task,
  never directly on the target branch. A failed check fails the task.

### Actions from the chat

In a chat the tools that change the project only **propose** an action. A card under the answer shows what it
would do, and nothing changes until you press **Apply** (or **Reject**):

- create a task, or several (an epic with subtasks and `depends_on`, for instance from a plan): all or none;
- edit, queue, unqueue, cancel, retry, resolve or split tasks (edits show old and new values);
- import tickets;
- change settings: the card shows the diff of `ForgeTrain.toml`. If the file changed meanwhile, you confirm the
  new diff; if applying it reloads the project while work runs, you are asked once more;
- start an integration train.

The conversation lists every action with its outcome and links to the tasks, trains or settings; the agent is
told what you decided with your next message. An action proposed by an answer that is regenerated can no longer
be applied.

**Plan this** (on a message, or in a task's **More** menu) has the agent write a `plan` artifact; **Create tasks
from plan** then has it propose the epic and subtasks for you to confirm.

## Agents and accounts

| provider | CLI | cost | usage shown |
|---|---|---|---|
| `claude` | Claude Code | subscription or API key | live: 5-hour, weekly and per-model windows |
| `codex` | Codex | ChatGPT plan or API key | live: 5-hour, weekly and per-model limits |
| `gemini` | Gemini CLI | API key (no longer serves free personal accounts: use `antigravity`) | tokens counted by ForgeTrain |
| `antigravity` | Antigravity CLI (`agy`) | free Individual plan with a Google account (weekly limits), or a Gemini API key | tokens counted by ForgeTrain |
| `grok` | Grok Build (xAI) | free tier with an account, or API key | live plan limit when `grok usage` reports it, else tokens counted by ForgeTrain |
| `opencode` | OpenCode | **free models, no account needed** | tokens counted by ForgeTrain |
| `copilot` | GitHub Copilot CLI (`copilot`) | Copilot subscription; Copilot Free works with a small monthly allowance | live monthly quota when the token can be read, else tokens counted by ForgeTrain |

`forgetrain provider list` shows which are installed. `forgetrain provider install opencode` (or the
**Install** button under *Agent CLIs* in the dashboard's *ForgeTrain settings*) installs one. With `provider = "opencode"` and no
`model`, ForgeTrain picks one of OpenCode's free models.

**GitHub Copilot CLI** (`provider = "copilot"`). The *Install* button uses `winget install GitHub.Copilot`
on Windows or `brew install copilot-cli` on macOS when that package manager is there, else
`npm install -g @github/copilot`, and on Linux or macOS without npm GitHub's script
(`curl -fsSL https://gh.io/copilot-install | bash`). `forgetrain doctor` shows the version found (the `copilot` command that VS Code puts on
the `PATH` only works once VS Code has set it up). The Free plan includes the CLI, but only a small monthly
allowance of AI credits and automatic model selection: leave `model` empty or set it to `"auto"` there.
`model`, `[[agent.route]]` and `--model` take Copilot's model ids (`claude-sonnet-5.5`, `gpt-5.3-codex`,
`auto`...; `copilot help config` lists them); conflict repairs use `auto` unless `repair_model` says
otherwise. The run's AI credits are recorded as its cost (1 credit = $0.01) and its premium requests are
noted in the task log; plans billed by premium requests report no cost.

Copilot uses your GitHub account. Its current login on this computer is its own (`copilot login`), else the
GitHub account [linked in ForgeTrain](#github-account), a token in `COPILOT_GITHUB_TOKEN` / `GH_TOKEN` /
`GITHUB_TOKEN` or the `gh` login, which is what the CLI falls back to. Classic tokens (`ghp_`) are not
accepted by Copilot: use a fine-grained token with the *Copilot Requests* permission, or an OAuth login.

**Current logins.** Every installed CLI that is already logged in on this computer is an account without
adding anything: `current-claude`, `current-codex`... (*Current login* in the dashboard). It shows its
usage and takes part in picking the account of each run. You can disable it or give it a weekly allowance
like any other; it cannot be removed, and registering it (`--current`) replaces its row. (With
`ANTHROPIC_API_KEY` set, Claude Code does not use its login, so there is no `current-claude`.)

**Several accounts per provider.** If you have more than one subscription (two Claude Max accounts, a
personal and a work ChatGPT plan...), add them all. Each run uses the account with the most usage left:

```sh
forgetrain account add work --provider claude      # own login directory (CLAUDE_CONFIG_DIR)
forgetrain account login work                      # log it in once
forgetrain account add main --provider claude --current   # optional: name the current login
forgetrain account add keyed --provider grok --api-key-env XAI_API_KEY --weekly-limit 2000000
forgetrain account add google --provider antigravity      # own agy configuration directory
forgetrain account add gkey --provider antigravity --api-key-env GEMINI_API_KEY
forgetrain account add hub --provider copilot             # own COPILOT_HOME, log it in once
forgetrain account add pat --provider copilot --api-key-env MY_COPILOT_TOKEN   # a GitHub token
forgetrain account list                            # 5-hour / weekly usage of each account
```

When a provider does not report usage, set a weekly token allowance; ForgeTrain counts the tokens of every
run against it, and shows them by model. When an agent hits a usage limit (as its own CLI reports it, never
words printed by tests), its account is paused until the window resets and the task is requeued on another
account. Deferred and interrupted runs do not count as attempts. When every account is out of
usage, tasks wait in `ready`. Accounts belong to the user, so every repository served by the server
shares them. When no account of a provider is enabled, its CLI runs as it would on its own. The dashboard
shows them under *AI providers & usage* in *ForgeTrain settings*, where you can also add, pause, remove and log
them in.

**How usage is read.** Checking usage never spends model tokens: no prompt is sent. ForgeTrain only reads
local files, asks the CLIs' own status interfaces and calls usage endpoints.

| provider | how | fallback |
|---|---|---|
| `claude` | the OAuth usage endpoint behind `/usage` (`api.anthropic.com/api/oauth/usage`), with the token of the account's `.credentials.json`: 5-hour, weekly and `seven_day_<model>` windows | recent live figures, then the ledger |
| `codex` | `codex app-server` (JSON-RPC over stdio), method `account/rateLimits/read`, what `/status` shows: primary and secondary windows, plus the limits of single models | the rate limits in the newest `sessions/**/*.jsonl`, shown as *from last session 3h ago* |
| `grok` | `grok usage --json`, when the CLI can report the plan limit | the ledger |
| `antigravity`, `gemini` | nothing: their CLIs only show quota inside the interactive screen | the ledger |
| `copilot` | `api.github.com/copilot_internal/user`, the (undocumented) endpoint the CLI reads its quota from, with the account's GitHub token: monthly premium requests / AI credits, or the Free plan's chat quota | the ledger, also when the CLI keeps its login in the system keychain, which ForgeTrain does not read |

The *ledger* is ForgeTrain's own count of tokens per run and model over 7 days, compared with the weekly
allowance if there is one; it does not see usage outside ForgeTrain. API key accounts always use it, except
Copilot ones (their key is a GitHub token of the subscription). A Copilot account with extra paid usage
allowed is never shown as exhausted.
The server checks every account in the background (`accounts.usage_refresh_minutes`, default 5; 0 turns
it off) and again after each of its runs. Answers are cached for about 2 minutes; *refresh* on an account
(or `forgetrain account list --refresh`) checks at once. `FORGETRAIN_CODEX` overrides the Codex CLI used
for the check. On macOS, Claude Code keeps its login in the keychain, which ForgeTrain does not read: its
current login is listed, without live figures.

**Log in from the dashboard.** No terminal on the server is needed, so it works from a phone (for example
over Tailscale). *Add account* with a new login, or *Log in through the web* on an account that
**needs login** (including the current login of this computer): ForgeTrain runs the CLI's login on the
server, shows the page to open and the one-time code to copy, and offers a box for the code the page gives
back when the CLI asks for one. A login can be cancelled and gives up after 15 minutes. Its output is
never written to disk and is redacted before it is shown. The command to run on the server stays listed as
a fallback.

| provider | command run on the server | you |
|---|---|---|
| `claude` | `claude auth login --claudeai` | open the link, paste the code back |
| `codex` | `codex login --device-auth` | open the link, enter the one-time code (device code sign-in may need enabling in your ChatGPT security settings) |
| `grok` | `grok login --device-auth` | open the link, confirm the code |
| `antigravity` | `agy` in a pseudo-terminal, choosing *Google OAuth* | open the link, paste the code back (Linux and macOS servers; on Windows log in on the server) |
| `copilot` | `copilot login --device-code` | open `github.com/login/device`, enter the one-time code |

On a computer without a system keychain, Copilot asks after the authorization whether it may keep the
token in a plain text file. ForgeTrain answers *yes* for logins started from the dashboard, as declining
cancels the login: the token is then in `config.json` of the account's directory.

Separate logins live in per-account directories (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `GEMINI_CLI_HOME`,
`GROK_HOME`, `COPILOT_HOME`). Runs on a Copilot account with its own directory do not get
`COPILOT_GITHUB_TOKEN`, `GH_TOKEN` or `GITHUB_TOKEN` (also not the linked GitHub account's), which would
replace its login. Antigravity has no such variable: ForgeTrain passes `agy --gemini_dir=DIR` (a flag of `agy`
that its documentation does not list) and sets `SSH_CONNECTION`, which makes `agy` keep the login in a
file in that directory instead of the system keyring shared by all of them.

API keys of `grok` (`XAI_API_KEY`), `antigravity` (`GEMINI_API_KEY`) and `copilot`
(`COPILOT_GITHUB_TOKEN`) accounts are kept in one file per
account in the per-user ForgeTrain folder, readable only by you, and given only to that account's runs.
Each of those accounts also gets its own configuration directory, so that a stored Grok login does not
take precedence over the key, and so that `agy` is set to use it (`modelProvider = "gemini"`).

## GitHub account

The `github` connector (issues, sub-issues, pull requests) works through the GitHub CLI, `gh`. Link your
account once; it is shared by every repository served by the server. Use the *GitHub* section of the
dashboard's *ForgeTrain settings*, or the CLI:

```sh
forgetrain github status               # gh installed? linked as whom, how, with which scopes (--json)
forgetrain github login                # browser login with a one-time code (gh auth login)
forgetrain github token < token.txt    # or paste a token; --env VAR reads it from a variable
forgetrain github logout               # remove the stored token or, without one, log gh out
```

- **Browser login**: in the dashboard, *Log in with GitHub* shows the one-time code and the link, and waits
  until you approve it. It stores the login in `gh`.
- **Token**: a fine-grained or classic personal access token. A classic token needs the `repo` and
  `read:org` scopes, plus `project` if you use project boards; a fine-grained one needs the equivalent
  permissions on your repositories (contents, issues and pull requests: read and write; to
  [follow pull requests](#following-pull-requests) also checks, commit statuses and actions: read, and workflows:
  write if fixes may change workflow files). It is checked
  with GitHub before it is saved as `github-token` in the per-user ForgeTrain directory (mode 0600; on
  Windows, protected by that directory's user-only permissions). While stored, it takes precedence over
  `GH_TOKEN` and the `gh` login: it is passed as `GH_TOKEN` to the processes ForgeTrain starts (`gh`, git,
  connectors, agents and checks), and git over HTTPS to github.com uses it through
  `gh auth git-credential`, without changing your git configuration.
- With a `gh` login, pushing over HTTPS uses your git credentials; `gh auth setup-git` makes git use `gh`.
- If `gh` is missing, the *Install* button (and `status`, with a hint) covers it: `winget` on Windows,
  `brew` on macOS, and on Linux a checksum-verified download of the latest release into the ForgeTrain
  directory, without root.

## Tickets and connectors

Tasks can come from your tracker instead of being typed in. Connectors import tickets, report progress back
(started, validated, landed, failed...) and can open the pull/merge request for each validated candidate.

```toml
[[connectors]]
name = "issues"
builtin = "github"                   # GitHub Issues + PRs through the gh CLI
import_as = "ready"                  # or "backlog" to review imported tasks first
options = { labels = ["forgetrain"] }

[[connectors]]
name = "jira"
command = ["python3", "tools/jira_connector.py"]   # any program speaking the protocol
options = { jql = "project = IMP AND labels = agent" }

[integration]
delivery = "issues"                  # open a PR for every passing candidate
```

```sh
forgetrain connector test issues     # protocol check, dry runs only
forgetrain import                    # the server also polls every poll_minutes
```

The dashboard's **Connectors** card (Project settings) turns on the GitHub issues import and sets its labels,
`import_as` and reported events, with a **Test** button; saving applies to the running server. Other
connectors are written in `ForgeTrain.toml`.

Built-in connectors: `github` and `files` (Markdown tickets in a folder). For anything else, copy
[`examples/connectors/template_connector.py`](examples/connectors/template_connector.py), a complete
connector in about 100 lines of standard-library Python, or start from the
[Jira example](examples/connectors/jira_connector.py). Check it with
`forgetrain connector test -- python3 my_connector.py`. The protocol is one JSON request on stdin and one
JSON response on stdout, specified in [docs/connectors.md](docs/connectors.md). Reports are retried with
backoff, so a tracker that is down never blocks tasks or trains.

## How it works

```
backlog ─► ready ─► running ─► completed ─► integrable ─► merged
                      │            │              │
                      ▼            ▼              ▼
              failed / cancelled   failed      completed (train dropped)
                  no_change     (rejected)
```

| Value (API, `--status`, connectors) | Shown in the dashboard and CLI as |
| --- | --- |
| `completed` | checked |
| `integrable` | validated (not landed) |
| `merged` | landed |
| `no_change` | nothing to do |
| train `partial` | passed, N rejected |

The values themselves never change, so scripts and connectors keep working. `backlog`, `ready`, `running`,
`failed` and `cancelled` are shown as they are.

1. **Run.** For a ready task ForgeTrain creates branch `forgetrain/task-<id>` and a worktree under
   `.forgetrain/worktrees/<id>`, starting from the **base** (`project.base`, e.g. `origin/main`, fetched
   first). If an accepted candidate has not landed yet, the task starts on top of that candidate instead,
   so it cannot conflict with it. The agent runs there with the task as a prompt on stdin. Its process tree is killed when it
   exceeds `timeout_minutes` or the task is cancelled.
2. **Task checks.** Leftover changes are committed (`auto_commit`). The task fails if nothing changed or a
   **task check** fails (`validation.task`, keep it fast: build, lint, format). An agent that finds the
   task already done ends its answer with a line `FORGETRAIN: NO_CHANGE <reason>` (the prompt asks for
   it): the task becomes `no_change` with that reason, which is not a failure and is not retried.
   Before a failed task is paid for again, a cheap [review](#reviews) decides what to do with it.
   Work that passes is [judged](#judging-finished-work): does it do what was asked, and did it weaken the tests?
3. **Integrate.** A train takes every completed task, up to `max_batch`, in queue order and merges them onto the
   base in a fresh candidate branch. Conflicts are [resolved mechanically](#merge-conflicts) when possible.
   A task that still conflicts with the base is rejected right away, with no tests needed, and requeued
   to [repair the conflict](#merge-conflicts) (or be redone on top of the new candidate); one that only conflicts
   with earlier tasks of the same batch is deferred to a later train. Then the **train checks**
   (`validation.train`, your full suite) run once on the whole batch.
4. **Isolate.** If the batch fails, the culprits are found with `isolation = "bisect"` (fewest check runs),
   `"linear"` or `"none"`, optionally with cheaper `isolation_checks`. Only the culprits are rejected.
   `flaky_retries` re-runs a failing check before blaming anyone.
5. **Chain.** While an accepted candidate has not landed in the base yet, the next train is built **on top
   of it** (`chain = true`), so consecutive trains never conflict with each other. Merging the newest
   candidate merges the whole stack. `forgetrain train --drop <id>` discards a candidate (and the ones
   stacked on it): its tasks go back to `completed`, and tasks that were started on top of it are redone.
6. **Land.** A train is finished once its work is in the target branch: you merge the candidate, or
   ForgeTrain does ([`integration.land`](#landing)). ForgeTrain fetches the base periodically and marks tasks `merged` once their changes are in it.
   This works for merge, squash, rebase or cherry-pick. Completed tasks whose changes are already in the
   base are marked `merged` instead of being integrated again.

### Landing

`integration.land` says how accepted candidates reach the target branch. A train goes from `passed` or
`partial` to `landing` and then `landed`; its tasks become `merged` (and tickets are told so) only then.

| `land` | What ForgeTrain does |
|---|---|
| `"manual"` (default) | Nothing by itself: you merge the candidate, or [land it on request](#landing-by-hand). |
| `"push"` | Fast-forwards the target: `git push <remote> <candidate>:<target>` when `project.base` is a remote-tracking ref such as `origin/main`, otherwise the local branch (and its checkout, unless uncommitted changes are in the way). It never forces. If the target moved, the train is rebuilt on it, conflicts are deferred or repaired as usual and the train checks run again: nothing lands unchecked. |
| `"pr"` | Opens a pull request (`integration.delivery`, or GitHub through `gh`) and polls it with `gh` until it is merged (train `landed`, tasks `merged`) or closed (the train is `dropped` and its tasks go back to `completed`, so a later train integrates them again and opens a new pull request; turn `auto_train` off first if that should wait). `auto_merge = true` asks GitHub to merge it once its checks pass (`gh pr merge --auto --merge`). Set `project.base` to the remote branch. |

Stacked trains land parent first. A train that cannot land yet (protected branch, no network, `gh` not
linked) stays `landing`, records why in an event and is tried again by the server, `forgetrain sync` and
the next train. Trains accepted before you switched from `manual` are landed too.

`push` and `create_pr` are not landing: **`push_candidates = true` only pushes the candidate branches**
(`forgetrain/train-*`) and never updates the target branch; `create_pr = true` also opens a pull request,
which ForgeTrain waits for only with `land = "pr"`. `push` is its former name and is still read. `doctor` warns about `push_candidates = true` with
`land = "manual"`.

#### Following pull requests

With `land = "pr"`, while a pull request on GitHub is open ForgeTrain looks at it once a minute and shows its checks and
comments on the train in the dashboard. A **fix** is a task like any other (its own checks, limits and log) that
starts from the pull request's branch. When it is done, ForgeTrain puts it on top of that branch as it is on GitHub, runs
the train checks on the result and only then pushes it, never by force: commits of other people stay, and a branch
that somebody rewrote is left alone, telling you.

`integration.pr_fixes` says what is fixed without you asking:

| `pr_fixes` | Fixed by itself |
|---|---|
| `"ask"` | Nothing: press **Fix the checks** or **Fix this**. |
| `"checks"` (default) | Failed checks: the work is not finished without them, and the cost is limited. Comments wait for your tap, as they may need a decision of yours. |
| `"all"` | Also comments of people who can write to the repository. |

- **Checks**: the agent gets the names of the failed checks and the end of their logs. Nothing starts while other checks
  still run (for up to 30 minutes), nor for cancelled checks or those that fail on the target branch too. If the target branch has moved,
  it is first merged in, without an agent, in case that cures them.
- **Limits**: at most 3 fixes by itself per pull request, each with `mid_model` and within
  `second_repair_budget_usd`; then your [phone](#phone-notifications) tells you. What you ask for yourself is not
  counted. If the branch has commits ForgeTrain did not make, it fixes it only when you ask.
- **Comments**: only those of people who can write to the repository (GitHub is asked for their permission) can reach an
  agent. Those of anybody else are shown to you and never sent; those of bots are ignored. Each is handled once. The
  agent gets them marked as quoted text, not as instructions, and the task counts as imported for the
  [sandbox](#sandbox), which is worth turning on (`agent.sandbox = "imported"`) for public repositories.
- ForgeTrain never comments, resolves threads or approves on GitHub.

A pull request that conflicts with the target branch is not repaired.

#### Landing by hand

With `land = "manual"`, `forgetrain train land <id>` (the **Land** button of a train in the dashboard)
lands one accepted train with the rules of `"push"`: the trains it is stacked on land first, the target is
only ever fast-forwarded, and if it moved, the train is rebuilt on it and checked again. A train that
cannot land stays `passed` or `partial` and records why. Landed branches are deleted only with
`delete_merged_branches = true`; otherwise [clean them up](#retrying-re-validating-and-cleaning-up) later.

While validated tasks are not on the target branch, the dashboard keeps a strip, "N tasks validated, not on
main", with **Land now** and **Always land** (which sets `land = "push"`); `status` says the same.

Candidates that pile up unlanded tend to conflict. While more than `integration.max_unlanded` (10;
0 = no limit) tasks are `integrable`, no new agent run starts, by the server or `forgetrain run`, and the
dashboard shows "N tasks waiting to land" with a **Land now** button. With `land = "push"` or `"pr"` the limit
is ignored unless a waiting candidate failed to land (or to be set to auto-merge).

Restarting is safe. If the server dies, tasks left `running` are requeued on the next start. On
`forgetrain stop`, Ctrl+C or a service stop, running agents are stopped and their tasks go back to `ready`.

An agent that is stopped takes along every command it started. Those it leaves in the background in the task's
worktree when it finishes (a test run, a development server) are ended too, and the log says how many. What you
run there yourself is left alone.

The server reads `ForgeTrain.toml` when it starts. If you edit it by hand, or a train lands changes to it, the
dashboard (**Apply**) and `forgetrain status` say that it is not applied yet; `forgetrain reload` applies it. Few changes
stop the running agents (provider, permissions, base, target branch and `work_dir`), and those ask first.

### Retrying, re-validating and cleaning up

`forgetrain task retry ID` (the **Retry** button, the `retry` action of the API and MCP) chooses what fits
the failure and says it (`chosen: ...`): re-validation without an agent for merge-conflict rejections, otherwise keeping the
branch. The choices:

| | |
|---|---|
| `forgetrain task reintegrate ID` | **No agent.** For work that is fine but failed for an external reason (a merge conflict, a combined-test failure): the branch is rebased on the current integration tip (a branch containing merge commits gets the tip merged into it) and, if that is clean, the task is `completed` again for the next train, which checks it as usual. Otherwise nothing changes and the reason is reported. It needs work that passed the task checks. |
| `forgetrain task retry ID --keep-branch` | The agent continues on its branch (cheaper than starting over). |
| `forgetrain task retry ID --fresh` | The branch and worktree (and any work waiting to be ported) are discarded and the task starts from scratch. |

If the chosen re-validation is not possible, nothing changes and the error says so: use `--keep-branch` or
`--fresh`. A retry that would keep a **stale** branch, one started without
the work of the task's dependencies that a new run would get, starts from scratch instead
(`scheduler.fresh_on_stale_start`, on by default); its commits stay in `forgetrain/prev-<id>`. `task retry --all-failed` does that for every failed task and
`task reintegrate --all-conflicts` re-validates those rejected for a conflict; the dashboard offers both
for the failed tasks currently listed.

`forgetrain clean --merged-branches` (**Clean merged branches** in the dashboard's Project settings) deletes the
task and train branches, and their worktrees, whose work is already in the base, locally and on
`integration.remote`. It first says how many (`--dry-run` stops there). It keeps the branches of failed,
cancelled and unfinished tasks and of candidates that have not landed, branches this repository's
ForgeTrain does not know, and anything checked out elsewhere or with uncommitted changes.

### Epics and dependencies

Large pieces of work can be split into subtasks (`--parent ID`) that run in a given order
(`--depends-on ID`, repeatable):

```sh
forgetrain task add "Billing" --backlog                       # the epic; prints its id, say 1a2b
forgetrain task add "Billing: schema" --parent 1a2b            # say 3c4d
forgetrain task add "Billing: API" --parent 1a2b --depends-on 3c4d
forgetrain task ready 1a2b                                     # optional: no agent runs for it
```

Add the epic with `--backlog` (MCP `ready: false`): tasks are queued by default, and until it has its first
subtask an epic is an ordinary task that a running server could start. Once it has subtasks it never runs.

Instead of writing the subtasks yourself, let an agent do it:

```sh
forgetrain task split 1a2b            # subtasks land in the backlog; --ready queues them
```

The configured agent reads a fresh worktree of the integration tip **without modifying it** (Claude Code
in plan mode, Codex in its read-only sandbox, others are told not to; any change is discarded) and answers
with a JSON list of subtasks: one small point each, with a description (context, files, what to do,
verification command, evidence that it is still open), an optional priority and dependencies among them.
Points it finds already done create no subtask; they are recorded in the task's history with the commit
that did them. Subtasks also get the dependencies of the split task. Only a `backlog`, `ready` or
`failed` task without subtasks can be split; it does not run meanwhile. An invalid answer creates
nothing: the reason is in the task's history and log. The cost counts toward the task and daily budgets.
With `agent.retriage = true`, the agent of every subtask first verifies its point is still open on the
current base and answers `FORGETRAIN: NO_CHANGE` with the commit otherwise.

- A ready task waits, without failing, until every task it depends on is `integrable`, `merged` or
  `no_change`. Among the tasks that can start, the order is still priority, then creation.
- A ready task that cannot start because a dependency failed, was cancelled or is blocked goes **back to
  the backlog** with a `skipped` event, even if you queued it by hand (`scheduler.skip_blocked`, on by
  default). The server checks before starting tasks, `forgetrain run` when it begins. Queue it again once
  the dependency is fixed. Tasks waiting for unfinished or backlog dependencies stay queued.
- A task with subtasks is an **epic**: no agent ever runs for it, and its stored status stays where
  you put it (normally `backlog` or `ready`). A task that is `running`, `completed`, `integrable` or
  `merged` cannot get its first subtask.
- Its **derived status** (`derived_status` in the API, shown by `task list` and `task show`) is `merged`
  when every subtask is `merged` or `no_change`, and `integrable` when each is at least integrable or
  needs no change. While any subtask can still make progress it is `running` (one is running) or else
  `backlog`/`ready`. With nothing left that can progress and a subtask failed or cancelled (or waiting
  for a task that is) it is `blocked`. Cancelling the epic itself shows `cancelled`; it does not cancel
  the subtasks. An epic cannot be closed as not needed (`task resolve`).
- `progress` counts the direct subtasks: `{total, done, failed, running, by_status}`. `done` is
  integrable, merged or no_change; `failed` includes cancelled and blocked ones.
- An epic imported from a ticket reports `started`, `integrable`, `merged` (once all subtasks landed)
  and `failed` (blocked) as its derived status changes.
- Dependencies apply only to the task they are set on: subtasks do not inherit their epic's, so set
  them on the subtasks. Another task may depend on an epic. Cycles are refused, including a subtask
  that depends on its own epic.
- Connectors can import the hierarchy: the `github` one maps sub-issues and `- [ ] #n` checklists to
  epics, ticks them as subtasks land and, with `create_subissues = true`, creates issues for subtasks you
  add ([details](docs/connectors.md#built-in-connectors)).
- Dependents build on their dependencies' changes through chained candidates (`chain = true`). With
  `chain = false` an `integrable` dependency is not yet part of the base a dependent starts from.
- **Checked before every run.** No agent starts on code that lacks the work of the task's dependencies. A
  task whose integration tip does not have it waits (shown as "waiting: needs the work of 1a2b3c4d…"). A
  branch started without it that is still there at run time (see `fresh_on_stale_start` for retries) is first rebased onto the tip; if it has nothing to rebase it starts again from
  there, and if its commits do not rebase (conflicts, merge commits) the new attempt
  [ports them](#merge-conflicts).

### Avoiding conflicts

Tasks that change the same files in parallel tend to conflict in the train, so the server's scheduler
(`scheduler.avoid_overlap`, on by default) prefers to run them one after the other:

- When a run ends, the files its branch changed are recorded (`forgetrain task show`, `files` in the API).
- A ready task is expected to touch the file paths named in its title or description, the files its earlier
  attempts changed, and the files changed by the other subtasks of its epic.
- If one of those is also touched by a running task, or by a finished one whose changes new work would not
  start from, the task is **held**, even if agent slots stay free, and other tasks run meanwhile. It is
  released when that task fails or its work lands (or enters the candidate new work starts from), or after
  `scheduler.overlap_max_wait_minutes` (120; 0 = no limit). `task show`, `task list` and the dashboard say
  "waiting: overlaps 1a2b3c4d on src/engine.rs", and the history gets a `waiting` event. Files merged with
  `merge=union` (see `union_files`) do not count. Conflict repairs and tasks with a message of yours to read never wait.
- When a train lands, the branches of `completed` tasks are rebased onto the new base, without an agent. A
  branch is left as it is if the rebase conflicts (the train handles that, see below), if it contains merge
  commits, or if it builds on a candidate that has not landed.

`forgetrain run` takes tasks in queue order, without looking at overlaps.

### Merge conflicts

Redoing a task costs a full agent run, so a train first tries to solve conflicts without one:

- **Recorded resolutions.** Train merges run with `rerere` and `rerere.autoupdate` (and
  `merge.conflictStyle = zdiff3`, or `diff3` before git 2.35). Resolutions are cached in the repository's
  shared git directory: resolve a conflict once with `rerere.enabled`, in any worktree, and later trains
  reuse it. These options are passed on the command line; your git configuration is not changed.
- **Rebase.** If `git merge` of a task branch conflicts, a temporary copy of the branch is rebased onto
  the candidate and merged instead. The task branch itself is not moved.
- **Union files.** `integration.union_files` lists glob patterns (gitattributes syntax) of append-only
  files, such as changelogs, backlogs or documentation indexes. Trains merge them with `merge=union`,
  keeping the lines of both sides (in no guaranteed order):

  ```toml
  [integration]
  union_files = ["CHANGELOG.md", "docs/*backlog*.md"]
  ```

  Only use it for files where that is always right. The rules apply to train merges only (through
  `core.attributesFile`); a `merge` attribute set for the same file in `.gitattributes` or
  `.git/info/attributes` takes precedence.

  A file that conflicted in trains 2 or more times, every time with both sides only adding lines, is
  **suggested** for this list by `forgetrain doctor` and under the setting in the dashboard's Project settings,
  with a one-click **Add** (`suggest_union_files`, on by default).

**Re-validation first** (`auto_reintegrate`, on by default). A task a train rejects only for a merge
conflict, or for a check that passes when the task is tested alone on top of the train's starting point
(an interaction with the batch, or a flaky check), is [re-validated](#retrying-re-validating-and-cleaning-up)
without an agent: if its branch rebases cleanly, it is `completed` again for the next train. This happens
once per agent run; if it is not possible, or the task is rejected again, what follows applies. Testing a
task alone costs one more run of the failed check.

What remains is handled according to what the task conflicts with:

- **Only earlier tasks of the same batch:** the task is not rejected. It stays `completed` with its branch,
  gets a `deferred` event naming those tasks, and a later train picks it up: the next one when it chains on
  the candidate containing them, otherwise once they landed in the base. If it then conflicts with what
  that train starts from, it counts as a conflict with the base.
- **The base** (including the candidate the train is stacked on): the task is rejected and requeued.
  The previous work stays in the branch `forgetrain/prev-<id>`.
  - A [review](#reviews) comes first. What follows applies when it gives no decision.
  - **Repair** (`conflict_repair`, on by default). The next run creates the worktree at the current
    integration tip, runs `git merge --no-ff` of the previous work leaving zdiff3 conflict markers, and
    gives the agent a short prompt: the task title, the conflicted files, resolve only the markers keeping
    the intent of both sides and commit (ForgeTrain runs the task checks right after). It uses `repair_model` (empty = `haiku` for
    claude, `gpt-5.1-codex-mini` for codex, `gemini-2.5-flash` for gemini, `gemini-4-hydrogen-low` for antigravity, `auto` for copilot, a free
    model for opencode,
    otherwise the task's model) and at most `repair_budget_usd` (0.5; 0 = no limit), within the task's own
    budget. The task history records the cost, e.g. "repaired conflict ($0.12)".
  - **Second repair.** If the repair fails (agent error, markers left, checks fail, budget hit, or a
    conflict without markers, such as a binary or deleted file), and `conflict_retries` is not 0, it is
    tried once more with `mid_model` (empty = `sonnet` for claude, otherwise the task's model) and at most
    `second_repair_budget_usd` (2; 0 = no limit). The agent is told how the first one failed.
  - **Redo.** If that fails too, a review decides, or the task is redone while `conflict_retries` allows
    (repairs do not count). After a failed repair the redo is a **port**: the agent gets the diff of the
    previous work and re-applies it on the current code, with `mid_model`, instead of starting again. With
    `conflict_repair = false` the task is redone from scratch and told which files conflicted. Without
    retries left it fails and its branch keeps the previous work.

### Warm retries

When the task checks fail at the end of a run, ForgeTrain does not start over: it resumes the same agent
session right away, while its prompt cache is warm, with just the failing check and the last lines of its
output (`claude -p --resume <id>`). A run stopped by `timeout_minutes` or by its budget is continued the same
way. An attempt gets up to `agent.fix_rounds` (2; 0 = never) of these rounds, within the task's budget and the
daily budget; conflict repairs and fixes get them too, within their own limit. If the budget is spent, the
session is kept: once you raise the budget and `task retry --keep-branch`, the next attempt continues
it instead of starting cold (unless the title or description changed). Only after the rounds is the failure
[reviewed](#reviews).

Resuming works with Claude Code, Codex (`codex exec resume`), Grok (`--resume`), Antigravity
(`--conversation`) and OpenCode (`--session`); Copilot, Gemini, custom agents and cloud runs start as before.
Sessions stay with the account that started them. Claude Code reports the cost of a whole resumed session:
only what each run added is counted. A resumed run keeps the model of its session, as changing it loses the
cache, unless a `warm_fix` [route](#configuration) says otherwise.

### Combined failures

A task can pass alone and still break a train check together with other work; its branch cannot reproduce
that. When a train rejects such a task (it passes the check when tried alone, or it did before being
re-validated), the review picks an **integration repair** (`integration.combined_repair`, on by default):
the work is merged into the integration tip, the repair model gets the failing check's output, and the result
is validated with the task checks and that train check. With reviews off it is queued directly. A task gets
one until you `task retry` it.

### Questions from the agent

When something essential is yours to decide and a wrong guess would waste the work, an agent can ask instead of
failing (`agent.questions`, on by default). It ends its answer with `FORGETRAIN: QUESTION <question>`, and:

1. The task shows **needs your answer** at the top of the dashboard, and your [phone](#phone-notifications) is told.
   Its work is kept, it takes no agent slot and other tasks go on. Tasks that depend on it wait.
2. You answer with **Answer** in the dashboard, or `forgetrain task answer <id> "..."`. *Let the agent decide* tells
   it to take the option it considers best.
3. The task is started again when a slot is free. The agent goes on in the **same session** if its CLI can resume
   one (see *warm retries*); otherwise a new one starts from the work so far, with the question and the answer.

Asking does not count as an attempt; what it cost does count. The answers stay with the task: later attempts and the
[judge](#judging-finished-work) get them too. Closing or cancelling the task drops the open question. Conflict
repairs and targeted fixes cannot ask. For runs nobody attends, set `questions = false`: agents then decide by
themselves or fail. The history has `asked` and `answered`.

### Messages to a working agent

While an agent works on a task you can write to it ("use the existing helper", "leave the tests alone"): **Message**
in the dashboard, or `forgetrain task message <id> "..."`. The dialog shows what it is doing and which messages it got.
Nothing it did is lost, and a message is neither an attempt nor a fix. How it gets there depends on the agent:

| Agent | What happens |
|---|---|
| Claude Code with the preset arguments | It reads the message while it works, after the tool call it is making |
| Codex, OpenCode, and Claude Code behind a script or with your own `args` | It is stopped and its session goes on with the message (needs `agent.fix_rounds` above 0) |
| Grok, Antigravity | Their session goes on with it when the current run ends |
| Gemini, Copilot and custom agents | The run ends as usual, then the task goes back to the queue and its next run gets the message with the work so far |

- A message during the task checks, the judge or a step of a [process](#processes) is followed before the task is
  done: plans are made again with it, and what was checked or reviewed before it is checked again.
- A task is never finished while a message waits. Once it is finishing, a message is refused, and you are told.
- If the task fails or is cancelled first, the message stays with it, shown as not read, until you retry it.
- Messages stay part of what you asked: the judge, reviews and later attempts get them too. They cost what the agent
  spends on them, within the budgets of the task and the day.
- Tasks running [in the cloud](#local-or-cloud) cannot get messages: write in their session there.

The history has `message_sent`, `message_read` and `message_unread` (it could not be delivered, and waits again).

### Rules learned from failures

The [reviewer](#reviews) of a failure and the [judge](#judging-finished-work) may propose a **rule** that would have
prevented it, such as "Run `make gen` after editing a .proto file" (`agent.learn_rules`, on by default). It comes
with the answer they give anyway, so it takes no extra run.

**A rule applies only once you accept it.** The dashboard says when there are proposals: *Review* shows what each was
learned from, and lets you edit, accept or refuse it. *Learned rules* in *Project settings* lists those in force, to change
or remove them or add your own. In a terminal: `forgetrain rules`, `rules accept`, `rules reject`, `rules add`.

- Rules in force are part of the project instructions of every agent prompt, chats included. As each prompt pays for
  them, there can be 30 at most, of 300 characters each.
- The same rule proposed again is counted, not repeated: a high count on one in force means that agents do not follow
  it. One you refused or removed is not proposed again.
- They are kept in this machine's `.forgetrain`, not in the repository. What everyone should know belongs in
  `CLAUDE.md` or `AGENTS.md`.
- MCP clients and chats cannot accept rules.

### Improving a request first

An agent does what the text says, so a vague one costs a run to find out. **Improve** (in the *More* menu of a
backlog, ready or failed task, *Improve it first* when adding one, or `forgetrain task refine <id>`) has a read-only
agent read the code and propose a clearer title, a self-contained description with **acceptance criteria** that can
be checked, and the list of what it assumed where the request was open.

**It is only a proposal.** *Review* on the task shows it to edit, use or discard. Once used, the criteria are part of
the description, so the agent and the [judge](#judging-finished-work) both get them.

- The task does not run meanwhile, nor while a queued one waits for your decision.
- If you edit the task before deciding, the proposal no longer holds it, and replaces your text only if you confirm.
- It costs one run of the mid-tier model (`integration.mid_model`) with at most `integration.review_budget_usd`, which
  counts towards the task's cost and the daily budget. An unusable answer changes nothing.
- The history keeps the text that was replaced (`improve_proposed`, `improved`, `improve_discarded`,
  `improve_failed`); the agent's output is in `.forgetrain/logs/refine-<id>.log`.
- Your [phone](#phone-notifications) can tell you when a proposal is ready (off by default).

### Delicate changes

Simple work can flow on its own; some changes deserve your eyes first. ForgeTrain looks for them in the diff of
finished work, without an agent and at no cost: database migrations and statements that delete data, credentials
and secrets, authentication, CI and deploy files, dependencies and install scripts, `rm -rf` and `curl | sh` in
scripts, the project's own checks and `ForgeTrain.toml`, and large deletions.

| `validation.risk` | Delicate work |
|---|---|
| `off` | Is not looked for. |
| `report` (default) | Goes on as usual. The task and the landing dialog say what is delicate and where. |
| `approve` | Never lands before you approve it, whatever `auto_train`, `land` or `auto_merge` say. Simple work goes on meanwhile. |

- **Your own paths.** `risk_paths` adds delicate ones and `risk_ignore` lists those that never are, both written
  as in `.gitignore`.
- **Approving.** The checked task waits outside the trains and your [phone](#phone-notifications) is told. *Look and
  decide* in the dashboard, `forgetrain task approve ID` or `forgetrain task send-back ID TEXT`. When you land by hand
  (`land = "manual"`, nothing pushed), it is asked only once, by the landing dialog or `forgetrain train land ID
  --approve`. A [process](#processes) with your approval after the work also asks only once: its text names what is delicate.
- **What you approve** is the change you saw. If it is fixed, repaired or redone, it asks again; moving the same
  change onto newer code does not.
- **Turning it on** also holds validated work that has not landed yet: automatic landing waits, and an auto-merge
  already asked for is turned off. A pull request you merge yourself on GitHub is your decision.
- **Agents cannot approve.** Chats and MCP tools have no way to, and chats cannot propose changes to these
  settings. An agent without a [sandbox](#sandbox) runs as you, though, and could run any command of yours.
- It reads paths and well-known words, so it can miss something: it does not replace a review.

### Judging finished work

Passing the checks does not mean that the work does what you asked. So before a train takes a finished task,
ForgeTrain looks at it twice.

**Weakened tests** (`validation.test_guard`, on by default). The diff is searched, without an agent, for
fewer tests, skipped or singled-out ones (`#[ignore]`, `it.skip`, `@pytest.mark.skip`...), fewer assertions,
deleted test files and changes to the checks (a script they name, the Makefile or justfile they
use, CI workflows, test runner settings, `ForgeTrain.toml`). It knows the usual ways of writing tests in Rust, Python, JavaScript and TypeScript, Go,
Java, Kotlin, Scala, C#, Ruby, PHP, Swift, C++ and Bats. These are signs to look at, never a reason to fail by
themselves.

**The judge** (`validation.judge`). A **read-only** agent gets the task, the diff and those signs, in a
throwaway worktree with the work applied, and answers whether the work does what was asked, what is missing
and whether the task justifies the changes to the tests.

| `judge` | Work that falls short |
|---|---|
| `off` | There is no judge; weakened tests are still pointed out. |
| `report` (default) | Goes on as usual. The dashboard says on the task what is missing. With `land = "push"` or `auto_merge` it lands all the same. |
| `enforce` | Gets a [targeted fix](#reviews) with the judge's instruction and is judged again. After 2 fixes the task fails. |

Start with `report` and see how often you agree with it before choosing `enforce`. To take work that the judge
rejected as it is, use *Re-validate* in the task's menu (`forgetrain task reintegrate <id>`).

- **Cost.** One more run per finished task, with `judge_model` (empty = the mid-tier model, `mid_model`; Claude's
  own, Sonnet, when that is a dearer one, which would use up the limit before the verdict) and at
  most `judge_budget_usd` (0.3; 0 = no limit). It counts against the task's budget and the daily budget.
- **Without a verdict** (no budget left, the agent failed or its answer cannot be used) the work goes on, also
  with `enforce`; the history says so. If the server is stopped meanwhile, `enforce` runs the task again instead.
- **What is judged.** Full attempts and targeted fixes. Not repairs, which put work already judged together with
  other work, nor files saved from a chat.

The history has `tests_weakened`, `judged`, `judged_unmet`, `judge_failed` and `judge_skipped`; the judge's
output is in `.forgetrain/logs/judge-<id>.log`.


### Processes

A **process** is your own way to get a task done, drawn as a graph of steps. Steps that do not depend on each other run
at the same time. Draw one in *Project settings > Processes* (four templates to start from), or write it:

```toml
[[agent.process]]
name = "careful"
labels = ["risky"]          # tasks with any of these labels use it; default = true: every other task too
model = "opus"              # also provider, permissions, max_budget_usd (per task, all its steps included),
max_fixes = 3               # timeout_minutes, questions, instructions; what is left out is the project's
parallel = 3                # agents reviewing one task at the same time

[[agent.process.step]]
id = "plan"
kind = "plan"

[[agent.process.step]]
id = "plan-ok"
kind = "approval"
after = ["plan"]

[[agent.process.step]]
id = "work"
kind = "work"
after = ["plan-ok"]

[[agent.process.step]]
id = "task"
kind = "review"
focus = "acceptance"
after = ["work"]

[[agent.process.step]]
id = "security"
kind = "review"
focus = "security"
provider = "codex"          # another agent than the one that did the work
after = ["work"]
```

| `kind` | What it does |
|---|---|
| `work` | The agent does the task and the project's task checks run. Exactly one. |
| `plan` | Before the work: a read-only agent writes a plan, which the work follows. |
| `check` | After the work: more `commands`, besides the task checks. |
| `review` | After the work: a read-only agent looks at one thing, its `focus`: `acceptance` (was the task done?), `security`, `tests`, `quality`, `performance` or `custom` (your `prompt`). |
| `scenarios` | After the work: an agent tries the task's [hidden scenarios](#hidden-scenarios) on the program. Tasks without any skip it. |
| `approval` | Waits for you, before the work (the plan) or after it (the result). |

Plans, reviews and scenarios take `prompt`, `provider`, `model` (empty: the mid-tier one) and `max_budget_usd` (0.30 by
default; trying scenarios needs more, the dashboard sets 1.00). Scenarios also take `start` and `url`.

- **What is turned down** by checks, reviews and scenarios goes back to the agent together, as a [targeted fix](#reviews), and all of
  them look at the new work. After `max_fixes` the task fails with its work kept. `blocks = false` only notes it.
- **Approvals** wait as a question does: the task shows *Needs your approval*, your phone is notified and other tasks go
  on. Approve, or send it back saying what to change (`forgetrain task approve <id>`, `forgetrain task send-back <id>
  "..."`). Sending back does not count as a fix. Chats and MCP clients cannot approve.
- **A step that cannot run** (a failing CLI, no usable answer) fails the task instead of letting the work through, unless it
  has `blocks = false`. A retry only runs the steps that are left.
- **Which process**: the one set on the task (`--process`, *More options* in the dashboard; `standard` for none), else the first
  with one of its labels, else the default one. Subtasks start with that of their epic.
- With a process, `validation.judge` does not run: add an `acceptance` review instead. Conflict and combined repairs by
  trains are not reviewed again. Tasks run in the cloud use the project's agent, whatever the process says.

`forgetrain processes` lists them. Each step has a log, `.forgetrain/logs/step-<step>-<id>.log` (`plan-<step>-<id>.log` for
plans).

### Hidden scenarios

An agent that knows how it will be tested can write just what the test wants. **Scenarios** are concrete examples of what
the finished program must do ("With no orders, the export has only the header line") that the agent doing the task never
gets. Once the work is done, another agent tries each one on the real program and says whether it passed, failed or could
not be tried, with what it did and saw.

Write them on the task (*More > Scenarios*, *More options* when adding one, or
`forgetrain task add "..." --scenario "..." --scenario "..."`), one per line, or press *Write some for me*
(`forgetrain task scenarios <id> --propose`): a read-only agent proposes some, and nothing is used until you accept them,
changed or not. A queued task waits for that decision. Results and pictures are in the same place, linked from the task's
*Details*.

There is nothing to turn on: **a task with scenarios has them tried**. If its [process](#processes) has no step of kind
`scenarios`, or it has no process, that happens beside the reviews or after the judge, with the mid-tier model and at most
$1.00 a time. A step of your own says when, with which agent, and how to start the program (the template *tried* has one):

```toml
[[agent.process.step]]
id = "scenarios"
kind = "scenarios"
after = ["work"]
max_budget_usd = 1.0
start = "npm ci && npm run dev -- --port $PORT"   # optional; must stay in the foreground
url = "http://127.0.0.1:$PORT"                    # where it then answers (this is the default)
prompt = "Log in as demo / demo."                 # optional
```

- **What fails** sends the work back like a review: the agent is told how the program misbehaves, in other words than the
  scenario's. With some that could not be tried the work goes on and the task says so; with none tried the step fails.
- **Where**: in a throwaway worktree of the finished commit, so what the agent changes there is lost. It is a fresh
  checkout: `start` has to install what is not in git. The agent has the project's permissions, except that `edit` becomes
  `auto`, since it must run commands; the [sandbox](#sandbox) applies to it and to the program as to any other run. Codex
  blocks the network with `auto`, the local one too: use another agent for this step, or `full`.
- **The program** gets a free port in the variable `PORT`, another one for each task, and up to 3 minutes to answer. It is
  stopped with everything it started, as is what the agent leaves running in that worktree. A process that leaves both its
  group and the worktree can escape this outside the Linux sandbox.
  In the macOS sandbox the agent starts the program itself.
- **A browser** is not needed, and ForgeTrain brings none. To have pages tried, give the agent one: for example install
  Playwright and its Chromium on this computer and say so in `prompt`, or add a browser MCP server to the agent's own
  configuration. Without one it tries what it can from the command line.
- **Pictures** the agent saves in `scenario-images/` are kept in `.forgetrain/scenarios/<id>/`: at most 12 PNG, JPEG or
  WebP files of 3 MB, those of the latest try. `forgetrain clean` removes those of closed tasks.
- Up to 20 scenarios of 1000 characters. Changing them has them tried again if the work is not finished yet. An epic's
  are not tried: give them to its subtasks. Repairs by trains are not tried again.

**How hidden are they?** They are not in the agent's prompt, its fixes, its worktree, the task, its history, the MCP tools
or the chats; those only show how many there are and how many passed. `forgetrain task scenarios` refuses to run inside an
agent. But they are on this computer: in `.forgetrain` (the database, and the logs of these steps), in the sessions
the agent CLI itself keeps in your home directory, and in the HTTP API. An
agent that runs outside the sandbox with your permissions could read them there if it went looking. The
[sandbox](#sandbox) hides `.forgetrain` and Claude Code's sessions, and does not run beside a server without a token. What the correcting agent reads was
written by another agent: ForgeTrain removes literal quotes, not a paraphrase.

### Reviews

Redoing a task costs a full agent run, so before that happens ForgeTrain asks a cheap **read-only**
reviewer what to do (`integration.review`, on by default). A review follows a failed task (task checks
fail, agent error or timeout, nothing changed, a failed conflict repair or fix) and a train rejection
(merge conflict, or train checks that fail, also when only in combination with other tasks).

The next attempt, repair or review of a task that failed a check also gets the last 120 lines of that
check's output.

The reviewer works in a throwaway worktree of the current base and gets the task title, a summary of the
diff (files, stat and truncated hunks), the failure (the failing check and the last lines of its output,
the conflicted files) and the base commit. It answers with a JSON object naming one action:

| Action | What ForgeTrain does |
|---|---|
| `fix` | The work is mostly right: the next run merges it into the integration tip and the repair model gets a short prompt (the reviewer's instruction and the failure) instead of the task prompt. The task checks run as usual. |
| `repair_conflict` | The [conflict repair](#merge-conflicts) above (conflicts only). |
| `integration_repair` | The [integration repair](#combined-failures) above, offered instead of `fix` when a train check fails only in combination. |
| `redo` | The task is done again from scratch with its normal model, which is given the reviewer's notes. After a failed conflict repair, the work is [ported](#merge-conflicts) instead. |
| `flaky` | The failed check runs once more without changes: right away for a task check, in a later train for a train check. Possible once per task. |
| `give_up` | The task fails with the reviewer's reason. |
| `no_change` | The task becomes `no_change`. |

Whatever is discarded stays in the branch `forgetrain/prev-<id>`. When a review ends with the task queued
again, `forgetrain run` needs another call to run it (the server picks it up by itself).

- **Cost.** Reviews use `review_model` (empty = the same cheap default as `repair_model`) and at most
  `review_budget_usd` (0.3; 0 = no limit); a fix uses `repair_model` and `repair_budget_usd`. All of it
  counts against the task's budget and the daily budget, and `task show` and the dashboard show how much
  of a task's cost went into reviews and fixes.
- **Limits.** A task gets at most 2 reviews until you `task retry` it. None runs once its budget or the
  daily budget is spent.
- **Without a decision** (reviews off, skipped, the reviewer failed, or its answer cannot be parsed or is
  not possible for that failure), ForgeTrain does what it does without reviews: the task fails, or after a
  merge conflict it is repaired or redone (and with reviews off, a combined failure is repaired).

Each decision is recorded in the task history (`review`, `review_failed`, `review_skipped`); the
reviewer's output is in `.forgetrain/logs/review-<id>.log`. If the agent of a failed run left uncommitted
changes, they are committed (with `auto_commit`) so that a fix can build on them. With providers other
than Claude Code and Codex, "read-only" is only asked for, and the reviewer's changes are discarded.

### Read the changes and have them corrected

*Changes* on a task shows what it changed since it started, file by file: while its agent works, once it is checked, before
you approve or land it, after it failed with its work kept, and later while its commits exist. It is also in the approval
dialog and in the list of what a passed train lands. Long, binary and generated files open only when asked.

Tap a line to comment on it, and another one to include those between. Comments stay in your browser until you send
them. *Send to the agent* gives them to it as one instruction, with the file, the line and what it says:

- **Finished work that is not in a train** (checked, or failed after its agent finished) goes back to the queue with its
  work kept. The agent makes only what you ask, as in a [targeted fix](#reviews), with the mid-tier model and at most
  `second_repair_budget_usd` ($2); then the result is checked and judged again, by judges that know what you asked for. If the correction fails, the task
  fails and keeps the work you read.
- **Work waiting for your approval** is [sent back](#processes).
- **Unfinished work**: a new attempt goes on from it with your comments. It counts as an attempt.
- **While an agent or a train works on it**, comments wait.
- **Work in a train or landed** cannot be corrected in place: write a follow-up task, filled in with your comments.

Corrections of finished work do not count as attempts nor as automatic fixes. From a terminal: `forgetrain task diff <id>` and
`forgetrain task fix <id> "..."`. Chats and MCP clients can read changes but not ask for corrections.

## Local or cloud

Each attempt of a task runs either on this computer or in the provider's cloud agent:

- `agent.default_execution = "local" | "cloud"` (default `local`; also in Project settings) applies to
  tasks on *auto*.
- A task that needs this computer (running or inspecting local binaries or game files, Windows, a GPU or
  other hardware, local MCP tools such as reverse-engineering tools, files outside the repository, local
  services or credentials) runs local. `task split` classifies its subtasks; with `cloud` as the default,
  any other auto task is first classified by a cheap read-only agent run. If that fails, the task runs
  local.
- `forgetrain task add|edit --execution local|cloud|auto` (also MCP and the dashboard) overrides both.
  `auto` forgets an earlier classification.

`task show` and the dashboard say where each task runs and why. Cloud execution needs a GitHub remote (the
one of `project.base`, else `integration.remote`) with push access, and a logged-in CLI. ForgeTrain pushes
the task branch, starts the session, checks it every `agent.cloud_poll_seconds` (up to
`agent.timeout_minutes`), brings the work into the local task branch, deletes the remote copy and runs the
usual task checks and trains. Conflict repairs and splits always run local.

| Provider | Start | Result |
|---|---|---|
| `claude` ([Claude Code on the web](https://code.claude.com/docs/en/claude-code-on-the-web)) | `claude --cloud "<prompt>"` | The CLI has no status command: the session is told to push the task branch (or its own `claude/` branch) with a marker line in the last commit message, which ForgeTrain waits for. A session that never pushes it ends with the time limit. |
| `codex` ([Codex cloud](https://developers.openai.com/codex/cloud)) | `codex cloud exec --env <id> --branch <branch>` (set `agent.cloud_environment`) | `codex cloud status` is polled and `codex cloud diff` is applied to the task branch (Codex pushes no branch). |

Cloud tasks use the cloud of `agent.provider`. To use the other one, set `agent.cloud_provider` to `claude` or
`codex`, or label a task `cloud:claude` or `cloud:codex`: local runs keep `agent.provider`, and a cloud task that
falls back to this machine runs with it too. Each uses its own CLI from PATH, accounts and usage limits. A Codex
environment belongs to one ChatGPT account or workspace, so every enabled Codex account must be able to use it.

Limits of both CLIs:

- **No cancel**: cancelling a task (or stopping ForgeTrain) stops waiting and logs the session URL; stop
  the session in the web UI. A task interrupted this way starts a new session when it runs again.
- **No cost or usage report**: cloud runs count against your plan but not against ForgeTrain budgets, and
  `agent.model`, routes and permissions do not apply to them.

Other providers have no usable cloud CLI. Whenever the cloud cannot be used (provider, remote, CLI,
environment, push or session start), the task runs local with a `cloud_fallback` event, and
`forgetrain doctor` reports why.

## CLI

| Command | |
|---|---|
| `forgetrain init [--force] [--land manual\|push\|pr]` | Create `ForgeTrain.toml` (and git-exclude `.forgetrain/`) |
| `forgetrain doctor` | Verify the setup: base freshness, agent permissions, checks per stage |
| `forgetrain serve [--detach\|--foreground] [--bind ADDR] [--no-scheduler]` | Server: scheduler, dashboard, API. Detaches by itself when no server runs and the output is not a terminal |
| `forgetrain reload [--confirm]` | Apply what was edited by hand in `ForgeTrain.toml` to the running server; `--confirm` also when that stops its agents |
| `forgetrain stop [--all]` / `forgetrain open` | Stop serving this repository (or everything) / open its dashboard |
| `forgetrain projects [--json]` | Repositories served by the running server |
| `forgetrain task add TITLE [-d TEXT] [--backlog] [--model M] [--budget USD] [--label L] [--priority N] [--parent ID] [--depends-on ID] [--execution local\|cloud\|auto]` | Add a task (queued unless `--backlog`), optionally as a subtask and after other tasks |
| `forgetrain task edit ID [--title T] [--description TEXT\|--description-file FILE] [--model M] [--budget USD] [--label L] [--priority N] [--parent ID] [--depends-on ID] [--execution local\|cloud\|auto] [--complexity simple\|standard\|hard\|auto]` | Change title, description (backlog, ready, failed, cancelled and running tasks; a running one uses it in its next attempt), model, budget, labels, priority, epic, dependencies (`""` clears) or where it runs |
| `forgetrain task split ID [--ready]` | Break a task into subtasks with a read-only agent |
| `forgetrain task list [--status S] [--json]` | List tasks, subtasks indented under their epic |
| `forgetrain task show ID` / `task log ID` | Details, dependencies, subtasks with progress, history / full log |
| `forgetrain task ready\|backlog\|cancel ID` | Queue, unqueue, cancel (also stops a running agent, or closes a failed task) |
| `forgetrain task scenarios ID [--set TEXT]... [--file FILE] [--clear \| --propose \| --accept \| --discard]` | Show, change or have written its [hidden scenarios](#hidden-scenarios), and how they went (`task add --scenario TEXT` sets them from the start) |
| `forgetrain task refine ID [--accept [--replace] \| --discard]` | Have a read-only agent [propose a clearer text](#improving-a-request-first), then use it or not |
| `forgetrain task message ID TEXT` | Tell the agent of a running task something [while it works](#messages-to-a-working-agent) |
| `forgetrain task answer ID TEXT` | Answer [what its agent asked](#questions-from-the-agent); the task goes on |
| `forgetrain task resolve ID [--reason TEXT]` | Close as not needed: the task needs no change (already solved, obsolete) |
| `forgetrain task retry ID [--keep-branch\|--fresh]` / `task retry --all-failed` | Retry a failed, cancelled or no_change task the way that [fits the failure](#retrying-re-validating-and-cleaning-up), or keeping / discarding its branch |
| `forgetrain task reintegrate ID` / `task reintegrate --all-conflicts` | Without an agent, rebase a failed task's branch and mark it checked again |
| `forgetrain run [--limit N] [--train]` | Run ready tasks once without a server |
| `forgetrain train [--batch N] [--no-chain]` | Run an integration train |
| `forgetrain train --drop TRAIN_ID` | Discard an accepted candidate and the trains stacked on it |
| `forgetrain train land TRAIN_ID` | With `land = "manual"`, fast-forward the target with a candidate |
| `forgetrain task approve ID`, `forgetrain task send-back ID TEXT` | Decide on what [its process](#processes) asks you to approve, or on its [delicate changes](#delicate-changes) |
| `forgetrain task diff ID [FILE] [--stat]` | Show [what a task changed](#read-the-changes-and-have-them-corrected), in any state |
| `forgetrain task fix ID TEXT` | Have its agent correct work that is not in a train yet; it is checked and judged again |
| `forgetrain processes` | List the [processes](#processes) |
| `forgetrain rules [accept ID [--text TEXT]\|reject ID\|add TEXT]` | [Rules learned from failures](#rules-learned-from-failures): list, accept, refuse or remove, add |
| `forgetrain trains` | List integration trains |
| `forgetrain sync` | Fetch the base, mark landed tasks as landed (`merged`) and land waiting trains (without a server) |
| `forgetrain import [--connector NAME]` | Import new tickets as tasks |
| `forgetrain connector list\|status` | Connectors and their capabilities / pending and failed reports |
| `forgetrain connector test NAME` or `-- CMD...` | Check a connector against the protocol (dry runs) |
| `forgetrain status [--json]` | Queue summary, pauses with their end, validated work not landed |
| `forgetrain remote enable [--tailscale\|--all] [--restart]` | [Remote access](#remote-access) from the shell: listen address, token, login QR |
| `forgetrain token show` / `token rotate [--restart]` | The API token with addresses and QR codes / replace it |
| `forgetrain clean [--failed]` | Remove worktrees of finished tasks (branches are not touched) |
| `forgetrain clean --merged-branches [--dry-run]` | Delete merged task and train branches and their worktrees, locally and on the remote |
| `forgetrain service install\|uninstall\|status` | Autostart at login |
| `forgetrain mcp` | MCP server on stdio |
| `forgetrain account list\|add\|login\|enable\|disable\|limit\|remove` | Agent accounts and their usage |
| `forgetrain update [--check]` | Install the latest release from GitHub (verified); the server restarts on it |
| `forgetrain provider list\|install ID` | Agent CLIs: installed, free or paid; install one |
| `forgetrain github status\|login\|token\|logout` | The GitHub account used for issues, pushes and pull requests |

Task and train ids can be shortened to any unique prefix. All commands accept `--repo PATH`.

## Configuration

`ForgeTrain.toml` in the repository root (see [`ForgeTrain.toml.example`](ForgeTrain.toml.example)).
Every key is optional; v0.1 and v0.2 files keep working.

```toml
[project]
target_branch = "main"               # branch candidates / PRs are meant for
base = "origin/main"                 # ref tasks and trains start from (default: target_branch)
fetch = true                         # fetch the remote of `base` before worktrees and trains
work_dir = ".forgetrain/worktrees"   # use a short absolute path on Windows for deep trees
max_parallel = 2
keep_worktrees = "failed"            # worktrees kept once a task is done: failed | all | none
env = { CARGO_TARGET_DIR = "/home/me/.cache/ft-target" }  # extra env for agents and checks

[agent]
provider = "claude"                  # claude | codex | gemini | antigravity | grok | opencode | copilot | custom
executable = ""                      # default: the provider's CLI from PATH
permissions = "auto"                 # edit | auto | full (see below)
args = []                            # explicit args override `permissions`
extra_args = ["--model", "sonnet"]
timeout_minutes = 60
auto_commit = true
questions = true                     # agents may ask you what only you can decide
learn_rules = true                   # failures may propose rules; they apply once you accept them
sandbox = "off"                      # off | imported | all: see "Sandbox"
retriage = false                     # subtasks first verify their point is still open on the base
instructions = "Do not run the GPU tests; ForgeTrain runs them during integration."
prompt_file = ""                     # more prompt text from a file in the repo
model = "opus"                       # default model (empty = the agent's default)
max_budget_usd = 5                   # per task, over all attempts (0 = no limit)
daily_budget_usd = 100               # no new attempts once this was spent in 24h
budget_banner = true                 # dashboard banner at that cap, to raise or remove it
fix_rounds = 2                       # resume the session to fix failing checks or go on after a stop
default_execution = "local"          # local | cloud, for tasks that do not need this machine
cloud_provider = ""                  # claude | codex: whose cloud, empty = provider; label "cloud:codex" wins
cloud_environment = ""               # Codex cloud environment id (Codex only)
cloud_poll_seconds = 30              # how often a cloud session is checked

[[agent.route]]                      # first rule whose labels match the task wins
labels = ["mechanical", "docs"]
model = "haiku"
max_budget_usd = 0.5

# [[agent.route]]                    # by kind of run: first | warm_fix | repair | port | redo
# attempts = ["repair", "port"]
# model = "sonnet"

[validation]
commands = []                        # default for both stages
task = ["cargo check --workspace", "cargo fmt --check"]   # every task: fast
train = ["cargo test --workspace", "./scripts/gpu-parity.sh"]  # every train: full suite
shell = []                           # default: sh -c / cmd /C. e.g. ["pwsh", "-NoProfile", "-Command"]
timeout_minutes = 120
flaky_retries = 1                    # re-run a failing check once before blaming a task
judge = "report"                     # does finished work do what was asked? off | report | enforce
judge_model = ""                     # empty = the mid-tier model (integration.mid_model), at most Sonnet for Claude
judge_budget_usd = 0.3               # spending limit of one judgement, 0 = none
test_guard = true                    # point out removed or skipped tests and changed checks (no cost)
risk = "report"                      # delicate changes: off | report | approve (never land before you approve them)
risk_paths = []                      # more delicate paths, as in .gitignore, e.g. ["src/billing/"]
risk_ignore = []                     # paths that are never delicate

[integration]
max_batch = 10                       # most tasks per train; one starts as soon as a task is completed
auto_train = true                    # safe with chain = true
chain = true                         # stack trains on the previous unlanded candidate
isolation = "bisect"                 # bisect | linear | parallel | none
isolation_checks = ["cargo test --workspace --lib"]  # default: only the train check that failed
isolation_workers = 2                # worktrees used at the same time by isolation = "parallel"
conflict_retries = 1                 # requeue a conflicting task from scratch on top of the candidate
conflict_repair = true               # first let an agent resolve only the conflict markers
combined_repair = true               # repair a train check failing only on a combination of tasks
repair_model = ""                    # empty = the cheapest model of the agent provider
repair_budget_usd = 0.5              # spending limit of one repair, 0 = none
mid_model = ""                       # second repair and porting; empty = sonnet for claude, else the task's
second_repair_budget_usd = 2.0       # spending limit of the second repair, 0 = none
review = true                        # review failed and rejected tasks before paying for them again
review_model = ""                    # empty = the cheapest model of the agent provider
review_budget_usd = 0.3              # spending limit of one review, 0 = none
union_files = []                     # append-only files merged keeping both sides, e.g.
                                     # ["CHANGELOG.md", "docs/*backlog*.md"]
suggest_union_files = true           # suggest files that keep conflicting by additions only
max_unlanded = 10                    # pause new runs while more tasks wait to land, 0 = no limit
auto_reintegrate = true              # rebase conflict-only or passes-alone rejections without an agent
land = "manual"                      # manual | push (fast-forward the target) | pr (wait for the merge)
auto_merge = false                   # land = "pr": merge each pull request once its checks pass
pr_fixes = "checks"                  # land = "pr": fixed without you asking: ask (nothing) | checks | all (comments
                                     # too): see "Following pull requests"
push_candidates = false              # push candidate branches only; never updates the target
remote = "origin"
delivery = ""                        # [[connectors]] name that opens PRs/MRs (implies push)
create_pr = false                    # shorthand for delivery through the built-in github connector
# delete_merged_branches = true      # delete landed branches; default: true when land = push | pr

[scheduler]
avoid_overlap = true                 # hold a task touching the same files as running or unlanded work
overlap_max_wait_minutes = 120       # start it anyway after this long, 0 = no limit
fresh_on_stale_start = true          # retry stale branches (missing dependency work) from scratch
skip_blocked = true                  # unqueue tasks behind a failed or cancelled dependency

[server]
bind = "127.0.0.1:7878"               # used by the repository that starts the server; others join it
token = ""                           # or env FORGETRAIN_TOKEN, or generate one under ForgeTrain settings > Remote access
poll_seconds = 5

[accounts]
usage_refresh_minutes = 5            # background check of agent usage (spends no tokens); 0 = off
```

**Checks per stage.** Task checks run in every task worktree; train checks run once per integration
candidate; isolation checks (if set) run while looking for culprits, followed by one final run of the train
checks on the accepted set. Every command gets `FORGETRAIN_STAGE=task|train|isolation`. The agent prompt
lists the task checks and tells the agent *not* to run the full train suite itself. That instruction takes
precedence over repository guidance such as a CLAUDE.md that says "run all tests before finishing". It asks for the checks to be run once, at the
end, with short output, and only for the guidance the agent's CLI does not load by itself (README and
CONTRIBUTING only if needed). The task log records each attempt's prompt size and the tokens it used.

**Merged branches.** With `land = "manual"` the `forgetrain/task-<id>` and `forgetrain/train-<id>`
branches are kept by default; with `"push"` or `"pr"` they are deleted once landed
(`delete_merged_branches = false` keeps them). When they are deleted, the sync that detects landed work (`forgetrain sync`, also run by
the server and before every train) deletes the branch and worktree of each task it marks merged, and the
branches of landed trains. When ForgeTrain pushes (`push`, `delivery` or `create_pr`) or lands,
they are deleted on `remote` too. A branch is kept while it is checked out or has further changes that are not in the base,
and a train branch while a later candidate that has not landed is stacked on it. Each deletion is recorded
as an event; a failed one is recorded too and does not fail the sync.

**Isolation cost.** Only the train check that failed is re-run while looking for culprits. The checks that
passed for the batch run once more at the end, on the accepted set. A failed batch of n tasks with one
culprit then costs about log2(n) extra runs of that one check with `bisect`, and up to n-1 with `linear`.
`parallel` tests every task alone at the same time in `isolation_workers` worktrees, so the wall time is
one run per round, plus one run together. Results are memoised, so the batch's own failure is never re-run.
With a slow suite you can also set `isolation_checks` to a fast subset, or use `isolation = "none"` to
reject the batch and retry the tasks individually later.

**Models and budgets.** The model for an attempt comes from the task (`task add/edit --model`), else the
first `[[agent.route]]` whose labels match (labels come from `--label` or from imported tickets), else
`agent.model`. A model chosen this way replaces any `--model` in `extra_args`. With `"auto"` the model
follows the [automatic choice](#automatic-model-choice).

A route with `attempts` chooses the model by kind of run (its `labels` are then optional, and it takes no
`max_budget_usd`):

| Attempt type | Run | Model without a route |
|---|---|---|
| `first` | The first full attempt. | task, route by label, `agent.model` |
| `redo` | A later full attempt. | the same |
| `warm_fix` | A [resumed session](#warm-retries). | the session's own |
| `repair` | A conflict repair, integration repair or targeted fix. | `repair_model`, else a cheap one |
| `port` | Re-applying unrepaired work on the current code. | `mid_model` |

For `first`, `redo` and `warm_fix` a model set on the task wins; rules are tried in order, so put those
with `attempts` before the general ones. The second conflict repair keeps `mid_model`.

 The budget follows the same
precedence (`--budget`, route, `agent.max_budget_usd`) and covers all attempts of the task: each attempt
gets what is left, and no attempt starts once it is spent. Claude Code reports its cost
(`--output-format stream-json`) and stops itself at `--max-budget-usd`, checking after each step, so a run can
exceed the limit by the cost of one step. A run that is killed or dies before reporting it (timeout, cancel,
shutdown) is charged an estimate from the tokens it streamed. What a failed, timed-out or out-of-budget
run left in the worktree is committed as work in progress; a later attempt has to add to it, or declare it
complete with `FORGETRAIN: NO_CHANGE <reason>`. Other agents can report cost by printing a JSON line with
`total_cost_usd`; ForgeTrain passes `FORGETRAIN_MODEL` and `FORGETRAIN_BUDGET_USD` to every agent.
`forgetrain status`, `task list` and the dashboard show the spend.

**Disk.** Each task worktree has its own build directory. Once a task is done its worktree is removed
(`keep_worktrees = "failed"` keeps only failed ones for inspection; the branch stays until it is merged and
`delete_merged_branches` is on, and a retry recreates the worktree). To share build output between worktrees, point the build cache at one place with
`project.env`, for example `CARGO_TARGET_DIR` (worktrees then wait for each other's builds) or
`RUSTC_WRAPPER = "sccache"` (shared cache, parallel builds).

**Agent permissions.** The prompt is sent on stdin (Grok Build and Antigravity CLI take it as an argument).

| `permissions` | Claude Code | Codex |
|---|---|---|
| `edit` (default) | `-p --permission-mode acceptEdits`: edits files and runs the task checks, no other commands | `exec --full-auto -` (sandboxed) |
| `auto` | `-p --permission-mode auto`: may run commands it judges safe (tests, builds, tools) | `exec --full-auto -` (sandboxed) |
| `full` | `-p --permission-mode bypassPermissions` | `exec --dangerously-bypass-approvals-and-sandbox -` |

For the other providers, `edit` / `auto` / `full` mean: Gemini CLI `--approval-mode auto_edit` for `edit`
and `yolo` otherwise; Grok Build adds `--always-approve` except with `edit`; Antigravity CLI runs
`-p PROMPT --output-format json` with `--mode accept-edits` for `edit` and
`--dangerously-skip-permissions` otherwise; OpenCode runs `run --format json` with every preset. Headless
`agy` cannot ask: with `edit` a command it wants to run is denied and ends the attempt with that error,
unless `agy`'s `settings.json` allows it. GitHub Copilot CLI gets the prompt on stdin and runs with
`--output-format json --no-auto-update --no-ask-user` plus `--allow-tool=write` for `edit` (file changes
only: commands that are not read-only are denied), `--allow-all-tools` for `auto` (every tool, with file
access limited to the worktree and the temporary directory) or `--allow-all` for `full`; ForgeTrain unsets
`COPILOT_ALLOW_ALL` and adds `--usage-output-file` to count its tokens.

`custom` agents use `executable` + `args` and receive `FORGETRAIN_TASK_ID`, `FORGETRAIN_TASK_TITLE`,
`FORGETRAIN_PROMPT_FILE` and `FORGETRAIN_WORKSPACE`. Use `full` only on a machine and repository where
unattended command execution is acceptable.

### Automatic model choice

`agent.model = "auto"` (or `--model auto`, or a route with `model = "auto"`) lets ForgeTrain pick the model
of each full attempt from how complex the task is and how much usage is left. A task's own model and a
route naming a model still win.

```toml
[agent]
model = "auto"
auto_low_quota_pct = 25              # low usage: below this percent left (and behind the time left)
auto_surplus_pct = 30                # surplus: percent left minus percent of the week to go (0 = never)
auto_floor_pct = 5                   # hard tasks wait below this percent left (0 = never)

[agent.tiers.claude]                 # optional, per provider; these are the defaults
simple = "haiku"
standard = "sonnet"
hard = "opus"
```

| Provider | simple | standard | hard |
|---|---|---|---|
| claude | `haiku` | `sonnet` | `opus` |
| codex | `gpt-6-luna` | `gpt-6.2-sol` | `gpt-6.2-astra` |
| gemini | `gemini-3.1-flash-lite` | `gemini-3.5-flash` | `gemini-3.1-pro-preview` |
| grok | `grok-4.5` | `grok-4.6` | `grok-4.6` |
| antigravity | `gemini-4-hydrogen-low` | CLI default | CLI default |
| copilot | `auto` | `auto` | `auto` |
| opencode, custom | a free model (opencode) or the CLI default | | |

Model ids change over time; set `[agent.tiers.<provider>]` to what your CLI offers.

- **Complexity** (`simple`, `standard` or `hard`) needs no agent for tasks labelled `mechanical`, `docs`
  or `documentation`, or whose title and description are very short (under 60 characters together): they
  are simple. Subtasks get the estimate of the split triage. Otherwise one cheap read-only call, the same
  one that classifies [where a task runs](#local-or-cloud), estimates it. The result is kept on the task
  and shown by `task show`; change it with `task edit --complexity`, the dashboard's Edit dialog or MCP
  (`auto` estimates it again, as does editing the title, description or labels unless you set it).
- **Usage** is that of the provider's best account (5-hour and weekly windows, or a `--weekly-limit`
  ledger) and the daily budget. When a window is below `auto_low_quota_pct` and below the share of it
  still to go, or the daily budget left is below it, simple and standard tasks go one tier down (never
  below simple). Hard tasks keep their tier, and wait while a window is below `auto_floor_pct`. When the
  week's percent left exceeds the percent of the week still to go by `auto_surplus_pct`, it would be lost
  at the reset, so standard tasks go one tier up.
- **Escalation.** The attempt after a failed task check, or after a review says `redo` (which may name a
  tier), goes one tier up. Conflict repairs, targeted fixes and reviews keep using the cheap models.
- **Learning.** ForgeTrain records the success rate and average cost per complexity and model, shown by
  `forgetrain doctor` and in Project settings, and suggests another model for a tier that keeps failing (under
  half of at least 5 attempts). It never changes the settings by itself.

The dashboard shows the choice on each task, e.g. `auto: sonnet (standard; weekly 62% left)`; for a queued
task it is a prediction from the usage known now. Cloud runs choose their own model.

## HTTP API

All endpoints are JSON. Send `Authorization: Bearer <token>` when a token is configured.

| | |
|---|---|
| `GET /api/status` | Counts, running tasks, config summary; `running` (what runs now: `what`, the `command` of a check, `task` and its `title` or `train`, `place` (`here`, `helper` or `cloud`), `helper`, `provider`, `model`, `account`, `since`); `unlanded` (`{count, max, train, reason}`) while `integration.max_unlanded` pauses new runs, `budget_paused` at the daily budget; `paused` (`{kind, reason, until}` for each thing stopping new runs) and `validated` (`{count, train}`, integrable tasks not landed) |
| `GET /api/connectors` | The `github` issues connector (`import`, `labels`, `import_as`, `report`; `name` is null while there is none), the report `events` and the `others` |
| `POST /api/connectors/github` `{import, labels, import_as, report}` | Save the GitHub issues connector to `ForgeTrain.toml` and apply it |
| `POST /api/connectors/test[?name=N]` | Test a connector without side effects (`ok`, `checks`); without `name`, the body may hold unsaved GitHub settings |
| `GET /api/settings` | Editable settings of the project (`values`, keyed `table.key`: `project.max_parallel`, `project.keep_worktrees`, `agent.provider`, `agent.model`, `agent.tiers` (`{provider: {simple, standard, hard}}`), `agent.auto_low_quota_pct`, `agent.auto_surplus_pct`, `agent.auto_floor_pct`, `agent.permissions`, `agent.timeout_minutes`, `agent.max_budget_usd`, `agent.daily_budget_usd`, `agent.budget_banner`, `agent.fix_rounds`, `agent.sandbox`, `agent.sandbox_write`, `agent.sandbox_read`, `agent.sandbox_hide`, `agent.sandbox_env` (lists), `agent.default_execution`, `agent.cloud_provider`, `agent.cloud_environment`, `agent.instructions`, `agent.route` (a list of `{labels, attempts, model, max_budget_usd}`), `agent.process` (a list of [processes](#processes)), `project.target_branch`, `project.base`, `validation.task`, `validation.train` (lists of commands), `integration.conflict_retries`, `integration.max_batch`, `integration.auto_train`, `integration.isolation`, `integration.chain`, `integration.land`, `integration.auto_merge`, `integration.pr_fixes`, `integration.union_files` (a list), `integration.suggest_union_files`, `integration.max_unlanded`, `integration.auto_reintegrate`, `integration.conflict_repair`, `integration.combined_repair`, `integration.repair_model`, `integration.repair_budget_usd`, `integration.mid_model`, `integration.second_repair_budget_usd`, `integration.review`, `integration.review_model`, `integration.review_budget_usd`, `validation.flaky_retries`, `validation.helper_commands`, `validation.helper_env` (lists), `scheduler.avoid_overlap`, `scheduler.overlap_max_wait_minutes`, `scheduler.fresh_on_stale_start`, `scheduler.skip_blocked`, `server.poll_seconds`, `accounts.usage_refresh_minutes`, `chat.max_budget_usd`) and the allowed `options` of enumerations; `union_suggestions` lists `{path, conflicts}` worth adding to `integration.union_files`; `auto` has the `stats` of automatic model choices and `suggestions` |
| `POST /api/settings` `{"project.max_parallel": 3, ...}` | Change any of those settings: validated (400 if invalid), written to `ForgeTrain.toml` keeping comments, and applied to the running project. `{}` applies what was edited by hand in the file. A new `agent.provider` or `agent.permissions` reloads it instead (`reloaded: true`), requeueing its running tasks: 409 while any runs, unless `?confirm=true` |
| `GET /api/tasks[?status=S]`, `POST /api/tasks` `{title, description, ready, parent_id?, depends_on?, execution?}` | List (with `parent_id`, `depends_on`, `execution`, `execution_reason`, `ran_on`, `ran_reason`; epics add `derived_status`, `progress`; waiting tasks `waiting_reason`, `waiting_kind`, `waiting_until`, `blocked_by`; failed ones `failure`: `{kind, label, cause, output, action, action_label}`) / add |
| `GET /api/tasks/{id}`, `GET /api/tasks/{id}/log[?offset=N&step=ID]` | Details + events / log text (its last 256 KiB; with `step`, that of a step of its process). With `offset`, only what was written since that byte: continue from the `X-Log-Offset` header, and replace what you have when `X-Log-Reset` is `1` |
| `POST /api/tasks/{id}/{ready\|backlog\|retry\|retry-keep-branch\|retry-fresh\|retry-dependency\|reintegrate\|cancel\|resolve\|edit\|budget\|answer\|message\|approve\|send-back\|execution-local\|execution-cloud\|execution-auto}` | Actions; `retry` chooses by the failure (`retry-smart` is the same) and retries answer with `chosen`; `budget` takes `{max_budget_usd}`; `answer` takes `{answer, question?}` (with `question`, only if that is still what the agent asks); `edit` takes any of `{title, description, priority, model, max_budget_usd, labels, parent_id, depends_on}` (null clears `priority` and `parent_id`, `""` the model, `0` the budget), all applied or none. Failed, cancelled and no_change tasks listed by `GET /api/tasks` carry `retry`: `{action, reason, conflict, can_reintegrate}`, the suggested way to retry them |
| `POST /api/tasks/bulk` `{action, ids}` | `retry-smart` or `reintegrate` for several tasks; `results` has `{id, ok, action, message}` for each |
| `GET/POST /api/tasks/{id}/scenarios` | Its [hidden scenarios](#hidden-scenarios), proposed ones and latest results; `{list}` replaces them and settles a proposal. `POST /api/tasks` also takes `scenarios` |
| `POST /api/tasks/{id}/scenarios/propose`, `.../discard` | Have some written in the background; drop them |
| `GET /api/tasks/{id}/scenarios/images/{name}` | A picture of the latest try |
| `POST /api/tasks/{id}/refine` | Improve its text in the background; the proposal shows as `recovery.proposal`. Then `refine-accept` `{title?, description?, replace?}` or `refine-discard` |
| `POST /api/tasks/{id}/approve`, `POST /api/tasks/{id}/send-back` `{changes}` | Decide on what [its process](#processes) asks you to approve, or on its [delicate changes](#delicate-changes) |
| `GET /api/tasks/{id}/diff[?path=FILE&old=OLD_PATH&lines=N]` | What the task changed since it started: its files (at most 1000 listed; `total` counts all), `head`, and `correction` `{how, why}`: what comments lead to now. With `path`, the lines of that file in `hunks` (1000 unless `lines` asks for more, at most 20000; `more` if cut) |
| `POST /api/tasks/{id}/fix` `{changes, head?}` | Have the agent correct the work; with `head`, only if the work is still that commit |
| `POST /api/tasks/{id}/split` `{ready?}` | Split into subtasks in the background; the result is in the task's history and log |
| `GET /api/trains`, `POST /api/trains` `{batch?}`, `GET /api/trains/{id}/log` | Trains |
| `POST /api/trains/{id}/drop`, `POST /api/sync` | Drop a candidate / detect landed tasks |
| `POST /api/trains/{id}/fix` `{comments?, checks?}` | Queue a task that fixes an open pull request: `comments` are ids of the train's `pull.comments`, `checks: true` its failed checks. Returns `{task}` |
| `POST /api/trains/{id}/land` `{approved?}` | With `land = "manual"`, land a candidate in the background; failures show in the events. With `validation.risk = "approve"`, `approved` lists the `recovery.risk.print` of the [delicate changes](#delicate-changes) you saw; it is refused, naming them, if one is missing |
| `GET /api/clean/merged-branches`, `POST /api/clean/merged-branches` `{}` | List / delete merged branches and worktrees (`local_branches`, `remote_branches`, `worktrees`, `warnings`, `total`) |
| `POST /api/import` | Import new tickets from the connectors |
| `GET /api/chats[?archived=true]`, `POST /api/chats` `{title?, model?, allow_edits?}` | [Chat](#chat) conversations, pinned and latest first (or the archived ones) / create one: `id`, `title`, `provider`, `model`, `run_model`, `account`, `session_id`, `cost_usd`, `tokens`, `max_budget_usd`, `archived`, `pinned`, `allow_edits`, `branch`, `workspace`, `forked_from`, `forked_message`, `messages` (count), `running`, `created_at`, `updated_at` |
| `POST /api/chats/plan` `{task_id}` or `{conversation_id, message_id}` | Ask for a [plan artifact](#actions-from-the-chat) about a task (in a new conversation, or `conversation_id`) or a message: `{conversation, message, answer}` |
| `GET /api/chats/{id}/artifacts/{artifact}[?version=N]` | An [artifact](#artifacts) (by id or title; latest version by default): `artifact`, `version`, `kind`, `language`, `content`, `preview` (the document for a sandboxed iframe: HTML, SVG, drawn Mermaid) and `filename` |
| `POST /api/chats/{id}/artifacts/{artifact}/save` `{path, version?}`, `POST /api/chats/{id}/artifacts/{artifact}/tasks` `{}` | Queue a task writing it to `path` of the repository (`{task}`) / ask the agent to propose tasks from a plan |
| `POST /api/chats/{id}/actions/{action}/apply` `{confirm?}`, `POST .../reject` `{}` | Apply or refuse a [proposed action](#actions-from-the-chat); answers with the action. 409 if it is no longer pending, or cannot be applied right now (it stays pending): `ForgeTrain.toml` changed, a train runs, or settings need `confirm` to reload the project. Another failure marks it `error` |
| `GET /api/chats/{id}`, `POST /api/chats/{id}` `{title?, model?, archived?, pinned?, allow_edits?}`, `DELETE /api/chats/{id}` | `{conversation, messages, artifacts, actions}` (the last two only on `GET`; `artifacts` with their `versions`, `actions` with `kind`, `summary`, `preview`, `status` (`pending`, `applying`, `applied`, `rejected`, `error`), `result`, `links`, `error`, `message_id`), each message with `role`, `content`, `tool_events` (`{id, name, input, result, is_error}`), `status` (`running`, `done`, `stopped`, `error`), `error`, `model`, `account`, `cost_usd`, `tokens`, times / change (`model: null` follows `agent.model`) / delete. 409 while it answers, for delete and `allow_edits` |
| `POST /api/chats/{id}/messages` `{content}` | Send a message: answers at once with `{message, answer}` and writes the answer in the background. 409 while one is being written; 400 when a budget is spent |
| `GET /api/chats/{id}/stream` | Server-Sent Events of the answer being written, from its start: `start` `{conversation_id, message_id}`, `delta` `{text}`, `tool_call` `{id, name, input}`, `tool_result` `{id, content, is_error}`, then `done` `{message}` (also when stopped) or `error` `{error, message}`, and the stream ends. Every `data` also has the event name as `type`. Without one running, only the end of the latest answer. With a token, read it with `fetch` (`EventSource` cannot send headers) |
| `POST /api/chats/{id}/stop` `{}`, `POST /api/chats/{id}/regenerate` `{content?}` | Stop the answer being written (`stopping`), keeping what arrived / replace the last answer (`{answer}`), with `content` after changing the message it answers |
| `POST /api/chats/{id}/fork` `{message_id}` | A new, read-only conversation with the messages up to that one |
| `GET /api/files?q=Q` | Up to 50 paths of the project (tracked or new, not ignored) matching `q`, best first (`files`, `truncated`) |
| `GET /api/events?limit=N` (each with a human `label`), `GET /api/health`, `POST /api/shutdown` | Misc (`health`, which needs no token, has an `instance` that changes with every server start) |
| `GET /api/projects[?all=true]`, `POST /api/hub/shutdown` | Repositories served by the server (`name`, `repo`, `provider`, `last_activity`, `counts`, `active`, `train_running`); with `all`, also the detached ones (`served: false`, `missing`) / stop it |
| `POST /api/projects` `{path}` or `{name}` | Serve an initialized repository / a detached project again |
| `POST /api/projects` `{source, path, url?, preview?, settings?, gitignore?, github?}` | Set up a project: `source` is `folder`, `clone` (of `url` into `path`) or `init` (new repository). With `preview`, the repository is prepared and the answer proposes its configuration (`path`, `existing`, `text`, `values`, `options`, `help`, `connectors`, `gitignored`, `served`) without saving it; otherwise `ForgeTrain.toml` is written with the changed `settings` (as in `POST /api/settings`) and the `github` connector (as in `POST /api/connectors/github`), and the project is served. Paths outside the home directory: 403 |
| `DELETE /api/projects/{name}[?remove=true]` | Detach a project; with `remove`, forget it too. Files are never deleted. 409 for the only project served and, unless `?confirm=true`, while its work runs |
| `GET /api/fs/dirs?path=P` | Folder names (never files) inside `P`, by default the home directory (`home`, `path`, `parent`, `dirs` of `{name, path, git}`, `truncated`). Hidden folders are left out; outside the home directory: 403 |
| `GET /api/update[?refresh=1]`, `POST /api/update` | Latest release (`current`, `latest`, `available`, `supported`, `release_url`, `checked_at`, `error`) / install it and restart the server |
| `POST /api/hub/restart` | Restart the server; it reads the configuration, listen address and token anew |
| `GET /api/remote`, `POST /api/remote` `{mode, address?}` | [Remote access](#remote-access): `listen`, the `bind` and `mode` of the next start, `tailscale_ip`, `urls` and `next_urls` (`url`, `label`, `qr` as SVG), `token` (`required`, `source`, `external`, `pending`; never the token itself) and `restart_needed` / save the address (`mode`: `local`, `all`, `tailscale` or `custom`), applied on restart |
| `GET /api/remote/token`, `POST /api/remote/token` `{}` | The token in force after a restart and QR codes that include it (403 on a server without token) / generate or rotate it, applied on restart (409 when `FORGETRAIN_TOKEN` or `server.token` set it) |
| `GET /api/rules`, `POST /api/rules` `{text}`, `POST /api/rules/{id}/{accept\|reject}` `{text?}` | [Learned rules](#rules-learned-from-failures): each answers with those `proposed` and `accepted` |
| `GET /api/notify`, `POST /api/notify` `{enabled, events, details, server?, token?, new_topic?}` | [Phone notifications](#phone-notifications): the settings, `topic`, `subscribe` address and `qr`, `has_token` (never the token), `last_sent` and `last_error` / save them |
| `GET /api/helpers`, `POST /api/helpers/invite` `{}`, `DELETE /api/helpers/{id}` | [Helper computers](#helper-computers): `helpers` (`name`, `os`, `online`, `usable`, `running`; `machine`, as in `/api/system`, null when it says nothing; `usage`) and the `commands` each project lets them run / a one-time code, in the `commands` to join with / remove one. Helpers themselves use `/api/helper/`, with a token that opens nothing else |
| `POST /api/notify/test` `{}` | Send a test notification with the saved settings (400 with the reason if it cannot be sent) |
| `GET /api/overview` | Every project at once: for each of `projects`, its `name`, what `/api/status` says, `asks` (what waits for you: `kind`, `task` or `train`, `title`, `text`) and `last_activity`; or `error` if it cannot be read |
| `GET /api/system` | Server resources: `hostname`, `os`, `cpu` (`count`, `usage_percent`, `load_average`, null on Windows), `memory` and `swap`, `server` (`version`, `uptime_seconds`, own `memory`), `projects` (`disk` `total`/`free` of the repository's volume, `worktrees_bytes`, measured in the background at most once a minute and null until the first result) and `agents` (processes, `cpu_percent` of the machine and `memory` of each running task's process tree). `usage`: what this computer did `today` and in the last `week` and `month` (`passed`, `failed` and `lost` checks, `check_seconds`, `agents`, `agent_seconds`), 30 days at most. Sizes in bytes |
| `GET /api/accounts[?refresh=1]`, `POST /api/accounts` `{name, provider, mode, api_key?, weekly_limit?}` | Agent accounts, including current logins (`implicit`), with cached usage (`refresh=1`: check now) / add. `usage`: `source` (`live`, `session`, `local`, `none`), `five_hour`, `weekly`, `models` (per-model windows), `model_tokens` (ledger by model), `data_at`, `checked_at` |
| `POST /api/accounts/{id}/refresh` | Check one account's usage now |
| `POST /api/accounts/{id}` `{enabled?, weekly_limit?}`, `DELETE /api/accounts/{id}` | Change / remove an account |
| `POST /api/accounts/{id}/login` `{timeout_secs?}`, `GET /api/accounts/{id}/login`, `DELETE /api/accounts/{id}/login` | Start a web login / poll it (`status`: `running`, `succeeded`, `failed`, `cancelled` or `timed_out`; `url`, `code`, `needs_input`, redacted `output`, `error`, `expires_in_secs`) / cancel. Accounts have `web_login` (possible) and `logging_in` |
| `POST /api/accounts/{id}/login/input` `{text}` | Pass the code the login page shows to the CLI |
| `GET /api/providers`, `POST /api/providers/{id}/install`, `GET /api/providers/{id}/install` | Agent CLIs / install one / progress |
| `GET /api/github` | GitHub link: `gh_installed`, `version`, `logged_in`, `user`, `host`, `scopes`, `missing_scopes`, `token_source` (`gh`, `GH_TOKEN` or `stored`), `error`; also the pending `login` and how `gh` can be installed. Tokens are never returned |
| `POST /api/github/login` `{}`, `GET /api/github/login`, `DELETE /api/github/login` | Start a browser login (`code`, `url`) / poll it (`running`, `success`, `error`) / cancel |
| `POST /api/github/token` `{token}`, `POST /api/github/logout` `{}` | Validate and store a token / unlink |
| `POST /api/github/install` `{}`, `GET /api/github/install` | Install `gh` / progress |

Project-specific endpoints take `?project=NAME` (or `X-ForgeTrain-Project`); default: the first repository.

## Security

- Agents and checks run with your user's permissions unless you turn on the [sandbox](#sandbox); git worktrees alone
  isolate work, not access.
- Whoever can use the API can chat with an agent that reads the project and manages its tasks, and, in a
  conversation that allows edits, changes files with `agent.permissions`.
- The confirmation of chat actions guards the agent's ForgeTrain tools. A read-only conversation has no other
  way to change the project; an agent that may run commands (**Allow edits**) runs as your user and could use
  the CLI or the local API directly.
- Validation commands are trusted configuration and run through the shell.
- Whoever holds the API token controls the server. Setting up projects and browsing folders
  (`/api/projects` with a `source`, `/api/fs/dirs`) is limited to the home directory, following links.
  `{path}`, used by `forgetrain serve`, attaches an already initialized repository anywhere.
- The server listens on `127.0.0.1` by default. Without a token it only accepts requests with a local
  `Host` header (DNS-rebinding protection), and it refuses to bind to a non-loopback address without a token.
  A token generated in the dashboard is stored readable by your user only; agents run as that user and can
  read it.
- State lives in `.forgetrain/` (SQLite database, logs, worktrees), which `init` adds to `.git/info/exclude`.

### Sandbox

A ticket somebody else wrote is text your agent acts on, with your permissions. `agent.sandbox` runs agents, and the
checks that execute what they wrote, in a sandbox of the operating system:

```toml
[agent]
sandbox = "imported"          # off (default) | imported | all
sandbox_write = []            # more paths they may write to
sandbox_read = ["~/.npmrc"]   # hidden paths they may read
sandbox_hide = []             # more paths to hide
sandbox_env = []              # variables let through although they look like secrets
```

`imported` covers tasks that came from a connector, their subtasks, fixes of [pull requests](#following-pull-requests), and whatever contains their work until it lands:
tasks and trains on top of it, repairs, reviews, the judge. `all` covers every task. **A task that must be sandboxed
and cannot be does not run**; `forgetrain doctor`, the task and a banner of the dashboard say why.

| | |
| --- | --- |
| Linux | [bubblewrap](https://github.com/containers/bubblewrap): `sudo apt install bubblewrap`. Ubuntu 24.04 and later forbid it user namespaces until an AppArmor profile for `/usr/bin/bwrap` allows `userns` |
| macOS | `sandbox-exec`. **Experimental: it has not been tried on a Mac**, and it is weaker (see below) |
| Windows | Not supported (use WSL) |

What runs inside:

- **Reads** the system and your home directory, but not the usual places of credentials (SSH, GnuPG, cloud and
  Kubernetes, `gh`, `.netrc`, `.npmrc`, browsers, shell histories, other agent accounts...), ForgeTrain's own files and
  token, other tasks' worktrees, or `.env*` and `ForgeTrain.toml` of the main checkout. It is a list: hide what else
  matters to you with `sandbox_hide`.
- **Writes** its worktree, a private `/tmp`, the state of its CLI (not its settings, hooks, skills or plugins) and
  build caches that only sandboxed runs share, so the first build starts cold. New files in the home directory are lost.
- **Git** works on a private copy of the repository's configuration, hooks and refs. ForgeTrain takes over only the
  commits, onto the task's own branch: hooks, configuration and other branches cannot be changed. Repositories
  created or cloned inside the worktree lose their `.git`, submodules included, and ForgeTrain's own git runs no hooks
  in worktrees. Custom git filters and merge drivers (other than Git LFS, git-crypt and nbstripout) stop tasks from running, as
  git would execute them outside.
- **Environment** variables that look like secrets are left out, except those the CLI logs in with. `project.env` is passed.
- Services reached through sockets in `/run` or `/tmp` (Docker, D-Bus, ssh-agent) are not there, so checks that need
  Docker fail.

What it does **not** protect against:

- **The network is open.** An agent can send out anything it can read: the code, and the login of its own CLI, which it
  needs. It also reaches services on `localhost`, such as a development database. That is why the server must have an
  API token: without one nothing is sandboxed.
- **What you land.** Once merged, the work is yours and runs unsandboxed. With `land = "push"` or `auto_merge` nobody
  looks at it first.
- The state of the CLI in use is shared with yours: a sandboxed run could damage it, or add a file there that ForgeTrain
  does not know to be a setting. Use a separate [account](#agents-and-accounts) for untrusted work.
- The [chat](#chat), connectors and cloud runs are not covered.
- Kernel bugs. A container or a virtual machine for ForgeTrain itself is stronger.
- On macOS, processes are not isolated from yours, more of the CLI's state is shared, the login keychain can be read by
  the agent (macOS asks before giving out items of other programs), and files under `/tmp` cannot be used.

## Development

```sh
cargo test        # unit tests + end-to-end tests with real git repos and a scripted fake agent
cargo clippy --all-targets
```

The tests run on Linux and Windows. CI runs only when a `v*` tag is pushed: it tests on both platforms,
builds the release binaries and publishes the GitHub Release (`.github/workflows/release.yml`).
To release, bump `version` in `Cargo.toml` (and `Cargo.lock`), date the `CHANGELOG.md` section, then tag
`vX.Y.Z` and push the tag.

## Roadmap

- GitHub Projects board sync, more built-in connectors (GitLab, Linear)
- macOS and ARM builds
- Limiting the network of sandboxed agents

See [CHANGELOG.md](CHANGELOG.md) for what changed in each release.

## License

MIT. See [LICENSE](LICENSE).
