---
id: "16"
title: Script avulso e prompt de migração do layout .loops
status: done
blocked_by: []
files: ["scripts/migrate-loops-layout.sh", "docs/migrations/2026-12-loops-layout.md"]
workflow: planner-worker-reviewer
gate_cmds: ["sh -n scripts/migrate-loops-layout.sh"]
run_id:
---
## Goal
Um script POSIX e um guia com prompt para mover repositórios existentes para o layout novo, uma única vez. Não é funcionalidade do produto.

## Spec Contract
- Source: `docs/superpowers/specs/2026-12-05-tui-ux-mockup-adaptation-design.md#script-avulso-não-é-funcionalidade-do-produto`
- `scripts/migrate-loops-layout.sh [--dry-run] [<repo>]` (padrão: cwd), POSIX `sh`, sem dependências.
- Ordem obrigatória: 1) `.loops/workflows/*.toml` → `.loops/loops/`; 2) `.loops/pipelines/*.toml` → `.loops/workflows/`; 3) `.loops/pipeline-runs/` → `.loops/workflow-runs/`.
- Idempotente; aborta **antes de mover qualquer coisa** se houver conflito de nome no destino; `git mv` se rastreado, `mv` se não; imprime cada movimento.
- Não toca `.loops/runs/`, `.loops/tickets/`, `.loops/roles/`, `orch.db`.
- `docs/migrations/2026-12-loops-layout.md`: o porquê, uso do script, verificação manual e um prompt curto para um agente fazer a mesma migração.
- Não entra na CLI, no `setup`, no `install.sh` nem nos testes de integração.

## Start Here
- `GLOSSARY.md` (layout antigo)

## Invariants (Must Not Break)
- Nenhum arquivo do produto.

## Out of Scope
- Código Rust.

## Acceptance Criteria
- [ ] `sh -n scripts/migrate-loops-layout.sh` passa.
- [ ] Em cópia temporária com layout antigo: `--dry-run` não altera nada; execução real move na ordem certa; segunda execução não faz nada — verificação manual registrada no `.md`.
- [ ] Com conflito no destino, aborta sem mover nada — verificação manual registrada.

## Verification Gate
- Required: `sh -n scripts/migrate-loops-layout.sh` e a verificação manual em tempdir.
- Unavailable: None.

## Escalation Rule
- Pare e marque `status: needs_decision` (não adivinhe) se um contrato do Spec Contract conflitar com o código ou exigir trade-off não aprovado.

## Handoff
- Estado / bloqueio / worktree: (preencher só em falha ou `needs_decision`)
