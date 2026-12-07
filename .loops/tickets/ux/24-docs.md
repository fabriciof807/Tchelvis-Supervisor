---
id: "24"
title: Docs - glossário, decisões, README, ROADMAP, CHANGELOG e llms.txt
status: merged
blocked_by: ["16", "20", "21", "23"]
files: ["GLOSSARY.md", "docs/DECISIONS.md", "README.md", "ROADMAP.md", "CHANGELOG.md", "llms.txt"]
workflow: planner-worker-reviewer
gate_cmds: ["cargo test"]
run_id: 20261206-004652-6d38
---
## Goal
Os docs descrevem a TUI, o Workflow e o layout novo exatamente como implementados.

## Spec Contract
- Source: `docs/superpowers/specs/2026-12-05-tui-ux-mockup-adaptation-design.md#docs-a-atualizar`
- `GLOSSARY.md`: Loop em `.loops/loops/<nome>.toml`; Workflow = loops encadeados em steps, `.loops/workflows/<nome>.toml`, `tchelvis workflow run <nome>`; Pipeline vira nota "nome antigo de Workflow"; atualizar "Note on the word loop".
- `docs/DECISIONS.md`: entrada 2026-12-05 com as decisões 1–12 da spec, citando as entradas que revertem (terminologia, abas por projeto, header).
- `README.md`: abas, sub-abas, `[e]`/`Ctrl+G`/`D`/`?`, `tchelvis workflow`, layout `.loops/`, link para `docs/migrations/2026-12-loops-layout.md`.
- `ROADMAP.md` (M11, M14), `CHANGELOG.md` `[Unreleased]`, `llms.txt` (subcomando `workflow`).
- Texto em inglês nos docs que já são em inglês.

## Start Here
- `GLOSSARY.md`, `docs/DECISIONS.md`

## Invariants (Must Not Break)
- Entradas antigas do DECISIONS ficam (a nova entrada registra a reversão).

## Out of Scope
- Código.

## Acceptance Criteria
- [ ] `grep -n 'Pipelines\|\.loops/pipelines' README.md GLOSSARY.md` só aparece na nota histórica/migração.
- [ ] Cada tecla citada no README existe em algum `keybindings()` — revisão.

## Verification Gate
- Required: `cargo test` (nenhum código muda) e revisão dos greps acima.
- Unavailable: None.

## Escalation Rule
- Pare e marque `status: needs_decision` (não adivinhe) se um contrato do Spec Contract conflitar com o código ou exigir trade-off não aprovado.

## Handoff
- Estado / bloqueio / worktree: (preencher só em falha ou `needs_decision`)
