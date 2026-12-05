---
id: "12"
title: Loops - drill-in de estágio, max_cycles e ações clicáveis
status: needs_decision
blocked_by: ["11"]
files: ["src/tui/workflows.rs", "src/tui/mouse.rs", "src/tui/mod.rs", "src/tui/board.rs"]
workflow: planner-worker-reviewer
gate_cmds: ["cargo fmt --check", "cargo clippy --all-targets -- -D warnings", "cargo test"]
run_id: 20261205-221751-35fe
---
## Goal
Editar um loop a partir dos cards: `Enter` abre o editor do estágio, `-`/`+` mudam `max_cycles`, e `+ LLM Stage`/`+ Gate Stage`/`Remove` funcionam por tecla e clique.

## Spec Contract
- Source: `docs/superpowers/specs/2026-12-05-tui-ux-mockup-adaptation-design.md#2-loops-decisão-8-forma-a`
- `Enter` num card: modal `Edit stage: <id>` com os campos e regras atuais de `render_inspector` (mesmos `EditTarget`/pickers). `J`/`K` reordenam.
- `Enter` no cabeçalho: modal `Loop settings` (`name`, `description`, `stage_timeout_secs`, `stall_secs`, `tool_stall_secs`, `max_duration_secs`).
- `-`/`+` e clique em `[-]`/`[+]`: 1..=20, marca dirty.
- `+ LLM Stage`/`+ Gate Stage` usam o picker atual; `Remove` com confirmação. `[TOML]` (`v`) abre o modal existente.
- `Workflows::keybindings` cobre lista, cards e modais da sub-aba.

## Start Here
- `src/tui/workflows.rs` — `activate_inspector_field` (ou equivalente), `OptionPickerKind`, `ConfirmAction`

## Invariants (Must Not Break)
- Salvar (`s`) grava o mesmo TOML de antes para as mesmas edições.

## Out of Scope
- `[Run Loop]` (13).

## Acceptance Criteria
- [ ] `Enter` abre o editor do estágio selecionado e `Esc` volta aos cards — teste.
- [ ] `-`/`+` saturam em 1 e 20 e marcam dirty — teste.
- [ ] Clique e tecla equivalentes para as quatro ações — teste.

## Verification Gate
- Required: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`
- Unavailable: smoke visual em terminal real (fora do sandbox).

## Escalation Rule
- Pare e marque `status: needs_decision` (não adivinhe) se um contrato do Spec Contract conflitar com o código ou exigir trade-off não aprovado.

## Handoff
- Estado / bloqueio / worktree: (preencher só em falha ou `needs_decision`)
