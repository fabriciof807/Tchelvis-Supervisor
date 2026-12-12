---
id: "03"
title: "Timeout separado (model_timeout vs tool_timeout_cap) e expected_build"
status: merged
blocked_by: ["02"]
files: ["src/loops/process.rs", "src/loops/workflow.rs", "src/loops/config.rs", "src/loops/engine.rs", "src/loops/state.rs", "src/loops/models.rs", "src/loops/cli.rs", "src/loops/preflight.rs", "src/loops/agy_notice.rs", "src/tickets/markdown.rs"]
workflow: planner-worker-reviewer
gate_cmds: ["cargo test --lib loops::process", "cargo test --lib loops::workflow", "cargo test --lib loops::engine", "cargo test --lib tickets::markdown"]
domain: []
run_id: 20261211-152135-37bf
---
## Goal
Separar orçamento de tempo do modelo (`model_timeout`) do teto com extensões de ferramenta (`tool_timeout_cap`), estendendo o prazo em fatias enquanto processos filhos progridem (CPU/IO/saída) e permitindo calibração via `expected_build` no frontmatter do ticket.

## From the spec
Fonte: `docs/superpowers/specs/2026-12-11-loop-reliability-campaigns-design.md` (§ Onda 1 — 1.3 Orçamento separado).
- Configuração em workflow/etapa e `.loops/config.toml`:
  - `model_timeout` (sucessor/alias de `stage_timeout_secs`; aceita duração humana como `"30m"` ou segundos; `stage_timeout_secs` continua funcionando por compatibilidade).
  - `tool_timeout_cap` (ex.: `"60m"`, teto absoluto com extensões; padrão = `model_timeout`).
  - `tool_extension_slice` (ex.: `"5m"`, fatia de extensão concedida por verificação de progresso).
- Frontmatter do ticket:
  - `expected_build: "15m"` opcional; quando presente e maior que o padrão da etapa, amplia `tool_timeout_cap` efetivo e ajusta `max_duration_secs` proporcionalmente até o teto configurado.
- Sinal de progresso em `process.rs`:
  - Quando a etapa atinge `model_timeout` (ou o fim da fatia atual), se houver ferramenta/processo filho do passo progredindo (`cpu_delta_ms` acima do limiar configurado entre amostras `/proc`, ou saída/atividade nova em stdout/diretórios monitorados), estende o prazo em `tool_extension_slice` até `tool_timeout_cap`, registrando quantas extensões foram concedidas no `state.json`/`Execution`.
  - Processo parado (`sleep`, sem CPU nem saída nova) nunca recebe extensão e cai em `stalled`.
  - Estouro com ferramenta ativa grava `failure_kind = tool_timeout`; estouro sem ferramenta ativa grava `failure_kind = model_timeout`.
- No modo headless (padrão), injeta no prompt inicial o orçamento efetivo da etapa.

## Start here
- `src/loops/process.rs` — `Limits`, `StallTracker`, `run_process_diagnosed`, amostragem `/proc` (`cpu_ms`). **Importante:** mantenha `Limits { timeout, stall }` sem novos campos para não quebrar `sandbox.rs`/`caches.rs`/`build_cache.rs`/`free_check.rs`; passe a política de extensão de ferramenta (ex.: `ToolTimeoutBudget`) como struct/parâmetro separado em `run_process_diagnosed` ou novo entrypoint.
- `src/loops/workflow.rs` — `WORKFLOW_KEYS`, `STAGE_KEYS`, `Workflow`, `UnresolvedWorkflow`. **Importante:** mantenha `Stage` sem novos campos para não quebrar `adapters.rs`; guarde `tool_timeout_cap_secs`, `tool_extension_slice_secs` e overrides por etapa (ex.: `BTreeMap<String, StageTimeoutOverride>`) em `Workflow`/`UnresolvedWorkflow` (atualizando literais de `Workflow` em `models.rs`, `cli.rs`, `preflight.rs`, `agy_notice.rs`).
- `src/loops/config.rs` — `.loops/config.toml` (`ProjectLoopsConfig` / `[stages]`).
- `src/loops/engine.rs` e `src/loops/state.rs` — cálculo de limites da etapa, registro de extensões e `FailureKind`.
- `src/tickets/markdown.rs` — `ParsedTicketFrontmatter` (`expected_build_secs: Option<u64>` + helper `parse_duration_secs`). **Importante:** NÃO altere `TicketRecord` em `src/tickets/mod.rs` (evita ripple em `tui/`, `web/`, `assistant/`).

## Out of scope
- Modo `--interactive` e aviso proativo mid-stage (tickets `04` e `05`).
- Alterar CLI `src/loops/cli.rs` (a passagem de `expected_build` do ticket para `EngineConfig` quando `cli.rs` monta a run entra no ticket `05`).

## Acceptance criteria
- [ ] Parser aceita `model_timeout`, `tool_timeout_cap` e `tool_extension_slice` (duração `"30m"`/`"60m"` ou segundos) e preserva compatibilidade total com `stage_timeout_secs` existente — provado por testes unitários em `loops::workflow` e `loops::config`.
- [ ] Processo filho com consumo ativo de CPU/saída recebe extensões em fatias além de `model_timeout` até completar ou bater `tool_timeout_cap`, gravando `tool_timeout` ao atingir o teto — provado por testes determinísticos com `FakeClock` em `loops::process` e `loops::engine`.
- [ ] Processo parado (`sleep`) não recebe extensão e termina com `stalled`; etapa parada esperando o modelo sem ferramenta ativa termina com `model_timeout` — provado por testes em `loops::process` e `loops::engine`.
- [ ] `expected_build: "15m"` no frontmatter de ticket é parseado e amplia o `tool_timeout_cap` efetivo no cálculo de orçamento — provado por testes em `tickets::markdown` e `loops::engine`.

## Verification
`cargo test --lib loops::process && cargo test --lib loops::workflow && cargo test --lib loops::config && cargo test --lib loops::engine && cargo test --lib tickets`
