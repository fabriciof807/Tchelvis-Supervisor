---
id: "10"
title: Aba Workflows & Loops com três sub-abas e tema
status: merged
blocked_by: ["09"]
files: ["src/tui/workflows.rs", "src/tui/mod.rs"]
workflow: planner-worker-reviewer
gate_cmds: ["cargo fmt --check", "cargo clippy --all-targets -- -D warnings", "cargo test"]
run_id: 20261205-211851-7860
---
## Goal
A aba `[2] Workflows & Loops` tem as sub-abas `[1] Workflows`, `[2] Loops`, `[3] Blocks`, todas com cores do tema.

## Spec Contract
- Source: `docs/superpowers/specs/2026-12-05-tui-ux-mockup-adaptation-design.md#2-workflows--loops`, `#global-header-navegação-rodapé`, decisões 1–3
- Rótulo da aba de topo: `[2] Workflows & Loops`; hit rects das abas e sub-abas calculados do texto renderizado (remover larguras fixas de `register_subtab_hits`).
- `WorkflowSubTab` ganha `Workflows` (primeira); teclas `1`/`2`/`3` dentro da aba trocam sub-aba. Sub-aba inicial `Loops`; lembrada na sessão.
- Workflows nesta fase: estado vazio `No workflows yet` (conteúdo real no ticket 20).
- `WorkflowTuiState::render(frame, area, &Theme, &mut HitMap)`; nenhum `Color::` fixo em `workflows.rs` (incluindo `render_loop_flow_diagram`).
- Layout lista ~35% / inspetor ~65%; dicas do rodapé contextuais vindas de `keybindings`.

## Start Here
- `src/tui/mod.rs` — `render_header`, `register_subtab_hits`, testes `loops_tab_*`, `key_three_is_ignored_inside_loops_tab`
- `src/tui/workflows.rs` — `render`, `render_sub_tabs`

## Invariants (Must Not Break)
- Edição/validação de loops e blocks existentes.

## Out of Scope
- Visual em cards (11+), execução de workflow (17+).

## Acceptance Criteria
- [ ] Header mostra `[2] Workflows & Loops` e as três sub-abas — reescrever testes que assertam `[2] Loops` e "3 ignorada".
- [ ] `3` dentro da aba vai para Blocks; clique em cada sub-aba acerta o alvo — teste.
- [ ] `grep -n 'Color::' src/tui/workflows.rs` vazio.

## Verification Gate
- Required: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`
- Unavailable: smoke visual em terminal real (fora do sandbox).

## Escalation Rule
- Pare e marque `status: needs_decision` (não adivinhe) se um contrato do Spec Contract conflitar com o código ou exigir trade-off não aprovado.

## Handoff
- Estado / bloqueio / worktree: (preencher só em falha ou `needs_decision`)
