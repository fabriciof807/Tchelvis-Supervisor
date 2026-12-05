# Decisions

## 2026-12-05 - Manual ticket status targets in the board

- **Decision:** the board status selector (`s`) offers only `backlog`, `ready`, `needs_decision`, `done` and `cancelled`. `running` and `merged` belong to the loop and `failed` is an execution result, so none of them is a manual target (to reopen a failed ticket, pick `ready` or `backlog`).
- **Decision:** "blocked" is only a label for `needs_decision` (shown as `needs_decision (blocked)`); no new status exists.
- **Decision:** a loop is "active" for a ticket only when `loop_runs` holds a run with the ticket's `active_loop_run_id` and status `RUNNING`. `active_loop_run_id` alone is never cleared, so it cannot prove a live loop.
- **Rationale:** avoids DB/loop divergence and accidental `done`/`running` marks, while letting a ticket stuck in `running` after a dead loop be corrected.

## 2026-12-05 - Fixed two-line ticket header in the board detail pane

- **Decision:** the ticket detail header is always two lines (`<id> <title>`, then the workflow), each truncated with `…` to the pane width by a pure function (`ticket_header_lines`). Status is not shown there because the left list already groups by status.
- **Rationale:** wrapping gave an unpredictable header height that ate content space; truncation is deterministic and testable, and the full title stays visible in the list. Width is counted in `char`s, so wide CJK/emoji may overflow slightly (same limitation as `truncate_chars`).

## 2026-12-05 - Terminology: block, loop, workflow, pipeline

- **Decision:** block = a role or a gate; loop = a cycle of blocks; workflow = loops chained with roles between them (not implemented yet); pipeline = in development and hidden from the TUI. Defined in `GLOSSARY.md`. The TUI tab `[2]` is `Loops` with sub-tabs `Loops` and `Blocks` (keys `1`/`2`, `3` ignored); the `Pipelines` sub-tab and its keys/mouse/cancel handling were removed, while pipeline parsing and validation stay.
- **Decision:** only labels change now. `.loops/workflows/`, `tchelvis loop run <name>` and the ticket field `workflow:` are not renamed; the docs say the field picks the loop to run. A future `loop:` field would keep `workflow:` as a read alias (ROADMAP, M11).
- **Rationale:** renaming persisted names and subcommands would break existing repositories and configs; one meaning per word in the UI, CLI help and docs removes the confusion at no migration cost.
