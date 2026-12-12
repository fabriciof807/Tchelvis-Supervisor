---
id: "12"
title: "Globs completos em files:, diff de violação e tchelvis ticket lint"
status: merged
blocked_by: ["11"]
files: ["src/tickets/lint.rs", "src/tickets/mod.rs", "src/tickets/cli.rs", "src/loops/engine.rs", "src/loops/report.rs", "src/loops/state.rs", "src/loops/workspace.rs", "src/loops/inspect.rs", "src/loops/watch.rs", "src/loops/cli.rs"]
workflow: worker-reviewer
gate_cmds: ["cargo test --lib tickets", "cargo test --lib loops::engine", "cargo test --lib loops::report"]
domain: []
run_id: 20261211-200737-63cf
---
## Goal
Suportar globs completos em `files:` (compilados sobre a crate `regex` já existente em `Cargo.toml` para compatibilidade 100% offline), enriquecer `scope_violation` com diff e sugestão de patch do ticket, e entregar `tchelvis ticket lint` para pegar conflitos de escopo e grafo antes da execução.

## From the spec
Fonte: `docs/superpowers/specs/2026-12-11-loop-reliability-campaigns-design.md` (§ Onda 4 — 4.1 e sugestão consultiva de § Onda 3 — 3.1).
- Globs completos em `find_scope_violations` (`src/loops/engine.rs`):
  - Compilar padrões glob (`**`, `*`, `?`, classes `[abc]`, diretórios `dir/` e caminhos exatos) sobre `regex` já presente em `Cargo.toml` (sem novas crates).
  - Preservar o bloqueio fixo de `.gitattributes` e `.gitmodules`.
- Diagnóstico acionável em `scope_violation`:
  - Incluir em `report.md` e no motivo/detalhe da run o `--stat` (e resumo limitado do diff) dos arquivos excedentes + snippet pronto para adicionar ao frontmatter `files:` do ticket.
- Novo subcomando `tchelvis ticket lint [--feature <nome>] [--json]` (`src/tickets/lint.rs`, `src/tickets/cli.rs`):
  - Valida antes de gastar tokens:
    1. Sobreposição de `files:` entre tickets paralelos (dois tickets sem relação transitiva em `blocked_by` cujos padrões `files:` podem casar o mesmo caminho);
    2. Referências em `blocked_by` para IDs inexistentes;
    3. Ciclos no grafo `blocked_by`;
    4. `workflow:`/`loop:` inexistente em `.loops/loops/` ou presets;
    5. Sugestões consultivas de workflow via `routing::suggest_workflow_for_ticket` (ticket `10`), emitidas como warnings.
  - Retorna exit code não-zero em erros estruturais (1–4) e `0` quando houver apenas warnings (5) ou nenhum problema.

## Start here
- `src/loops/engine.rs` — `pattern_matches_path`, `find_scope_violations` e o ponto onde violação de escopo dispara `ESCALATE`.
- `src/loops/report.rs` — renderização de falha de escopo no `report.md`.
- `src/tickets/cli.rs` e `src/tickets/mod.rs` — `TicketCommands`, `pub mod lint;`.
- `src/loops/routing.rs` — `suggest_workflow_for_ticket`.

## Out of scope
- Alterar `Cargo.toml` / `Cargo.lock` (usar `regex` já instalado).
- Guarda de status `merged` e `_common.md` (ticket `13`).

## Acceptance criteria
- [ ] `find_scope_violations` aprova `src/ui/mod_hud.rs` e `assets/sprites/hero.png` contra `["src/**/mod_*.rs", "assets/**"]`, reprova `Cargo.toml` e continua bloqueando `.gitattributes`/`.gitmodules` — provado por testes unitários em `loops::engine`.
- [ ] Violação de escopo inclui lista/stat dos arquivos excedentes e sugestão pronta de patch para `files:` no `report.md` — provado por testes em `loops::engine` e `loops::report`.
- [ ] `tchelvis ticket lint` retorna erro (exit != 0) em sobreposição paralela de `files:`, `blocked_by` inexistente, ciclo no DAG ou workflow inexistente, e retorna `0` com aviso consultivo quando só houver sugestão de workflow (em texto e `--json`) — provado por testes em `tickets::lint` e `tickets::cli`.

## Verification
`cargo test --lib tickets && cargo test --lib loops::engine && cargo test --lib loops::report`
