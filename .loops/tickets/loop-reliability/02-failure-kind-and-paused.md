---
id: "02"
title: "FailureKind fechado e unificação DISK_LOW para Paused"
status: merged
blocked_by: []
files: ["src/loops/state.rs", "src/loops/engine.rs", "src/loops/pipeline.rs", "src/loops/report.rs", "src/loops/inspect.rs", "src/tui/board.rs", "tests/caches_retention_e2e.rs"]
workflow: worker-reviewer
gate_cmds: ["cargo test --lib loops::state", "cargo test --lib loops::engine", "cargo test --test caches_retention_e2e"]
domain: []
run_id: 20261211-150355-4905
---
## Goal
Introduzir o enum fechado `FailureKind` em todas as saídas estruturadas de loop e unificar `RunStatus::DiskLow` em `RunStatus::Paused` mantendo exit code `5` e deserialização retrocompatível de `state.json` legados.

## From the spec
Fonte: `docs/superpowers/specs/2026-12-11-loop-reliability-campaigns-design.md` (§ Onda 1 — 1.2).
- `RunStatus`: adiciona `Paused` e unifica o antigo `DiskLow` em `Paused` (`Running`, `Pass`, `Error`, `Escalate`, `Cancelled`, `Paused`).
  - `Paused` retorna exit code `5` (preservando compatibilidade com scripts de `DISK_LOW`).
  - Deserialização retrocompatível: `"DISK_LOW"` em `state.json` antigos deserializa como `RunStatus::Paused` (e normaliza `failure_kind = Some(FailureKind::Infra)` se ausente).
- `FailureKind` (enum fechado `snake_case`):
  - `tool_timeout`, `model_timeout`, `stalled`, `scope_violation`, `gate_failed`, `review_rejected`, `infra`, `cancelled`.
- `failure_kind: Option<FailureKind>` (`None` em `PASS`/`RUNNING`) é gravado em `RunState` (`state.json`), `ResultReceipt` (`loop result --json|--yaml`), `loop inspect --json` e `report.md`.
- Toda execução que termina fora de `PASS` grava exatamente um `failure_kind`.

## Start here
- `src/loops/state.rs` — `RunStatus`, `RunState`, `ResultReceipt`, `format_result_*`.
- `src/loops/engine.rs` — todos os pontos `end_run(...)` e substituição de `RunStatus::DiskLow`.
- `src/loops/pipeline.rs`, `src/loops/report.rs`, `src/loops/inspect.rs`, `src/tui/board.rs`, `tests/caches_retention_e2e.rs` — usos de `RunStatus::DiskLow` e renderização do motivo/causa.

## Out of scope
- Persistir `failure_kind` no `orch.db` (ticket `06`).
- Lógica de latch global de pausa por `infra` (ticket `07`).
- Separar orçamento `model_timeout` vs `tool_timeout_cap` (ticket `03` — aqui classificar `STAGE_TIMEOUT` com ferramenta aberta como `tool_timeout` e sem ferramenta como `model_timeout` já sobre o `StopDiagnostic` existente).

## Acceptance criteria
- [ ] `RunStatus::Paused.exit_code() == 5` e deserializar `{"status": "DISK_LOW", ...}` produz `RunStatus::Paused` com `failure_kind = Some(FailureKind::Infra)` — provado por teste unitário em `loops::state`.
- [ ] Cada caminho terminal não-`PASS` no motor (`STALLED`, `STAGE_TIMEOUT`, violação de escopo, gate vermelho, revisor rejeitou, `DISK_LOW`/infra, `CANCELLED`) grava o `FailureKind` correspondente em `state.json`, `ResultReceipt` (`--json`/`--yaml`), `inspect --json` e `report.md` — provado por testes em `loops::engine`, `loops::report` e `loops::inspect`.
- [ ] `tests/caches_retention_e2e.rs` atualizado para `Paused` + `failure_kind = infra` (exit code `5`, mensagem com `DISK_LOW`) passa integralmente — provado por `cargo test --test caches_retention_e2e`.

## Verification
`cargo test --lib loops::state && cargo test --lib loops::engine && cargo test --lib loops::report && cargo test --lib loops::inspect && cargo test --test caches_retention_e2e`
