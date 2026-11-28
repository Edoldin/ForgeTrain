# ForgeTrain

**Autonomous Software Engineering Pipeline**

ForgeTrain is an open-source orchestration engine for autonomous software development. It coordinates AI coding agents across a controlled engineering lifecycle: task intake, scheduling, isolated execution, validation, batch integration, and recovery.

Agents implement changes. ForgeTrain owns workflow state, guardrails, workspaces, and validation evidence.

## Status

**Early MVP.** The current CLI supports task creation and tracking, ready-state transitions, isolated Git worktrees, Claude Code/Codex CLI execution, configured validation commands, and batch integration candidate creation. It is not yet a production-grade autonomous scheduler: concurrent execution, GitHub Issues sync, detailed telemetry, robust failure isolation, and automatic PR publishing remain future work.

## Quick start

Requirements:
- Rust stable toolchain
- Git
- Claude Code CLI (claude) or Codex CLI (codex) authenticated and installed
- Shell environment capable of running configured validation commands

Build from source:

    git clone https://github.com/Edoldin/ForgeTrain.git
    cd ForgeTrain
    cargo build --release

Initialize inside the repository agents will work on:

    forgetrain init

Review ForgeTrain.toml and configure agent/provider settings and project validation. The default example validation command is cargo test; change it to the target repository's actual test command.

**Warning:** Review agent permissions and validation commands before running on important repositories.

## CLI

    # Create a task
    forgetrain task add "Fix parser edge case" --description "Add regression coverage and fix the parsing bug."

    # List tasks
    forgetrain task list

    # Inspect task
    forgetrain task show 1a2b3c4d

    # Mark a task ready for execution
    forgetrain task ready 1a2b3c4d

    # Run a limited number of ready tasks (sequential in this MVP)
    forgetrain run --limit 2

    # Assemble completed task branches into an integration candidate
    forgetrain train

    # Set batch size for this train
    forgetrain train --batch 4

    # Retry a failed task
    forgetrain task retry 1a2b3c4d

    # Queue summary
    forgetrain status

## Task lifecycle

    Backlog -> Ready -> Running -> Completed -> Integrable

Task state is persisted in .forgetrain/state.sqlite3. Tasks must be explicitly marked ready. ForgeTrain creates one Git branch and worktree per task. The agent receives instructions to read repository guidance, stay within task scope, run relevant tests, and commit its work. ForgeTrain independently checks that a commit was created, the workspace is clean, and configured validation passes.

## Agent providers

Claude Code:

    [agent]
    provider = "claude"
    executable = ""
    extra_args = []
    timeout_minutes = 60

Codex CLI:

    [agent]
    provider = "codex"
    executable = ""
    extra_args = []
    timeout_minutes = 60

Claude is invoked using print mode. Codex is invoked using exec mode. Verify the non-interactive CLI behavior against your installed version before unattended use.

## Configuration

ForgeTrain.toml is local and ignored by Git. ForgeTrain.toml.example is the reference template:

    [project]
    target_branch = "main"
    work_dir = ".forgetrain/worktrees"
    max_parallel = 2
    train_batch_size = 3

    [agent]
    provider = "claude"
    executable = ""
    extra_args = []
    timeout_minutes = 60

    [validation]
    commands = ["cargo test"]

Validation commands execute through the local shell in each worktree. Only configure trusted commands. max_parallel is reserved for a future concurrent scheduler; current task execution is sequential.

## Integration train

The train command:
1. Pins the current target branch commit as the candidate base.
2. Creates an isolated train worktree and candidate branch.
3. Merges selected completed task branches.
4. Runs the configured validation suite on the combined candidate.
5. Marks tasks integrable only when validation passes.

ForgeTrain does not push, merge, or modify the target branch. Candidate branches should be reviewed and delivered through your normal branch protection and PR process. Failed batch validation leaves tasks in completed state and the candidate branch available for investigation. Conflict candidates are also preserved.

## Safety and limitations

- Agents run with the local user's permissions; ForgeTrain is not a sandbox.
- Never put secrets in task descriptions or prompts.
- Do not run agents against untrusted repositories without reviewing their permissions.
- Agent CLIs can execute arbitrary code.
- Shell validation commands are trusted project configuration.
- No automated push or target-branch merge is performed.
- Worktrees are retained for auditability and manual cleanup.
- Timeout configuration is currently advisory; enforcement is not implemented.
- Current task execution is sequential; max_parallel is not yet active.
- Batch failure attribution and automatic task isolation are not yet implemented.

## Roadmap

- [x] CLI and local SQLite task store
- [x] Explicit ready-state workflow
- [x] Git worktree task isolation
- [x] Initial Claude Code and Codex CLI adapters
- [x] Project-defined validation commands
- [x] Batch integration candidate creation
- [x] Candidate safety: never modify target branch
- [ ] Concurrent scheduler and hard resource limits
- [ ] Timeout enforcement and cancellation
- [ ] Structured validation evidence
- [ ] Batch failure isolation / bisect
- [ ] GitHub Issues and Projects synchronization
- [ ] Automatic task deduplication and main-branch relevance checks
- [ ] Restart recovery and idempotent jobs
- [ ] Cost budgets and model routing
- [ ] PR creation and approval flow
- [ ] Dashboard and telemetry
- [ ] Provider adapter/plugin interface
- [ ] Sandboxing and permission controls

## Contributing

Issues and pull requests are welcome. Discuss large architectural changes in an issue before implementation.

## License

MIT. See LICENSE.

---

**Agents write the code. ForgeTrain runs the engineering process.**
