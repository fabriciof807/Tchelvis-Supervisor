---
id: "05"
title: Runs without ticket só na aba General
status: merged
blocked_by: ["04"]
files: ["src/tui/board.rs", "src/tui/projects.rs"]
workflow: planner-worker-reviewer
gate_cmds: ["cargo fmt --check", "cargo clippy --all-targets -- -D warnings", "cargo test"]
run_id: 20261205-195740-fd0a
---
## Goal
O grupo `Runs without ticket` sai das abas de repo e aparece só em General, abaixo dos tickets gerais, juntando runs de todos os repositórios.

## Spec Contract
- Source: `docs/superpowers/specs/2026-12-05-tui-ux-mockup-adaptation-design.md#lista` (decisão 4)
- Em General: runs sem ticket de **todos** os repos, 10 mais recentes no total. Abas de repo não mostram o grupo.
- `linked_runs` continua calculado sobre todos os tickets.
- Ações em run no General: `[o]` sempre; `[x]` só se o repo do run (derivado do `dir`) for o repo atual, senão `read-only outside the current repository`.
- Contadores das abas de projeto refletem a nova regra.

## Start Here
- `src/tui/board.rs` — `rebuild_rows`, `stop_selected_loop`, testes `standalone_runs_are_capped_per_project`, `each_project_tab_shows_only_its_tickets_and_runs`
- `src/tui/projects.rs` — `project_of_run`

## Invariants (Must Not Break)
- Nenhum item some; tickets continuam na aba do seu repo.

## Out of Scope
- Excluir runs de steps de workflow (ticket 21).

## Acceptance Criteria
- [ ] Runs sem ticket de dois repos aparecem só em General — teste (reescrever os testes antigos de grupo por projeto, sem apagá-los).
- [ ] Limite de 10 no total — teste.
- [ ] `[x]` em run de outro repo responde a mensagem read-only — teste.

## Verification Gate
- Required: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`
- Unavailable: smoke visual em terminal real (fora do sandbox).

## Escalation Rule
- Pare e marque `status: needs_decision` (não adivinhe) se um contrato do Spec Contract conflitar com o código ou exigir trade-off não aprovado.

## Handoff
- Estado / bloqueio / worktree: (preencher só em falha ou `needs_decision`)
