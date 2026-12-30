# AGENTS.md (src-tauri/src/domain)

Domain models shared across backend modules. These types define the core data structures.

## Models

- **agent.rs** - Agent types and status
- **agent_request.rs** - An external agent's request to have changes approved or a pull request authorized: what it is bound to, the person's decision, the one use of it, and its derived state. See `docs/architecture/agent-review-delivery.md`
- **integration.rs** - The durable record of integrating a Task's approved commit into a local branch, including the checkout a person confirmed moving it in
- **review_record.rs** - The async-safety review record of one exact commit: its required fields, and the section a new pull request carries. Stored per Task outside the Task board
- **project.rs** - Project definition and metadata, including where its tasks start and whether a person chose the local branch over a remote default
- **github_issue_link.rs** - Linking a GitHub Issue to a Task: the one accepted Issue address form (parsing refuses other hosts, pull requests, queries, fragments and non-positive numbers), and the repeated-link check. The read that confirms the Issue lives in `commands/github.rs`
- **repository.rs** - Repository configuration
- **session.rs** - Chat session with agents
- **storage_usage.rs** - Disk usage summary, what each total means, and the disk pressure policy
- **task.rs** - Task definition with dependencies
- **task_dependencies.rs** - The rules for the dependencies a person configures: parsing (refuses malformed, repeated and more-than-one identifiers), checks against the Project's Tasks (self, missing, other Project, cycles), and when a recorded set may change. Creation and `set_task_dependencies` both use it, so they decide alike. A Task with several recorded dependencies keeps them
- **workspace.rs** - Workspace: the Product Workspace that groups Projects (not a Task Checkout; see `docs/architecture/product-model.md`)

## Serialization

All domain models use `serde::{Serialize, Deserialize}` for JSON serialization via Tauri IPC. UUIDs use `uuid` crate with `serde` feature. Dates use `chrono` with `serde` feature.

## Naming Convention

Model files use singular form (e.g., `agent.rs`) to distinguish them from the plural feature modules that implement behavior for those models (e.g., `agents/`).
