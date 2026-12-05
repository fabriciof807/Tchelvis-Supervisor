---
id: "07"
title: Board - barra de ações contextual e Delete
status: failed
blocked_by: ["06"]
files: ["src/tui/board.rs"]
workflow: planner-worker-reviewer
gate_cmds: ["cargo fmt --check", "cargo clippy --all-targets -- -D warnings", "cargo test"]
run_id: 20261205-200647-2512
---
## Goal
O rodapé do painel direito mostra só as ações válidas para o item, todas clicáveis; `D` apaga o ticket com confirmação.

## Spec Contract
- Source: `docs/superpowers/specs/2026-12-05-tui-ux-mockup-adaptation-design.md#barra-de-ações-contextual` e `#modais` (Delete)
- Função pura `board_actions(item, ctx) -> Vec<ActionId>`:
  - Ticket: `[s] Status` (se picker liberado), `[e] Edit`, `[l] Launch Loop` **ou** `[x] Stop Loop` (regra "loop ativo" de `docs/DECISIONS.md`), `[o] Logs` (se há run), `[a] Assistant Summary`, `[D] Delete` à direita em danger.
  - Run: `[o] Raw Logs`, `[x] Stop` (se RUNNING). Fora do repo atual: sem `[l]`/`[x]`.
- Cada ação registra `HitTarget::Action` e chama o mesmo método da tecla.
- `D`: modal `Delete ticket <id>? [y/N]` (+ `N tickets depend on it`); confirma → `store.delete_ticket` + remove o `.md` se `source_path` estiver em `<repo>/.loops/tickets/`. Recusado com loop ativo.
- Atualizar `Board::keybindings` com as ações e motivos de indisponibilidade.

## Start Here
- `src/tui/board.rs` — `render_right_pane` (hint), `open_status_picker`, `guard_current_repo`
- `src/orch/store.rs` — `delete_ticket`

## Invariants (Must Not Break)
- `d` continua recolhendo o Done; regras read-only fora do repo atual.

## Out of Scope
- NÃO altere `src/tui/mod.rs` nem qualquer arquivo fora de `files` (a tentativa anterior foi rejeitada por isso). Se algo exigir mudança fora de `files`, pare e marque `needs_decision`.
- Modais `[n]`/`[e]` (08, 09).

## Acceptance Criteria
- [ ] Matriz de `board_actions`: ticket parado, com loop ativo, de outro repo, run RUNNING, run terminado — teste.
- [ ] `D` + `y` remove do DB e o arquivo; `N`/`Esc` não mudam nada; recusado com loop ativo — teste com tempdir.
- [ ] Clique em cada ação = tecla — teste.

## Verification Gate
- Required: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`
- Unavailable: smoke visual em terminal real (fora do sandbox).

## Escalation Rule
- Pare e marque `status: needs_decision` (não adivinhe) se um contrato do Spec Contract conflitar com o código ou exigir trade-off não aprovado.

## Handoff
- Estado / bloqueio / worktree: (preencher só em falha ou `needs_decision`)
