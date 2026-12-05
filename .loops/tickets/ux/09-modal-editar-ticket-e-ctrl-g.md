---
id: "09"
title: Board - modal de edição em [e] e $EDITOR em Ctrl+G
status: needs_decision
blocked_by: ["08"]
files: ["src/tickets/markdown.rs", "src/tui/ticket_form.rs", "src/tui/board.rs", "src/tui/mod.rs"]
workflow: planner-worker-reviewer
gate_cmds: ["cargo fmt --check", "cargo clippy --all-targets -- -D warnings", "cargo test"]
run_id: 20261205-210307-fb97
---
## Goal
`[e]` edita o ticket num modal que grava DB e frontmatter sem perder formatação; `Ctrl+G` passa a abrir o `$EDITOR`.

## Spec Contract
- Source: `docs/superpowers/specs/2026-12-05-tui-ux-mockup-adaptation-design.md#modais` (`[e] Edit ticket`, `Ctrl+G`)
- Form do ticket 08 preenchido, mais `Priority`, `Files`, `Gate cmds`. ID e Feature somente leitura; mudar Title não renomeia o arquivo. Status fica no `[s]`.
- Bloqueado com loop ativo: toast `ticket is running; stop the loop first`.
- Salvar: `store.update_ticket` com `TicketPatch` → patch por chave do frontmatter em `source_path`, preservando chaves desconhecidas e o corpo → briefing atualizado no corpo. Estender `update_ticket_frontmatter_file` para um patch de campos. **Proibido** regravar com `render_loop_ticket_markdown`.
- Ticket General sem arquivo: só DB.
- `Ctrl+G`: comportamento antigo de `[e]` (`open_selected_in_editor`, usa o `repo_root` do ticket, `no file for General tickets`).

## Start Here
- `src/tickets/markdown.rs` — `update_ticket_frontmatter_file`, `parse_ticket_markdown`
- `src/tui/board.rs` — `open_selected_in_editor`, teste `e_uses_ticket_repo_and_refuses_general_without_file`

## Invariants (Must Not Break)
- Chamadas atuais de `update_ticket_frontmatter_file` (status, run id) continuam funcionando.

## Out of Scope
- Renomear arquivo ou mudar feature.

## Acceptance Criteria
- [ ] Edição grava DB e frontmatter mantendo chave desconhecida e corpo — teste com tempdir.
- [ ] Recusado com loop ativo — teste.
- [ ] `Ctrl+G` mantém as regras do antigo `[e]` (reescrever o teste existente para Ctrl+G) — teste.

## Verification Gate
- Required: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`
- Unavailable: smoke visual em terminal real (fora do sandbox).

## Escalation Rule
- Pare e marque `status: needs_decision` (não adivinhe) se um contrato do Spec Contract conflitar com o código ou exigir trade-off não aprovado.

## Handoff
- Estado / bloqueio / worktree: (preencher só em falha ou `needs_decision`)
