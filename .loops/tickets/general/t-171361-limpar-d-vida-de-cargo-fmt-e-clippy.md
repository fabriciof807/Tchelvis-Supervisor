---
id: t-171361
title: Limpar dívida de cargo fmt e clippy
status: backlog
blocked_by: []
files: []
workflow: planner-worker-reviewer
gate_cmds: [cargo fmt --check, cargo clippy --all-targets -- -D warnings, cargo test]
run_id:
---
## Goal
`cargo fmt --check` e `cargo clippy --all-targets -- -D warnings` passam no repositório inteiro.

## Problem
Dívida anterior ao batch de 2026-12-05: `cargo fmt --check` falha no repo todo (HEAD já não formatado) e o clippy tem 2 erros: `ptr_arg` em `src/assistant/cli.rs:152` e `large_enum_variant` em `BoardItem` (`src/tui/board.rs`). O CI de release só roda `cargo test`, então passou despercebido; os gates dos tickets cobram os três.

## What needs to be done
- Rodar `cargo fmt` em commit separado, só de formatação, sem mudança de comportamento (depois do batch estar commitado).
- Corrigir `ptr_arg` (`&PathBuf` → `&Path`).
- Resolver `large_enum_variant` (boxar `BoardItem::Ticket` ou justificar `#[allow]`).
- Considerar adicionar fmt/clippy ao CI.

## Acceptance
- `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` e `cargo test` verdes.
