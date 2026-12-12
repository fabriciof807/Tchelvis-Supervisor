---
id: "07"
title: "Classificador infra, latch PAUSED, preflight de onda e resume --all-paused"
status: merged
blocked_by: ["06"]
files: ["src/loops/infra.rs", "src/loops/mod.rs", "src/loops/engine.rs", "src/loops/cli.rs", "src/loops/disk.rs", "src/orch/store.rs", "tests/loop_integration.rs"]
workflow: worker-reviewer
gate_cmds: ["cargo test --lib loops::infra", "cargo test --lib loops::engine", "cargo test --lib loops::cli", "cargo test --lib orch::store"]
domain: []
run_id: 20261211-172138-914e
---
## Goal
Fazer falhas de infraestrutura pausarem a run (`PAUSED` + `failure_kind = infra`) e suspenderem novos despachos via latch em `orch.db` sem reprovar o ticket, adicionando checagem prévia de disco/auth/sandbox e retomada em lote com `tchelvis loop resume --all-paused`.

## From the spec
Fonte: `docs/superpowers/specs/2026-12-11-loop-reliability-campaigns-design.md` (§ Onda 2 — 2.1).
- Classificador único em `src/loops/infra.rs` (unificando sinais já usados pelo trigger de `fallback`):
  - auth revogada/expirada do provedor, `ENOSPC`/disco baixo (`DISK_LOW`), falha de montagem/execução do `bwrap`/sandbox, rede indisponível em etapa LLM.
- Reação na run quando ocorrer `infra` sem fallback aplicável (ou em erro local de disco/sandbox):
  - encerra em `RunStatus::Paused` com `failure_kind = FailureKind::Infra`;
  - preserva workspace, branch parcial e caches;
  - não marca o ticket vinculado como `failed` (mantém status pausado/retomável sem gastar retry nem virar `ESCALATE`).
- Latch de pausa de fila em `orch.db`:
  - Nova tabela `infra_pauses(scope TEXT PRIMARY KEY, reason TEXT NOT NULL, provider TEXT, paused_at_ms INTEGER NOT NULL, sample_run_id TEXT)` (`scope = "global"` para disco/sandbox/rede ou `"provider:<nome>"` para auth/quota de provedor).
  - Enquanto pausa estiver ativa no escopo aplicável, `loop run` recusa iniciar novas runs imediatamente exibindo a causa e `tchelvis loop resume --all-paused`.
  - Notifica o coordenador uma única vez de forma agregada quando o latch é acionado.
- Checagem prévia (preflight de despacho/onda):
  - espaço livre estimado: `max(min_free_disk_bytes, media_disco_por_run * paralelismo_previsto)` (com fallback conservador sem histórico);
  - credenciais válidas por provedor em uso;
  - sanidade resolvida do sandbox.
- `tchelvis loop resume --all-paused`:
  - executa a checagem prévia; se verde, limpa os latches resolvidos em `infra_pauses` e retoma as runs `PAUSED` elegíveis.

## Start here
- `src/loops/engine.rs` — heurísticas atuais de fallback por erro de infra/auth/quota e tratamento de `DiskLowError`.
- `src/loops/cli.rs` — `LoopCommands::Resume`, `record_ticket_final`, preflight em `cmd_run`.
- `src/orch/store.rs` — `init_schema` e notificações de loop.
- `src/loops/mod.rs` — registrar `pub mod infra;`.

## Out of scope
- Despachante de campanha e `auto_merge` (tickets `08` e `09`).

## Acceptance criteria
- [ ] Simular erro de auth sem fallback ou `ENOSPC` coloca a run em `PAUSED` (`failure_kind = infra`), preserva o workspace, não marca o ticket como `failed` e grava latch em `infra_pauses` — provado por testes em `loops::infra`, `loops::engine` e `orch::store`.
- [ ] Novo `loop run` no mesmo escopo pausado é recusado imediatamente apontando `tchelvis loop resume --all-paused` sem criar workspace nem gastar tokens — provado por teste em `loops::cli`.
- [ ] Checagem prévia estima disco para `N` runs paralelas e bloqueia despacho quando o espaço livre é insuficiente — provado por teste unitário em `loops::infra`.
- [ ] `tchelvis loop resume --all-paused` limpa o latch após preflight bem-sucedido e retoma as runs `PAUSED` — provado por teste em `loops::cli`.

## Verification
`cargo test --lib loops::infra && cargo test --lib orch::store && cargo test --lib loops::engine && cargo test --lib loops::cli`
