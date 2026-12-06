---
id: "18"
title: LoopEngineExecutor - executor real de step de workflow
status: needs_decision
blocked_by: ["17"]
files: ["src/loops/workflow_exec.rs", "src/loops/mod.rs", "src/loops/cli.rs", "src/loops/pipeline.rs"]
workflow: planner-worker-reviewer
gate_cmds: ["cargo fmt --check", "cargo clippy --all-targets -- -D warnings", "cargo test"]
run_id: 20261205-233122-f9fa
---
## Goal
Cada step de workflow roda um loop de verdade a partir do commit base e devolve status e árvore final.

## Spec Contract
- Source: `docs/superpowers/specs/2026-12-05-tui-ux-mockup-adaptation-design.md#execução-de-workflow-novo-srcloops--cli` (Executor real)
- `LoopEngineExecutor: PipelineLoopExecutor` em `src/loops/workflow_exec.rs`:
  1. grava o input em `.loops/workflow-runs/<id>/step-<n>-input.md`;
  2. roda o loop `loop_name` de forma bloqueante com `--from-ref <base_commit>` e o `run_id` recebido;
  3. lê o `RunState`;
  4. devolve `loop_run_id`, `status`, `reason`, `final_tree` (árvore do commit final da branch do loop em PASS; `None` sem mudança).
- Chamada interna do `loop run` ou subprocesso: decisão do builder, atrás de fronteira injetável para teste.
- Se `final_tree` não puder ser derivado com segurança: `ERROR` com motivo claro, nunca seguir com árvore errada.
- Loop que exigiria interação (modelos não confirmados): `ERROR` com o motivo.

## Start Here
- `src/loops/cli.rs` — `Run` (`from_ref`, `commit_on_pass`, branch do loop)
- `src/loops/pipeline.rs` — `PipelineLoopExecutor`, `GitPipelineOps`

## Invariants (Must Not Break)
- Motor de loop e `state.json` de loop sem mudança.

## Out of Scope
- CLI `workflow` (19).

## Acceptance Criteria
- [ ] Com loop fake: PASS com e sem mudança de árvore, ERROR, ESCALATE, CANCELLED mapeados certo — teste em repo git temporário.
- [ ] Input gravado no caminho esperado — teste.

## Verification Gate
- Required: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`
- Unavailable: smoke visual em terminal real (fora do sandbox).

## Escalation Rule
- Pare e marque `status: needs_decision` (não adivinhe) se um contrato do Spec Contract conflitar com o código ou exigir trade-off não aprovado.

## Handoff
- Estado / bloqueio / worktree: (preencher só em falha ou `needs_decision`)
