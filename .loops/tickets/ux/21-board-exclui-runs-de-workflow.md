---
id: "21"
title: Board exclui runs de steps de workflow de Runs without ticket
status: merged
blocked_by: ["09", "17"]
files: ["src/tui/board.rs", "src/tui/projects.rs"]
workflow: planner-worker-reviewer
gate_cmds: ["cargo fmt --check", "cargo clippy --all-targets -- -D warnings", "cargo test"]
run_id: 20261206-001956-f1d7
---
## Goal
Os loops executados como step de workflow não poluem `Runs without ticket` no General.

## Spec Contract
- Source: `docs/superpowers/specs/2026-12-05-tui-ux-mockup-adaptation-design.md#execução-de-workflow-novo-srcloops--cli` (Runs dos steps)
- No refresh, ler `.loops/workflow-runs/*/state.json` de cada repo conhecido e juntar `steps[].loop_run_id` e `active_loop_run_id` num conjunto de runs ligados a workflow.
- Esses runs ficam fora de `Runs without ticket` (como `linked_runs`). Leitura tolerante: `state.json` ilegível é ignorado sem pânico.

## Start Here
- `src/tui/board.rs` — `refresh`, `rebuild_rows`, `linked_runs`
- `src/loops/pipeline.rs` — `load_pipeline_state`, `WorkflowRunState`

## Invariants (Must Not Break)
- Regras do ticket 05 (General, limite 10).

## Out of Scope
- Mostrar workflows no Board.

## Acceptance Criteria
- [ ] Run citado em `state.json` de workflow não aparece em General — teste com tempdir.
- [ ] `state.json` corrompido não quebra o refresh — teste.

## Verification Gate
- Required: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`
- Unavailable: smoke visual em terminal real (fora do sandbox).

## Escalation Rule
- Pare e marque `status: needs_decision` (não adivinhe) se um contrato do Spec Contract conflitar com o código ou exigir trade-off não aprovado.

## Handoff
- Estado / bloqueio / worktree: (preencher só em falha ou `needs_decision`)
