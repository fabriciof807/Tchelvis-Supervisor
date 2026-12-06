---
id: "22"
title: Assistant - cabeçalho, estado vazio com sugestões e mensagens em cards
status: needs_decision
blocked_by: ["02"]
files: ["src/tui/assistant.rs", "src/tui/board.rs", "src/tui/mod.rs", "src/tui/mouse.rs"]
workflow: planner-worker-reviewer
gate_cmds: ["cargo fmt --check", "cargo clippy --all-targets -- -D warnings", "cargo test"]
run_id: 20261206-002338-445f
---
## Goal
O Assistant ganha cabeçalho com atalhos clicáveis, estado vazio com três sugestões clicáveis e mensagens em cards.

## Spec Contract
- Source: `docs/superpowers/specs/2026-12-05-tui-ux-mockup-adaptation-design.md#3-assistant`
- Cabeçalho: `On-Demand Assistant` accent + `provider: <backend> · board-aware` muted; à direita `[p] /plan`, `[s] Summarize ticket`, `[c] Clear` (`HitTarget::Action`).
- Vazio: título `Tchelvis Board Assistant`, frase de uso, sugestões em caixa: `Ask: "What is blocked right now?"` (envia), `Try: /plan <goal>` (preenche `/plan ` e foca), `Summarize selected ticket` (só com ticket selecionado).
- Dicas de `[Ctrl+G]` e `[L]` vão para a linha de dicas do input.
- Cards: `› You` borda accent; `◈ Assistant` borda `border`, Markdown renderizado com código inline como chip.
- Input com borda `border_focus`, botão `Send` clicável; dicas com `[A]`/`[D]` só quando há ações pendentes. `Assistant::keybindings` atualizado.

## Start Here
- `src/tui/assistant.rs` — `render`, `start_chat`, `start_summarize_ticket`

## Invariants (Must Not Break)
- Histórico persistido, `Ctrl+G`, descoberta de modelos locais.

## Out of Scope
- Banner de ações pendentes (23).

## Acceptance Criteria
- [ ] Vazio mostra as três sugestões e omite a terceira sem ticket — teste.
- [ ] Clique em cada sugestão produz o efeito descrito — teste.
- [ ] Cards renderizam `› You` e `◈ Assistant` — teste de render.

## Verification Gate
- Required: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`
- Unavailable: smoke visual em terminal real (fora do sandbox).

## Escalation Rule
- Pare e marque `status: needs_decision` (não adivinhe) se um contrato do Spec Contract conflitar com o código ou exigir trade-off não aprovado.

## Handoff
- Estado / bloqueio / worktree: (preencher só em falha ou `needs_decision`)
