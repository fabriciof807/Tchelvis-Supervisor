---
id: "16"
title: "Integração final e verificação completa das 4 ondas"
status: needs_decision
blocked_by: ["15"]
files: ["src/**/*.rs", "tests/**/*.rs", "GLOSSARY.md"]
workflow: planner-worker-reviewer
gate_cmds: ["cargo fmt --check", "cargo clippy --all-targets -- -D warnings", "cargo test"]
domain: []
run_id: 20261212-194801-0ace
---
## Goal
Validar a integração ponta a ponta das 4 ondas da spec `2026-12-11-loop-reliability-campaigns-design.md`, corrigir qualquer quebra cruzada entre fatias e garantir formatação, clippy e suíte completa de testes verdes.

## From the spec
Fonte: `docs/superpowers/specs/2026-12-11-loop-reliability-campaigns-design.md` (todas as Ondas 1–4).
- Verificar consistência entre os contratos de todas as ondas:
  - Onda 1: `loop init` local/`--global`, `FailureKind` + `Paused` (`DISK_LOW` compat), timeout separado + `expected_build`, `--interactive` (`InteractiveSession` nos 4 providers), histórico persistente no `orch.db` + `clean --purge` + `stats` JSON/CSV.
  - Onda 2: pausa `infra` + `resume --all-paused`, `[campaign.auto_merge]` seguro em `integration/<campanha>`, `tchelvis campaign` + `GLOSSARY.md` + `campaign_e2e`.
  - Onda 3: `ladder`, `auto_demote` opt-in, `--cost-benefit`, `[[gate.smoke]]` (`cmd` e `start_cmd`+`health_cmd`, `display = "virtual"`).
  - Onda 4: globs completos em `files:` + `ticket lint`, guarda monotônica de status + `_common.md`, cota por projeto + `clean_on_merge` + órfãs, `loop watch` + timeline + `ReworkMetrics`.

## Start here
- `docs/superpowers/specs/2026-12-11-loop-reliability-campaigns-design.md`
- Todos os módulos criados/modificados nos tickets `01`–`15`.

## Out of scope
- Novas funcionalidades fora da spec `2026-12-11-loop-reliability-campaigns-design.md`.
- `git push` ou merge automático em `main`.

## Acceptance criteria
- [ ] `cargo fmt --check` passa sem diffs — provado por `cargo fmt --check`.
- [ ] `cargo clippy --all-targets -- -D warnings` passa com zero warnings — provado por `cargo clippy --all-targets -- -D warnings`.
- [ ] Suíte completa de testes unitários e E2E passa integralmente — provado por `cargo test`.
- [ ] Contrato cruzado entre `campaign run`, `ticket lint`, `_common.md`, `auto_merge`, `clean_on_merge` e `loop stats` (pós-clean) funciona sem regressões — provado por `cargo test --test campaign_e2e && cargo test --test caches_retention_e2e`.

## Verification
`cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`
