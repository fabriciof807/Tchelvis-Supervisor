---
id: "09"
title: "CLI tchelvis campaign, GLOSSARY.md e teste E2E de DAG"
status: merged
blocked_by: ["08"]
files: ["src/loops/campaign_cli.rs", "src/loops/campaign.rs", "src/loops/mod.rs", "src/main.rs", "GLOSSARY.md", "tests/campaign_e2e.rs"]
workflow: worker-reviewer
gate_cmds: ["cargo test --lib loops::campaign_cli", "cargo test --test campaign_e2e"]
domain: []
run_id: 20261211-183434-63d5
---
## Goal
Expor `tchelvis campaign` (`run`, `status`, `pause`, `resume`, `stop`) na CLI principal, documentar o termo **Campaign** em `GLOSSARY.md` (distinto de `Loop` e `Workflow`) e validar ponta a ponta uma campanha DAG em repositório git real via `tests/campaign_e2e.rs`.

## From the spec
Fonte: `docs/superpowers/specs/2026-12-11-loop-reliability-campaigns-design.md` (§ Onda 2 — 2.3 e § Invariantes 4).
- CLI `tchelvis campaign`:
  - `tchelvis campaign run <campanha> [--max-parallel N] [--auto-merge] [--from-ref <ref>] [--interactive] [--detach]`
  - `tchelvis campaign status [campanha] [--json]`
  - `tchelvis campaign pause <campanha>`
  - `tchelvis campaign resume <campanha>`
  - `tchelvis campaign stop <campanha>`
- Conectar `Campaign` em `Commands` de `src/main.rs` delegando a `src/loops/campaign_cli.rs` (que instancia o `CampaignEngine` do ticket `08` com o backend real de subprocesso `tchelvis loop run`).
- Atualizar `GLOSSARY.md` adicionando **Campaign**: execução orientada a DAG de tickets sobre uma worktree dedicada `integration/<campanha>`, distinta de **Loop** (1 tarefa) e **Workflow** (cadeia linear de loops).
- Criar `tests/campaign_e2e.rs` testando uma campanha completa com 4 tickets em DAG (`01`/`02` paralelos → `03` bloqueado por ambos → `04` integração) e cenário de `ESCALATE` parcial onde `01` mergeia, `03` permanece bloqueado e a saída final exibe o resumo agregado.

## Start here
- `src/loops/campaign.rs` — `CampaignEngine`, config de campanha e resumo agregado.
- `src/loops/workflow_cli.rs` e `src/main.rs` — padrão de subcomandos CLI já usado para `tchelvis workflow`.
- `GLOSSARY.md` — tabela de vocabulário compartilhado.
- `src/loops/mod.rs` — registrar `pub mod campaign_cli;`.

## Out of scope
- Alterações na TUI (`src/tui/`) ou interface web (`src/web/`).
- `tchelvis ticket lint` completo (entra no ticket `12`; aqui o `campaign run` usa validação de DAG/ciclos já disponível).

## Acceptance criteria
- [ ] `tchelvis campaign --help` lista `run`, `status`, `pause`, `resume` e `stop` com as flags especificadas — provado por teste unitário em `loops::campaign_cli`.
- [ ] `tests/campaign_e2e.rs` executa uma campanha DAG de 4 tickets em repo git temporário com `--auto-merge`, mergeia na ordem correta em `integration/<campanha>` (deixando `main` intocada) e verifica o cenário de `ESCALATE` com resumo agregado — provado por `cargo test --test campaign_e2e`.
- [ ] `GLOSSARY.md` define **Campaign** de forma clara e coerente com **Loop** e **Workflow** — provado por inspeção do arquivo.

## Verification
`cargo test --lib loops::campaign_cli && cargo test --test campaign_e2e`
