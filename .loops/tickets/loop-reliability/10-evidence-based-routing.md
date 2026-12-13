---
id: "10"
title: "Roteamento por evidência (ladder, auto_demote opt-in, --cost-benefit)"
status: merged
blocked_by: ["09"]
files: ["src/loops/routing.rs", "src/loops/mod.rs", "src/loops/workflow.rs", "src/loops/models.rs", "src/loops/config.rs", "src/loops/state.rs", "src/loops/report.rs", "src/loops/engine.rs", "src/loops/usage_report.rs", "src/loops/cli.rs", "src/orch/store.rs"]
workflow: worker-reviewer
gate_cmds: ["cargo test --lib loops::routing", "cargo test --lib loops::workflow", "cargo test --lib loops::usage_report", "cargo test --lib loops::cli"]
domain: []
run_id: 20261211-191849-0c53
---
## Goal
Adicionar escada de modelos `ladder` unificada ao `escalate`, rebaixamento automático opt-in baseado em falhas não-`infra` no `orch.db` restrito ao `fallback` aprovado pelo usuário, relatório `tchelvis loop stats --cost-benefit` e helper consultivo de sugestão de workflow.

## From the spec
Fonte: `docs/superpowers/specs/2026-12-11-loop-reliability-campaigns-design.md` (§ Onda 3 — 3.1).
- `ladder = ["pi:cheap-model", "pi:mid-model", "claude:sonnet"]` em etapa/role:
  - Compila internamente para modelo primário (`ladder[0]`) + `escalate` automático por ciclo (`from_cycle = 2` → `ladder[1]`, `from_cycle = 3` → `ladder[2]`, ...).
  - Mutuamente exclusivo com `escalate` explícito na mesma etapa (erro claro de validação).
- Rebaixamento automático (`[routing]` em `~/.config/tchelvis/loops.toml` / `.loops/config.toml`):
  - `auto_demote = false` (padrão opt-in), `consecutive_failures = 3`, `window_hours = 24`.
  - Consulta `loop_stage_executions` em `orch.db` por `(project_root, stage_id, provider, model)`.
  - Com `N` falhas seguidas dentro da janela **por motivos não-`infra`** (ignorando `FailureKind::Infra` e `Cancelled`), seleciona o próximo candidato da lista `fallback` **explicitamente aprovada pelo usuário** naquela etapa/role e registra aviso visível em `state.json`, `report.md` e saída. Nunca escolhe modelos fora da lista configurada.
- Relatório de custo-benefício:
  - `tchelvis loop stats --cost-benefit [--project ...] [--by model]`: exibe taxa de `PASS`, duração mediana, ciclos médios, custo médio por `PASS` e contagem por `failure_kind` lendo de `orch.db`.
- Função consultiva em `src/loops/routing.rs` (`suggest_workflow_for_ticket`) que, dado o histórico de `PASS` em `worker-reviewer` do projeto no `orch.db` e o tamanho do ticket (poucos `files:`), retorna aviso consultivo caso o ticket declare `planner-worker-reviewer` (consumida por `ticket sync`/`ticket lint` no ticket `12`).

## Start here
- `src/loops/workflow.rs` — `Stage`, `RoleDefault`, `CycleEscalation`, `STAGE_KEYS`.
- `src/loops/config.rs` — `LoopsConfig`, `ProjectLoopsConfig`.
- `src/loops/engine.rs` — seleção de modelo primário / `escalate` / `fallback`.
- `src/loops/usage_report.rs` e `src/loops/cli.rs` — `cmd_stats`, `LoopCommands::Stats`.
- `src/loops/mod.rs` — registrar `pub mod routing;`.

## Out of scope
- Ligar a sugestão consultiva dentro de `tchelvis ticket lint` / `ticket sync` (ticket `12`).
- Gate `smoke` (ticket `11`).

## Acceptance criteria
- [ ] Etapa com `ladder` de 3 modelos executa o 1º no ciclo 1, o 2º no ciclo 2 e o 3º no ciclo 3+, e rejeita `ladder` junto com `escalate` na mesma etapa — provado por testes em `loops::workflow` e `loops::engine`.
- [ ] Com `auto_demote = true` e 3 falhas seguidas não-`infra` no `orch.db`, a próxima run pula o modelo primário para o 1º `fallback` aprovado e registra aviso; falhas `infra` não incrementam o contador, e sem `fallback` mantém o primário sem inventar modelo — provado por testes em `loops::routing` e `loops::engine`.
- [ ] `tchelvis loop stats --cost-benefit` calcula taxa de `PASS`, duração mediana, ciclos médios e custo médio por `PASS` (em tabela, `--json` e `--csv`) — provado por testes em `loops::usage_report` e `loops::cli`.

## Verification
`cargo test --lib loops::routing && cargo test --lib loops::workflow && cargo test --lib loops::engine && cargo test --lib loops::usage_report && cargo test --lib loops::cli`
