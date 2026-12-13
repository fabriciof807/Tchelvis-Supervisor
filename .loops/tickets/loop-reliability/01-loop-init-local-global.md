---
id: "01"
title: "loop init local (--local/default) vs --global"
status: merged
blocked_by: []
files: ["src/loops/cli.rs"]
workflow: worker-reviewer
gate_cmds: ["cargo test --lib loops::cli"]
domain: []
run_id: 20261211-150337-b16b
---
## Goal
Separar a inicialização de `.loops/` por projeto (`tchelvis loop init` / `--local`) da inicialização da configuração global (`tchelvis loop init --global`), sem tocar em `~/.config/tchelvis/loops.toml` no modo local.

## From the spec
Fonte: `docs/superpowers/specs/2026-12-11-loop-reliability-campaigns-design.md` (§ Onda 1 — 1.1).
- `tchelvis loop init` (padrão) e `tchelvis loop init --local`:
  - Exige estar dentro de um repositório git (erro claro com exit code `2` fora de um repositório).
  - Inicializa somente `<repo>/.loops/` de forma idempotente (nunca sobrescreve arquivos existentes, nunca segue symlinks): diretórios `loops/`, `workflows/`, `roles/`, `tickets/`, `runs/` (com `.gitignore` contendo `*\n`), `loop-usage/`; presets padrão em `.loops/loops/*.toml` e `.loops/roles/*.md` apenas quando ausentes.
  - Não cria, não lê para sobrescrita nem faz prompt sobre `~/.config/tchelvis/loops.toml`. Se o arquivo global não existir, imprime aviso informativo sugerindo `tchelvis loop init --global`.
- `tchelvis loop init --global`:
  - Cria/verifica `~/.config/tchelvis/loops.toml` (`0600`, preservando existente salvo confirmação interativa, com dica de `auto_approve_in_sandbox = true`).
  - Se dentro de um repositório git, também inicializa `<repo>/.loops/` com as mesmas regras idempotentes; fora de um repo git, inicializa apenas a config global e informa isso.
- `--local` e `--global` são mutuamente exclusivos (`conflicts_with`).

## Start here
- `src/loops/cli.rs` — `LoopCommands::Init`, `cmd_init`, `init_loops_config_with_confirm`, `ensure_dir_no_symlink`, `write_if_absent_nofollow`.

## Out of scope
- Alterar `tchelvis setup --default-loops` em `src/setup.rs`.
- Alterar o layout já migrado de `.loops/loops/` e `.loops/workflows/`.

## Acceptance criteria
- [ ] `tchelvis loop init` e `tchelvis loop init --local` criam `.loops/{loops,workflows,roles,tickets,runs,loop-usage}` + `.loops/runs/.gitignore` + presets ausentes e não criam nem perguntam sobre `~/.config/tchelvis/loops.toml` — provado por testes unitários em `loops::cli`.
- [ ] `tchelvis loop init` fora de um repositório git retorna erro de uso (`EXIT_USAGE = 2`) sem tocar na config global — provado por teste unitário em `loops::cli`.
- [ ] `tchelvis loop init --global` cria `~/.config/tchelvis/loops.toml` (`0600`) e inicializa `.loops/` quando em repo git (ou só global fora de repo git) — provado por testes unitários em `loops::cli`.
- [ ] `--local` e `--global` juntos falham no parse de CLI (`conflicts_with`), e reexecutar `init` preserva arquivos existentes modificados pelo usuário — provado por testes unitários em `loops::cli`.

## Verification
`cargo test --lib loops::cli`
