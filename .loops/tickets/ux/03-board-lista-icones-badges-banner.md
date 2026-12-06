---
id: "03"
title: Board - lista com ícones, badges à direita e banner de ciclo
status: merged
blocked_by: ["02"]
files: ["src/tui/board.rs"]
workflow: planner-worker-reviewer
gate_cmds: ["cargo fmt --check", "cargo clippy --all-targets -- -D warnings", "cargo test"]
run_id: 20261205-194605-af3e
---
## Goal
A lista do Board fica igual ao mockup: ícones da proposta, título que usa a largura disponível, badge alinhado à direita e aviso de ciclo no DAG.

## Spec Contract
- Source: `docs/superpowers/specs/2026-12-05-tui-ux-mockup-adaptation-design.md#lista` e `#layout`
- `status_icon_and_color`: running `●` info, ready `○` accent, needs_decision `!` warning, failed `✗` danger, backlog `◌` muted, done/merged `✓` success, cancelled `–` muted.
- Linha: `▶`, ícone, ID negrito, título truncado ao espaço restante, badge à direita (prioridade: `[waiting: a,b]` > `(cN/M • stage)` > último veredito `[PASS]`). Sem espaço, o badge cai antes do título.
- Banner não selecionável na 1ª linha: `▲ DAG cycle detected: A → B → A` (+ `(+N more)`), via `tickets::detect_ticket_cycles` sobre a aba ativa.
- Split 42/58. Título esquerdo com `[n] New [r] Sync` clicáveis (`ActionId`); título direito com `source_path` relativo, truncado à esquerda com `…`.
- Cabeçalho Done mostra a dica `[d]` à direita.

## Start Here
- `src/tui/board.rs` — `render_left_pane`, `status_icon_and_color`, `truncate_chars`

## Invariants (Must Not Break)
- Abas de projeto, grupos e colapso do Done; testes de projeto existentes.

## Out of Scope
- Painel direito (ticket 04).

## Acceptance Criteria
- [ ] Tabela de ícones por `TicketStatus` — teste unitário.
- [ ] Badge na ordem de prioridade e alinhado à direita em 120 colunas — teste de render.
- [ ] Banner aparece com ciclo e some sem; seleção pula o banner — teste.
- [ ] Render em 80×24 sem pânico — teste.

## Verification Gate
- Required: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`
- Unavailable: smoke visual em terminal real (fora do sandbox).

## Escalation Rule
- Pare e marque `status: needs_decision` (não adivinhe) se um contrato do Spec Contract conflitar com o código ou exigir trade-off não aprovado.

## Handoff
- Estado / bloqueio / worktree: (preencher só em falha ou `needs_decision`)
