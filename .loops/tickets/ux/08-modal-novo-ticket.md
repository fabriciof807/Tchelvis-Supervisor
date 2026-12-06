---
id: "08"
title: Board - modal de novo ticket com vários campos
status: merged
blocked_by: ["07"]
files: ["src/tui/ticket_form.rs", "src/tui/board.rs", "src/tui/mod.rs"]
workflow: planner-worker-reviewer
gate_cmds: ["cargo fmt --check", "cargo clippy --all-targets -- -D warnings", "cargo test"]
run_id: 20261205-205636-5238
---
## Goal
`[n]` abre um formulário com Title, Feature, Loop, Blocked by e Briefing e cria o ticket com esses campos.

## Spec Contract
- Source: `docs/superpowers/specs/2026-12-05-tui-ux-mockup-adaptation-design.md#modais` (`[n] New ticket`)
- Novo `src/tui/ticket_form.rs` (reutilizável pelo ticket 09): campos `Title` (obrigatório), `Feature` (padrão `general`), `Loop` (picker com loops existentes; vazio = padrão), `Blocked by` (IDs por vírgula, validados contra tickets existentes, erro inline), `Briefing` (multilinha via `text_input.rs`).
- Teclas: `Tab`/`Shift+Tab` trocam campo, `Ctrl+S` cria, `Esc` cancela, `Ctrl+G` no Briefing abre `$EDITOR` para o campo.
- Mantém regras atuais: repo da aba ativa; em General, só DB (sem `source_path`).
- `mod.rs`: só registrar o módulo; `keybindings` do modal no próprio form.

## Start Here
- `src/tui/board.rs` — `create_quick_ticket`, `BoardInputMode::NewTicketTitle`, `render_new_ticket_modal`
- `src/tui/text_input.rs`

## Invariants (Must Not Break)
- Teste `board_new_ticket_persists_to_orch_db` e `n_in_general_creates_db_only_and_in_repo_tab_writes_file_there` (adaptar ao form, sem apagar).

## Out of Scope
- Edição (09).

## Acceptance Criteria
- [ ] `Blocked by` com ID inexistente mostra erro e não cria — teste.
- [ ] Ticket criado com feature, loop e briefing no DB e no `.md` — teste com tempdir.
- [ ] `Ctrl+G` no Briefing pede editor (`pending_editor`) — teste.

## Verification Gate
- Required: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`
- Unavailable: smoke visual em terminal real (fora do sandbox).

## Escalation Rule
- Pare e marque `status: needs_decision` (não adivinhe) se um contrato do Spec Contract conflitar com o código ou exigir trade-off não aprovado.

## Handoff
- Estado / bloqueio / worktree: (preencher só em falha ou `needs_decision`)
