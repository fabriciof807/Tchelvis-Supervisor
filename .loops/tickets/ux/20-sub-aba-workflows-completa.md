---
id: "20"
title: Sub-aba Workflows - lista, inspetor, edição e execução
status: merged
blocked_by: ["19"]
files: ["src/tui/workflows.rs", "src/tui/launch.rs"]
workflow: planner-worker-reviewer
gate_cmds: ["cargo fmt --check", "cargo clippy --all-targets -- -D warnings", "cargo test"]
run_id: 20261206-001028-2993
---
## Goal
Na sub-aba Workflows o usuário vê, edita e roda workflows, e controla runs pausados ou em execução.

## Spec Contract
- Source: `docs/superpowers/specs/2026-12-05-tui-ux-mockup-adaptation-design.md#1-workflows-decisões-13`
- Lista `Workflows (N)` + `+ New`; linha: nome negrito, `N step(s)`, ícone do último run (`●` running, `!` paused, `✓` completed, `✗` aborted, `–` cancelled, interrupted em warning).
- Inspetor `Workflow Inspector` com `[View TOML]` e `[Run Workflow]`; nome, descrição, `Path:`; card por step (`1. id → loop: x`, `on_escalate=… · on_error=…`, `prompt:`/`input_file:`); loop inexistente em danger.
- Último run: run-id, status, branch `workflow/<nome>-<id>`, ícone por step. Ações: Running → `[x] Stop`; Paused → `[r] Resume` (modal opcional de prompt), `[S] Skip`, `[A] Abort`; `[o] Logs` mostra `runner.log`.
- Edição: `Enter` no card abre modal do step (id, loop picker, tipo de input, texto/caminho, `on_escalate`, `on_error`); `a` adiciona, `Delete` remove (confirmação), `J`/`K` reordena, `s` salva, `n` cria. Base: `git show 02b91af^:src/tui/workflows.rs`.
- `[Run Workflow]`: confirmação com o nome da branch; bloqueado com erro de validação; dispara `workflow run <nome> --background` via `launch.rs`. Resume/Skip/Abort/Stop idem pela CLI.

## Start Here
- `src/tui/workflows.rs` — `load_workflows`, `workflow_validation_report`, `WorkflowStepDraft`

## Invariants (Must Not Break)
- Sub-abas Loops e Blocks.

## Out of Scope
- Lançar workflow a partir de ticket.

## Acceptance Criteria
- [ ] Ações mostradas por estado (Running, Paused, Completed, interrupted) — teste.
- [ ] `[Run Workflow]` envia ao spawner fake `["workflow","run",<nome>,"--background"]` e é bloqueado com erro — teste.
- [ ] Editar e salvar um step grava o TOML esperado — teste com tempdir.

## Verification Gate
- Required: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`
- Unavailable: smoke visual em terminal real (fora do sandbox).

## Escalation Rule
- Pare e marque `status: needs_decision` (não adivinhe) se um contrato do Spec Contract conflitar com o código ou exigir trade-off não aprovado.

## Handoff
- Estado / bloqueio / worktree: (preencher só em falha ou `needs_decision`)
