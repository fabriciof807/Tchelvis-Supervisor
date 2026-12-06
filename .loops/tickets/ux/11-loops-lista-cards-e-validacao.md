---
id: "11"
title: Loops - lista de loops, cards de estágio e caixa de validação
status: merged
blocked_by: ["10"]
files: ["src/tui/workflows.rs"]
workflow: planner-worker-reviewer
gate_cmds: ["cargo fmt --check", "cargo clippy --all-targets -- -D warnings", "cargo test"]
run_id: 20261205-221005-ee5e
---
## Goal
A sub-aba Loops lista os loops à esquerda e mostra, à direita, validação com diagrama e um card por estágio.

## Spec Contract
- Source: `docs/superpowers/specs/2026-12-05-tui-ux-mockup-adaptation-design.md#2-loops-decisão-8-forma-a`
- Lista `Loops (N)` + ação `+ New Loop`; linha: nome negrito, badge de origem (`ItemOrigin::label`), `*` se dirty. `j`/`k` navegam; `Tab` alterna lista ↔ cards. Remover a navegação `[`/`]` "File".
- Inspetor `Loop Inspector & Validator`: nome accent, descrição muted, `max_cycles: [-] N [+]` à direita (só render aqui).
- Caixa de validação: borda success/warning/danger; título `✓ Valid loop (N reachable stages)` / `▲ Valid loop (N warnings)` / `✗ Invalid loop (N errors)`; `timeout=…s · stall=…s` à direita; diagrama + lista `✗ [stage] …`/`▲ [stage] …`. Remover o painel "Live Validation".
- `render_loop_flow_diagram` no formato da spec (`START ──▶ [plan]`, `PASS ──▶`, `FAIL ↺`, `RETRY ↺`).
- `STAGES (N)`: card com `[id]`, chip `ROLE: x`/`COMMAND GATE`, `provider:model`, `edits=true`, `verdict_gate`; linha 2 reads/writes ou `cmd:` truncado; selecionado com `border_focus`.

## Start Here
- `src/tui/workflows.rs` — `render_left_panel`, `render_inspector`, `render_validation_panel`, `render_loop_flow_diagram`

## Invariants (Must Not Break)
- `validate_loop_for_tui` e regras de validação.

## Out of Scope
- Edição por drill-in e botões de ação (12).

## Acceptance Criteria
- [ ] Cor da borda nos três estados de validação — teste.
- [ ] Snapshot de linhas do diagrama para o preset `planner-worker-reviewer` — teste.
- [ ] Um card por estágio com os chips certos — teste de render.

## Verification Gate
- Required: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`
- Unavailable: smoke visual em terminal real (fora do sandbox).

## Escalation Rule
- Pare e marque `status: needs_decision` (não adivinhe) se um contrato do Spec Contract conflitar com o código ou exigir trade-off não aprovado.

## Handoff
- Estado / bloqueio / worktree: (preencher só em falha ou `needs_decision`)
