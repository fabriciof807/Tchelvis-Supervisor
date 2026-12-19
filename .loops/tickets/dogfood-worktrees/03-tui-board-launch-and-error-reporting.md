---
id: "03"
title: "Preset worker-reviewer e erro visível no [l] do Board TUI"
status: ready
blocked_by: []
files: ["src/tui/board.rs", "src/tui/launch.rs", "src/tui/mod.rs"]
loop: worker-reviewer
gate_cmds: ["cargo test --lib tui::"]
run_id:
---

## Goal
Fazer a tecla `[l]` do Board TUI usar o preset existente `"worker-reviewer"`, delegar para `Spawner` e exibir falhas precoces do processo filho na barra de status sem travar a UI.

## Spec Contract
- Source: `docs/superpowers/specs/2026-12-19-dogfood-worktrees-design.md#53-l-do-board-tui-com-worker-reviewer-e-erro-precoce-visível`
- `src/tui/launch.rs`: adicionar `run_ticket_args(loop_name, ticket_id)` e `fn drain_failures(&self) -> Vec<String>` no trait `Spawner`.
- `ProcessSpawner`: captura `stderr` via `Stdio::piped()` em thread leve (cap `4 KiB`), aguarda término do filho e, se `!status.success()`, empilha a última linha útil sanitizada (ou `"exit code <N>"`).
- `BoardState` recebe `pub spawner: Arc<dyn Spawner>`, substitui `"implement-gate-review"` por `"worker-reviewer"` em `launch_selected_loop` e no fallback de exibição, e `src/tui/mod.rs` drena falhas no tick exibindo `"Loop launch failed: <msg>"` em `status_message`.

## Start Here
- `src/tui/launch.rs` — `Spawner` e `ProcessSpawner`.
- `src/tui/board.rs` — `BoardState`, `launch_selected_loop` e fallback `"implement-gate-review"`.
- `src/tui/mod.rs` — loop de eventos/tick do Ratatui.

## Invariants (Must Not Break)
- `WorkflowTuiState` continua compilando e passando seus testes com `Spawner` injetável.
- A thread de eventos da TUI nunca bloqueia esperando o filho terminar.

## Out of Scope
- Alterar resolução de `.loops/` em `src/loops/` ou arquivos em `src/tickets/`.

## Acceptance Criteria
- [ ] `[l]` em ticket sem workflow definido dispara `["loop", "run", "worker-reviewer", "--ticket", "<id>"]` via `Spawner` — provado por teste unitário em `tui::board`.
- [ ] Falha imediata do processo filho aparece em `status_message` após `poll_spawn_failures()` — provado por testes unitários em `tui::launch` e `tui::board`.

## Verification Gate
- Required: `cargo test --lib tui::`
- Unavailable: None

## Escalation Rule
- Stop and set `status: needs_decision` if any contract in `Spec Contract` conflicts with disk state or requires an unapproved design trade-off.

## Handoff
- State / blocker / worktree:
