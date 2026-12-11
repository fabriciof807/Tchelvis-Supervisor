# Glossary

Shared vocabulary for the UI, the CLI and the docs. One word, one meaning.

| Term | Meaning |
|---|---|
| **Block** | A reusable piece: a **role** (`worker`, `reviewer`, `planner`; prompt in `.loops/roles/*.md`) or a **gate** (a deterministic stage with a command or checks). Shown in the TUI as `Blocks`. |
| **Loop** | A cycle of blocks, for example planner -> worker -> gate -> reviewer, repeated until it passes or hits `max_cycles`. Defined in `.loops/loops/<name>.toml` and started with `tchelvis loop run <name>`. |
| **Workflow** | Loops chained together in steps, with an input for each step. Defined in `.loops/workflows/<name>.toml` and started with `tchelvis workflow run <name>`; runs live in `.loops/workflow-runs/<id>/`. Shown in the TUI as `Workflows`. |
| **Campaign** | A DAG of tickets executed on a dedicated `integration/<campaign>` worktree: ready tickets run in parallel waves, and each `PASS` loop may merge into the integration branch (never `main`). Started with `tchelvis campaign run <campaign>`; tickets are grouped by the campaign's feature. A **Campaign** coordinates many **Loops**; it is not a **Workflow** (a linear chain of loops for one task). |
| **Pipeline** | Old name of **Workflow**. It is no longer used in the TUI, the CLI or the docs, except in migration notes. |

## Related terms

- **Stage**: one step inside a loop (a role stage or a gate stage).
- **Cycle**: one pass through the stages of a loop.
- **Run**: one execution of a loop, with its own `run_id`, state and report.

## Note on the word "loop"

"Loop" also names the `tchelvis loop` command and the `.loops/` directory. Two names are kept for compatibility:

- `.loops/workflows/*.toml` files are now **workflows** (chained loops); loops live in `.loops/loops/*.toml`. A repository still using the old layout (loops in `.loops/workflows/`) must be migrated once, see [`docs/migrations/2026-12-loops-layout.md`](docs/migrations/2026-12-loops-layout.md).
- The ticket field `workflow:` selects the **loop** to run (the TUI shows it as `Loop:`). A future `loop:` field is planned, with `workflow:` kept as a read alias (see `ROADMAP.md`, M11).
- In `tchelvis loop run <name>` the positional argument is the loop name.
