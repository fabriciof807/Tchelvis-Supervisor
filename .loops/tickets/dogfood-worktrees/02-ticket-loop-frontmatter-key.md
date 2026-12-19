---
id: "02"
title: "Chave canônica loop: em novos tickets e flag --loop na CLI"
status: ready
blocked_by: []
files: ["src/tickets/markdown.rs", "src/tickets/cli.rs"]
loop: worker-reviewer
gate_cmds: ["cargo test --lib tickets::"]
run_id:
---

## Goal
Emitir `loop:` como chave padrão na criação de tickets e expor `--loop` (mantendo `--workflow` como alias) em `tchelvis ticket create|update`, sem quebrar tickets legados com `workflow:`.

## Spec Contract
- Source: `docs/superpowers/specs/2026-12-19-dogfood-worktrees-design.md#52-chave-canônica-loop-nos-tickets`
- `render_loop_ticket_markdown` emite `loop: <valor>` (ou `loop:` quando vazio/`None`) em novos tickets.
- `patch_ticket_file` usa `&["loop", "workflow", "loop_profile"]` ao aplicar `TicketFilePatch.workflow`, preservando in-place a chave já existente no arquivo e inserindo `loop:` quando ausente.
- `TicketCommands::Create` e `TicketCommands::Update` usam `#[arg(long = "loop", visible_alias = "workflow")]`.

## Start Here
- `src/tickets/markdown.rs` — `render_loop_ticket_markdown` e `patch_ticket_file`.
- `src/tickets/cli.rs` — `TicketCommands::Create` e `TicketCommands::Update`.

## Invariants (Must Not Break)
- `parse_ticket_markdown` continua lendo `loop:`, `workflow:` e `loop_profile:`.
- `patch_ticket_file` preserva `workflow:` quando o arquivo editado já usa `workflow:`.

## Out of Scope
- Alterar tickets existentes em `.loops/tickets/general/` ou código da TUI/loops.

## Acceptance Criteria
- [ ] `render_loop_ticket_markdown` gera `loop:` no frontmatter — provado por teste unitário em `tickets::markdown`.
- [ ] `patch_ticket_file` preserva `workflow:` em ticket legado e insere `loop:` quando a chave não existe — provado por teste unitário em `tickets::markdown`.
- [ ] `tchelvis ticket create` e `update` aceitam `--loop` e `--workflow` — provado por testes CLI em `tickets::cli`.

## Verification Gate
- Required: `cargo test --lib tickets::`
- Unavailable: None

## Escalation Rule
- Stop and set `status: needs_decision` if any contract in `Spec Contract` conflicts with disk state or requires an unapproved design trade-off.

## Handoff
- State / blocker / worktree:
