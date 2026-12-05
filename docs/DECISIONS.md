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

## 2026-12-05 - Board project tabs (one per repository) and General

- **Decision:** a "project" is a repository. The board has one tab per project and a final `General` tab for tickets with an empty `repo_root` (and runs whose directory is not `<repo>/.loops/runs/<id>`). This is distinct from the `general` feature folder `.loops/tickets/general/`, whose tickets have a `repo_root` and stay in their repo's tab. `Runs Avulsos` is gone: runs without a linked ticket are the per-project group `Runs without ticket` (latest 10 per project).
- **Decision:** projects are discovered from `orch.db` (distinct ticket `repo_root` plus the repo derived from each run `dir`) with optional `[[projects]] path = "..."` in `config.toml` (no schema change). Tab order: current repo, the others alphabetical, `General` last. Header counters are global. Worktrees get their own tab (accepted).
- **Decision:** first delivery is read-only for loops outside the current repo: `l` / `x` only act on the current repo (`read-only outside the current repository`). `n` and `r` act on the repo of the active tab; in `General`, `n` creates the ticket only in `orch.db` and `r` only reloads. `e` uses the ticket's own `repo_root` (never the current repo) and answers `no file for General tickets` when there is none; `s` and `a` work in any tab.
- **Decision:** legacy tickets (`repo_root` empty), previously visible and launchable in the current repo, move to `General` and become read-only for `l` / `x`. To reassign one, put its `.md` under `.loops/tickets/` of the right repo and run `r` / `tchelvis ticket sync` there (`ticket update` does not change `repo_root`).
- **Rationale:** separates work of different repositories without a schema change; launching loops in another repo involves sandbox and worktree and deserves its own spec.
