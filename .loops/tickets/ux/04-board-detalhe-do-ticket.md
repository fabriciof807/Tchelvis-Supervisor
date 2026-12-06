---
id: "04"
title: Board - detalhe do ticket com dependências e caixa de progresso
status: merged
blocked_by: ["03"]
files: ["src/tui/board.rs", "src/tui/markdown.rs"]
workflow: planner-worker-reviewer
gate_cmds: ["cargo fmt --check", "cargo clippy --all-targets -- -D warnings", "cargo test"]
run_id: 20261205-195214-eab3
---
## Goal
O painel Details & Progress mostra dependências ✓/◌, caixa de progresso com estágios em caixas e seções SUMMARY/BRIEFING.

## Spec Contract
- Source: `docs/superpowers/specs/2026-12-05-tui-ux-mockup-adaptation-design.md#detalhe-de-ticket`
- Cabeçalho de duas linhas (decisão 11): linha 2 = `Loop: <nome>` + `Priority: <p>` se `!= normal`. Atualizar `ticket_header_lines` e seus testes.
- `Depends on:` com chip por dependência: `✓ id` success (dependência completa) ou `◌ id` warning.
- Caixa com borda (se há run): linha 1 `[VERDICT] run-id cycle X/Y` + botão `[o] Raw logs (N)` à direita (N = arquivos de log, `collect_log_files`); linha 2 `[✓ plan] ─▶ [● implement] ─▶ [○ gate]` quebrando linha se faltar largura.
- Estágios vêm da definição do loop (status do `RunState`); se a definição não carregar, só os executados. Substitui `render_stage_progress_line`; "Ciclo" vira "cycle".
- Seções `SUMMARY`/`BRIEFING` em muted negrito com régua; `##` do Markdown em accent com régua (`markdown.rs`).

## Start Here
- `src/tui/board.rs` — `render_right_pane`, `ticket_header_lines`, `render_stage_progress_line`
- `src/loops/workflow.rs` — carga da definição de loop

## Invariants (Must Not Break)
- Rolagem do detalhe (`detail_scroll`) e modal de logs `[o]`.

## Out of Scope
- Detalhe de run (06) e barra de ações (07).

## Acceptance Criteria
- [ ] Linha 2 do cabeçalho é `Loop: x` (+ Priority só se != normal) — teste.
- [ ] Chips ✓/◌ conforme status das dependências — teste.
- [ ] Estágios não executados aparecem como `○` vindos da definição — teste.
- [ ] `Raw logs (N)` conta os arquivos do run — teste com tempdir.

## Verification Gate
- Required: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`
- Unavailable: smoke visual em terminal real (fora do sandbox).

## Escalation Rule
- Pare e marque `status: needs_decision` (não adivinhe) se um contrato do Spec Contract conflitar com o código ou exigir trade-off não aprovado.

## Handoff
- Estado / bloqueio / worktree: (preencher só em falha ou `needs_decision`)
