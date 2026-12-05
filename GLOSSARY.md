# Glossary

Shared vocabulary for the UI, the CLI and the docs. One word, one meaning.

| Term | Meaning |
|---|---|
| **Block** | A reusable piece: a **role** (`worker`, `reviewer`, `planner`; prompt in `.loops/roles/*.md`) or a **gate** (a deterministic stage with a command or checks). Shown in the TUI as `Blocks`. |
| **Loop** | A cycle of blocks, for example planner -> worker -> gate -> reviewer, repeated until it passes or hits `max_cycles`. Defined in `.loops/workflows/<name>.toml` and started with `tchelvis loop run <name>`. |
| **Workflow** | Loops chained together, with roles between them. **Not implemented yet**: reserved for a future evolution of the engine. |
| **Pipeline** | Work in progress. It is hidden from the TUI for now; the parser, the validation and the `.loops/pipelines/*.toml` format are kept so the work can resume later. |

## Related terms

- **Stage**: one step inside a loop (a role stage or a gate stage).
- **Cycle**: one pass through the stages of a loop.
- **Run**: one execution of a loop, with its own `run_id`, state and report.

## Note on the word "loop"

"Loop" also names the `tchelvis loop` command and the `.loops/` directory. For compatibility those names are not renamed:

- `.loops/workflows/*.toml` files are loops (the directory name predates this glossary).
- The ticket field `workflow:` selects the loop to run. A future `loop:` field is planned, with `workflow:` kept as a read alias (see `ROADMAP.md`, M11).
- In `tchelvis loop run <workflow>` the positional argument is the loop name.
