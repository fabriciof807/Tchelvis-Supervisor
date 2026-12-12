---
id: "17"
title: "Atualizar README, docs e CHANGELOG com todas as mudanças"
status: needs_decision
blocked_by: ["16"]
files: ["README.md", "CHANGELOG.md", "ROADMAP.md", "docs/TCHELVIS-ORCH.md"]
workflow: worker
gate_cmds: ["test -s README.md && test -s CHANGELOG.md"]
domain: []
run_id: 20261212-195838-c3b5
---
## Goal
Atualizar `README.md`, `docs/TCHELVIS-ORCH.md`, `ROADMAP.md` e `CHANGELOG.md` (criando `CHANGELOG.md` se não existir; preservando versões anteriores se já existir) refletindo todas as mudanças entregues nas 4 ondas da spec `loop-reliability` e organizando o histórico por versão.

## From the spec
Fonte: `docs/superpowers/specs/2026-12-11-loop-reliability-campaigns-design.md` (Ondas 1–4) + solicitação do usuário.
- Atualizar `README.md` e `docs/TCHELVIS-ORCH.md` documentando de forma clara e concisa:
  - `tchelvis loop init` (`--local`/padrão vs `--global`);
  - `FailureKind` fechado e unificação `DISK_LOW` → `PAUSED` (exit code `5`);
  - timeout separado (`model_timeout` vs `tool_timeout_cap`, `expected_build`) e modo `--interactive` (`stream-json`, `rpc`, `acp`);
  - histórico e uso persistentes no `orch.db`, `loop clean --purge` e `loop stats` multi-projeto (`--json`/`--csv`/`--cost-benefit`);
  - pausa automática em falhas `infra`, preflight de onda e `loop resume --all-paused`;
  - `tchelvis campaign` (`run`, `status`, `pause`, `resume`, `stop`) e `[campaign.auto_merge]` seguro em `integration/<campanha>`;
  - roteamento por evidência (`ladder`, `auto_demote` opt-in);
  - gate `[[gate.smoke]]` (`cmd`, `start_cmd` + `health_cmd`, `fail_on_stderr`, `display = "virtual"`, `scope`);
  - globs completos em `files:`, `tchelvis ticket lint`, guarda monotônica de status e `_common.md` / `kind: context`;
  - cota por projeto (`max_project_size_bytes`), `clean_on_merge`, runs órfãs, `tchelvis loop watch`, linha do tempo e contadores de trabalho refeito.
- Atualizar `CHANGELOG.md` (ou criá-lo no padrão Keep a Changelog caso não exista), mantendo o histórico de todas as versões anteriores intacto e registrando todas as mudanças sob `## [Unreleased]` / versão correspondente.
- Atualizar `ROADMAP.md` (seção M11/M13) refletindo o novo estado entregue.

## Start here
- `README.md`
- `CHANGELOG.md`
- `ROADMAP.md`
- `docs/TCHELVIS-ORCH.md`
- `docs/superpowers/specs/2026-12-11-loop-reliability-campaigns-design.md`

## Out of scope
- Alterar código Rust em `src/` ou `tests/`.

## Acceptance criteria
- [ ] `README.md` e `docs/TCHELVIS-ORCH.md` documentam os novos comandos, flags e chaves de configuração das 4 ondas sem referências desatualizadas — provado por revisão dos arquivos.
- [ ] `CHANGELOG.md` existe, preserva todas as versões anteriores (ex.: `0.2.0`) e lista as mudanças entregues de forma organizada por categoria (`Added`/`Changed`/`Fixed`) — provado por inspeção de `CHANGELOG.md`.
- [ ] `ROADMAP.md` reflete o status atualizado de M11/M13 — provado por inspeção de `ROADMAP.md`.

## Verification
`test -s README.md && test -s CHANGELOG.md && test -s ROADMAP.md && test -s docs/TCHELVIS-ORCH.md`
