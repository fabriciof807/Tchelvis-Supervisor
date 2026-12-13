---
id: "11"
title: "Gate [[gate.smoke]] (cmd, start_cmd+health_cmd, display virtual)"
status: merged
blocked_by: ["10"]
files: ["src/loops/smoke.rs", "src/loops/mod.rs", "src/loops/workflow.rs", "src/loops/models.rs", "src/loops/preflight.rs", "src/loops/agy_notice.rs", "src/loops/config.rs", "src/loops/sandbox.rs", "src/loops/engine.rs", "src/loops/report.rs", "src/loops/cli.rs", "src/loops/campaign_cli.rs", "src/doctor.rs"]
workflow: worker-reviewer
gate_cmds: ["cargo test --lib loops::smoke", "cargo test --lib loops::workflow", "cargo test --lib loops::sandbox", "cargo test --lib loops::engine", "cargo test --lib doctor"]
domain: []
run_id: 20261211-194251-1e66
---
## Goal
Implementar o gate `[[gate.smoke]]` com execução real do artefato nos dois modos mutuamente exclusivos (`cmd` único ou serviço `start_cmd` + `health_cmd` com teardown garantido), checagem de `fail_on_stderr`, `scope`, display virtual (`display = "virtual"`) no `bwrap` e diagnóstico de capacidades em `loop check` e `tchelvis doctor`.

## From the spec
Fonte: `docs/superpowers/specs/2026-12-11-loop-reliability-campaigns-design.md` (§ Onda 3 — 3.2).
- Esquema `[[gate.smoke]]` (em loop TOML / `.loops/config.toml`):
  - Campos comuns: `name`, `timeout` (ex.: `"2m"`), `display` (`"none"` padrão | `"virtual"`), `expect_exit` (padrão `0`), `fail_on_stderr = [...]`, `scope` (`"every_ticket"` padrão | `"integration_only"`).
  - Modos mutuamente exclusivos (erro de validação no parse/`loop check` se misturar ou omitir metade do par):
    1. `cmd = "..."` (comando único).
    2. `start_cmd = "..."` + `health_cmd = "..."`, com `ready_timeout` (padrão `"30s"`) e `health_interval` (padrão `"500ms"`).
- Semântica de avaliação (`src/loops/smoke.rs`):
  - Modo `cmd`: passa apenas se `exit_code == expect_exit`, dentro de `timeout`, e `stderr` não casar com nenhum padrão de `fail_on_stderr`.
  - Modo `start_cmd` + `health_cmd`: inicia `start_cmd` em grupo de processos próprio (`setpgid`) dentro do sandbox, sonda `health_cmd` a cada `health_interval` até `ready_timeout` (respeitando `timeout`), falha imediatamente se `start_cmd` sair antes de ficar saudável, e valida `expect_exit` + `fail_on_stderr` em ambos os logs.
  - **Teardown garantido:** ao terminar (sucesso, falha, timeout ou cancelamento), envia `SIGTERM` ao grupo de processos de `start_cmd` com grace period e `SIGKILL` se persistir, garantindo zero processos/portas órfãs.
  - Captura `stdout` e `stderr` (sanitizados/redigidos, respeitando limite de bytes) como artefato `.tchelvis-loop/out/smoke-<name>.log` e referencia no `report.md`.
- Display virtual (`display = "virtual"`):
  - Detecta capacidades do host (`xvfb-run` ou compositor headless Wayland + Mesa software `LIBGL_ALWAYS_SOFTWARE=1` / `VK_ICD_FILENAMES` lavapipe quando instalado), expõe o mínimo necessário dentro do `bwrap` e encerra o display virtual ao fim do comando sem deixar `Xvfb` órfão.
  - `tchelvis loop check` e `tchelvis doctor` verificam essas dependências e reportam diagnóstico acionável quando ausentes.
- `scope = "integration_only"`: pulado com registro `SKIPPED (integration_only)` em tickets comuns; executado automaticamente no ticket de integração da campanha ou quando `--smoke` for passado a `tchelvis loop run`.

## Start here
- `src/loops/workflow.rs` — parse de estágios `command` e `checks`.
- `src/loops/sandbox.rs` — `BwrapSandbox::wrap_command` e `check`.
- `src/loops/engine.rs` — execução de estágios de gate e gravação de artefatos em `.tchelvis-loop/out/`.
- `src/loops/cli.rs` — `LoopCommands::Run` (`--smoke`) e `LoopCommands::Check`.
- `src/doctor.rs` — checagens de ambiente do host.
- `src/loops/mod.rs` — registrar `pub mod smoke;`.

## Out of scope
- Empacotar Xvfb/Wayland/Mesa dentro do binário `tchelvis`.

## Acceptance criteria
- [ ] Parse valida exclusividade mútua entre `cmd` e `start_cmd`+`health_cmd`, rejeitando combinação inválida ou metade do par — provado por testes em `loops::smoke` e `loops::workflow`.
- [ ] Comando com exit code `0` que escreve `"panicked"` no `stderr` falha o gate `smoke` quando `"panicked"` está em `fail_on_stderr`, gravando artefato sanitizado — provado por teste em `loops::smoke`.
- [ ] Serviço fake via `start_cmd` + `health_cmd` que demora ~300 ms para responder passa no `health_cmd` e tem todo o grupo de processos encerrado após o check; queda prematura ou estouro de `ready_timeout` falha sem processos órfãos — provado por testes determinísticos em `loops::smoke`.
- [ ] `scope = "integration_only"` é pulado em run comum e executado com `--smoke` ou ticket de integração — provado por teste em `loops::engine`.
- [ ] Teste de `display = "virtual"` valida execução com `$DISPLAY` sem tela física (sem `Xvfb` órfão) quando `xvfb-run` existe no host, ou reporta explicitamente `"not run"` se ausente; `doctor` e `loop check` diagnosticam dependência ausente — provado por testes em `loops::smoke`, `loops::sandbox` e `doctor`.

## Verification
`cargo test --lib loops::smoke && cargo test --lib loops::workflow && cargo test --lib loops::sandbox && cargo test --lib loops::engine && cargo test --lib loops::cli && cargo test --lib doctor`
