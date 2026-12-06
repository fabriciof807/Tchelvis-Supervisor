---
id: "14"
title: Blocks - lista agrupada, Markdown renderizado e checks em caixas
status: merged
blocked_by: ["13"]
files: ["src/tui/workflows.rs"]
workflow: planner-worker-reviewer
gate_cmds: ["cargo fmt --check", "cargo clippy --all-targets -- -D warnings", "cargo test"]
run_id: 20261205-225051-9141
---
## Goal
A sub-aba Blocks fica igual ao mockup: Roles e Gate Templates agrupados, prompt de role renderizado e checks do gate em caixas.

## Spec Contract
- Source: `docs/superpowers/specs/2026-12-05-tui-ux-mockup-adaptation-design.md#3-blocks-roles--gates`
- Lista com cabeçalhos não selecionáveis `Roles (N)` (accent) e `Gate Templates (N)` (warning); linhas `planner.md` + origem à direita, `rust-cargo` + `N chk` à direita.
- Role: título `Role Prompt: <nome>.md`, ação `[Edit Role Prompt]` ($EDITOR atual); linha muted `used in: … · verdict tag: present|absent`; prompt via `tui::markdown::render_markdown`.
- Gate: título `Gate Template: <nome>`; nome warning, descrição muted, `gate_mode: … writes: …`, `Checks:` com cada comando em caixa `$ cmd`; `Enter` abre o modal de campos atual.

## Start Here
- `src/tui/workflows.rs` — `bloco_entries`, braço `WorkflowSubTab::Blocks` de `render_left_panel`/`render_inspector`

## Invariants (Must Not Break)
- Remoção de role/template e built-ins não removíveis.

## Out of Scope
- Novas operações em blocks.

## Acceptance Criteria
- [ ] Cabeçalhos não selecionáveis e contagens — teste.
- [ ] Markdown do role renderizado (título sem `#`) — teste de render.
- [ ] Uma caixa por check — teste de render.

## Verification Gate
- Required: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`
- Unavailable: smoke visual em terminal real (fora do sandbox).

## Escalation Rule
- Pare e marque `status: needs_decision` (não adivinhe) se um contrato do Spec Contract conflitar com o código ou exigir trade-off não aprovado.

## Handoff
- Estado / bloqueio / worktree: (preencher só em falha ou `needs_decision`)
