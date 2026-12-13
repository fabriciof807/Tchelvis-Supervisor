---
id: "05"
title: "Modo --interactive em loop run/resume com aviso proativo de tempo"
status: merged
blocked_by: ["01", "03", "04"]
files: ["src/loops/engine.rs", "src/loops/cli.rs", "src/loops/sandbox.rs", "src/loops/interactive.rs", "src/loops/process.rs", "src/loops/config.rs"]
workflow: worker-reviewer
gate_cmds: ["cargo test --lib loops::interactive", "cargo test --lib loops::engine", "cargo test --lib loops::cli", "cargo test --lib loops::sandbox"]
domain: []
run_id: 20261211-155901-eb2c
---
## Goal
Integrar o modo `--interactive` em `tchelvis loop run`, `tchelvis loop resume` e `tchelvis loop check`, conectando `InteractiveSession` dentro do sandbox (`bwrap`) com envio proativo do aviso de tempo restante (`warn_before_timeout`) e repasse do `expected_build` do ticket ao motor.

## From the spec
Fonte: `docs/superpowers/specs/2026-12-11-loop-reliability-campaigns-design.md` (§ Onda 1 — 1.3).
- `tchelvis loop run` e `tchelvis loop resume` ganham flag `--interactive` (ou `--mode headless|interactive`, padrão `headless`).
- No modo `headless` (padrão), o comportamento permanece idêntico ao atual, informando o orçamento da etapa no prompt inicial.
- No modo `--interactive`:
  - O motor executa estágios LLM usando `InteractiveSession` (ticket `04`) envolto no sandbox (`bwrap` com `stdin`/`stdout` abertos em pipe, sem PTY), preservando isolamento, coleta de `Usage`/`ToolView`, detecção `/proc`, `--detach` e `.tchelvis-loop/{in,out}`.
  - Quando restar `warn_before_timeout` (padrão `"5m"`, configurável) para o limite efetivo da etapa, envia uma única vez via `send_message`: *"Faltam <N> min para o limite da etapa: salve o progresso, evite novos rebuilds completos e rode apenas os testes direcionados"*.
  - `tchelvis loop check` (e o preflight de `loop run --interactive`) valida que o CLI instalado suporta o modo estruturado correspondente antes de gastar tokens.
- `loop run --ticket <id>` repassa `expected_build` do ticket (parseado no ticket `03`) para `EngineConfig`/`FrozenRunConfig`.

## Start here
- `src/loops/interactive.rs` — `InteractiveSession`, `check_interactive_support`.
- `src/loops/engine.rs` — `EngineConfig`, `ProcessStageRunner`, `run_stage`.
- `src/loops/cli.rs` — `LoopCommands::Run`, `LoopCommands::Resume`, `LoopCommands::Check`, `FrozenRunConfig`.
- `src/loops/sandbox.rs` — `BwrapSandbox::wrap` e suporte a `stdin` aberto em modo interativo.

## Out of scope
- Persistir `execution_mode` no `orch.db` (ticket `06`).
- Qualquer fallback de PTY.

## Acceptance criteria
- [ ] `tchelvis loop run` sem `--interactive` executa exatamente em modo headless e preserva todos os testes existentes de `loops::engine` e `loops::cli` — provado por `cargo test --lib loops::engine && cargo test --lib loops::cli`.
- [ ] Com `--interactive` e um adapter fake bidirecional, ao cruzar `warn_before_timeout`, o motor envia exatamente um aviso estruturado via `stdin`, coleta `Usage`/`running_tools` normalmente e finaliza no veredicto do estágio — provado por teste determinístico em `loops::engine`.
- [ ] `loop check` / `loop run --interactive` falha antes de gastar tokens se o CLI do provider não reportar suporte ao protocolo estruturado — provado por teste unitário em `loops::cli`.
- [ ] `loop run --ticket` aplica `expected_build` do ticket ao `tool_timeout_cap` efetivo em `FrozenRunConfig` — provado por teste unitário em `loops::cli`.

## Verification
`cargo test --lib loops::engine && cargo test --lib loops::cli && cargo test --lib loops::sandbox`
