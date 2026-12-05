---
id: "15"
title: Novo layout em disco .loops/loops, workflows e workflow-runs
status: needs_decision
blocked_by: ["14"]
files: ["src/tui/board.rs", "src/loops/cli.rs", "src/loops/workspace.rs", "src/loops/workflow.rs", "src/loops/pipeline.rs", "src/setup.rs", "src/tickets/cli.rs", "src/tui/workflows.rs", "tests/loop_integration.rs", "tests/loop_resume_e2e.rs", "tests/ticket_integration.rs"]
workflow: planner-worker-reviewer
gate_cmds: ["cargo fmt --check", "cargo clippy --all-targets -- -D warnings", "cargo test"]
run_id: 20261205-225610-8ff2
---
## Goal
O código lê e grava loops em `.loops/loops/`, workflows em `.loops/workflows/` e runs de workflow em `.loops/workflow-runs/`, e avisa quando encontra o layout antigo.

## Spec Contract
- Source: `docs/superpowers/specs/2026-12-05-tui-ux-mockup-adaptation-design.md#migração-do-layout-em-disco-decisão-10` (seção Código)
- Loops: `loop new`/`init`/`run`/`check`/`models`, presets, resolução do campo `workflow:` do ticket e TUI usam `.loops/loops/`.
- Workflows: `.loops/workflows/*.toml`; runs: `.loops/workflow-runs/<id>/` (com `.gitignore`).
- Sem fallback de leitura dos caminhos antigos.
- Aviso de layout antigo: se existir `.loops/pipelines/` ou `.loops/pipeline-runs/`, ou um `.loops/workflows/*.toml` com `[[stages]]` e sem `[[steps]]`: `status_message` `old .loops layout detected; see docs/migrations/2026-12-loops-layout.md` (vira toast via ticket 01) e sub-aba Workflows marca o arquivo `legacy loop file`.
- `--help` e mensagens citam os caminhos novos. `~/.config/tchelvis/loops/` (global) não muda.

## Start Here
- `grep -rnE '"workflows"|\.loops/workflows|pipeline-runs|"pipelines"' src tests`

## Invariants (Must Not Break)
- `.loops/runs/` (runs de loop), `.loops/tickets/`, `.loops/roles/` e o `orch.db`.

## Out of Scope
- Script de migração (16); CLI `workflow` (19).

## Acceptance Criteria
- [ ] `loop new x` cria `.loops/loops/x.toml` e `loop run` o encontra — teste de integração.
- [ ] Loop em `.loops/workflows/` gera o aviso e é marcado `legacy loop file` — teste.
- [ ] `grep -rn 'pipeline-runs\|\.loops/pipelines' src` só encontra a detecção de legado.

## Verification Gate
- Required: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`
- Unavailable: smoke visual em terminal real (fora do sandbox).

## Escalation Rule
- Pare e marque `status: needs_decision` (não adivinhe) se um contrato do Spec Contract conflitar com o código ou exigir trade-off não aprovado.

## Handoff
- Estado / bloqueio / worktree: (preencher só em falha ou `needs_decision`)
