---
id: "14"
title: "Cota de disco por projeto, limpeza no merge e runs órfãs"
status: merged
blocked_by: ["13"]
files: ["src/loops/disk.rs", "src/loops/config.rs", "src/loops/cli.rs", "src/loops/infra.rs", "src/orch/store.rs", "src/tickets/cli.rs", "tests/caches_retention_e2e.rs"]
workflow: worker-reviewer
gate_cmds: ["cargo test --lib loops::disk", "cargo test --lib loops::config", "cargo test --lib loops::cli", "cargo test --lib tickets::cli"]
domain: []
run_id: 20261211-203503-cfb2
---
## Goal
Complementar o gerenciamento de disco existente (`loop du`/`loop gc`) com cota por projeto (`max_project_size_bytes`), limpeza automática do workspace ao marcar um ticket como `merged` (`clean_on_merge = true`) preservando o histórico no `orch.db`, e suporte completo a runs órfãs de qualquer diretório.

## From the spec
Fonte: `docs/superpowers/specs/2026-12-11-loop-reliability-campaigns-design.md` (§ Onda 4 — 4.3).
- Limpeza automática no merge:
  - Nova opção `[retention] clean_on_merge = true` (padrão `false` para não surpreender scripts existentes; opt-in em `~/.config/tchelvis/loops.toml` ou `.loops/config.toml`).
  - Quando `tchelvis ticket update <id> --status merged` é executado com `clean_on_merge = true` e o ticket possui `active_loop_run_id` finalizado em `PASS`, remove workspace/overlays da run preservando o histórico no `orch.db` (mesma semântica do `loop clean` sem `--purge`).
- Cota de disco por projeto:
  - `max_project_size_bytes` em `[retention]` (e override em `.loops/config.toml`), complementar à cota global `max_total_size_bytes` já existente.
  - Avisa/bloqueia antes do despacho de nova run se o uso real do projeto ultrapassar a cota (e `loop gc` respeita a cota por projeto ao selecionar candidatos).
- Runs órfãs (worktree de origem removida):
  - `tchelvis loop list --runs --all` lista runs de todos os projetos incluindo órfãs (marcando-as claramente quando `dir` não existe mais).
  - `tchelvis loop du` e `tchelvis loop clean <run_id>` funcionam pelo `run_id` via `orch.db` de qualquer diretório atual, mesmo fora de um repositório git ou após remoção da worktree de origem.

## Start here
- `src/loops/disk.rs` — `run_gc`, `measure_path_disk_usage`, `LoopDuReport`.
- `src/loops/config.rs` — `RetentionConfig`, `ProjectLoopsConfig`.
- `src/loops/cli.rs` — `LoopCommands::List`, `cmd_list`, `cmd_du`, `cmd_clean`, `cmd_gc`, checagem pré-despacho em `cmd_run`.
- `src/tickets/cli.rs` — `TicketCommands::Update` (transição para `merged`).

## Out of scope
- Alterar a medição `compsize` / `FIEMAP` já existente em `src/loops/disk.rs`.
- `loop watch` e contadores de trabalho refeito (ticket `15`).

## Acceptance criteria
- [ ] `max_project_size_bytes` é parseado em `[retention]` e `.loops/config.toml`, dispara aviso/recusa pré-despacho quando excedido e é aplicado em `loop gc` — provado por testes em `loops::config`, `loops::disk` e `loops::cli`.
- [ ] Com `clean_on_merge = true`, marcar ticket como `merged` remove workspace/overlays da run vinculada e preserva seu histórico/result em `orch.db` — provado por teste em `tickets::cli` e `loops::cli`.
- [ ] Run cuja worktree de origem foi apagada continua listável em `loop list --runs --all`, mensurável em `loop du` e limpável via `loop clean <run_id> --yes` fora de qualquer repo git — provado por testes em `loops::cli`.

## Verification
`cargo test --lib loops::disk && cargo test --lib loops::config && cargo test --lib loops::cli && cargo test --lib tickets::cli`
