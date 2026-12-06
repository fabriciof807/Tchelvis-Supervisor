---
id: "25"
title: Integração - varredura sem emoji, 80x24 e suíte completa
status: needs_decision
blocked_by: ["24"]
files: ["src/tui/mod.rs", "src/tui/assistant.rs", "src/tui/mouse.rs"]
workflow: planner-worker-reviewer
gate_cmds: ["cargo fmt --check", "cargo clippy --all-targets -- -D warnings", "cargo test"]
run_id: 20261206-015113-9f38
---
## Goal
Garantir que as fatias funcionam juntas: nenhuma tela com emoji, nenhuma quebra em 80×24, toda ação visível com tecla e clique, suíte verde.

## Spec Contract
- Source: `docs/superpowers/specs/2026-12-05-tui-ux-mockup-adaptation-design.md#testes-tdd-determinísticos-sem-rede-nem-sleep` e `#critérios-de-aceite`
- Teste em `tui::tests` que renderiza, com dados de exemplo (tickets em todos os status, run com execuções, loop, workflow pausado, blocks, assistant com pendências), cada aba e sub-aba e o modal `?`, em 120×30 e 80×24, e aplica `assert_no_emoji`.
- Para cada `HitTarget::Action` registrado nessas telas, existe entrada em `keybindings(ctx)`.
- Corrigir quebras de integração entre fatias nos arquivos onde aparecerem (registrar no Handoff o que foi tocado fora de `src/tui/mod.rs`).

- Decisão do usuário: `AssistantUiAction::AskBlocked` (sugestão clicável do estado vazio do Assistant) NÃO tem tecla. Dê uma tecla livre a ela em `src/tui/assistant.rs` (entrada em `AssistantTuiState::keybindings` + braço em `handle_key`) e faça o teste de varredura cobrir também o estado vazio do Assistant, sem nenhuma isenção silenciosa (`None`/`continue`). Registre no Handoff o que foi tocado fora de `src/tui/mod.rs`.

## Start Here
- Helpers de teste dos tickets 01 e 02.

## Invariants (Must Not Break)
- Nenhum teste é apagado ou enfraquecido.

## Out of Scope
- Funcionalidade nova.

## Acceptance Criteria
- [ ] Varredura sem emoji passa em todas as telas — teste.
- [ ] Nenhum pânico em 80×24 — teste.
- [ ] Toda ação clicável tem tecla na janela `?` — teste.
- [ ] `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test` verdes.

## Verification Gate
- Required: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`
- Unavailable: smoke visual em terminal real (fora do sandbox).

## Escalation Rule
- Pare e marque `status: needs_decision` (não adivinhe) se um contrato do Spec Contract conflitar com o código ou exigir trade-off não aprovado.

## Handoff
- Estado / bloqueio / worktree: (preencher só em falha ou `needs_decision`)
