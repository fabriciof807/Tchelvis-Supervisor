---
id: "15"
title: "loop watch ao vivo, linha do tempo e contadores de trabalho refeito"
status: merged
blocked_by: ["14"]
files: ["src/loops/live_watch.rs", "src/loops/mod.rs", "src/loops/state.rs", "src/loops/engine.rs", "src/loops/report.rs", "src/loops/inspect.rs", "src/loops/usage_report.rs", "src/loops/cli.rs", "src/loops/watch.rs", "src/loops/process.rs", "src/orch/store.rs"]
workflow: worker-reviewer
gate_cmds: ["cargo test --lib loops::live_watch", "cargo test --lib loops::report", "cargo test --lib loops::inspect", "cargo test --lib loops::usage_report", "cargo test --lib loops::cli"]
domain: []
run_id: 20261211-215929-ae7b
---
## Goal
Entregar `tchelvis loop watch <run_id>` para observabilidade ao vivo da etapa em execução, linha do tempo cronológica em `loop report`/`inspect`, e contadores agnósticos de "trabalho refeito" persistidos em `state.json` e `orch.db` (`rework_json`) para medir o ganho real dos caches.

## From the spec
Fonte: `docs/superpowers/specs/2026-12-11-loop-reliability-campaigns-design.md` (§ Onda 4 — 4.4).
- `tchelvis loop watch [run_id]` (`src/loops/live_watch.rs`, `src/loops/cli.rs`):
  - Acompanha ao vivo uma run em andamento (lendo `state.json` + heartbeat leve atualizado pelo motor em disco e tail do log da etapa ativa, sem interferir no motor nem vazar segredos):
    - etapa ativa, ciclo, provider/modelo e modo (`headless`/`interactive`);
    - ferramenta em execução detectada (stream + `/proc`);
    - tempo decorrido contra `model_timeout` e `tool_timeout_cap` (incluindo extensões já concedidas);
    - últimas N linhas da saída da etapa;
    - encerra automaticamente imprimindo o status final (e `failure_kind`, se houver) quando a run termina.
- Linha do tempo no `loop report` e `loop inspect`:
  - Seção cronológica detalhando cada etapa, ciclo, duração, extensões de timeout concedidas, pausas (`PAUSED`), retries/fallbacks e trocas de modelo.
- Contadores de "trabalho refeito" (agnósticos de build system):
  - Struct `ReworkMetrics` gravada em `RunState` (`state.json`) e persistida na coluna `rework_json` de `loop_runs` em `orch.db`:
    - `command_stage_reruns` (quantas vezes estágios `command`/gate reexecutaram na run);
    - `cache_hits`, `cache_misses`, `cold_builds` (reaproveitamento vs miss de `build_cache`/`caches` e herança em `resume`);
    - `cycle_retries` e `resume_chain_depth`.
  - Renderizados no `loop report` e agregáveis no `loop stats` (`--json`/`--csv`/tabela).

## Start here
- `src/loops/state.rs` — `RunState`, `Execution`.
- `src/loops/engine.rs` — hooks de heartbeat da etapa ativa e contagem de cache hits/misses/reruns.
- `src/loops/report.rs`, `src/loops/inspect.rs`, `src/loops/usage_report.rs`.
- `src/loops/cli.rs` — `LoopCommands` (`Watch`).
- `src/orch/store.rs` — persistência de `rework_json` em `loop_runs`.
- `src/loops/mod.rs` — registrar `pub mod live_watch;`.

## Out of scope
- Parsers específicos de logs internos de compiladores individuais (Cargo/CMake/Godot).

## Acceptance criteria
- [ ] `tchelvis loop watch <run_id>` renderiza etapa ativa, ferramenta detectada, tempo decorrido vs `model_timeout`/`tool_timeout_cap` e últimas linhas redigidas do log, encerrando ao detectar status terminal — provado por testes determinísticos em `loops::live_watch` e `loops::cli`.
- [ ] `loop report` e `loop inspect` incluem a linha do tempo cronológica com durações, extensões de timeout, pausas e trocas de modelo — provado por testes em `loops::report` e `loops::inspect`.
- [ ] `ReworkMetrics` (`command_stage_reruns`, `cache_hits`, `cache_misses`, `cold_builds`, `cycle_retries`, `resume_chain_depth`) é gravado em `state.json` e `orch.db` (`rework_json`), exibido no `loop report` e agregado no `loop stats` — provado por testes em `loops::engine`, `loops::usage_report` e `orch::store`.

## Verification
`cargo test --lib loops::live_watch && cargo test --lib loops::state && cargo test --lib loops::engine && cargo test --lib loops::report && cargo test --lib loops::inspect && cargo test --lib loops::usage_report && cargo test --lib orch::store && cargo test --lib loops::cli`
