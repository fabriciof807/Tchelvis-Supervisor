---
id: "08"
title: "Motor de campanha DAG e política [campaign.auto_merge]"
status: merged
blocked_by: ["07"]
files: ["src/loops/campaign.rs", "src/loops/mod.rs", "src/loops/config.rs", "src/loops/disk.rs", "src/orch/store.rs", "src/tickets/markdown.rs"]
workflow: worker-reviewer
gate_cmds: ["cargo test --lib loops::campaign", "cargo test --lib loops::config", "cargo test --lib orch::store"]
domain: []
run_id: 20261211-181330-0ce6
---
## Goal
Implementar o motor determinístico de campanhas (`CampaignEngine`) e a política opt-in `[campaign.auto_merge]` em Rust, executando o DAG de tickets sobre uma worktree dedicada `integration/<campanha>` com merge `--no-ff` seguro, auto-resume em `tool_timeout`, limpeza pós-merge e resumo agregado.

## From the spec
Fonte: `docs/superpowers/specs/2026-12-11-loop-reliability-campaigns-design.md` (§ Onda 2 — 2.2 e 2.3).
- Política `[campaign.auto_merge]` em `.loops/config.toml` / config da campanha:
  - `enabled` (bool), `into = "integration/<campanha>"`, `require = ["gate_green", "review_approved", "scope_ok", "no_conflicts"]`, `mark_ticket = "merged"`, `post_merge_gate = []`, `clean_workspace_on_merge = true`, `allow_unsandboxed_auto_merge = false`.
  - **Invariante de segurança:** recusa `into = "main"`, `"master"` ou qualquer branch fora do prefixo de integração configurado (padrão `integration/`); **nunca** executa `git push`. Runs `SEM SANDBOX` caem em `needs_decision` salvo `allow_unsandboxed_auto_merge = true`.
- Execução do `auto_merge`:
  - Verifica todas as pré-condições de `require` (incluindo checagem de conflitos na worktree `integration/<campanha>`).
  - Executa `git -c core.hooksPath=/dev/null merge --no-ff <loop-branch>` na worktree de integração.
  - Se `post_merge_gate` falhar ou houver conflito, reverte o merge deixando `integration/<campanha>` intacta, marca o ticket como `needs_decision` com diagnóstico e notifica.
  - Em sucesso: marca o ticket como `merged` (`orch.db` + frontmatter), commita a atualização do ticket se versionado, limpa o workspace/overlays da run quando `clean_workspace_on_merge = true` (preservando histórico em `orch.db`) e libera dependentes (`blocked_by`).
- Estado persistido em `orch.db`:
  - Tabela `campaigns(id TEXT PRIMARY KEY, repo_root TEXT NOT NULL, feature TEXT NOT NULL, integration_branch TEXT NOT NULL, worktree_path TEXT NOT NULL, status TEXT NOT NULL, max_parallel INTEGER NOT NULL, config_json TEXT NOT NULL, created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL)`.
- Ciclo do despachante DAG (`CampaignEngine` com trait injetável para executar loops em testes):
  - Garante worktree/branch `integration/<campanha>` a partir de `--from-ref` ou `HEAD`.
  - Roda checagem prévia (ticket `07`) antes de cada onda/despacho e respeita `infra_pauses` + `heavy_queue`.
  - Seleciona tickets `ready` cujos `blocked_by` estejam `merged`/`done` e cujos `files:` não sobreponham nenhum ticket atualmente `running`, respeitando `max_parallel`.
  - Em `tool_timeout`, aplica política configurável de auto-resume até o limite definido; ticket final de integração (`kind: integration` ou dependente de todos os demais) só roda quando todos os outros estiverem `merged`.
  - Produz **resumo agregado** ao fim ou quando só restarem itens em `needs_decision` (ex.: `"5 PASS mergeados, 1 ESCALATE: ticket 07 (tool_timeout)"`).

## Start here
- `src/loops/config.rs` — `ProjectLoopsConfig` e parsing de `.loops/config.toml`.
- `src/orch/store.rs` — tabela `tickets`, `loop_runs`, `infra_pauses`.
- `src/loops/infra.rs` — preflight de onda e verificação de pausas.
- `src/loops/mod.rs` — registrar `pub mod campaign;`.

## Out of scope
- Subcomandos CLI `tchelvis campaign ...`, `src/main.rs` e atualização de `GLOSSARY.md` (ticket `09`).

## Acceptance criteria
- [ ] Configuração `[campaign.auto_merge]` com `into = "main"` ou `"master"` é recusada na validação — provado por teste unitário em `loops::campaign`/`loops::config`.
- [ ] Em repo git temporário real, `PASS` limpo é mergeado via `--no-ff` em `integration/<campanha>`, atualiza ticket para `merged` e limpa workspace mantendo histórico no `orch.db`; conflito ou falha em `post_merge_gate` reverte a branch de integração intacta e marca `needs_decision` — provado por testes em `loops::campaign`.
- [ ] DAG com 4 tickets (`01`, `02` paralelos → `03` bloqueado por ambos → `04` integração) respeita `max_parallel`, evita rodar dois tickets com `files:` sobrepostos simultaneamente, só dispara `04` após `03` mergeado e emite resumo agregado — provado por testes em `loops::campaign`.
- [ ] Falha `infra` durante campanha pausa sem reprovar tickets e retoma a partir da tabela `campaigns` em `orch.db` — provado por teste em `loops::campaign` e `orch::store`.

## Verification
`cargo test --lib loops::campaign && cargo test --lib loops::config && cargo test --lib orch::store`
