---
id: "17"
title: Runner de workflow - estado aditivo, interrupted e continue descarta
status: needs_decision
blocked_by: ["15"]
files: ["src/loops/pipeline.rs", "src/tui/workflows.rs"]
workflow: planner-worker-reviewer
gate_cmds: ["cargo fmt --check", "cargo clippy --all-targets -- -D warnings", "cargo test"]
run_id: 20261205-231844-5ca0
---
## Goal
O runner registra o loop do step antes de bloquear, detecta processo morto e descarta mudanças de step falho em `continue`.

## Spec Contract
- Source: `docs/superpowers/specs/2026-12-05-tui-ux-mockup-adaptation-design.md#execução-de-workflow-novo-srcloops--cli`
- `WorkflowRunState` ganha `active_loop_run_id: Option<String>` e `runner_pid: Option<u32>` com `#[serde(default)]`.
- O `run_id` do loop do step é gerado pelo runner e passado em `PipelineStepRequest` (novo campo); gravado no `state.json` antes de `run_step`.
- Run órfão: `Running` com `runner_pid` não vivo → reportado `interrupted` (função pura com checagem de pid injetável); `abort_run` aceita `Paused` ou interrupted.
- Política `continue`: o próximo step parte de `current_head_commit`; não repassa `final_tree` do step falho.

## Start Here
- `src/loops/pipeline.rs` — `run_from_current_step`, `abort_run`, `PipelineStepRequest`, testes com `FakeLoopExecutor`

## Invariants (Must Not Break)
- Testes de parse/validação e do runner existentes (ajustar só o que muda de contrato).

## Out of Scope
- Executor real (18), CLI (19).

## Acceptance Criteria
- [ ] `state.json` sem os campos novos carrega — teste.
- [ ] `active_loop_run_id` está no disco enquanto o fake bloqueia — teste.
- [ ] Pid morto → interrupted e `abort_run` aceita — teste.
- [ ] `continue` não leva a árvore do step falho — teste.

## Verification Gate
- Required: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`
- Unavailable: smoke visual em terminal real (fora do sandbox).

## Escalation Rule
- Pare e marque `status: needs_decision` (não adivinhe) se um contrato do Spec Contract conflitar com o código ou exigir trade-off não aprovado.

## Handoff
- Estado / bloqueio / worktree: (preencher só em falha ou `needs_decision`)
