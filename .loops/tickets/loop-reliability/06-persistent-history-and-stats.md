---
id: "06"
title: "Histórico e uso persistentes no orch.db, clean --purge e stats JSON/CSV"
status: merged
blocked_by: ["05"]
files: ["src/orch/store.rs", "src/loops/usage_report.rs", "src/loops/engine.rs", "src/loops/cli.rs", "src/loops/state.rs", "tests/loop_integration.rs"]
workflow: worker-reviewer
gate_cmds: ["cargo test --lib orch::store", "cargo test --lib loops::usage_report", "cargo test --lib loops::cli"]
domain: []
run_id: 20261211-165046-2bfd
---
## Goal
Persistir resumo estruturado, `failure_kind` e uso por etapa/modelo em `orch.db` para que `loop result` e `loop stats` sobrevivam a `loop clean` e deleção de worktrees, adicionar `loop clean --purge` e enriquecer `loop stats` com filtros multi-projeto e export JSON/CSV.

## From the spec
Fonte: `docs/superpowers/specs/2026-12-11-loop-reliability-campaigns-design.md` (§ Onda 1 — 1.4).
- Schema em `orch.db` (migração aditiva idempotente via `ALTER TABLE` + `CREATE TABLE IF NOT EXISTS`):
  - Enriquecer `loop_runs` com: `project_root`, `campaign_id`, `ticket_id`, `failure_kind`, `reason`, `summary`, `branch`, `commit_sha`, `current_cycle`, `max_cycles`, `files_json`, `resumed_from`, `execution_mode`, `started_at_ms`, `finished_at_ms`, `duration_ms`, `rework_json`, `cleaned_at_ms`.
  - Nova tabela `loop_stage_executions`: `(id, run_id, seq, cycle, gate_retry, stage_id, role, provider, model, outcome, verdict, stop_kind, fallback_from, escalated_from_cycle, turns, input_tokens, output_tokens, cache_read_tokens, cost_usd, duration_ms, started_at_ms, finished_at_ms)`.
  - Logs brutos e `report.md` integrais NÃO entram no SQLite; textos gravados passam por redação de segredos.
- `tchelvis loop clean`:
  - Sem `--purge`: remove apenas workspace, overlays e caches temporários, marca `cleaned_at_ms` no `orch.db` e preserva o histórico estruturado. `loop result <run_id>` (texto/`--json`/`--yaml`) continua respondendo com status, `failure_kind`, resumo, arquivos e branch a partir do `orch.db` mesmo após `clean` ou remoção da worktree.
  - Com `--purge`: remove também os registros correspondentes em `orch.db` (`loop_runs` e `loop_stage_executions`).
- `tchelvis loop stats`:
  - Lê diretamente de `orch.db` (com importação best-effort de `.loops/loop-usage/*.json` legados ainda ausentes no banco).
  - Filtros: `--project`, `--campaign`, `--since`, `--until`, `--workflow`, `--model`, `--status`, `--failure-kind`.
  - Agrupamento: `--by workflow|provider|model|failure_kind|project|campaign`.
  - Exportação: `--json` e `--csv`.

## Start here
- `src/orch/store.rs` — `init_schema`, `loop_runs`, `LoopRunRecord`, `upsert_loop`, `get_loop`, `list_loops`. **Importante:** mantenha os campos existentes de `LoopRunRecord` inalterados (para não quebrar literais em `tui/`, `web/`, `watch.rs`) e crie structs dedicadas `LoopRunHistoryRecord` e `LoopStageExecutionRecord` com métodos `record_loop_run_history`, `get_loop_run_history`, `list_loop_run_histories`, `mark_loop_cleaned`, `purge_loop_run` e queries em `loop_stage_executions`.
- `src/loops/usage_report.rs` — `compute_loop_stats`, `StatsGroupBy`, `load_usage_reports`, `render_loop_stats_table`.
- `src/loops/engine.rs`, `src/loops/state.rs` e `src/loops/cli.rs` — `on_final`, `cmd_clean` (`--purge`), `cmd_result`, `cmd_stats`.
- `tests/loop_integration.rs` — atualizar teste de `clean` (`cleaned_run_commands_report_removed_records_and_preserve_unstarted_message`) para cobrir `clean` (preserva histórico via `orch.db`) e `clean --purge` (remove registros).

## Out of scope
- Modo `--cost-benefit` do `loop stats` (ticket `10`).
- Popular `rework_json` (ticket `15`; aqui apenas criar a coluna nullable).

## Acceptance criteria
- [ ] Banco `orch.db` existente migra de forma idempotente adicionando as novas colunas em `loop_runs` e a tabela `loop_stage_executions` sem perder dados anteriores — provado por teste em `orch::store`.
- [ ] Ao finalizar uma run, resumo, `failure_kind`, arquivos, branch e todas as execuções de etapa (tokens/cache/custo) são gravados em `orch.db` sem segredos — provado por testes em `orch::store` e `loops::cli`.
- [ ] Após `loop clean --yes` (ou deleção do diretório da worktree), `loop result <run_id>` retorna status/resumo/arquivos/branch a partir de `orch.db` e `loop stats` mantém os totais; após `loop clean --purge --yes`, o registro é removido de `orch.db` e desaparece de `loop stats` — provado por testes em `loops::cli`.
- [ ] `loop stats` suporta `--project`, `--campaign`, `--since`, `--until`, `--workflow`, `--model`, `--status`, `--failure-kind`, `--by failure_kind|project|campaign` e emite `--json` e `--csv` válidos — provado por testes em `loops::usage_report` e `loops::cli`.

## Verification
`cargo test --lib orch::store && cargo test --lib loops::usage_report && cargo test --lib loops::engine && cargo test --lib loops::cli`
