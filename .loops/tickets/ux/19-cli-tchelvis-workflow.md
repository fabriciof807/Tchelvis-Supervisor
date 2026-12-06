---
id: "19"
title: CLI tchelvis workflow (list, run, status, resume, skip, abort, stop)
status: merged
blocked_by: ["18"]
files: ["src/loops/workflow_cli.rs", "src/loops/mod.rs", "src/main.rs"]
workflow: planner-worker-reviewer
gate_cmds: ["cargo fmt --check", "cargo clippy --all-targets -- -D warnings", "cargo test"]
run_id: 20261206-000532-664c
---
## Goal
O usuário e a TUI controlam workflows pela CLI, com um workflow por repo e log em arquivo.

## Spec Contract
- Source: `docs/superpowers/specs/2026-12-05-tui-ux-mockup-adaptation-design.md#execução-de-workflow-novo-srcloops--cli`
- Subcomando `workflow` em `main.rs`; ajuda em inglês:
  - `list`; `run <name> [--run-id <id>] [--background]`; `status <run-id> [--json]`; `resume <run-id> [--prompt <t> | --prompt-file <p>]`; `skip <run-id>`; `abort <run-id>`; `stop <run-id>`.
- `run`/`resume`/`skip`/`abort` usam `PipelineRunner` + `LoopEngineExecutor`; grava `runner_pid`.
- `stop`: para o loop de `active_loop_run_id` pelo caminho de `tchelvis loop stop`; o workflow vira `Cancelled`.
- Concorrência: `run` recusa se houver run `Running` não interrompido: `a workflow is already running: <id>`.
- Segundo plano (sem Herdr `--detach`): sessão própria; stdout/stderr em `.loops/workflow-runs/<id>/runner.log`.
- Arquivo de loop legado em `.loops/workflows/`: `run` recusa com a mensagem do ticket 15.

## Start Here
- `src/main.rs` — `enum Commands`
- `src/loops/cli.rs` — `loop stop`, `--detach`

## Invariants (Must Not Break)
- Subcomandos existentes.

## Out of Scope
- TUI (20).

## Acceptance Criteria
- [ ] `run`/`status --json`/`resume`/`skip`/`abort`/`stop` sobre repo git temporário com executor fake — testes.
- [ ] Segundo `run` concorrente recusado; run interrompido não bloqueia — teste.
- [ ] `tchelvis workflow --help` lista os 7 subcomandos — teste via `clap`.

## Verification Gate
- Required: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`
- Unavailable: smoke visual em terminal real (fora do sandbox).

## Escalation Rule
- Pare e marque `status: needs_decision` (não adivinhe) se um contrato do Spec Contract conflitar com o código ou exigir trade-off não aprovado.

## Handoff
- Estado / bloqueio / worktree: (preencher só em falha ou `needs_decision`)
