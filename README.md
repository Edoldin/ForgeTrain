# ForgeTrain

**Autonomous Software Engineering Pipeline**

ForgeTrain is an open-source orchestration engine for autonomous software development. It coordinates AI coding agents across a controlled engineering lifecycle: task intake, scheduling, isolated execution, validation, batch integration, and recovery.

Agents implement changes. ForgeTrain owns the workflow, state transitions, guardrails, and evidence needed to move those changes safely through a repository.

## Why ForgeTrain?

Running several coding agents is easy. Operating them as a reliable engineering team is not. Without centralized state and explicit policies, teams end up with duplicate tasks, conflicting worktrees, repeated tests, unbounded model spend, and integrations that depend on a human coordinator remembering every step.

ForgeTrain aims to make that process repeatable and observable.

## Core workflow

```mermaid
flowchart TD
  A[Backlog] --> B[Readiness checks]
  B --> C[Scheduler]
  C --> D[Isolated agent workspace]
  D --> E[Task validation]
  E -->|Needs work| D
  E -->|Complete| F[Integration queue]
  F --> G[Batch integration]
  G --> H[Full validation]
  H -->|Pass| I[Controlled delivery]
  H -->|Fail| J[Isolate failing task]
  J --> C
```

1. **Backlog:** import work from an issue tracker and maintain one canonical task identity.
2. **Triage:** verify that a task is still relevant, sufficiently specified, and not already solved on the target branch.
3. **Scheduling:** dispatch ready tasks within configurable concurrency and budget limits.
4. **Development:** run each agent in an isolated workspace with repository-specific instructions.
5. **Task validation:** require the configured build, tests, and acceptance checks before a task can enter the integration queue.
6. **Integration trains:** group completed tasks and validate a batch against a stable target revision.
7. **Recovery:** isolate failed work, preserve successful candidates, and requeue only what needs more development.
8. **Delivery:** update the target branch only after the configured integration gates pass.

## Design principles

- **Deterministic orchestration:** scripts and state machines handle routine transitions; models are invoked for reasoning and implementation.
- **Isolation by default:** concurrent agents never share a mutable working directory.
- **Explicit state:** task and execution state is persisted, not held only in chat history.
- **Evidence-based transitions:** a task cannot become integrable without recorded validation results.
- **Failure isolation:** one failing task should not discard unrelated successful work, provided independence can be demonstrated.
- **Provider independence:** orchestration is separate from the coding-agent runtime.
- **Least privilege:** agents should not receive credentials or permissions they do not need.
- **Human-controlled delivery:** protected branches and merge policy remain authoritative.

## Planned components

| Component | Responsibility |
|---|---|
| Backlog adapter | Synchronize tasks and tracker metadata |
| Triage engine | Detect duplicates, stale work, dependencies, and readiness |
| Scheduler | Enforce concurrency, priorities, and budgets |
| Agent adapters | Launch Claude Code, Codex, OpenCode, local, or custom agents |
| Workspace manager | Create and clean up isolated Git worktrees |
| Validation engine | Run project-defined checks and capture evidence |
| Integration train | Build and validate batches against a stable base |
| Recovery manager | Retry, isolate, or escalate failed work |
| Observability | Expose state, cost, throughput, and failure metrics |

## Repository configuration

ForgeTrain is intended to adapt to each repository. A project configuration will define:

- build and test commands;
- acceptance checks and quality gates;
- agent instructions and available tools;
- target branch and branch naming conventions;
- maximum concurrent development agents;
- integration batch size;
- retry limits and timeout policies;
- model preferences and execution budgets;
- merge and approval requirements.

The exact configuration schema and runtime are still under design.

## Agent runtimes

The architecture is intended to support multiple execution backends, including:

- Claude Code;
- OpenAI Codex;
- OpenCode;
- local model runtimes;
- custom agent adapters.

No provider is required by the project vision. Runtime support will be added through explicit adapters rather than provider-specific orchestration logic.

## Metrics

ForgeTrain should measure engineering outcomes, not just agent activity:

- task cycle time;
- active agent time versus queue and integration wait time;
- throughput of successfully integrated tasks;
- integration pass rate;
- retries and recovery rate;
- cost per task and per successful integration;
- regression and rollback frequency.

## Project status

ForgeTrain is at the initial design / MVP stage. The repository currently establishes the project direction and architecture; production orchestration, agent adapters, persistence, and integrations are not yet implemented.

The first implementation milestones are:

1. Define a versioned task and execution state model.
2. Implement a local persistent task queue and safe state transitions.
3. Add a workspace manager based on Git worktrees.
4. Add a provider-neutral agent runner interface.
5. Implement task-level validation and evidence storage.
6. Implement batch integration with failure isolation.
7. Add GitHub Issues integration and a minimal operational CLI.
8. Add metrics, restart recovery, and a dashboard.

## Safety model

ForgeTrain must not treat an agent's claim that work is complete as proof. State transitions should be validated by the orchestrator. Integration must use a pinned base revision, preserve test evidence, and reject unexpected repository state changes. Destructive cleanup, credential access, and delivery to protected branches require explicit policy checks.

## Contributing

Design discussions, bug reports, and implementation contributions are welcome. Until the runtime and contribution conventions are established, open an issue describing the proposed change and its expected behavior.

## License

A license has not yet been selected. No reuse or redistribution terms should be assumed until a license is added.

---

**Agents write the code. ForgeTrain runs the engineering process.**
