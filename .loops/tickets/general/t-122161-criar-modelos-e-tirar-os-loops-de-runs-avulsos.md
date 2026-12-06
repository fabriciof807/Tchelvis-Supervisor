---
id: t-122161
title: abas de projetos no board e fim dos Runs Avulsos
status: backlog
blocked_by: [t-67239]
files: ["src/tui/board.rs", "src/tui/projects.rs", "src/tui/mod.rs", "src/tui/mouse.rs", "src/config.rs", "README.md", "ROADMAP.md", "CHANGELOG.md", "docs/DECISIONS.md"]
workflow: planner-worker-reviewer
gate_cmds: ["cargo fmt --check", "cargo clippy --all-targets -- -D warnings", "cargo test"]
run_id:
---
## Goal
O board do TUI passa a ter uma aba por projeto, e os loops deixam de aparecer num grupo solto "Runs Avulsos".

## Definition (usuário, 2026-12-05)
"Projeto" é um repositório, no mesmo sentido que Claude e Codex usam. `tchelvis-supervisor` é um projeto, `~/projetos/Tchelvis-Studio/` é outro. **General** agrupa tickets sem projeto (`repo_root` vazio). Não confundir com a *feature* `general` (pasta `.loops/tickets/general/`): tickets lá têm `repo_root` e ficam na aba do repo.

## Problem
O board mistura tudo numa lista só e tem o grupo "Runs Avulsos" (`src/tui/board.rs`), onde runs sem ticket ficam órfãos. Não há como separar o trabalho de repositórios diferentes. Hoje só existe a feature/pasta `general` em `.loops/tickets/` (organização de arquivos, não um projeto).

## What needs to be done
- Uma aba por projeto + aba Geral, no board.
- Descoberta dos projetos: definir na spec (lista configurada, repositórios que já têm `.loops/`, ou repos conhecidos pelo `orch.db`).
- Cada run pertence ao projeto do seu repositório; "Runs Avulsos" deixa de existir como grupo global.
- Alternar entre abas por teclado e mouse.
- Tickets sem projeto aparecem em General. Tickets legados (`repo_root` vazio), antes visíveis e lançáveis no repo atual, passam a General e a somente leitura para `[l]`/`[x]`; reatribuir colocando o `.md` no repo certo e rodando `[r]`/`tchelvis ticket sync` lá.
- UI em inglês: `General`, `Runs without ticket`, `read-only outside the current repository`.

## Acceptance
- Tickets e runs de cada repositório aparecem só na aba do seu projeto.
- Nenhum item some: runs antes avulsos aparecem no projeto correto ou em General (o limite de 10 runs sem ticket por projeto continua na renderização).
- Testes de agrupamento por projeto.

## Decisões (usuário, 2026-12-05)
- Projetos vêm do `orch.db` + `[[projects]]` opcional no `config.toml`; abas: repo atual, demais em ordem alfabética, Geral por último; contadores globais.
- Primeira entrega só leitura em outros repos: `[l]`/`[x]` só no repo atual; `[n]` e `[r]` agem no repo da aba ativa. Na aba General `[n]` cria só no DB (sem arquivo) e `[e]` responde "no file for General tickets"; `[e]` usa sempre o `repo_root` do ticket; `[s]` e `a` funcionam em qualquer aba. Worktrees geram aba própria (aceito).

## Spec
docs/superpowers/specs/2026-12-05-project-tabs-board-design.md
