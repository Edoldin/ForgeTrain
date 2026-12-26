use crate::automodel::{self, AUTO, Tier};
use crate::config::{self, Config};
use crate::engine::{self, Engine};
use crate::store::TaskEdit;
use crate::store::{self, Store, Task};
use crate::{failure, gitops, mcp, procs, projects, remote, server};
use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

#[derive(Parser)]
#[command(name = "forgetrain", version = env!("FORGETRAIN_VERSION"), about = "Autonomous software engineering pipeline for AI coding agents")]
pub struct Cli {
    /// Repository to operate on (default: the git repository containing the current directory)
    #[arg(long, global = true, value_name = "PATH")]
    pub repo: Option<PathBuf>,
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Create ForgeTrain.toml (validation commands are auto-detected)
    Init {
        #[arg(long)]
        force: bool,
        /// How validated work reaches the target branch (asked on a terminal; default manual)
        #[arg(long, value_name = "HOW", value_parser = ["manual", "push", "pr"])]
        land: Option<String>,
    },
    /// Lend this computer to a ForgeTrain server: run its checks here, without agents or accounts
    Join {
        /// Address of the server (with the code: 'forgetrain helpers invite' there gives both)
        #[arg(requires = "code")]
        address: Option<String>,
        /// The one-time code. Without address and code, go on helping the server joined before
        code: Option<String>,
        /// What to call this computer (default: its own name)
        #[arg(long)]
        name: Option<String>,
        /// Checks to run at a time (default 1)
        #[arg(long)]
        jobs: Option<usize>,
    },
    /// Other computers that run checks for this one
    Helpers {
        #[command(subcommand)]
        command: Option<HelperCommands>,
    },
    /// Manage tasks
    Task {
        #[command(subcommand)]
        command: TaskCommands,
    },
    /// Start the server: scheduler + dashboard + HTTP API. One server serves all your repositories:
    /// if it is already running, this repository is added to it
    Serve {
        /// Listen address (default: server.bind from ForgeTrain.toml)
        #[arg(long)]
        bind: Option<String>,
        /// Dashboard/API only; do not execute tasks
        #[arg(long)]
        no_scheduler: bool,
        /// Run in the background (logs to server.log in the per-user ForgeTrain directory). The
        /// default when no server runs yet and the output is not a terminal
        #[arg(long)]
        detach: bool,
        /// Stay in the foreground even when the output is not a terminal
        #[arg(long, conflicts_with = "detach")]
        foreground: bool,
        /// Used by a restart: the address the previous server listened on
        #[arg(long, hide = true)]
        previous_bind: Option<std::net::SocketAddr>,
    },
    /// Stop serving this repository (the server exits when no repository is left)
    Stop {
        /// Stop the whole server, for every repository
        #[arg(long)]
        all: bool,
    },
    /// Apply what was changed by hand in ForgeTrain.toml to the running server
    Reload {
        /// Also when that stops the running agents (their tasks are requeued)
        #[arg(long)]
        confirm: bool,
    },
    /// Update ForgeTrain to the latest GitHub release (the running server restarts on it)
    Update {
        /// Only report whether an update is available
        #[arg(long)]
        check: bool,
    },
    /// Repositories served by the running server
    Projects {
        #[arg(long)]
        json: bool,
    },
    /// Open the dashboard in the browser
    Open,
    /// Run ready tasks once without the server, then exit
    Run {
        #[arg(long, default_value_t = 1)]
        limit: usize,
        /// Run an integration train afterwards
        #[arg(long)]
        train: bool,
    },
    /// Integrate checked tasks into a validated candidate branch
    #[command(args_conflicts_with_subcommands = true)]
    Train {
        #[command(subcommand)]
        command: Option<TrainCommands>,
        #[arg(long)]
        batch: Option<usize>,
        /// Build on the base even if a previous accepted candidate has not landed yet
        #[arg(long)]
        no_chain: bool,
        /// Discard an accepted train (and trains stacked on it); its tasks are integrated again later
        #[arg(long, value_name = "TRAIN_ID", conflicts_with_all = ["batch", "no_chain"])]
        drop: Option<String>,
    },
    /// Fetch the target branch and mark tasks whose changes already landed there as landed
    Sync,
    /// Rules learned from failures, which agents get once you accept them (without a subcommand: list them)
    Rules {
        #[command(subcommand)]
        command: Option<RuleCommands>,
    },
    /// List the processes tasks can follow: graphs of steps set in [[agent.process]]
    Processes,
    /// List recent integration trains
    Trains,
    /// Queue summary
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Remove worktrees of validated and cancelled tasks (branches are kept)
    Clean {
        /// Also remove worktrees of failed tasks
        #[arg(long)]
        failed: bool,
        /// Instead, delete the task and train branches (and worktrees) whose work is in the base,
        /// locally and on the remote; failed tasks keep theirs
        #[arg(long, conflicts_with = "failed")]
        merged_branches: bool,
        /// With --merged-branches: only list what would be removed
        #[arg(long, requires = "merged_branches")]
        dry_run: bool,
    },
    /// Check that everything needed is installed and configured
    Doctor,
    /// Import new tickets from the configured connectors as tasks
    Import {
        /// Only this connector
        #[arg(long)]
        connector: Option<String>,
    },
    /// Inspect and test ticket/delivery connectors
    Connector {
        #[command(subcommand)]
        command: ConnectorCommands,
    },
    /// Agent accounts: several logins per provider; each run uses the one with the most usage left
    Account {
        #[command(subcommand)]
        command: AccountCommands,
    },
    /// Agent CLIs: which are installed, which are free, install one
    Provider {
        #[command(subcommand)]
        command: ProviderCommands,
    },
    /// The GitHub account used for issues, pushes and pull requests
    Github {
        #[command(subcommand)]
        command: GithubCommands,
    },
    /// Let other devices open the dashboard (for headless servers)
    Remote {
        #[command(subcommand)]
        command: RemoteCommands,
    },
    /// The API token that lets other devices in
    Token {
        #[command(subcommand)]
        command: TokenCommands,
    },
    /// Run as an MCP server on stdio (for Claude Code, Codex, Cursor...)
    Mcp {
        /// Serve a chat conversation: changes are proposed for the user to confirm
        #[arg(long)]
        chat: Option<String>,
    },
    /// Start the server automatically when you log in
    Service {
        #[command(subcommand)]
        command: ServiceCommands,
    },
}

#[derive(Subcommand)]
pub enum RemoteCommands {
    /// Listen on a remote address (Tailscale when detected), create an API token if there is none and
    /// print the dashboard address with a QR code that logs in
    Enable {
        /// Listen on this computer's Tailscale address only
        #[arg(long, conflicts_with = "all")]
        tailscale: bool,
        /// Listen on every network interface
        #[arg(long)]
        all: bool,
        /// Restart the running server to apply it (stops its agents; their tasks are requeued)
        #[arg(long)]
        restart: bool,
    },
}

#[derive(Subcommand)]
pub enum TokenCommands {
    /// Print the API token, with the dashboard addresses and QR codes that include it
    Show,
    /// Replace the token generated by ForgeTrain; it applies when the server restarts
    Rotate {
        /// Restart the running server to apply it (stops its agents; their tasks are requeued)
        #[arg(long)]
        restart: bool,
    },
}

#[derive(Subcommand)]
pub enum TaskCommands {
    /// Add a task
    Add {
        title: String,
        #[arg(long, short, default_value = "")]
        description: String,
        /// Queue it to run (the default)
        #[arg(long)]
        ready: bool,
        /// Keep it in the backlog: nothing runs until it is queued (use it for epics, until their
        /// subtasks are added)
        #[arg(long, conflicts_with = "ready")]
        backlog: bool,
        /// Model for this task (overrides [[agent.route]] and agent.model)
        #[arg(long)]
        model: Option<String>,
        /// Spending limit over all attempts, in USD
        #[arg(long, value_name = "USD")]
        budget: Option<f64>,
        /// Label used by [[agent.route]] rules (repeatable)
        #[arg(long = "label", value_name = "LABEL")]
        labels: Vec<String>,
        /// Scheduling priority: lower runs first (0 = most urgent); tasks without one run last
        #[arg(long, value_name = "N")]
        priority: Option<i64>,
        /// Make it a subtask of this epic (a task with subtasks is never run itself)
        #[arg(long, value_name = "ID")]
        parent: Option<String>,
        /// Start only once this task is validated, landed or has nothing to do (repeatable)
        #[arg(long = "depends-on", value_name = "ID")]
        depends_on: Vec<String>,
        /// Runs on: local, or the provider's cloud; auto follows agent.default_execution
        #[arg(long, value_name = "WHERE", value_parser = ["local", "cloud", "auto"])]
        execution: Option<String>,
        /// Process it follows (see 'forgetrain processes'): a name, standard, or auto (by its labels)
        #[arg(long, value_name = "NAME")]
        process: Option<String>,
        /// Something the finished program must do, which the agent that does the task never sees
        /// (repeatable; see 'forgetrain task scenarios')
        #[arg(long = "scenario", value_name = "TEXT")]
        scenarios: Vec<String>,
    },
    /// Change a task's title, description, model, budget, labels, priority, epic or dependencies
    /// ("" / 0 clears)
    Edit {
        id: String,
        /// New title (backlog, ready, running, failed and cancelled tasks; same for the description)
        #[arg(long)]
        title: Option<String>,
        /// New description, replacing the old one
        #[arg(long, short)]
        description: Option<String>,
        /// Read the new description from this file
        #[arg(long, value_name = "FILE", conflicts_with = "description")]
        description_file: Option<PathBuf>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long, value_name = "USD")]
        budget: Option<f64>,
        /// Replace the labels (repeatable; pass --label "" to clear)
        #[arg(long = "label", value_name = "LABEL")]
        labels: Option<Vec<String>>,
        /// Scheduling priority (lower runs first); -1 clears it
        #[arg(long, value_name = "N", allow_negative_numbers = true)]
        priority: Option<i64>,
        /// Move it under this epic; --parent "" detaches it
        #[arg(long, value_name = "ID")]
        parent: Option<String>,
        /// Replace the dependencies (repeatable; pass --depends-on "" to clear)
        #[arg(long = "depends-on", value_name = "ID")]
        depends_on: Option<Vec<String>>,
        /// Runs on: local | cloud | auto (follow agent.default_execution)
        #[arg(long, value_name = "WHERE", value_parser = ["local", "cloud", "auto"])]
        execution: Option<String>,
        /// Process it follows (see 'forgetrain processes'): a name, standard, or auto (by its labels)
        #[arg(long, value_name = "NAME")]
        process: Option<String>,
        /// How complex it is, for agent.model = "auto": simple | standard | hard | auto (estimate again)
        #[arg(long, value_name = "LEVEL", value_parser = ["simple", "standard", "hard", "auto"])]
        complexity: Option<String>,
    },
    /// Break a task into subtasks with a read-only triage agent
    Split {
        id: String,
        /// Queue the subtasks (otherwise they stay in the backlog)
        #[arg(long)]
        ready: bool,
    },
    /// Have a read-only agent propose a clearer text with acceptance criteria, then use it or not
    Refine {
        id: String,
        /// Use the proposed text
        #[arg(long, conflicts_with = "discard")]
        accept: bool,
        /// With --accept: also if the task was edited after the proposal (that edit is lost)
        #[arg(long, requires = "accept")]
        replace: bool,
        /// Drop the proposal; the task keeps its text
        #[arg(long)]
        discard: bool,
    },
    /// Show or change the hidden scenarios of a task: the agent that does it never sees them, and
    /// another one tries them on the finished program
    Scenarios {
        id: String,
        /// Use these instead of the ones it has (repeatable; also decides on proposed ones)
        #[arg(long = "set", value_name = "TEXT", conflicts_with_all = ["file", "clear", "propose", "accept", "discard"])]
        set: Vec<String>,
        /// The same, from a file with one in each line
        #[arg(long, value_name = "FILE", conflicts_with_all = ["clear", "propose", "accept", "discard"])]
        file: Option<PathBuf>,
        /// Remove all
        #[arg(long, conflicts_with_all = ["propose", "accept", "discard"])]
        clear: bool,
        /// Have a read-only agent write some, for you to accept
        #[arg(long, conflicts_with_all = ["accept", "discard"])]
        propose: bool,
        /// Add the proposed ones to those it has
        #[arg(long, conflicts_with = "discard")]
        accept: bool,
        /// Drop the proposed ones
        #[arg(long)]
        discard: bool,
    },
    /// List tasks
    List {
        #[arg(long)]
        status: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Show task details and history
    Show { id: String },
    /// Print the task execution log
    Log { id: String },
    /// Queue a task to run
    Ready { id: String },
    /// Move a ready task back to the backlog
    Backlog { id: String },
    /// Retry a failed or cancelled task the way that fits its failure: re-validate it without an
    /// agent, keep its branch or start from scratch
    Retry {
        #[arg(required_unless_present = "all_failed")]
        id: Option<String>,
        /// Discard the previous branch and worktree
        #[arg(long)]
        fresh: bool,
        /// Requeue it keeping the branch: the agent continues from its previous work
        #[arg(long, conflicts_with = "fresh")]
        keep_branch: bool,
        /// The default; accepted for older scripts
        #[arg(long, hide = true, conflicts_with_all = ["fresh", "keep_branch"])]
        smart: bool,
        /// Retry every failed task, each the way that fits its failure
        #[arg(long, conflicts_with_all = ["id", "fresh", "keep_branch"])]
        all_failed: bool,
    },
    /// Re-validate without agent: rebase the branch of a failed or cancelled task onto the integration tip and
    /// mark it checked again (for failures that are not its fault, such as a merge conflict)
    #[command(visible_alias = "revalidate")]
    Reintegrate {
        #[arg(required_unless_present = "all_conflicts")]
        id: Option<String>,
        /// Every failed task rejected for a merge conflict
        #[arg(long, conflicts_with = "id")]
        all_conflicts: bool,
    },
    /// Cancel a queued or running task, or Close a failed one so it is not retried
    Cancel { id: String },
    /// Answer what the agent of a task asked; the task then goes on
    Answer { id: String, answer: String },
    /// Tell the agent of a running task something while it works (nothing is lost, and it is no new attempt)
    Message { id: String, text: String },
    /// Approve what the process of a task asks you to
    Approve { id: String },
    /// Send back what the process of a task asks you to approve, saying what to change
    SendBack { id: String, changes: String },
    /// Show what a task changed since it started, in any state
    Diff {
        id: String,
        /// Only this file
        path: Option<String>,
        /// Only the files and how much they changed
        #[arg(long)]
        stat: bool,
    },
    /// Have the agent of a task change its work, before it is in a train; it is checked and judged again
    Fix { id: String, changes: String },
    /// Close as not needed: the task needs no change (already solved, obsolete); it is not retried
    Resolve {
        id: String,
        /// Why no change is needed (kept with the task and reported to its ticket)
        #[arg(long)]
        reason: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum RuleCommands {
    /// Put a proposed rule in force, optionally with another text
    Accept {
        id: String,
        #[arg(long)]
        text: Option<String>,
    },
    /// Refuse a proposed rule, or remove one in force; it is not proposed again
    Reject { id: String },
    /// Add a rule of your own
    Add { text: String },
}

#[derive(Subcommand)]
pub enum TrainCommands {
    /// Fast-forward the target branch with an accepted train, and those it is stacked on
    /// (integration.land = "manual")
    Land {
        id: String,
        /// You looked at its delicate changes and approve them (validation.risk = "approve")
        #[arg(long)]
        approve: bool,
    },
}

#[derive(Subcommand)]
pub enum AccountCommands {
    /// Accounts with their usage (weekly and 5-hour windows)
    List {
        /// Fetch live usage now instead of using the last minutes' cache
        #[arg(long)]
        refresh: bool,
        #[arg(long)]
        json: bool,
    },
    /// Add an account. By default it gets its own login (then run 'forgetrain account login NAME')
    Add {
        name: String,
        /// claude | codex | gemini | antigravity | grok | copilot
        #[arg(long)]
        provider: String,
        /// Use the CLI's current login instead of a new one
        #[arg(long, conflicts_with_all = ["api_key_env", "home"])]
        current: bool,
        /// Use an API key read from this environment variable (stored in ForgeTrain's account file)
        #[arg(long, value_name = "VAR", conflicts_with = "home")]
        api_key_env: Option<String>,
        /// Existing configuration directory for this account (e.g. another ~/.claude)
        #[arg(long)]
        home: Option<PathBuf>,
        /// Weekly token allowance, for providers that do not report usage (gemini, antigravity, grok, API keys)
        #[arg(long, value_name = "TOKENS")]
        weekly_limit: Option<i64>,
    },
    /// Log an account in (runs the provider's login with the account's configuration directory)
    Login { name: String },
    /// Stop using an account (it stays configured)
    Disable { name: String },
    /// Use an account again
    Enable { name: String },
    /// Set or clear (0) the weekly token allowance
    Limit { name: String, tokens: i64 },
    /// Remove an account from ForgeTrain (its login files are kept)
    Remove { name: String },
}

#[derive(Subcommand)]
pub enum HelperCommands {
    /// The helpers, whether they are there and what they run (default)
    List {
        #[arg(long)]
        json: bool,
    },
    /// Get the command that makes another computer a helper of this one (good once, for a while)
    Invite,
    /// Remove a helper: its access ends at once
    Remove { name: String },
}

#[derive(Subcommand)]
pub enum GithubCommands {
    /// Whether GitHub is linked, as whom and how
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Log in through the browser with the GitHub CLI (gh auth login)
    Login,
    /// Link with a personal access token (fine-grained or classic: repo, read:org, project as needed),
    /// read from standard input
    Token {
        /// Read the token from this environment variable instead
        #[arg(long, value_name = "VAR")]
        env: Option<String>,
    },
    /// Remove the stored token or, without one, log the GitHub CLI out
    Logout,
}

#[derive(Subcommand)]
pub enum ProviderCommands {
    /// Agent CLIs, whether they are installed and how they are paid for
    List,
    /// Install a provider's CLI (e.g. 'opencode', free without an account)
    Install { id: String },
}

#[derive(Subcommand)]
pub enum ConnectorCommands {
    /// List configured connectors and what they support
    List,
    /// Check a connector against the protocol without changing anything (dry runs)
    Test {
        /// Name of a configured connector
        name: Option<String>,
        /// Options (JSON object) when testing a command that is not configured yet
        #[arg(long, value_name = "JSON")]
        options: Option<String>,
        /// Test an unconfigured connector program: forgetrain connector test -- python my_connector.py
        #[arg(last = true, value_name = "COMMAND")]
        command: Vec<String>,
    },
    /// Pending and failed progress reports
    Status,
    /// Serve a built-in connector over the protocol (used internally)
    #[command(hide = true)]
    Builtin { name: String },
}

#[derive(Subcommand)]
pub enum ServiceCommands {
    Install,
    Uninstall,
    Status,
}

pub fn repo_root(repo: Option<&Path>) -> Result<PathBuf> {
    let start = match repo {
        Some(p) => p.to_path_buf(),
        None => std::env::current_dir()?,
    };
    if !start.exists() {
        bail!("{} does not exist", start.display());
    }
    gitops::toplevel(&start)
}

pub fn main(cli: Cli) -> Result<()> {
    if let Commands::Connector { command: ConnectorCommands::Builtin { name } } = &cli.command {
        return crate::connectors::serve_builtin(name);
    }
    if let Commands::Init { force, land } = &cli.command {
        return init(cli.repo.as_deref(), *force, land.as_deref());
    }
    if let Commands::Remote { command } = cli.command {
        return remote_cmd(cli.repo.as_deref(), command);
    }
    if let Commands::Token { command } = cli.command {
        return token_cmd(cli.repo.as_deref(), command);
    }
    if let Commands::Update { check } = cli.command {
        return update_cmd(check);
    }
    if let Commands::Account { command } = cli.command {
        return account_cmd(command);
    }
    if let Commands::Provider { command } = cli.command {
        return provider_cmd(command);
    }
    if let Commands::Github { command } = cli.command {
        return github_cmd(command);
    }
    if let Commands::Projects { json } = cli.command {
        return projects(json);
    }
    if let Commands::Join { address, code, name, jobs } = cli.command {
        return crate::helpers::work(address.zip(code), name, jobs, &engine::SHUTDOWN);
    }
    if let Commands::Helpers { command } = cli.command {
        return helpers_cmd(command);
    }
    if let Commands::Stop { all: true } = cli.command {
        return stop_all();
    }
    let root = repo_root(cli.repo.as_deref())?;
    match cli.command {
        Commands::Init { .. } | Commands::Remote { .. } | Commands::Token { .. } => unreachable!(),
        Commands::Mcp { chat } => mcp::serve_stdio(&root, chat.as_deref()),
        Commands::Task { command } => {
            task(&root, command)?;
            if let Ok(e) = Engine::open(&root) {
                flush_reports(&e, &root);
            }
            Ok(())
        }
        Commands::Serve { bind, no_scheduler, detach, foreground, previous_bind } => {
            if let Some(v) = server::running_server(&root) {
                println!("Already being served: {}", server::dashboard_url(&v));
                return Ok(());
            }
            // A server tied to a script or agent would die with it (or keep it waiting forever).
            // Services manage the process themselves.
            let unattended = !foreground
                && !std::io::stdout().is_terminal()
                && std::env::var_os("FORGETRAIN_SUPERVISED").is_none()
                && server::running_hub().is_none();
            if detach || unattended {
                let url = spawn_detached_with(&root, bind.as_deref(), no_scheduler)?;
                println!("ForgeTrain is serving this repository: {url}");
                println!("Server log: {}", server::hub_dir().join("server.log").display());
                println!("Stop with: forgetrain stop (this repository) or forgetrain stop --all");
                return Ok(());
            }
            server::serve(&root, server::ServeOptions { bind, scheduler: !no_scheduler, previous: previous_bind })
        }
        Commands::Stop { .. } => stop(&root),
        Commands::Reload { confirm } => reload(&root, confirm),
        Commands::Projects { .. } | Commands::Join { .. } | Commands::Helpers { .. } => unreachable!(),
        Commands::Github { .. } => unreachable!(),
        Commands::Open => {
            let v = server::running_server(&root)
                .context("no server running for this repository; start it with 'forgetrain serve --detach'")?;
            let url = server::dashboard_url(&v);
            open_browser(&url);
            println!("{url}");
            Ok(())
        }
        Commands::Run { limit, train } => {
            let e = Arc::new(Engine::open(&root)?);
            let lock = e.lock_runner()?;
            let n = e.recover(&lock)?;
            if n > 0 {
                println!("Recovered {n} interrupted task(s).");
            }
            let results = e.run_batch(limit)?;
            if results.is_empty() && e.store.runnable()?.is_empty() {
                match e.store.count("ready")? {
                    0 => println!("No ready tasks. Add one with: forgetrain task add \"...\""),
                    n => println!(
                        "{n} ready task(s) cannot start yet: epics, or waiting for their dependencies or for you."
                    ),
                }
            }
            for t in e.store.tasks(Some("ready"))? {
                if let Some(q) = t.recovery.open_question() {
                    println!("\nTask {} ({}) asks:\n{}", t.id, t.title, q.question);
                    match q.step.is_empty() {
                        true => println!("Answer with: forgetrain task answer {} \"...\"", t.id),
                        false => println!(
                            "Approve with: forgetrain task approve {0}, or forgetrain task send-back {0} \"...\"",
                            t.id
                        ),
                    }
                }
                if t.open_proposal().is_some() {
                    print_proposal(&t);
                }
                print_proposed_scenarios(&t, &e.store.scenarios(&t.id)?);
            }
            print_delicate(&e)?;
            if train && !engine::shutting_down() {
                print_train(e.train(None, false)?);
            }
            flush_reports(&e, &root);
            if results.iter().any(|(_, s)| s == "failed") {
                std::process::exit(2);
            }
            Ok(())
        }
        Commands::Train { command, batch, no_chain, drop } => {
            let e = Engine::open(&root)?;
            let _lock = e.lock_runner()?;
            if let Some(TrainCommands::Land { id, approve }) = command {
                let mut seen = vec![];
                let mut waits = false;
                for train in e.landing_chain(&id)? {
                    for (t, risk) in e.delicate_in(&e.store.train(&train)?)? {
                        waits |= risk.unapproved() && e.cfg.validation.risk == "approve";
                        let approved = if risk.unapproved() { "" } else { " (approved)" };
                        println!("Delicate changes in {} {}{approved}:\n{}", t.id, t.title, risk.list().trim_end());
                        seen.push(risk.print);
                    }
                }
                if approve {
                    refuse_agents("approves delicate changes")?;
                } else if waits {
                    bail!("the changes above wait for your approval: look at them, then land it with --approve");
                } else {
                    seen.clear();
                }
                let t = e.land_train(&id, &seen)?;
                flush_reports(&e, &root);
                println!("Train {} {}: {}", t.id, t.status_label(), t.details);
                if t.status != "landed" {
                    bail!("train {} did not land (see 'forgetrain trains' and its log)", t.id);
                }
                println!("Landed in {}.", e.cfg.project.base_ref());
                return Ok(());
            }
            if let Some(id) = drop {
                let dropped = e.drop_train(&id)?;
                println!(
                    "Dropped train(s) {}; their tasks are checked again, waiting for a train.",
                    dropped.join(", ")
                );
                return Ok(());
            }
            print_train(e.train(batch, no_chain)?);
            print_delicate(&e)?;
            flush_reports(&e, &root);
            Ok(())
        }
        Commands::Sync => {
            let e = Engine::open(&root)?;
            let n = e.sync_landed(true)?;
            // With a server running, landing is its job.
            let landed = match e.lock_runner() {
                Ok(_lock) => {
                    let before = e.store.count("merged")?;
                    e.land()?;
                    e.store.count("merged")?.saturating_sub(before)
                }
                Err(_) => 0,
            };
            let n = n + landed as usize;
            flush_reports(&e, &root);
            println!("{n} task(s) marked landed (target branch: {}).", e.cfg.project.base_ref());
            Ok(())
        }
        Commands::Processes => {
            let e = Engine::open(&root)?;
            if e.cfg.agent.process.is_empty() {
                println!(
                    "No processes yet. Draw one in the dashboard (Project settings) or add [[agent.process]] tables."
                );
            }
            for p in &e.cfg.agent.process {
                let when = match (p.default, p.labels.is_empty()) {
                    (true, _) => " (default)".to_string(),
                    (_, false) => format!(" (labels: {})", p.labels.join(", ")),
                    _ => String::new(),
                };
                println!("{}{when}{}{}", p.name, if p.description.is_empty() { "" } else { ": " }, p.description);
                for s in &p.steps {
                    let what = if s.focus.is_empty() { s.kind.clone() } else { format!("{} {}", s.kind, s.focus) };
                    let after =
                        if s.after.is_empty() { String::new() } else { format!("  after {}", s.after.join(", ")) };
                    println!("  {:<14} {what}{after}", s.id);
                }
            }
            Ok(())
        }
        Commands::Rules { command } => {
            let e = Engine::open(&root)?;
            match command {
                Some(RuleCommands::Accept { id, text }) => {
                    println!("In force: {}", e.store.accept_rule(&id, text.as_deref())?.text)
                }
                Some(RuleCommands::Reject { id }) => {
                    println!("Refused or removed: {}", e.store.reject_rule(&id)?.text)
                }
                Some(RuleCommands::Add { text }) => println!("In force: {}", e.store.add_rule(&text)?.text),
                None => {
                    for (what, status) in [("Proposed", "proposed"), ("In force", "accepted")] {
                        let rules = e.store.rules(status)?;
                        println!("{what}: {}", if rules.is_empty() { "none" } else { "" });
                        for r in rules {
                            println!("  {}  {}", r.id, r.text);
                            if let Some(task) = &r.task_id {
                                println!("            seen {}x, first in task {task}: {}", r.seen, r.why);
                            }
                        }
                    }
                }
            }
            Ok(())
        }
        Commands::Trains => {
            let e = Engine::open(&root)?;
            let trains = e.store.trains(20)?;
            if trains.is_empty() {
                println!("No trains yet.");
            }
            for t in trains {
                println!(
                    "{}  {:<18} {}  accepted={} rejected={}  {}{}",
                    t.id,
                    t.status_label(),
                    t.branch,
                    t.accepted.len(),
                    t.rejected.len(),
                    t.details,
                    t.pr_url.map(|u| format!("  {u}")).unwrap_or_default()
                );
            }
            Ok(())
        }
        Commands::Status { json } => {
            let e = Engine::open(&root)?;
            let mut v = server::status_json(&e)?;
            let srv = server::running_server(&root);
            // What this reads from the file is not what a server started before is using.
            let served = srv.as_ref().and_then(|s| served_status(&root, s));
            let unapplied = served.and_then(|s| s["config_unapplied"].as_str().map(str::to_string));
            v["config_unapplied"] = serde_json::json!(unapplied);
            if json {
                v["server"] = srv.unwrap_or(serde_json::Value::Null);
                println!("{}", serde_json::to_string_pretty(&v)?);
                return Ok(());
            }
            println!("Repository: {}", root.display());
            match srv {
                Some(s) => println!("Server:     running at {}/ (pid {})", s["url"].as_str().unwrap_or("?"), s["pid"]),
                None => println!("Server:     not running (start with: forgetrain serve --detach)"),
            }
            if let Some(why) = &unapplied {
                println!("CONFIG:     {why}");
            }
            println!(
                "Agent:      {} ({})   max_parallel={}",
                e.cfg.agent.provider, e.cfg.agent.permissions, e.cfg.project.max_parallel
            );
            println!("Target:     {}", e.cfg.project.base_ref());
            let day = e.store.spend(Some(24))?;
            let cap = e.cfg.agent.daily_budget_usd;
            println!(
                "Spend:      ${:.2} last 24h{}   ${:.2} total",
                day,
                if cap > 0.0 { format!(" (daily budget ${cap:.2})") } else { String::new() },
                e.store.spend(None)?
            );
            for (s, n) in e.store.counts()? {
                println!("  {:<22} {n}", crate::store::status_label(&s));
            }
            for p in e.pauses()? {
                println!("PAUSED:     {}", p.reason);
            }
            if let Some(v) = e.validated()? {
                let land = match (&v.train, e.cfg.integration.lands()) {
                    (_, true) => format!("landing automatically ({})", e.cfg.integration.land),
                    (Some(train), false) => format!("land them: forgetrain train land {train}"),
                    (None, false) => "see: forgetrain trains".into(),
                };
                println!("Validated:  {} task(s) not on {}; {land}", v.count, e.cfg.project.base_ref());
            }
            Ok(())
        }
        Commands::Clean { failed, merged_branches, dry_run } => {
            let e = Engine::open(&root)?;
            if merged_branches {
                let found = e.merged_branches()?;
                print_clean(&found, "To remove");
                if !dry_run && found.total > 0 {
                    print_clean(&e.clean_merged_branches()?, "Removed");
                    flush_reports(&e, &root);
                }
                return Ok(());
            }
            let n = e.clean(failed)?;
            println!("Removed {n} worktree(s).");
            Ok(())
        }
        Commands::Import { connector } => {
            let e = Engine::open(&root)?;
            if e.cfg.connectors.iter().all(|c| !c.import) {
                bail!("no importing connectors configured; add a [[connectors]] table to ForgeTrain.toml");
            }
            let mut failed = false;
            for (name, r) in e.import_tickets(connector.as_deref())? {
                match r {
                    Ok(n) => println!("{name}: {n} new task(s)"),
                    Err(err) => {
                        failed = true;
                        eprintln!("{name}: {err:#}");
                    }
                }
            }
            flush_reports(&e, &root);
            if failed {
                std::process::exit(1);
            }
            Ok(())
        }
        Commands::Connector { command } => connector_cmd(&root, command),
        Commands::Account { .. } | Commands::Provider { .. } | Commands::Update { .. } => unreachable!(),
        Commands::Doctor => doctor(&root),
        Commands::Service { command } => service(&root, command),
    }
}

fn print_clean(r: &engine::CleanReport, verb: &str) {
    println!(
        "{verb}: {} local branch(es), {} remote branch(es), {} worktree(s).",
        r.local_branches.len(),
        r.remote_branches.len(),
        r.worktrees.len()
    );
    for (kind, list) in [("branch", &r.local_branches), ("remote", &r.remote_branches), ("worktree", &r.worktrees)] {
        for item in list {
            println!("  {kind:<8} {item}");
        }
    }
    for w in &r.warnings {
        eprintln!("warning: {w}");
    }
}

/// Run a bulk action and print each outcome; an error if any task failed.
fn bulk(e: &Engine, action: &str, ids: &[String]) -> Result<()> {
    if ids.is_empty() {
        println!("No matching tasks.");
        return Ok(());
    }
    let results = e.bulk(action, ids)?;
    for r in &results {
        let done = if r.ok { r.action.as_str() } else { "not done" };
        let chosen = if r.ok && action == "retry-smart" { "chosen: " } else { "" };
        println!("{}  {done}  {chosen}{}", r.id, r.message);
    }
    flush_reports(e, &e.root);
    let failed = results.iter().filter(|r| !r.ok).count();
    if failed > 0 {
        bail!("{failed} of {} task(s) could not be handled", results.len());
    }
    Ok(())
}

/// Coding agents run with variables of ForgeTrain. It does not stop one that wants to cheat, which works as
/// the same user unless it is sandboxed; it keeps the others from approving their own work.
fn refuse_agents(what: &str) -> Result<()> {
    if ["FORGETRAIN_TASK_ID", "FORGETRAIN_CHAT_ID"].iter().any(|v| std::env::var_os(v).is_some()) {
        bail!("only the user {what}, not an agent");
    }
    Ok(())
}

/// Say which checked tasks wait for the user to approve their delicate changes.
fn print_delicate(e: &Engine) -> Result<()> {
    for t in e.store.tasks(Some("completed"))? {
        if let Some(q) = t.recovery.open_question() {
            println!("\nTask {} ({}) waits for your approval:\n{}", t.id, t.title, q.question);
            println!("Approve with: forgetrain task approve {0}, or forgetrain task send-back {0} \"...\"", t.id);
        }
    }
    Ok(())
}

fn print_train(t: Option<crate::store::Train>) {
    match t {
        None => println!("No checked tasks to integrate."),
        Some(t) => {
            println!("Train {} {}: {}", t.id, t.status_label(), t.details);
            if !t.accepted.is_empty() && t.status == "landed" {
                println!("Landed in the target branch: {}", t.accepted.join(", "));
            } else if !t.accepted.is_empty() {
                println!("Candidate branch: {} (contains {})", t.branch, t.accepted.join(", "));
            }
            if !t.rejected.is_empty() {
                println!("Rejected (marked failed): {}", t.rejected.join(", "));
            }
            if let Some(p) = &t.parent
                && t.status != "landed"
            {
                println!("Stacked on train {p}: merging this candidate also merges that one.");
            }
            if let Some(u) = t.pr_url {
                println!("Pull request: {u}");
            }
        }
    }
}

/// Ask on the terminal how validated work should reach `branch`.
fn ask_land(branch: &str) -> Result<&'static str> {
    use std::io::Write;
    println!("How should validated work reach {branch}?");
    println!("  1) manual: you land it ('forgetrain train land' or the dashboard)  [default]");
    println!("  2) push:   ForgeTrain fast-forwards {branch} after each train (never forced)");
    println!("  3) pr:     ForgeTrain opens a pull request and waits for the merge (needs gh)");
    loop {
        print!("Choice [1]: ");
        std::io::stdout().flush()?;
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line)? == 0 {
            return Ok("manual");
        }
        match line.trim() {
            "" | "1" | "manual" => return Ok("manual"),
            "2" | "push" => return Ok("push"),
            "3" | "pr" => return Ok("pr"),
            other => println!("'{other}' is not 1, 2 or 3."),
        }
    }
}

fn init(repo: Option<&Path>, force: bool, land: Option<&str>) -> Result<()> {
    let root =
        repo_root(repo).context("ForgeTrain must be initialized inside a git repository (run 'git init' first)")?;
    let path = Config::path(&root);
    if path.exists() && !force {
        println!("{} already exists (use --force to overwrite).", path.display());
        if land.is_some() {
            println!("Nothing changed: set integration.land in it (or in the dashboard's Project settings).");
        }
    } else {
        let found = projects::detect(&root);
        let land = match land {
            Some(l) => l,
            None if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() => ask_land(&found.branch)?,
            None => "manual",
        };
        std::fs::write(&path, projects::generate(&found, land)?)?;
        let projects::Detected { branch, base, validation } = &found;
        println!("Created {}", path.display());
        println!("  target branch: {branch}");
        println!("  base:          {}", if base.is_empty() { branch } else { base });
        println!("  landing:       {land} (integration.land)");
        if validation.is_empty() {
            println!("  validation:    none detected; add your test command to [validation].commands");
        } else {
            println!("  validation:    {}", validation.join(", "));
        }
    }
    gitops::ensure_excluded(&root, "/.forgetrain/")?;
    let e = Engine::open(&root)?;
    drop(e);
    println!("\nNext steps:");
    println!("  forgetrain doctor                       # check agent CLI, git, validation");
    println!("  forgetrain task add \"Describe a task\"");
    println!("  forgetrain serve --detach && forgetrain open");
    Ok(())
}

/// The [server] settings of the repository at hand; the defaults outside one.
fn server_config(repo: Option<&Path>) -> Result<config::ServerConfig> {
    match repo_root(repo) {
        Ok(root) if Config::path(&root).exists() => Ok(Config::load(&root)?.server),
        _ if repo.is_some() => bail!("--repo does not point to a repository with {}", config::CONFIG_FILE),
        _ => Ok(Default::default()),
    }
}

/// Where the next server listens: the saved address, else server.bind, with the port of the running
/// server when none is fixed.
fn next_listen(cfg: &config::ServerConfig, hub: Option<&Value>) -> Result<std::net::SocketAddr> {
    // A running server knows best: it may have been started with --bind.
    let asked = hub.and_then(|h| h["url"].as_str()).and_then(|url| {
        let token = remote::token(&cfg.token).map(|(t, _)| t);
        let (code, body) = server::local_request(url, "GET", "/api/remote", token.as_deref(), None).ok()?;
        let v: Value = serde_json::from_str(&body).ok().filter(|_| code == 200)?;
        v["bind"].as_str().map(str::to_string)
    });
    let bind = asked.or_else(remote::saved_bind).unwrap_or_else(|| cfg.bind.clone());
    let mut addr = remote::resolve(&bind)?;
    if addr.port() == 0
        && let Some(url) = hub.and_then(|h| h["url"].as_str())
    {
        addr.set_port(remote::resolve(url.trim_start_matches("http://").trim_end_matches('/'))?.port());
    }
    Ok(addr)
}

/// Print the dashboard addresses of a server listening on `addr`; those other devices can open come
/// with a link that logs in and its QR code.
fn print_access(addr: std::net::SocketAddr, tailscale: Option<std::net::Ipv4Addr>, token: Option<&str>) {
    let color = std::io::stdout().is_terminal() && !cfg!(windows);
    for a in remote::addresses(addr, tailscale) {
        println!("\n{} ({})", a.url, a.label);
        if !a.remote {
            continue;
        }
        let link = match token {
            Some(t) => remote::login_url(&a.url, t),
            None => a.url,
        };
        if token.is_some() {
            println!("Log in with: {link}");
        }
        if let Some(qr) = remote::qr_terminal(&link, color) {
            print!("{qr}");
        }
    }
    if addr.port() == 0 {
        println!("(The port is chosen when the server starts: set one in server.bind to keep it.)");
    }
}

/// Send a request to the running server.
fn hub_post(url: &str, path: &str, token: Option<&str>, body: &str) -> Result<()> {
    let (code, response) = server::local_request(url, "POST", path, token, Some(body))?;
    if code != 200 {
        let v: Value = serde_json::from_str(&response).unwrap_or_default();
        bail!("the server at {url} refused: {}", v["error"].as_str().unwrap_or(&response));
    }
    Ok(())
}

/// After a change that needs a restart of the server: do it, or say how to.
fn restart_or_explain(hub: Option<&Value>, token: Option<&str>, restart: bool, command: &str) -> Result<()> {
    match hub.and_then(|h| h["url"].as_str()) {
        None => println!("\nNo server is running; start one with 'forgetrain serve --detach'."),
        Some(url) if restart => {
            hub_post(url, "/api/hub/restart", token, "{}")?;
            println!("\nThe server is restarting to apply this.");
        }
        Some(_) => println!(
            "\nThe running server applies this when it restarts: run '{command} --restart' (running agents \
             are stopped and their tasks requeued)."
        ),
    }
    Ok(())
}

fn remote_cmd(repo: Option<&Path>, command: RemoteCommands) -> Result<()> {
    let RemoteCommands::Enable { tailscale, all, restart } = command;
    let cfg = server_config(repo)?;
    let hub = server::running_hub();
    let ts = remote::tailscale_ip();
    let mode = match (all, tailscale || ts.is_some()) {
        (true, _) => "all",
        (false, true) => "tailscale",
        (false, false) => bail!(
            "no Tailscale address detected; use --all to listen on every network interface (the API token \
             then protects the dashboard)"
        ),
    };
    let port = match next_listen(&cfg, hub.as_ref())?.port() {
        0 => 7878,
        p => p,
    };
    let bind = remote::bind_for(mode, "", port, ts)?;
    // The token the running server expects now, before a new one is generated.
    let current = remote::token(&cfg.token).map(|(t, _)| t);
    if remote::startup_token(&cfg.token).is_none() {
        remote::generate_token()?;
        println!("Generated an API token.");
    }
    match hub.as_ref().and_then(|h| h["url"].as_str()) {
        // Through the running server, so that its restart uses this address even if started with --bind.
        Some(url) => {
            let body = serde_json::json!({ "mode": mode }).to_string();
            hub_post(url, "/api/remote", current.as_deref(), &body)?;
        }
        None => remote::save_bind(&bind)?,
    }
    let addr = next_listen(&cfg, hub.as_ref())?;
    println!("Remote access: the server listens on {addr}.");
    let token = remote::startup_token(&cfg.token).map(|(t, _)| t);
    print_access(addr, ts, token.as_deref());
    let again = format!("forgetrain remote enable --{mode}");
    restart_or_explain(hub.as_ref(), current.as_deref(), restart, &again)
}

fn token_cmd(repo: Option<&Path>, command: TokenCommands) -> Result<()> {
    let cfg = server_config(repo)?;
    let hub = server::running_hub();
    let current = remote::token(&cfg.token).map(|(t, _)| t);
    let rotate = matches!(command, TokenCommands::Rotate { .. });
    if rotate {
        if remote::external_token(&cfg.token).is_some() {
            bail!("the token is set by FORGETRAIN_TOKEN or server.token; change it there");
        }
        remote::generate_token()?;
    }
    let Some((token, source)) = remote::startup_token(&cfg.token) else {
        println!("No API token: the server only accepts connections from this computer.");
        println!("Create one with 'forgetrain token rotate' or 'forgetrain remote enable'.");
        return Ok(());
    };
    let from = match source {
        "env" => "from FORGETRAIN_TOKEN",
        "config" => "from server.token",
        _ => "generated by ForgeTrain",
    };
    println!("Token: {token}  ({from})");
    if source == "stored" && remote::token_pending() {
        println!("It applies when the server restarts; a running server still expects the previous one.");
    }
    print_access(next_listen(&cfg, hub.as_ref())?, remote::tailscale_ip(), Some(&token));
    if let TokenCommands::Rotate { restart } = command {
        restart_or_explain(hub.as_ref(), current.as_deref(), restart, "forgetrain token rotate")?;
    }
    Ok(())
}

fn task(root: &Path, command: TaskCommands) -> Result<()> {
    let e = Engine::open(root)?;
    match command {
        TaskCommands::Add {
            title,
            description,
            ready: _,
            backlog,
            model,
            budget,
            labels,
            priority,
            parent,
            depends_on,
            execution,
            process,
            scenarios,
        } => {
            let scenarios = crate::scenarios::checked(&scenarios)?;
            let process = process.unwrap_or_default();
            e.check_process(&process)?;
            // Its process and scenarios must be known when it starts, and its labels may choose the first.
            let hold = !backlog && (!process.is_empty() || !labels.is_empty() || !scenarios.is_empty());
            let t = e.store.create_task(&title, &description, !backlog && !hold, parent.as_deref(), &depends_on)?;
            let t = match execution.as_deref() {
                Some(x) => set_execution(&e.store, &t.id, x)?,
                None => t,
            };
            let t = match priority {
                Some(p) => e.store.set_priority(&t.id, Some(p))?,
                None => t,
            };
            let t = if model.is_some() || budget.is_some() || !labels.is_empty() {
                e.store.set_options(
                    &t.id,
                    model.as_deref(),
                    budget,
                    (!labels.is_empty()).then_some(labels.as_slice()),
                )?
            } else {
                t
            };
            let t = match process.as_str() {
                "" => t,
                p => e.store.edit(&t.id, &TaskEdit { process: Some(p), ..Default::default() })?,
            };
            if !scenarios.is_empty() {
                e.store.set_scenarios(&t.id, &scenarios)?;
            }
            let t = if hold { e.store.transition(&t.id, "ready", None)? } else { t };
            let (limits, total) = e.limits_for(&t);
            println!(
                "Created task {} [{}]: {}{}{}",
                t.id,
                crate::store::status_label(&t.status),
                t.title,
                limits.model.map(|m| format!("  model={m}")).unwrap_or_default(),
                total.map(|b| format!("  budget={}", engine::usd(b))).unwrap_or_default()
            );
            if let Some(p) = t.priority {
                println!("  priority {p}");
            }
            if let Some(p) = e.process_of(&t)? {
                println!("  process {}", p.name);
            }
            if !scenarios.is_empty() {
                println!("  hidden scenarios: {}", scenarios.len());
            }
            if let Some(x) = &t.execution {
                println!("  runs on {x}");
            }
            if let Some(p) = &t.parent_id {
                println!("  subtask of {p}");
            }
            if !t.depends_on.is_empty() {
                println!("  depends on {}", t.depends_on.join(", "));
            }
            if !backlog && server::running_server(root).is_none() {
                println!("No server running; start one with 'forgetrain serve --detach' or run 'forgetrain run'.");
            }
        }
        TaskCommands::Edit {
            id,
            title,
            description,
            description_file,
            model,
            budget,
            labels,
            priority,
            parent,
            depends_on,
            execution,
            process,
            complexity,
        } => {
            let description = match description_file {
                Some(f) => Some(std::fs::read_to_string(&f).with_context(|| format!("reading {}", f.display()))?),
                None => description,
            };
            let text = title.is_some() || description.is_some();
            let links = parent.is_some() || depends_on.is_some();
            let other = priority.is_none()
                && execution.is_none()
                && complexity.is_none()
                && process.is_none()
                && !links
                && !text;
            if model.is_none() && budget.is_none() && labels.is_none() && other {
                bail!(
                    "nothing to change; pass --title, --description, --description-file, --model, --budget, \
                     --label, --priority, --parent, --depends-on, --execution, --process or --complexity"
                );
            }
            process.as_deref().map_or(Ok(()), |p| e.check_process(p))?;
            // Checked before anything changes; written last.
            if text {
                e.store.check_text(&id, title.as_deref())?;
            }
            // First, so that an unknown id or a cycle leaves the task untouched.
            let new_parent = parent.as_deref().map(|p| Some(p).filter(|p| !p.is_empty()));
            match (new_parent, depends_on.as_deref()) {
                (Some(p), None) => drop(e.store.set_parent(&id, p)?),
                (None, Some(d)) => drop(e.store.set_depends_on(&id, d)?),
                (Some(p), Some(d)) => drop(e.store.set_links(&id, Some(p), Some(d))?),
                (None, None) => {}
            }
            if let Some(p) = priority {
                e.store.set_priority(&id, (p >= 0).then_some(p))?;
            }
            if let Some(x) = execution.as_deref() {
                let t = set_execution(&e.store, &id, x)?;
                println!("Task {}: runs on={}", t.id, t.execution.as_deref().unwrap_or("auto"));
            }
            let mut t = e.store.set_options(&id, model.as_deref(), budget, labels.as_deref())?;
            if text {
                t = e.store.set_text(&id, title.as_deref(), description.as_deref())?;
                println!("Task {}: title={}", t.id, t.title);
                if t.status == "running" {
                    println!("{}", store::RUNNING_EDIT_NOTE);
                }
            }
            if let Some(p) = process.as_deref() {
                t = e.store.edit(&id, &TaskEdit { process: Some(p), ..Default::default() })?;
                println!("Task {}: process={}", t.id, t.process.as_deref().unwrap_or("auto"));
            }
            // Last, so that the user's word outlives the other changes.
            if let Some(c) = complexity.as_deref() {
                t = e.store.edit(&id, &TaskEdit { complexity: Some(c), ..Default::default() })?;
                println!("Task {}: complexity={}", t.id, t.complexity.as_deref().unwrap_or("auto"));
            }
            let (limits, total) = e.limits_for(&t);
            println!(
                "Task {}: model={} budget={} labels=[{}]",
                t.id,
                limits.model.as_deref().unwrap_or("(agent default)"),
                total.map(engine::usd).unwrap_or_else(|| "none".into()),
                t.labels.join(", ")
            );
            if links {
                println!(
                    "  epic={} depends_on=[{}]",
                    t.parent_id.as_deref().unwrap_or("none"),
                    t.depends_on.join(", ")
                );
            }
        }
        TaskCommands::List { status, json } => {
            let tasks = e.store.tasks(status.as_deref())?;
            if json {
                println!("{}", serde_json::to_string_pretty(&e.describe_tasks(&tasks)?)?);
            } else if tasks.is_empty() {
                println!("No tasks.");
            } else {
                println!("{:<9} {:<22} {:>8} {:>8}  TITLE", "ID", "STATUS", "ATTEMPTS", "COST");
                let waiting = e.waiting_reasons(&tasks)?;
                for (depth, t) in as_tree(&tasks) {
                    let cost = if t.cost_usd > 0.0 { format!("${:.2}", t.cost_usd) } else { "-".into() };
                    let indent = match depth {
                        0 => String::new(),
                        d => format!("{}└ ", "  ".repeat(d - 1)),
                    };
                    let mut note = String::new();
                    if let Some(p) = &t.progress {
                        note.push_str(&format!("  [{}/{} done]", p.done, p.total));
                    }
                    // Filtered out of this list: say which epic it belongs to.
                    if let Some(p) = t.parent_id.as_ref().filter(|_| depth == 0) {
                        note.push_str(&format!("  [subtask of {p}]"));
                    }
                    let mut status = t.effective_status();
                    match waiting.get(&t.id) {
                        Some(w) if w.kind == "blocked" => {
                            status = "blocked";
                            note.push_str(&format!(
                                "  [{}; retry it: forgetrain task retry {}]",
                                w.reason, w.blocked_by[0]
                            ));
                        }
                        Some(w) => note.push_str(&format!("  [waiting: {}]", w.reason)),
                        None => {}
                    }
                    if let Some(f) = failure::explain(t, None) {
                        note.push_str(&format!("  [{}: {}]", f.label, f.cause));
                    }
                    let status = crate::store::status_label(status);
                    println!("{:<9} {:<22} {:>8} {:>8}  {indent}{}{note}", t.id, status, t.attempts, cost, t.title);
                }
            }
        }
        TaskCommands::Show { id } => {
            let t = e.store.task(&id)?;
            let status = crate::store::status_label(&t.status);
            println!("ID:        {}\nTitle:     {}\nStatus:    {status}\nAttempts:  {}", t.id, t.title, t.attempts);
            if let Some(d) = &t.derived_status {
                println!("Epic:      {} (derived from its subtasks)", crate::store::status_label(d));
            }
            if let Some(p) = &t.parent_id {
                println!("Subtask of: {p}  {}", e.store.task(p)?.title);
            }
            if !t.depends_on.is_empty() {
                let deps = t
                    .depends_on
                    .iter()
                    .map(|d| Ok(format!("{d} ({})", crate::store::status_label(e.store.task(d)?.effective_status()))))
                    .collect::<Result<Vec<_>>>()?;
                println!("Depends:   {}", deps.join(", "));
            }
            println!(
                "Branch:    {}\nWorkspace: {}",
                t.branch.as_deref().unwrap_or("-"),
                t.workspace.as_deref().unwrap_or("-")
            );
            if let Some(tr) = &t.train_id {
                println!("Train:     {tr}");
            }
            let (limits, total) = e.limits_for(&t);
            println!(
                "Model:     {}\nCost:      ${:.4}{}",
                limits.model.as_deref().unwrap_or("(agent default)"),
                t.cost_usd,
                total.map(|b| format!(" of {} budget", engine::usd(b))).unwrap_or_default()
            );
            if let Some(c) = &t.complexity {
                let why = t.complexity_reason.as_deref().map(|r| format!(" ({r})")).unwrap_or_default();
                println!("Complexity: {c}{why}");
            }
            if matches!(t.status.as_str(), "backlog" | "ready") && e.auto_applies(&t, None) {
                println!("Next model: {}", e.auto_choice(&t, false).label());
            } else if let Some(run) = &t.recovery.auto {
                println!("Chosen:    {}", run.label);
            }
            let r = &t.recovery;
            if r.reviews > 0 || r.review_cost_usd > 0.0 || r.fix_cost_usd > 0.0 {
                println!(
                    "Reviews:   {} (cost {} reviewing, {} on targeted fixes)",
                    r.reviews,
                    engine::usd(r.review_cost_usd),
                    engine::usd(r.fix_cost_usd)
                );
            }
            match e.process_of(&t) {
                Ok(Some(p)) => {
                    println!("Process:   {}", p.name);
                    for s in &p.steps {
                        let how = r.flow.as_ref().and_then(|f| f.steps.get(&s.id));
                        let how = how.map(|h| format!(": {} {}", json_word(&h.state), h.note)).unwrap_or_default();
                        println!("  {} ({}){how}", s.id, s.kind);
                    }
                }
                Ok(None) => {}
                Err(e) => println!("Process:   {e:#}"),
            }
            let s = e.store.scenarios(&t.id)?;
            if !s.list.is_empty() || !s.proposed.is_empty() {
                let tried = s.report.map(|r| format!("; latest try: {}", r.note())).unwrap_or_default();
                println!(
                    "Scenarios: {}, {} proposed{tried} (forgetrain task scenarios {})",
                    s.list.len(),
                    s.proposed.len(),
                    t.id
                );
            }
            if let Some(j) = &r.judgement {
                let cost = if r.judge_cost_usd > 0.0 {
                    format!(" (cost {})", engine::usd(r.judge_cost_usd))
                } else {
                    String::new()
                };
                println!("Judge:     {}{cost}", j.note());
                if !j.tests.is_empty() {
                    println!("Tests:     may be weaker: {}", j.tests.join("; "));
                }
            }
            // An approval that is asked names them already.
            let shown = e.cfg.validation.risk != "off" && r.open_question().is_none();
            if let Some(risk) = r.risk.as_ref().filter(|r| !r.found.is_empty() && shown) {
                let approved = if risk.unapproved() { "" } else { " (approved)" };
                println!("Delicate:{approved}\n{}", risk.list().trim_end());
            }
            for m in &r.messages {
                let state = match &m.delivered {
                    Some(at) => format!("read {at}"),
                    None if matches!(t.status.as_str(), "running" | "ready") => "waiting for the agent".into(),
                    None => "not read: the agent gets it if you retry the task".into(),
                };
                println!("Message:   {} ({state})", m.text.replace('\n', "\n           "));
            }
            if let Some(fix) = &r.fix {
                match &fix.check {
                    Some(check) => println!("Next run:  integration repair of '{check}'"),
                    None => println!("Next run:  targeted fix: {}", fix.instruction),
                }
            }
            if !t.labels.is_empty() {
                println!("Labels:    {}", t.labels.join(", "));
            }
            println!(
                "Runs on:   {}{}",
                t.execution.as_deref().unwrap_or("auto"),
                t.execution_reason.as_deref().map(|r| format!(" ({r})")).unwrap_or_default()
            );
            if let (Some(on), Some(why)) = (&t.ran_on, &t.ran_reason) {
                println!("Ran on:    {on} ({why})");
            }
            if let (Some(src), Some(ext)) = (&t.source, &t.ext_id) {
                println!("Ticket:    {src} #{ext} {}", t.ext_url.as_deref().unwrap_or(""));
            }
            if let Some(err) = &t.last_error {
                println!("{}{err}", if t.status == "no_change" { "Reason:    " } else { "Error:     " });
            }
            if let Some(w) = e.waiting_reasons(std::slice::from_ref(&t))?.get(&t.id) {
                println!("Waiting:   {}", w.reason);
                if w.kind == "approval" {
                    if let Some(q) = t.recovery.open_question() {
                        println!("\n{}\n", q.question);
                    }
                    println!("Next:      forgetrain task approve {0}, or forgetrain task send-back {0} \"...\"", t.id);
                }
                if w.kind == "question" {
                    println!("Next:      forgetrain task answer {} \"...\"", t.id);
                }
                if w.kind == "blocked" {
                    println!("Next:      forgetrain task retry {}  (retry the dependency)", w.blocked_by[0]);
                }
            }
            let advice = e.retry_advice(&t);
            if let Some(f) = failure::explain(&t, advice.as_ref()) {
                println!("Failure:   {}: {}", f.label, f.cause);
                if !f.output.is_empty() {
                    println!("Check output (last lines):\n  {}", f.output.replace('\n', "\n  "));
                }
                match (f.action, &advice) {
                    ("budget", _) => println!(
                        "Next:      forgetrain task edit {0} --budget <usd>, then forgetrain task retry {0}",
                        t.id
                    ),
                    (_, Some(a)) => println!("Next:      forgetrain task retry {}  ({})", t.id, a.reason),
                    _ => println!("Next:      forgetrain task retry {}", t.id),
                }
            }
            if !t.files.is_empty() {
                println!("Files:     {}", t.files.join("\n           "));
            }
            println!("Created:   {}\nUpdated:   {}", t.created_at, t.updated_at);
            if !t.description.is_empty() {
                println!("\n{}", t.description);
            }
            if let Some(p) = &t.progress {
                println!("\nSubtasks:");
                for c in e.store.children(&t.id)? {
                    println!("  {}  {:<22} {}", c.id, crate::store::status_label(c.effective_status()), c.title);
                }
                let by_status = p
                    .by_status
                    .iter()
                    .map(|(s, n)| format!("{} {n}", crate::store::status_label(s)))
                    .collect::<Vec<_>>()
                    .join(", ");
                println!(
                    "Progress:  {}/{} done, {} failed, {} running ({by_status})",
                    p.done, p.total, p.failed, p.running
                );
            }
            println!("\nHistory:");
            for ev in e.store.events(Some(&t.id), 50)?.into_iter().rev() {
                let details = match ev.kind.as_str() {
                    "state" => crate::store::state_label(&ev.details),
                    _ => ev.details,
                };
                println!("  {}  {:<16} {details}", ev.created_at, ev.kind);
            }
        }
        TaskCommands::Log { id } => {
            let t = e.store.task(&id)?;
            print!("{}", procs::tail(&e.log_path(&t.id), u64::MAX));
        }
        TaskCommands::Ready { id } => report(server::task_action(&e, &id, "ready", &Value::Null)?.0),
        TaskCommands::Backlog { id } => report(server::task_action(&e, &id, "backlog", &Value::Null)?.0),
        TaskCommands::Retry { id, fresh, keep_branch, smart: _, all_failed } => {
            if all_failed {
                let failed = e.store.tasks(Some("failed"))?;
                let ids: Vec<String> = failed.into_iter().filter(|t| t.progress.is_none()).map(|t| t.id).collect();
                return bulk(&e, "retry-smart", &ids);
            }
            let id = id.context("a task id is required")?;
            let action = match (fresh, keep_branch) {
                (true, _) => "retry-fresh",
                (_, true) => "retry-keep-branch",
                _ => "retry",
            };
            let retried = e.retry_as(&id, action)?;
            println!("chosen: {}", retried.chosen);
            report(retried.task);
        }
        TaskCommands::Reintegrate { id, all_conflicts } => {
            if all_conflicts {
                let all = e.store.tasks(None)?;
                let conflict =
                    |t: &&Task| t.status == "failed" && e.retry_advice(t).is_some_and(|a| a.action == "reintegrate");
                let ids: Vec<String> = all.iter().filter(conflict).map(|t| t.id.clone()).collect();
                return bulk(&e, "reintegrate", &ids);
            }
            report(e.reintegrate(&id.context("a task id is required")?)?);
        }
        TaskCommands::Split { id, ready } => {
            let t = e.store.task(&id)?;
            println!("Splitting task {}; follow it with 'forgetrain task log {}'...", t.id, t.id);
            println!("{}", e.split(&t.id, ready)?.summary());
            if ready && server::running_server(root).is_none() {
                println!("No server running; start one with 'forgetrain serve --detach' or run 'forgetrain run'.");
            }
        }
        TaskCommands::Refine { id, accept: true, replace, .. } => {
            let t = e.store.accept_proposal(&id, None, None, replace)?;
            println!("Task {} [{}] has its new text: {}", t.id, crate::store::status_label(&t.status), t.title);
        }
        TaskCommands::Refine { id, discard: true, .. } => {
            println!("Task {} keeps its text.", e.store.discard_proposal(&id)?.id);
        }
        TaskCommands::Refine { id, .. } => {
            println!("An agent is reading the code to improve the task (it changes nothing)...");
            let t = e.refine(&id)?;
            print_proposal(&t);
        }
        TaskCommands::Scenarios { id, set, file, clear, propose, accept, discard } => {
            // Agents inherit these: the scenarios are hidden from them.
            if ["FORGETRAIN_TASK_ID", "FORGETRAIN_CHAT_ID"].iter().any(|v| std::env::var_os(v).is_some()) {
                bail!("the scenarios of a task are only for the user");
            }
            let id = e.store.task(&id)?.id;
            if propose {
                println!("An agent is reading the code to write scenarios (it changes nothing)...");
                let t = e.propose_scenarios(&id)?;
                print_proposed_scenarios(&t, &e.store.scenarios(&id)?);
                return Ok(());
            }
            if discard {
                e.store.discard_scenarios(&id)?;
            } else if accept {
                let s = e.store.scenarios(&id)?;
                if s.proposed.is_empty() {
                    bail!("task {id} has no proposed scenarios");
                }
                e.store.set_scenarios(&id, &[s.list, s.proposed].concat())?;
            } else if let Some(file) = file {
                let text = std::fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
                e.store.set_scenarios(&id, &text.lines().map(str::to_string).collect::<Vec<_>>())?;
            } else if clear || !set.is_empty() {
                e.store.set_scenarios(&id, &set)?;
            }
            print_scenarios(&e, &e.store.task(&id)?)?;
        }
        TaskCommands::Answer { id, answer } => report(e.store.answer(&id, &answer)?),
        TaskCommands::Approve { id } => {
            refuse_agents("approves work")?;
            report(e.decide(&id, None)?)
        }
        TaskCommands::SendBack { id, changes } => report(e.decide(&id, Some(&changes))?),
        TaskCommands::Diff { id, path, stat } => {
            let t = e.store.task(&id)?;
            let Some(work) = e.changes(&t)? else {
                println!("Task {} has no changes.", t.id);
                return Ok(());
            };
            let args: &[&str] = if stat { &["--stat"] } else { &[] };
            print!("{}", work.range.text(args, path.as_deref(), usize::MAX - 1)?.0);
        }
        TaskCommands::Fix { id, changes } => report(e.request_changes(&id, &changes, None)?),
        TaskCommands::Message { id, text } => {
            let t = e.store.tell_agent(&id, &text)?;
            let note = e.conversation(&t.id)?["note"].as_str().unwrap_or_default().to_string();
            let note = if note.is_empty() { "Its next run starts with it.".to_string() } else { note };
            println!("Message to the agent of task {} noted. {note}", t.id);
        }
        TaskCommands::Resolve { id, reason } => report(e.resolve(&id, reason.as_deref())?),
        TaskCommands::Cancel { id } => {
            let was_failed = e.store.task(&id)?.status == "failed";
            let t = e.store.request_cancel(&id)?;
            if was_failed {
                println!("Closed task {}: it will not be retried.", t.id);
            } else if t.status == "running" {
                println!("Cancellation requested for {}; the runner will stop the agent shortly.", t.id);
            } else {
                report(t);
            }
        }
    }
    Ok(())
}

fn print_proposal(t: &Task) {
    let Some(p) = &t.recovery.proposal else { return };
    let (stale, replace) = match p.is_stale(t) {
        true => (" (the task was edited since)", " --replace"),
        false => ("", ""),
    };
    println!("\nProposed text for task {}{stale}:\n\n{}\n", t.id, p.text());
    println!("Use it:     forgetrain task refine {} --accept{replace}", t.id);
    println!("Or not:     forgetrain task refine {} --discard", t.id);
}

fn print_scenarios(e: &Engine, t: &Task) -> Result<()> {
    let s = e.store.scenarios(&t.id)?;
    if s.list.is_empty() && s.proposed.is_empty() {
        println!("Task {} has no scenarios. Add some with --set \"...\", or have them written with --propose.", t.id);
    }
    for (i, x) in s.list.iter().enumerate() {
        println!("{}. {x}", i + 1);
    }
    if let Some(r) = &s.report {
        println!("\nLatest try, {}: {}", r.at, r.note());
        for x in &r.results {
            println!("\n[{}] {}\n  {}", x.outcome.label(), x.scenario, x.evidence.replace('\n', "\n  "));
        }
        let images = e.scenario_images(&t.id);
        if images.is_dir() {
            println!("\nPictures: {}", images.display());
        }
    }
    print_proposed_scenarios(t, &s);
    Ok(())
}

fn print_proposed_scenarios(t: &Task, s: &crate::scenarios::Scenarios) {
    if s.proposed.is_empty() {
        return;
    }
    println!("\nProposed scenarios for task {} ({}):\n", t.id, t.title);
    for x in &s.proposed {
        println!("- {x}");
    }
    println!("\nUse them:   forgetrain task scenarios {} --accept", t.id);
    println!("Or not:     forgetrain task scenarios {} --discard (or --set your own)", t.id);
}

/// Tasks with subtasks listed right under their epic, with their nesting depth. A task whose epic
/// is not in the list stays at the top level.
fn as_tree(tasks: &[Task]) -> Vec<(usize, &Task)> {
    let listed: HashSet<&str> = tasks.iter().map(|t| t.id.as_str()).collect();
    let mut children: HashMap<&str, Vec<&Task>> = HashMap::new();
    let mut roots = vec![];
    for t in tasks {
        match t.parent_id.as_deref().filter(|p| listed.contains(p)) {
            Some(p) => children.entry(p).or_default().push(t),
            None => roots.push(t),
        }
    }
    let mut out = vec![];
    let mut stack: Vec<(usize, &Task)> = roots.into_iter().rev().map(|t| (0, t)).collect();
    while let Some((depth, t)) = stack.pop() {
        out.push((depth, t));
        if let Some(c) = children.get(t.id.as_str()) {
            stack.extend(c.iter().rev().map(|t| (depth + 1, *t)));
        }
    }
    out
}

fn report(t: crate::store::Task) {
    println!("Task {} is now {}.", t.id, crate::store::status_label(&t.status));
}

pub fn spawn_detached(root: &Path) -> Result<String> {
    spawn_detached_with(root, None, false)
}

fn spawn_detached_with(root: &Path, bind: Option<&str>, no_scheduler: bool) -> Result<String> {
    let cfg = Config::load(root)?;
    // One server for all repositories: join it when it is already running.
    if let Some((url, name)) = server::attach_to_hub(root, cfg.token().as_deref())? {
        return Ok(format!("{url}/?project={name}"));
    }
    let log_path = server::hub_dir().join("server.log");
    let mut child = spawn_server(root, bind, no_scheduler, None)?;
    for _ in 0..100 {
        std::thread::sleep(Duration::from_millis(100));
        if let Some(v) = server::running_server(root) {
            return Ok(server::dashboard_url(&v));
        }
        if let Ok(Some(status)) = child.try_wait() {
            bail!("server exited ({status}):\n{}", procs::tail(&log_path, 4000));
        }
    }
    bail!("server did not become ready in 10s; see {}", log_path.display())
}

/// Start `forgetrain serve` for `root` as a background process (logs to the per-user server.log).
pub fn spawn_server(
    root: &Path,
    bind: Option<&str>,
    no_scheduler: bool,
    previous: Option<std::net::SocketAddr>,
) -> Result<std::process::Child> {
    let exe = crate::update::self_exe()?;
    std::fs::create_dir_all(server::hub_dir())?;
    let log_path = server::hub_dir().join("server.log");
    let log = procs::open_log(&log_path)?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--repo").arg(root).args(["serve", "--foreground"]);
    // A server started by a chat tool is no part of that conversation, nor are its agents.
    cmd.env_remove("FORGETRAIN_CHAT_ID");
    if let Some(p) = previous {
        cmd.arg("--previous-bind").arg(p.to_string());
    }
    if let Some(b) = bind {
        cmd.args(["--bind", b]);
    }
    if no_scheduler {
        cmd.arg("--no-scheduler");
    }
    cmd.current_dir(root)
        .stdin(std::process::Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .env_remove("CLAUDECODE");
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
        // Windows children inherit every inheritable handle. Our own stdio may be a pipe owned by
        // whoever launched us (a terminal wrapper, an MCP client, a test); if the long-lived server
        // inherited it, that caller would never see EOF and hang.
        win::disinherit_std_handles();
    }
    cmd.spawn().context("starting background server")
}

/// The status of the running server `v` for this repository, if it answers.
fn served_status(root: &Path, v: &Value) -> Option<Value> {
    let token = Config::load(root).map_or_else(|_| hub_token(), |c| c.token());
    let path = format!("/api/status?project={}", v["project"].as_str().unwrap_or_default());
    match server::local_request(v["url"].as_str()?, "GET", &path, token.as_deref(), None) {
        Ok((200, body)) => serde_json::from_str(&body).ok(),
        _ => None,
    }
}

/// Have the running server use ForgeTrain.toml as it is now.
fn reload(root: &Path, confirm: bool) -> Result<()> {
    let cfg = Config::load(root)?;
    let Some(v) = server::running_server(root) else {
        println!("No server running for this repository; it reads ForgeTrain.toml when it starts.");
        return Ok(());
    };
    let path = format!("/api/settings?confirm={confirm}&project={}", v["project"].as_str().unwrap_or_default());
    let url = v["url"].as_str().unwrap_or_default();
    let (code, body) = server::local_request(url, "POST", &path, cfg.token().as_deref(), Some("{}"))?;
    let said: Value = serde_json::from_str(&body).unwrap_or_default();
    match code {
        200 if said["reloaded"] == true => println!("Applied ForgeTrain.toml; the project was reloaded."),
        200 => println!("Applied ForgeTrain.toml."),
        409 if !confirm => {
            bail!(
                "{}",
                said["error"]
                    .as_str()
                    .unwrap_or(&body)
                    .replace("not saved: ", "")
                    .replace("repeat with ?confirm=true", "add --confirm")
            )
        }
        _ => bail!("the server refused ({code}): {}", said["error"].as_str().unwrap_or(&body)),
    }
    Ok(())
}

fn stop(root: &Path) -> Result<()> {
    let Some(v) = server::running_server(root) else {
        println!("No server running for this repository.");
        return Ok(());
    };
    let url = v["url"].as_str().unwrap_or("").to_string();
    let token = Config::load(root)?.token();
    let path = match v["project"].as_str() {
        Some(p) => format!("/api/shutdown?project={p}"),
        None => "/api/shutdown".into(),
    };
    let (code, body) = server::local_request(&url, "POST", &path, token.as_deref(), Some("{}"))?;
    if code != 200 {
        bail!("server refused shutdown ({code}): {body}");
    }
    let whole = serde_json::from_str::<serde_json::Value>(&body).map(|b| b["server"] != false).unwrap_or(true);
    if whole {
        println!("Stopping server at {url} (running agents are stopped and their tasks requeued)...");
    } else {
        println!(
            "Stopping this repository on {url} (its agents are stopped and their tasks requeued; other repositories keep running)..."
        );
    }
    // The server removes server.json as its very last step.
    let file = server::server_file(root);
    let mut unreachable_since: Option<std::time::Instant> = None;
    for _ in 0..1200 {
        std::thread::sleep(Duration::from_millis(100));
        if !file.exists() {
            println!("Stopped.");
            return Ok(());
        }
        if server::running_server(root).is_none() {
            let since = *unreachable_since.get_or_insert_with(std::time::Instant::now);
            if since.elapsed() > Duration::from_secs(70) {
                let _ = std::fs::remove_file(&file);
                println!("Stopped (stale server file removed).");
                return Ok(());
            }
        }
    }
    bail!("server still running after 120s")
}

/// The token for requests about the whole server, which concern no repository's configuration.
fn hub_token() -> Option<String> {
    crate::remote::token("").map(|(t, _)| t)
}

fn helpers_cmd(command: Option<HelperCommands>) -> Result<()> {
    let h = server::running_hub()
        .context("no ForgeTrain server is running; start one with 'forgetrain serve --detach' in a repository")?;
    let url = h["url"].as_str().unwrap_or_default();
    let ask = |method: &str, path: &str, body: Option<&str>| -> Result<Value> {
        let (code, text) = server::local_request(url, method, path, hub_token().as_deref(), body)?;
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        match code {
            200 => Ok(v),
            _ => bail!("{}", v["error"].as_str().unwrap_or(&text)),
        }
    };
    match command.unwrap_or(HelperCommands::List { json: false }) {
        HelperCommands::Invite => {
            let v = ask("POST", "/api/helpers/invite", Some("{}"))?;
            println!("On the other computer, with ForgeTrain and git installed, within {} minutes:\n", v["minutes"]);
            for c in v["commands"].as_array().into_iter().flatten() {
                let s = |k: &str| c[k].as_str().unwrap_or_default().to_string();
                println!("  {}    ({})", s("command"), s("label"));
            }
            if v["reachable"] == false {
                println!(
                    "\nThis server only listens on this computer: open it to your network first, with 'forgetrain remote enable'."
                );
            }
        }
        HelperCommands::Remove { name } => {
            let list = ask("GET", "/api/helpers", None)?;
            let found =
                list["helpers"].as_array().into_iter().flatten().find(|h| h["name"] == *name || h["id"] == *name);
            let id = found.and_then(|h| h["id"].as_str()).with_context(|| format!("no helper is called '{name}'"))?;
            ask("DELETE", &format!("/api/helpers/{id}"), None)?;
            println!("Removed the helper '{name}'.");
        }
        HelperCommands::List { json } => {
            let v = ask("GET", "/api/helpers", None)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&v)?);
                return Ok(());
            }
            let list = v["helpers"].as_array().cloned().unwrap_or_default();
            if list.is_empty() {
                println!("No helpers. Add a computer with 'forgetrain helpers invite'.");
                return Ok(());
            }
            for h in &list {
                let s = |k: &str| h[k].as_str().unwrap_or_default();
                let running: Vec<&str> =
                    h["running"].as_array().into_iter().flatten().filter_map(|r| r["command"].as_str()).collect();
                let state = match (h["usable"] == true, h["online"] == true) {
                    (false, _) => "not used: its system is not the one of this computer".into(),
                    (_, false) => "away".into(),
                    _ if running.is_empty() => "waiting for checks".into(),
                    _ => format!("running {}", running.join(", ")),
                };
                println!("{:<24} {:<9} {state}", s("name"), s("os"));
                let m = &h["machine"];
                if let (Some(cpu), Some(used), Some(total)) =
                    (m["cpu"]["usage_percent"].as_f64(), m["memory"]["used"].as_f64(), m["memory"]["total"].as_f64())
                {
                    println!("{:<34} CPU {cpu:.0}%, RAM {:.0}%", "", 100.0 * used / total.max(1.0));
                }
                let week = &h["usage"]["week"];
                let n = |k: &str| week[k].as_u64().unwrap_or(0);
                println!(
                    "{:<34} last 7 days: {} check(s) passed, {} failed, {} lost, {:.0} min busy",
                    "",
                    n("passed"),
                    n("failed"),
                    n("lost"),
                    week["check_seconds"].as_f64().unwrap_or(0.0) / 60.0
                );
            }
            for p in v["projects"].as_array().into_iter().flatten() {
                if p["commands"].as_array().is_none_or(|c| c.is_empty()) {
                    println!(
                        "\n{} lets them run no check: choose which in validation.helper_commands.",
                        p["name"].as_str().unwrap_or_default()
                    );
                }
            }
        }
    }
    Ok(())
}

fn projects(json: bool) -> Result<()> {
    let Some(h) = server::running_hub() else {
        if json {
            println!("[]");
        } else {
            println!("No ForgeTrain server is running. Start one with 'forgetrain serve --detach' in a repository.");
        }
        return Ok(());
    };
    let url = h["url"].as_str().unwrap_or_default();
    let token = hub_token();
    let (code, body) = server::local_request(url, "GET", "/api/projects", token.as_deref(), None)?;
    if code != 200 {
        bail!("server answered {code}: {body}");
    }
    let list: Vec<serde_json::Value> = serde_json::from_str(&body)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&list)?);
        return Ok(());
    }
    println!("Server: {url}/");
    println!("{:<24} {:>7} {:>6} {:>9} {:>6}  REPOSITORY", "PROJECT", "RUNNING", "READY", "CHECKED", "FAILED");
    for p in list {
        let c = |k: &str| p["counts"][k].as_i64().unwrap_or(0);
        println!(
            "{:<24} {:>7} {:>6} {:>9} {:>6}  {}",
            p["name"].as_str().unwrap_or("?"),
            p["active"],
            c("ready"),
            c("completed"),
            c("failed"),
            p["repo"].as_str().unwrap_or("?")
        );
    }
    Ok(())
}

fn update_cmd(check_only: bool) -> Result<()> {
    let info = crate::update::check(true);
    if let Some(e) = &info.error {
        bail!("cannot check for updates: {e}");
    }
    let latest = info.latest.clone().unwrap_or_default();
    if !info.available {
        println!("ForgeTrain {} is up to date (latest release: {latest}).", info.current);
        return Ok(());
    }
    println!("ForgeTrain {latest} is available (installed: {}).", info.current);
    if check_only {
        println!("Update with: forgetrain update");
        return Ok(());
    }
    let exe = crate::update::install(&latest)?;
    println!("Installed {latest} at {}.", exe.display());
    if let Some(h) = server::running_hub() {
        let url = h["url"].as_str().unwrap_or_default().to_string();
        let token = hub_token();
        let (code, body) = server::local_request(&url, "POST", "/api/hub/restart", token.as_deref(), Some("{}"))?;
        if code != 200 {
            bail!(
                "updated, but the server at {url} refused to restart ({code}): {body}; restart it with 'forgetrain stop --all' and 'forgetrain serve --detach'"
            );
        }
        println!("Restarting the server at {url} (running agents are stopped and their tasks requeued)...");
        let want = latest.trim_start_matches('v').to_string();
        for _ in 0..1200 {
            std::thread::sleep(Duration::from_millis(100));
            if let Ok((200, b)) = server::local_request(&url, "GET", "/api/health", None, None)
                && b.contains(&format!("\"{want}\""))
            {
                println!("Server running {latest}.");
                return Ok(());
            }
        }
        println!("The server has not come back yet; check {}", server::hub_dir().join("server.log").display());
    }
    Ok(())
}

fn pct(v: Option<f64>) -> String {
    v.map(|p| format!("{p:.0}%")).unwrap_or_else(|| "-".into())
}

fn account_cmd(command: AccountCommands) -> Result<()> {
    use crate::accounts::{Accounts, NewAccount, login_command, login_program};
    let s = Accounts::open_default()?;
    match command {
        AccountCommands::List { refresh, json } => {
            let views = s.views(refresh)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&views)?);
                return Ok(());
            }
            if views.is_empty() {
                println!("No accounts and no logged in agent CLI. Each provider uses its CLI's current login.");
                println!("Add one: forgetrain account add work --provider claude");
                return Ok(());
            }
            println!(
                "{:<16} {:<8} {:>6} {:>6} {:>10}  {:<7} STATUS",
                "ACCOUNT", "PROVIDER", "5H", "WEEK", "TOKENS 7D", "SOURCE"
            );
            for v in views {
                let u = &v.usage;
                println!(
                    "{:<16} {:<8} {:>6} {:>6} {:>10}  {:<7} {}{}",
                    v.account.name,
                    v.account.provider,
                    pct(u.five_hour.as_ref().map(|w| w.used_pct)),
                    pct(u.weekly.as_ref().map(|w| w.used_pct)),
                    u.tokens_7d,
                    u.source,
                    u.status,
                    u.note.as_deref().map(|n| format!(" ({n})")).unwrap_or_default()
                );
                if let Some(days) = u.weekly.as_ref().and_then(|w| w.minutes).map(|m| m / (24 * 60)).filter(|d| *d > 7)
                {
                    println!("  WEEK is a {days}-day window: this plan has no weekly one");
                }
                for m in &u.models {
                    let long = m.window.minutes.is_none_or(|n| n >= 24 * 60);
                    let used = pct(Some(m.window.used_pct));
                    println!("  {:<23} {used:>6} of its {} window", m.model, if long { "weekly" } else { "5-hour" });
                }
                if u.models.is_empty() && matches!(u.source.as_str(), "local" | "none") {
                    for m in &u.model_tokens {
                        let name = if m.model.is_empty() { "default model" } else { &m.model };
                        println!("  {name:<23} {} tokens in 7 days", m.tokens);
                    }
                }
            }
            println!("\n5H/WEEK = share of the window already used. Each run picks the account with the most left.");
            println!("SOURCE: live (provider), session (last CLI session), local (ForgeTrain's ledger).");
            println!("current-PROVIDER = the login that CLI already has on this computer.");
        }
        AccountCommands::Add { name, provider, current, api_key_env, home, weekly_limit } => {
            let api_key = match &api_key_env {
                Some(var) => {
                    Some(std::env::var(var).with_context(|| format!("environment variable {var} is not set"))?)
                }
                None => None,
            };
            let mode = if current {
                "default"
            } else if api_key.is_some() {
                "api_key"
            } else {
                "login"
            };
            let a = s.add(&NewAccount {
                name,
                provider,
                mode: mode.into(),
                api_key,
                weekly_limit,
                home: home.map(|h| h.to_string_lossy().into_owned()),
            })?;
            println!("Added {} account '{}'.", a.provider, a.name);
            if let Some(h) = &a.home {
                println!("Configuration directory: {h}");
            }
            if !crate::accounts::login_ready(&a)
                && let Some(cmd) = login_command(&a)
            {
                println!("Log it in with: {cmd}");
            }
        }
        AccountCommands::Login { name } => {
            let a = s.get(&name)?;
            let (prog, args) = login_program(&a);
            let exe = which::which(&prog)
                .with_context(|| format!("'{prog}' is not installed (forgetrain provider install {})", a.provider))?;
            println!(
                "Logging in {} account '{}'. Follow the instructions of {prog}; quit it when you are done.",
                a.provider, a.name
            );
            let mut command = std::process::Command::new(exe);
            command.args(&args);
            for var in crate::accounts::env_remove_for(&a) {
                command.env_remove(var);
            }
            let st = command.envs(crate::accounts::env_for(&a)).status().with_context(|| format!("running {prog}"))?;
            let ready = crate::accounts::login_ready(&s.get(&name)?);
            println!("{}", if ready { "Logged in." } else { "No login found yet for this account." });
            if !st.success() && !ready {
                bail!("{prog} exited with {st}");
            }
        }
        AccountCommands::Disable { name } => {
            println!("Account '{}' disabled.", s.update(&name, Some(false), None)?.name)
        }
        AccountCommands::Enable { name } => println!("Account '{}' enabled.", s.update(&name, Some(true), None)?.name),
        AccountCommands::Limit { name, tokens } => {
            let a = s.update(&name, None, Some(Some(tokens)))?;
            match a.weekly_limit {
                Some(l) => println!("Account '{}': weekly allowance {l} tokens.", a.name),
                None => println!("Account '{}': no weekly allowance.", a.name),
            }
        }
        AccountCommands::Remove { name } => println!("Removed account '{}'.", s.remove(&name)?.name),
    }
    Ok(())
}

fn github_cmd(command: GithubCommands) -> Result<()> {
    use crate::github;
    match command {
        GithubCommands::Status { json } => {
            let s = github::status();
            if json {
                println!("{}", serde_json::to_string_pretty(&s)?);
                return Ok(());
            }
            match &s.version {
                Some(v) => println!("gh: {v}"),
                None if s.gh_installed => println!("gh: installed"),
                None => println!("gh: not installed ({})", github::install_hint()),
            }
            println!("{}", github_summary(&s));
            if !s.logged_in {
                println!("To link it: {}", github::LINK_HINT);
            }
        }
        GithubCommands::Login => {
            github::login_interactive()?;
            println!("{}", github_summary(&github::status()));
        }
        GithubCommands::Token { env } => {
            let token = match env {
                Some(var) => std::env::var(&var).with_context(|| format!("environment variable {var} is not set"))?,
                None => {
                    use std::io::BufRead;
                    let stdin = std::io::stdin();
                    if stdin.is_terminal() {
                        eprintln!(
                            "Paste a GitHub token (scopes: {}; project for project boards) and press Enter. \
                             It will be visible:",
                            github::REQUIRED_SCOPES.join(", ")
                        );
                    }
                    let mut line = String::new();
                    stdin.lock().read_line(&mut line)?;
                    line
                }
            };
            github::link_token(&token)?;
            println!("{}", github_summary(&github::status()));
        }
        GithubCommands::Logout => {
            println!("{}", github::logout()?);
            let s = github::status();
            if s.logged_in {
                println!("{}", github_summary(&s));
            }
        }
    }
    Ok(())
}

/// One line describing the GitHub link.
fn github_summary(s: &crate::github::Status) -> String {
    if !s.logged_in {
        return format!("GitHub: not linked ({})", s.error.as_deref().unwrap_or("not logged in"));
    }
    let mut line = format!(
        "GitHub: linked to {} as {} (token: {})",
        s.host,
        s.user.as_deref().unwrap_or("?"),
        s.token_source.unwrap_or("gh")
    );
    if !s.scopes.is_empty() {
        line.push_str(&format!(", scopes: {}", s.scopes.join(", ")));
    }
    if !s.missing_scopes.is_empty() {
        line.push_str(&format!("; missing scopes: {}", s.missing_scopes.join(", ")));
    }
    line
}

fn provider_cmd(command: ProviderCommands) -> Result<()> {
    match command {
        ProviderCommands::List => {
            println!("{:<10} {:<10} {:<13} NOTES", "PROVIDER", "INSTALLED", "ACCESS");
            for p in crate::accounts::providers() {
                let access = match p.access {
                    "free" => "free",
                    "free_account" => "free tier*",
                    _ => "paid",
                };
                println!(
                    "{:<10} {:<10} {:<13} {}",
                    p.id,
                    p.version.as_deref().unwrap_or(if p.installed.is_some() { "yes" } else { "no" }),
                    access,
                    p.access_note
                );
            }
            println!("\n* needs a (free) account. Install one with: forgetrain provider install <provider>");
        }
        ProviderCommands::Install { id } => {
            let log = server::hub_dir().join(format!("install-{id}.log"));
            let mut child = crate::accounts::install(&id, &log)?;
            println!("Installing {id}...");
            let st = child.wait()?;
            print!("{}", procs::tail(&log, 8 * 1024));
            if !st.success() {
                bail!("installation failed ({st}); log: {}", log.display());
            }
            match crate::accounts::providers().into_iter().find(|p| p.id == id).and_then(|p| p.installed) {
                Some(path) => println!("Installed: {path}"),
                None => println!("Finished, but '{id}' is not on PATH yet; open a new terminal."),
            }
        }
    }
    Ok(())
}

fn stop_all() -> Result<()> {
    let Some(h) = server::running_hub() else {
        println!("No ForgeTrain server is running.");
        return Ok(());
    };
    let url = h["url"].as_str().unwrap_or_default().to_string();
    let token = hub_token();
    let (code, body) = server::local_request(&url, "POST", "/api/hub/shutdown", token.as_deref(), Some("{}"))?;
    if code != 200 {
        bail!("server refused shutdown ({code}): {body}");
    }
    println!("Stopping the server at {url} for every repository...");
    // The server removes its file as its very last step, after releasing every repository.
    let mut unreachable_since: Option<std::time::Instant> = None;
    for _ in 0..1200 {
        std::thread::sleep(Duration::from_millis(100));
        if !server::hub_file().exists() {
            println!("Stopped.");
            return Ok(());
        }
        if server::running_hub().is_none() {
            let since = *unreachable_since.get_or_insert_with(std::time::Instant::now);
            if since.elapsed() > Duration::from_secs(70) {
                let _ = std::fs::remove_file(server::hub_file());
                println!("Stopped (stale server file removed).");
                return Ok(());
            }
        }
    }
    bail!("server still running after 120s")
}

fn open_browser(url: &str) {
    let attempts: &[(&str, &[&str])] = if cfg!(windows) {
        &[("explorer.exe", &[])]
    } else if cfg!(target_os = "macos") {
        &[("open", &[])]
    } else {
        &[("xdg-open", &[]), ("wslview", &[]), ("explorer.exe", &[])]
    };
    for (prog, pre) in attempts {
        if std::process::Command::new(prog)
            .args(*pre)
            .arg(url)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .is_ok()
        {
            return;
        }
    }
}

/// Apply a user's `--execution` choice to a task.
pub fn set_execution(store: &Store, id: &str, value: &str) -> Result<Task> {
    let choice = crate::cloud::choice(value)?;
    store.set_execution(id, choice, choice.map(|_| "set by the user"))
}

fn doctor(root: &Path) -> Result<()> {
    let mut problems = 0;
    let mut line = |ok: Option<bool>, what: &str, detail: String| {
        let tag = match ok {
            Some(true) => " ok ",
            Some(false) => {
                problems += 1;
                "FAIL"
            }
            None => "warn",
        };
        println!("[{tag}] {what}: {detail}");
    };
    line(
        Some(true),
        "forgetrain",
        format!("{} ({} {})", env!("FORGETRAIN_VERSION"), std::env::consts::OS, std::env::consts::ARCH),
    );
    match gitops::git(root, &["--version"]) {
        Ok(v) => line(Some(true), "git", v),
        Err(e) => line(Some(false), "git", format!("{e:#}")),
    }
    line(Some(true), "repository", root.display().to_string());
    let cfg = match Config::load(root) {
        Ok(c) => {
            line(Some(true), "config", Config::path(root).display().to_string());
            c
        }
        Err(e) => {
            line(Some(false), "config", format!("{e:#}"));
            println!("\n{problems} problem(s) found.");
            std::process::exit(1);
        }
    };
    let target = &cfg.project.target_branch;
    let base = cfg.project.base_ref();
    if cfg.project.fetch
        && gitops::remote_of(root, base).is_some()
        && let Err(e) = gitops::fetch_ref(root, base)
    {
        line(None, "fetch", format!("could not fetch {base}: {e:#}"));
    }
    match gitops::rev(root, base) {
        Ok(r) => line(Some(true), "base", format!("{base} @ {}", &r[..r.len().min(10)])),
        Err(_) => line(Some(false), "base", format!("'{base}' does not exist or has no commits")),
    }
    // A local branch used as base that lags behind its upstream silently builds on old code.
    if gitops::remote_of(root, base).is_none() {
        if let Some(up) = gitops::upstream_of(root, base)
            && let Some((_, behind)) = gitops::ahead_behind(root, base, &up).filter(|(_, b)| *b > 0)
        {
            line(
                None,
                "base",
                format!("local '{base}' is {behind} commit(s) behind {up}; consider project.base = \"{up}\""),
            );
        }
    } else if gitops::rev(root, target).is_ok()
        && let Some((ahead, _)) = gitops::ahead_behind(root, target, base).filter(|(a, _)| *a > 0)
    {
        line(
            None,
            "base",
            format!("local '{target}' has {ahead} commit(s) that are not in {base}; tasks will not see them"),
        );
    }
    if let Some(why) = crate::judge::costly(&cfg) {
        line(None, "judge", why);
    }
    match crate::agent::resolve(&cfg.agent, root) {
        Ok(p) => {
            line(Some(true), "agent", format!("{} -> {}", cfg.agent.provider, p.display()));
            if cfg.agent.provider == "copilot" {
                match crate::accounts::copilot_version(&p) {
                    Some(v) => line(Some(true), "copilot", format!("GitHub Copilot CLI {v}")),
                    None => line(
                        Some(false),
                        "copilot",
                        format!(
                            "'{} --version' does not report a GitHub Copilot CLI (forgetrain provider install copilot, \
                             or set agent.executable)",
                            p.display()
                        ),
                    ),
                }
            }
        }
        Err(e) => line(Some(false), "agent", format!("{e:#}")),
    }
    let auto = cfg.agent.model == AUTO;
    let default_limits = crate::agent::RunLimits {
        model: match auto {
            true => automodel::tier_model(&cfg.agent, Tier::Standard),
            false => Some(cfg.agent.model.clone()).filter(|m| !m.trim().is_empty()),
        },
        budget_usd: Some(cfg.agent.max_budget_usd).filter(|b| *b > 0.0),
        resume: None,
    };
    let args = crate::agent::effective_args(&cfg.agent, &default_limits).join(" ");
    if cfg.agent.args.is_empty() {
        let what = match cfg.agent.permissions.as_str() {
            "edit" if !crate::agent::check_args(&cfg.agent, cfg.validation.task_checks()).is_empty() => {
                "may edit files and run the task checks, but no other commands"
            }
            "edit" => "may edit files but not run commands (cannot run tests or tools itself)",
            "auto" => "may run commands the agent considers safe (tests, builds, tools)",
            _ => "runs without any permission checks",
        };
        line(Some(true), "permissions", format!("{} - {what}  [{args}]", cfg.agent.permissions));
    } else {
        let note =
            if cfg.agent.permissions != "edit" { " (agent.permissions is ignored because args is set)" } else { "" };
        line(None, "permissions", format!("explicit args: {args}{note}"));
    }
    match (cfg.agent.sandbox.as_str(), crate::sandbox::problem(root)) {
        ("off", None) => line(Some(true), "sandbox", "off, and would work here (agent.sandbox)".into()),
        ("off", Some(_)) => line(Some(true), "sandbox", "off: agents and checks run with your permissions".into()),
        (mode, None) => {
            let who = if mode == "all" { "every task" } else { "tasks from tickets" };
            line(Some(true), "sandbox", format!("{mode}: {who}; the network is open"))
        }
        (mode, Some(why)) => line(Some(false), "sandbox", format!("{mode}, but nothing can be sandboxed: {why}")),
    }
    let a = &cfg.agent;
    let mut models = vec![format!("default {}", if a.model.is_empty() { "(agent default)" } else { &a.model })];
    for r in &a.route {
        let mut what = vec![];
        if !r.model.is_empty() {
            what.push(r.model.clone());
        }
        if r.max_budget_usd > 0.0 {
            what.push(engine::usd(r.max_budget_usd));
        }
        let kinds = if r.attempts.is_empty() { String::new() } else { format!(" on {}", r.attempts.join(", ")) };
        models.push(format!("[{}]{kinds} -> {}", r.labels.join(", "), what.join(" ")));
    }
    line(Some(true), "models", models.join("; "));
    if crate::accounts::ACCOUNT_PROVIDERS.contains(&cfg.agent.provider.as_str())
        && let Ok(store) = crate::accounts::Accounts::open_default()
        && let Ok(views) = store.views(false)
    {
        let mine: Vec<_> = views.iter().filter(|v| v.account.provider == cfg.agent.provider).collect();
        if mine.is_empty() {
            line(
                None,
                "accounts",
                format!("none: {} uses its current login (forgetrain account add)", cfg.agent.provider),
            );
        } else {
            let usable = mine.iter().filter(|v| v.usage.status == "available").count();
            let desc = mine
                .iter()
                .map(|v| {
                    format!(
                        "{} ({}{})",
                        v.account.name,
                        v.usage.status,
                        v.usage.remaining_pct.map(|r| format!(", {r:.0}% left")).unwrap_or_default()
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            line(Some(usable > 0), "accounts", desc);
        }
    }
    let budgets = [
        (a.max_budget_usd > 0.0).then(|| format!("${:.2} per task", a.max_budget_usd)),
        (a.daily_budget_usd > 0.0).then(|| format!("${:.2} per 24h", a.daily_budget_usd)),
    ];
    let budgets: Vec<String> = budgets.into_iter().flatten().collect();
    let any_budget = !budgets.is_empty() || a.route.iter().any(|r| r.max_budget_usd > 0.0);
    if any_budget && !crate::agent::enforces_budget(&a.provider) {
        line(
            None,
            "budget",
            format!(
                "{}: {} does not enforce a budget itself; ForgeTrain only stops further attempts once the \
                 reported cost (a JSON line with total_cost_usd) exceeds it",
                budgets.join(", "),
                a.provider
            ),
        );
    } else if any_budget {
        line(Some(true), "budget", if budgets.is_empty() { "per route".into() } else { budgets.join(", ") });
    }
    if auto {
        let tiers: Vec<String> = Tier::ALL
            .into_iter()
            .map(|t| {
                let model = automodel::tier_model(&cfg.agent, t).unwrap_or_else(|| "agent default".into());
                format!("{} = {model}", t.name())
            })
            .collect();
        line(Some(true), "auto model", tiers.join(", "));
    }
    // What the automatic choices learned, if a state file exists.
    if engine::state_dir(root).join("state.sqlite3").exists() {
        match Engine::with_config(root, cfg.clone()).and_then(|e| e.store.model_stats()) {
            Ok(stats) => {
                for s in &stats {
                    line(
                        Some(true),
                        "auto model",
                        format!(
                            "{} on {}: {} of {} attempt(s) succeeded, {} on average",
                            s.complexity,
                            if s.model.is_empty() { "agent default" } else { &s.model },
                            s.successes,
                            s.runs,
                            engine::usd(s.avg_cost)
                        ),
                    );
                }
                for advice in automodel::suggestions(&cfg.agent, &stats) {
                    line(None, "auto model", advice);
                }
            }
            Err(e) => line(None, "auto model", format!("could not read what it learned: {e:#}")),
        }
    }
    match crate::cloud::Cloud::detect(&cfg, root, &[]) {
        Ok(c) => line(
            Some(true),
            "cloud",
            format!(
                "{} via remote '{}' (runs on by default: {}); the CLI cannot cancel sessions or report their cost",
                c.name(),
                c.remote,
                a.default_execution
            ),
        ),
        Err(why) => line(
            // Only a problem worth flagging when tasks are meant to go there.
            (a.default_execution != "cloud").then_some(true),
            "cloud",
            format!("unavailable, tasks run locally: {why}"),
        ),
    }
    // Without a state file no train ran yet (and doctor must not create one).
    let found = match engine::state_dir(root).join("state.sqlite3").exists() {
        true => Engine::with_config(root, cfg.clone()).and_then(|e| e.union_suggestions()),
        false => Ok(vec![]),
    };
    match found {
        Ok(found) => {
            for s in found {
                line(
                    None,
                    "union files",
                    format!(
                        "{} conflicted {} times with both sides only adding lines; consider adding it to \
                         integration.union_files (one click in the dashboard's Options)",
                        s.path, s.conflicts
                    ),
                );
            }
        }
        Err(e) => line(None, "union files", format!("could not check for conflicting files: {e:#}")),
    }
    let worktrees = std::fs::read_dir(cfg.work_root(root)).map(|d| d.count()).unwrap_or(0);
    line(
        Some(true),
        "worktrees",
        format!(
            "{worktrees} in {} (keep_worktrees = {}; 'forgetrain clean --failed' frees the rest)",
            cfg.project.work_dir, cfg.project.keep_worktrees
        ),
    );
    let land = cfg.integration.land.as_str();
    if cfg.integration.push_candidates && land == "manual" {
        let hint = "trains are pushed but never merged (set integration.land = \"push\" or \"pr\")";
        line(None, "landing", format!("push_candidates = true and land = manual: {hint}"));
    } else if land == "pr" && gitops::remote_of(root, cfg.project.base_ref()).is_none() {
        let hint = "merged pull requests do not update it; set project.base (the target ref) to the remote branch";
        line(None, "landing", format!("land = pr with the local target branch '{}': {hint}", cfg.project.base_ref()));
    } else {
        line(Some(true), "landing", format!("land = {land}"));
    }
    let delete = cfg.integration.deletes_merged_branches();
    let effect = if delete { "task and train branches are deleted once landed" } else { "branches are kept" };
    line(Some(true), "landed branches", format!("delete_merged_branches = {delete} ({effect})"));
    let v = &cfg.validation;
    if v.task_checks().is_empty() && v.train_checks().is_empty() {
        line(None, "validation", "no checks configured; agent work is only checked for producing commits".into());
    } else {
        let shell =
            v.shell.first().cloned().unwrap_or_else(|| if cfg!(windows) { "cmd.exe".into() } else { "sh".into() });
        match which::which(&shell) {
            Ok(_) => {
                let show = |c: &[String]| if c.is_empty() { "(none)".to_string() } else { c.join(" && ") };
                line(Some(true), "task checks", show(v.task_checks()));
                line(Some(true), "train checks", show(v.train_checks()));
                if let Some(iso) = &cfg.integration.isolation_checks {
                    line(Some(true), "isolation checks", show(iso));
                }
                line(
                    Some(true),
                    "integration",
                    format!(
                        "max_batch={} isolation={} chain={} flaky_retries={} auto_train={}",
                        cfg.integration.max_batch,
                        cfg.integration.isolation,
                        cfg.integration.chain,
                        v.flaky_retries,
                        cfg.integration.auto_train
                    ),
                );
            }
            Err(_) => line(Some(false), "validation", format!("shell '{shell}' not found")),
        }
    }
    if !cfg.agent.prompt_file.trim().is_empty() && !root.join(cfg.agent.prompt_file.trim()).is_file() {
        line(Some(false), "prompt_file", format!("{} not found", cfg.agent.prompt_file));
    }
    if cfg.integration.push_candidates || cfg.integration.create_pr || land == "pr" {
        let remote = &cfg.integration.remote;
        match gitops::git(root, &["remote", "get-url", remote]) {
            Ok(u) => line(Some(true), "remote", format!("{remote} -> {u}")),
            Err(_) => line(Some(false), "remote", format!("remote '{remote}' not configured")),
        }
    }
    // Pull requests and the github connector need the link; anything else only benefits from it.
    let needs_github =
        cfg.integration.create_pr || land == "pr" || cfg.connectors.iter().any(|c| c.builtin == "github");
    let github = crate::github::status();
    let problem = needs_github.then_some(false);
    if !github.gh_installed {
        let what =
            format!("GitHub CLI 'gh' not installed ({}); {}", crate::github::install_hint(), github_summary(&github));
        line(problem, "github", what);
    } else if github.logged_in {
        line(github.missing_scopes.is_empty().then_some(true), "github", github_summary(&github));
    } else {
        line(problem, "github", format!("{}; {}", github_summary(&github), crate::github::LINK_HINT));
    }
    for c in &cfg.connectors {
        let kind = if c.builtin.is_empty() { c.command.join(" ") } else { format!("builtin {}", c.builtin) };
        match crate::connectors::Connector::new(c, root).capabilities() {
            Ok(ops) => {
                let mut ok = true;
                let mut detail = format!("{kind}: {}", ops.join(", "));
                if c.import && !ops.iter().any(|o| o == "list") {
                    ok = false;
                    detail.push_str(" (import = true needs 'list')");
                }
                if cfg.integration.delivery == c.name && !ops.iter().any(|o| o == "deliver") {
                    ok = false;
                    detail.push_str(" (used as integration.delivery but has no 'deliver')");
                }
                line(Some(ok), &format!("connector {}", c.name), detail);
            }
            Err(e) => line(Some(false), &format!("connector {}", c.name), format!("{kind}: {e:#}")),
        }
    }
    match server::running_server(root) {
        Some(v) => line(Some(true), "server", format!("running at {}", v["url"].as_str().unwrap_or("?"))),
        None => line(None, "server", "not running (forgetrain serve --detach)".into()),
    }
    println!();
    if problems == 0 {
        println!("Everything looks good.");
        Ok(())
    } else {
        println!("{problems} problem(s) found.");
        std::process::exit(1);
    }
}

fn slug(root: &Path) -> String {
    let name: String = root
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "repo".into())
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect();
    // Stable short hash of the path so two repos with the same folder name don't collide.
    let mut h: u32 = 2166136261;
    for b in root.to_string_lossy().bytes() {
        h = (h ^ b as u32).wrapping_mul(16777619);
    }
    format!("{name}-{:06x}", h & 0xff_ffff)
}

fn service(root: &Path, command: ServiceCommands) -> Result<()> {
    Config::load(root)?;
    let exe = crate::update::self_exe()?;
    let name = format!("forgetrain-{}", slug(root));
    platform_service(root, &exe, &name, command)
}

#[cfg(windows)]
fn platform_service(root: &Path, exe: &Path, name: &str, command: ServiceCommands) -> Result<()> {
    let appdata = std::env::var("APPDATA").context("APPDATA not set")?;
    let file =
        PathBuf::from(appdata).join(r"Microsoft\Windows\Start Menu\Programs\Startup").join(format!("{name}.cmd"));
    match command {
        ServiceCommands::Install => {
            let script = format!("@echo off\r\n\"{}\" --repo \"{}\" serve --detach\r\n", exe.display(), root.display());
            std::fs::write(&file, script)?;
            println!("Installed autostart: {}", file.display());
            if server::running_server(root).is_none() {
                let url = spawn_detached(root)?;
                println!("Server started: {url}/");
            }
        }
        ServiceCommands::Uninstall => {
            if file.exists() {
                std::fs::remove_file(&file)?;
                println!("Removed {}", file.display());
            } else {
                println!("Autostart was not installed.");
            }
            stop(root)?;
        }
        ServiceCommands::Status => {
            println!("Autostart: {}", if file.exists() { file.display().to_string() } else { "not installed".into() });
            println!(
                "Server:    {}",
                server::running_server(root)
                    .map(|v| v["url"].as_str().unwrap_or("?").to_string())
                    .unwrap_or("not running".into())
            );
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn platform_service(root: &Path, exe: &Path, name: &str, command: ServiceCommands) -> Result<()> {
    let home = std::env::var("HOME").context("HOME not set")?;
    let dir = PathBuf::from(home).join(".config/systemd/user");
    let unit = dir.join(format!("{name}.service"));
    let systemctl = |args: &[&str]| -> Result<()> {
        let st = std::process::Command::new("systemctl")
            .arg("--user")
            .args(args)
            .status()
            .context("running systemctl (is systemd available?)")?;
        if !st.success() {
            bail!("systemctl --user {} failed", args.join(" "));
        }
        Ok(())
    };
    let unit_name = format!("{name}.service");
    match command {
        ServiceCommands::Install => {
            if server::running_server(root).is_some() {
                stop(root)?;
            }
            std::fs::create_dir_all(&dir)?;
            let path = std::env::var("PATH").unwrap_or_default();
            let text = format!(
                "[Unit]\nDescription=ForgeTrain server for {root}\nAfter=network-online.target\n\n\
                 [Service]\nType=simple\nWorkingDirectory={root}\nExecStart=\"{exe}\" --repo \"{root}\" serve --foreground\n\
                 Environment=\"PATH={path}\"\nEnvironment=FORGETRAIN_SUPERVISED=1\nRestart=on-failure\nRestartSec=5\nKillMode=mixed\nTimeoutStopSec=90\n\n\
                 [Install]\nWantedBy=default.target\n",
                root = root.display(),
                exe = exe.display(),
            );
            std::fs::write(&unit, text)?;
            systemctl(&["daemon-reload"])?;
            systemctl(&["enable", "--now", &unit_name])?;
            println!("Installed and started {unit_name} ({})", unit.display());
            println!("Logs: journalctl --user -u {unit_name} -f");
            println!("To keep it running while logged out: loginctl enable-linger $USER");
        }
        ServiceCommands::Uninstall => {
            let _ = systemctl(&["disable", "--now", &unit_name]);
            if unit.exists() {
                std::fs::remove_file(&unit)?;
            }
            let _ = systemctl(&["daemon-reload"]);
            println!("Removed {unit_name}");
        }
        ServiceCommands::Status => {
            let _ =
                std::process::Command::new("systemctl").args(["--user", "status", "--no-pager", &unit_name]).status();
        }
    }
    Ok(())
}

#[cfg(not(any(windows, target_os = "linux")))]
fn platform_service(_root: &Path, _exe: &Path, _name: &str, _command: ServiceCommands) -> Result<()> {
    bail!("autostart is supported on Linux (systemd) and Windows; use 'forgetrain serve --detach' instead")
}

#[cfg(windows)]
mod win {
    type Handle = *mut core::ffi::c_void;
    unsafe extern "system" {
        fn GetStdHandle(n: u32) -> Handle;
        fn SetHandleInformation(h: Handle, mask: u32, flags: u32) -> i32;
    }
    const HANDLE_FLAG_INHERIT: u32 = 1;

    pub fn disinherit_std_handles() {
        // STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE
        for n in [-10i32, -11, -12] {
            unsafe {
                let h = GetStdHandle(n as u32);
                if !h.is_null() && h as isize != -1 {
                    SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0);
                }
            }
        }
    }
}

/// Send pending ticket reports, unless a server is running (it does that itself).
fn flush_reports(e: &Engine, root: &Path) {
    if e.cfg.connectors.is_empty() || server::running_server(root).is_some() {
        return;
    }
    match e.flush_reports() {
        Ok((_, 0)) => {}
        Ok((sent, failed)) => eprintln!(
            "warning: {failed} ticket report(s) failed ({sent} sent); they are retried later. See: forgetrain connector status"
        ),
        Err(err) => eprintln!("warning: ticket reports: {err:#}"),
    }
}

fn connector_cmd(root: &Path, command: ConnectorCommands) -> Result<()> {
    use crate::connectors::{Connector, conformance};
    match command {
        ConnectorCommands::Builtin { .. } => unreachable!(),
        ConnectorCommands::List => {
            let cfg = Config::load(root)?;
            if cfg.connectors.is_empty() {
                println!("No connectors configured. See ForgeTrain.toml.example and docs/connectors.md.");
            }
            for c in &cfg.connectors {
                let kind = if c.builtin.is_empty() { c.command.join(" ") } else { format!("builtin {}", c.builtin) };
                let ops = Connector::new(c, root)
                    .capabilities()
                    .map(|o| o.join(", "))
                    .unwrap_or_else(|e| format!("ERROR: {e:#}"));
                let mut roles = vec![];
                if c.import {
                    roles.push(format!("import as {} every {} min", c.import_as, c.poll_minutes));
                }
                if cfg.integration.delivery == c.name {
                    roles.push("delivery".to_string());
                }
                println!("{:<12} {kind}\n             ops: {ops}\n             role: {}", c.name, roles.join("; "));
            }
            Ok(())
        }
        ConnectorCommands::Test { name, options, command } => {
            let adhoc;
            let cfg_holder;
            let c: &crate::config::ConnectorConfig = if !command.is_empty() {
                let opts: toml::Table = match options {
                    Some(o) => {
                        let v: serde_json::Value =
                            serde_json::from_str(&o).context("--options must be a JSON object")?;
                        toml::Table::try_from(v).context("--options must be a JSON object")?
                    }
                    None => toml::Table::new(),
                };
                adhoc = crate::config::ConnectorConfig {
                    name: name.unwrap_or_else(|| "adhoc".into()),
                    command,
                    options: opts,
                    ..Default::default()
                };
                &adhoc
            } else {
                cfg_holder = Config::load(root)?;
                let n = name.context("give a connector name, or a command after --")?;
                cfg_holder
                    .connectors
                    .iter()
                    .find(|c| c.name == n)
                    .with_context(|| format!("no connector named '{n}'"))?
            };
            let failures = conformance(&Connector::new(c, root));
            println!();
            if failures.is_empty() {
                println!("Connector '{}' follows the protocol.", c.name);
                Ok(())
            } else {
                println!("{} problem(s) found.", failures.len());
                std::process::exit(1);
            }
        }
        ConnectorCommands::Status => {
            let e = Engine::open(root)?;
            let (pending, dead) = e.store.outbox_counts(crate::engine::REPORT_ATTEMPTS)?;
            println!("Reports pending: {pending}   given up: {dead}");
            for f in e.store.outbox_failures(20)? {
                println!(
                    "  task {} {:<10} attempts={} {}",
                    f.task_id,
                    f.event,
                    f.attempts,
                    f.last_error.unwrap_or_default()
                );
            }
            Ok(())
        }
    }
}

/// The name of an enum value, as in JSON.
fn json_word(v: &impl serde::Serialize) -> String {
    serde_json::to_value(v).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default()
}
