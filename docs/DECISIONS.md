# Decisions

## 2026-12-05 - Manual ticket status targets in the board

- **Decision:** the board status selector (`s`) offers only `backlog`, `ready`, `needs_decision`, `done` and `cancelled`. `running` and `merged` belong to the loop and `failed` is an execution result, so none of them is a manual target (to reopen a failed ticket, pick `ready` or `backlog`).
- **Decision:** "blocked" is only a label for `needs_decision` (shown as `needs_decision (blocked)`); no new status exists.
- **Decision:** a loop is "active" for a ticket only when `loop_runs` holds a run with the ticket's `active_loop_run_id` and status `RUNNING`. `active_loop_run_id` alone is never cleared, so it cannot prove a live loop.
- **Rationale:** avoids DB/loop divergence and accidental `done`/`running` marks, while letting a ticket stuck in `running` after a dead loop be corrected.

## 2026-12-05 - Fixed two-line ticket header in the board detail pane

- **Decision:** the ticket detail header is always two lines (`<id> <title>`, then the workflow), each truncated with `…` to the pane width by a pure function (`ticket_header_lines`). Status is not shown there because the left list already groups by status.
- **Rationale:** wrapping gave an unpredictable header height that ate content space; truncation is deterministic and testable, and the full title stays visible in the list. Width is counted in `char`s, so wide CJK/emoji may overflow slightly (same limitation as `truncate_chars`).
