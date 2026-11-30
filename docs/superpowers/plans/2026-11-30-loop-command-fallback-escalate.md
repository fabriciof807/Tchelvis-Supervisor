# Plano de Implementação — Etapa `command`, `fallback`, `escalate` e `timeout_secs`

**Spec:** `docs/superpowers/specs/2026-11-30-loop-command-fallback-escalate-design.md`  
**Worktree:** `.work/worktrees/loop-123` (branch `feat/loop-command-fallback-escalate`)

## Lote 1 — Schema, Config, Resolução de Modelos e Confirmação (Worker 1)

**Arquivos:** `src/loops/workflow.rs`, `src/loops/config.rs`, `src/loops/models.rs` (+ literais mínimos de compilação em `adapters.rs`, `preflight.rs`, `engine.rs`, `cli.rs`).

1. **`workflow.rs`:**
   - Definir `ModelChoice`, `parse_model_choice(raw: &str)` e `CycleEscalation { from_cycle: u32, choice: ModelChoice }`.
   - Desserializar `RoleDefault.fallback` (strings `"provider[:model]"`) e `RoleDefault.escalate` (`{ from_cycle, use }`) compatíveis com TOML e JSON.
   - Alterar `Stage.provider` e `Execution`-compatibilidade: `Stage.provider: Option<Provider>`, adicionar `command: Option<String>`, `timeout_secs: Option<u64>`, `on_fail: Option<String>`, `fallback: Vec<ModelChoice>`, `escalate: Vec<CycleEscalation>`.
   - Atualizar `STAGE_KEYS` e `parse_workflow_inner`: validar etapa `command` vs etapa LLM, `on_pass`/`on_fail`, reachability, cycle detection (ignorando `on_retry` e `on_fail`), `timeout_secs`, `fallback` (`<= 5`), `escalate` (`from_cycle in 2..=20`, único, ordenado).
   - Testes TDD cobrindo todas as regras válidas e inválidas.
2. **`config.rs`:**
   - Validar `fallback` e `escalate` em `[defaults.<role>]` (incluindo `validate_pi_model` e limites).
   - Testes TDD em `config.rs`.
3. **`models.rs`:**
   - Re-exportar `ModelChoice`, `CycleEscalation`, `parse_model_choice` de `workflow.rs`.
   - Estender `[stages.<wf>.<stage>]` e `[defaults.<role>]` em `ProjectModels` para aceitar `fallback` e `escalate`.
   - Atualizar `StageResolution` e `resolve_workflow`: suportar etapa `command`, rejeitar `--use` em etapa `command`, aplicar precedência de `fallback` e `escalate`, limpar ambos quando `--use` é usado.
   - Atualizar `repo_choices_digest`: incluir primários do repo, `fallback` do repo, `escalate` do repo e `command` de workflows do repo.
   - Testes TDD em `models.rs`.

**Verificação Lote 1:** `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --locked`.

---

## Lote 2 — Sandbox, Estado, Motor e Relatório (Worker 2)

**Arquivos:** `src/loops/sandbox.rs`, `src/loops/state.rs`, `src/loops/engine.rs`, `src/loops/report.rs` (+ literais mínimos em `src/daemon.rs` e `src/loops/cli.rs`).

1. **`sandbox.rs`:**
   - Implementar `wrap_for_command(sandbox, command, workspace)` usando `sandbox.wrap(&["/bin/sh", "-c", command], workspace)` e removendo `OPENCODE_API_KEY`.
   - Teste garantindo ausência de credenciais LLM no comando gerado para `BwrapSandbox`.
2. **`state.rs`:**
   - `Execution.provider: Option<Provider>`, `ActiveStage.provider: Option<Provider>`.
   - Novos campos opcionais em `Execution`: `command`, `fallback_from`, `escalated_from_cycle`.
   - Atualizar `loop_progress_from_state` para emitir `"command"` quando `provider` for `None`.
   - Teste de retrocompatibilidade carregando `state.json` legado.
3. **`engine.rs`:**
   - Atualizar `StageRequest` para carregar `choice: Option<&ModelChoice>` e `command: Option<&str>` (ou resolver a partir de `req.stage` + overrides).
   - Timeout efetivo por etapa: `stage.timeout_secs.unwrap_or(workflow.stage_timeout_secs)`.
   - Executar etapa `command` via `wrap_for_command` (sem `EventParser`, `stall = timeout`, `tool_stall = timeout`), captura e truncagem UTF-8 segura (`64 KiB` = 8 KiB head + aviso + 56 KiB tail) com redação de segredos, verificação de `edits = false`, transições `on_pass` / `on_fail` / `ESCALATE`.
   - Seleção de `escalate` por ciclo e loop de tentativas `fallback` com `failed_models_in_run`, restauração de workspace em `edits = true`, atualização de `ActiveStage` e `EvidenceRecorder`.
   - Testes unitários completos para `command`, `fallback`, `escalate` e interações.
4. **`report.rs`:**
   - `artifact_names`: incluir `.md`, `.log`, `.txt` (exceto `report.md`).
   - `## Linha do tempo` suportando etapas `command`.
   - Nova seção `## Trocas de modelo` para `fallback` e `escalate`.
   - Testes unitários de renderização.

**Verificação Lote 2:** `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --locked`.

---

## Lote 3 — Preflight, CLI, Testes de Integração e Changelog (Worker 3)

**Arquivos:** `src/loops/preflight.rs`, `src/loops/cli.rs`, `tests/loop_integration.rs`, `CHANGELOG.md`.

1. **`preflight.rs`:**
   - Separar alvos obrigatórios (primários + `escalate`) de alvos de reserva (`fallback_only`), ignorando etapas `command`.
   - Testes unitários.
2. **`cli.rs`:**
   - `load_roles_for_workflow`: ignorar etapas `command`.
   - `opencode_key_for`, `pi_run_gate`, `pi_check_notes`: incluir providers de `fallback` e `escalate`.
   - `cmd_models`, `cmd_models confirm`, `cmd_check` e `cmd_run`: exibir etapas `command`, `fallback` e `escalate`; nível 1 para todos (aviso em falha de fallback); nível 2/3 no `run` para obrigatórios, `--live` no `check` para todos.
3. **`tests/loop_integration.rs`:**
   - Testes E2E: (1) etapa `command` falha c1 (`gate.log` entregue ao worker em c2) e passa c2; (2) confirmação obrigatória para etapa `command` do repo e invalidação ao alterar comando; (3) fallback automático em erro de cota/auth do revisor; (4) escada `escalate` trocando modelo no ciclo 2.
4. **`CHANGELOG.md`:**
   - Registrar novidades na seção `Unreleased`.

**Verificação Lote 3:** `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --locked`.
