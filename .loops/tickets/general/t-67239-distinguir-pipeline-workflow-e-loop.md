---
id: t-67239
title: distinguir pipeline, workflow e loop
status: backlog
blocked_by: [t-165358]
files: ["src/tui/mod.rs", "src/tui/workflows.rs", "src/loops/pipeline.rs", "src/loops/cli.rs", "src/tickets/cli.rs", "GLOSSARY.md", "README.md", "ROADMAP.md", "CHANGELOG.md", "docs/DECISIONS.md", "docs/TCHELVIS-ORCH.md"]
workflow: planner-worker-reviewer
gate_cmds: ["cargo fmt --check", "cargo clippy --all-targets -- -D warnings", "cargo test"]
run_id:
---
## Goal
Bloco, loop, workflow e pipeline têm significado único e aparecem consistentes na UI, na CLI e nos docs.

## Definition (usuário, 2026-12-05)
- **Bloco** = role (worker/reviewer/planner) ou gate.
- **Loop** = ciclo de blocos (ex.: planner → worker → reviewer).
- **Workflow** = loops com roles entre eles (ainda não existe no código).
- **Pipeline** = em desenvolvimento; sai da TUI por enquanto (código mantido).

## What needs to be done
- `GLOSSARY.md` e entrada em `docs/DECISIONS.md`.
- Só rótulos: aba `[2]` vira `Loops`, sub-abas `[1] Loops` e `[2] Blocks` (teclas 1/2; 3 ignorada), variante `Pipelines` removida do enum e da UI (parse/validação mantidos); `--help` e docs alinhados.
- Não renomear `.loops/workflows/`, `loop run <nome>` nem o campo `workflow:` (ROADMAP propõe `loop:` no futuro).

## Acceptance
- `GLOSSARY.md` existe e é linkado do README; decisão em `docs/DECISIONS.md`.
- A TUI não mostra pipeline em nenhum lugar; nenhum rótulo usa termo diferente do glossário.
- Repositórios e frontmatter antigos carregam sem alteração; `cargo test` verde.

## Spec
docs/superpowers/specs/2026-12-05-pipeline-workflow-loop-terminology-design.md
