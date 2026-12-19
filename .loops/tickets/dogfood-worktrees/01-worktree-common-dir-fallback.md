---
id: "01"
title: "Fallback de .loops/ via --git-common-dir e aviso em loop check"
status: ready
blocked_by: []
files: ["src/loops/mod.rs", "src/loops/layout.rs", "src/loops/cli.rs", "src/loops/config.rs", "src/tui/workflows.rs", "src/tickets/lint.rs"]
loop: worker-reviewer
gate_cmds: ["cargo test --lib loops::", "cargo test --lib tui::workflows", "cargo test --lib tickets::lint"]
run_id:
---

## Goal
Permitir que linked worktrees herdem definições e configs de `<main_repo>/.loops/` via `--git-common-dir`, mantendo `runs/` e escritas locais à worktree e emitindo aviso de divergência no `loop check`.

## Spec Contract
- Source: `docs/superpowers/specs/2026-12-19-dogfood-worktrees-design.md#51-fallback-de-loops-via---git-common-dir`
- `resolve_common_repo_root(repo_root)` usa `git -C <repo_root> rev-parse --path-format=absolute --git-common-dir` (limpando `GIT_*`), retorna `None` se igual ao `repo_root` ou se `<main>/.loops` for symlink.
- `LoopsRoots { primary, fallback }`: catálogos (`loops/`, `workflows/`, `roles/`, `gates/`) e singletons (`models.toml`, `config.toml`) fazem fallback para `fallback`; `primary` vence quando presente.
- `detect_worktree_divergences` compara SHA-256 de itens sobrepostos (`loops/<name>.toml`, `roles/<role>.md`, `models.toml`, `config.toml`) e `tchelvis loop check` imprime aviso não-fatal.
- `tickets::lint::workflow_exists` também resolve `.loops/loops/` (e legado `.loops/workflows/`) em `fallback`.

## Start Here
- `src/loops/workspace.rs` — padrão existente de `--git-common-dir` (`main_git_dir_cmd`).
- `src/loops/cli.rs` — `collect_workflow_catalog`, `cmd_check`, `open_dir_nofollow_from_root`.
- `src/loops/config.rs` — leitura de `.loops/config.toml`.
- `src/tickets/lint.rs` — `workflow_exists`.

## Invariants (Must Not Break)
- Toda leitura continua symlink-safe (`open_dir_nofollow_from_root` / `read_regular_file_at`).
- `runs/`, `workflow-runs/`, `loop-usage/`, `loop init`, `loop new` e `models set|confirm` nunca escrevem em `fallback`.

## Out of Scope
- Alterar chaves `workflow:`/`loop:` em `src/tickets/markdown.rs` ou o `[l]` do Board em `src/tui/board.rs`.

## Acceptance Criteria
- [ ] Linked worktree sem `.loops/` próprio lista e valida loops/roles/configs do repositório principal — provado por testes unitários em `loops::` e `tickets::lint`.
- [ ] Arquivo presente em `primary` e `fallback` com bytes diferentes faz `primary` vencer e gera aviso em `tchelvis loop check` — provado por teste unitário em `loops::`.
- [ ] `.loops` symlink no repositório principal é ignorado com segurança — provado por teste unitário em `loops::layout`.

## Verification Gate
- Required: `cargo test --lib loops:: && cargo test --lib tui::workflows && cargo test --lib tickets::lint`
- Unavailable: None

## Escalation Rule
- Stop and set `status: needs_decision` if any invariant in `Spec Contract` conflicts with disk state or requires an unapproved design trade-off.

## Handoff
- State / blocker / worktree:
