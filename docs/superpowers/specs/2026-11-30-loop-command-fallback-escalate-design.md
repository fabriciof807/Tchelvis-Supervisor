# Loop: etapa `command`, `fallback` por provider/modelo, escada `escalate` e `timeout_secs` por etapa

**Data:** 2026-11-30 · **Status:** aprovado para implementação (Fase B) · **Origem:** análise de 40 execuções reais de `fast-worker-reviewer` (`24/11` a `30/11/2026`). Estende `2026-11-23-loop-engine-design.md`.

## Problema

1. **Validação pesada fora do loop:** builds e suítes completas (ex.: 11 min) são caros para o worker/revisor rodarem a cada ciclo. Sem uma etapa determinística sem LLM, regressões só aparecem pós-`PASS`, exigindo outra rodada manual.
2. **Falhas de conta/cota perdem o ciclo:** erros de OAuth/cota (`OAuth token revoked`, limite de 5 h) encerravam a run em `ERROR` mesmo havendo outro provider/modelo disponível.
3. **Ciclos 2–3 repetem o mesmo modelo fraco:** após `RETRY`, manter o mesmo modelo barato produzia remendos estreitos e `ESCALATE` após 75–95 min; trocar para um modelo mais forte a partir do ciclo 2 resolve na primeira tentativa.
4. **Timeout único no workflow:** etapas com suíte pesada ou revisores lentos não podiam ter `timeout_secs` próprio.

## Objetivos e não objetivos

**Objetivos:**
- Etapa `command` determinística executada **dentro do sandbox** (sem credenciais de LLM), com confirmação explícita quando vier do repositório.
- `fallback` por etapa/role acionado **apenas** por falhas de infra/provider/cota/autenticação/travamento sem saída inicial (nunca por veredito ou violação de contrato).
- Escada `escalate` por ciclo (`from_cycle >= 2`), combinável com presets sem fixar modelo no workflow.
- `timeout_secs` opcional por etapa (LLM ou `command`).
- Retrocompatibilidade total com `state.json` e `frozen.json` existentes.

**Não objetivos:** `VERDICT: PASS_WITH_NOTES`, `--attach`, `loop resume` / `--continue`, `startup_stall_secs`, `loop stats`, `.loops/` compartilhado entre worktrees (ficam nos próximos lotes da Fase B).

---

## 1. Etapa `command` determinística (sem LLM)

### Schema TOML (`[[stages]]`)

```toml
[[stages]]
id = "gate"
command = "game/tools/validate.sh"
timeout_secs = 1500      # opcional (1..=604800); padrão = workflow.stage_timeout_secs
writes = "gate.log"      # opcional; captura saída sanitizada/truncada para run_dir/<writes> e c<N>-<writes>
edits = false            # opcional; padrão false
on_pass = "done"         # obrigatório (exit 0): stage_id ou "done"
on_fail = "implement"    # obrigatório (exit != 0): stage_id (nunca "done")
```

- `timeout_secs` (`1..=604800`) é aceito em **qualquer** etapa (`command` ou LLM). Quando ausente, usa `workflow.stage_timeout_secs`.

### Validação estática (`workflow.rs`)

- Novas chaves permitidas em `STAGE_KEYS`: `"command"`, `"timeout_secs"`, `"on_fail"`, `"fallback"`, `"escalate"`.
- Em etapa com `command`:
  - `command` deve ser string não vazia, sem `\0`, com até `4096` bytes (`MAX_COMMAND_BYTES`).
  - Chaves proibidas junto com `command`: `role`, `provider`, `model`, `reads`, `verdict_gate`, `next`, `on_retry`, `fallback`, `escalate`.
  - Obrigatórias: `on_pass` (`stage_id` válido ou `"done"`) e `on_fail` (`stage_id` válido, nunca `"done"`).
  - Opcionais: `writes`, `edits` (padrão `false`), `timeout_secs`.
- Em etapa sem `command` (LLM):
  - `role` obrigatório; `on_fail` proibido.
- **Grafo e ciclos:**
  - `on_pass` de `command` pode ir para `"done"` (assim como `on_pass` de `verdict_gate`).
  - Alcance a partir da etapa inicial e alcance reverso até `"done"` seguem `next`, `on_pass`, `on_retry` e `on_fail`.
  - Detecção de ciclos sem contagem ignora `on_retry` **e** `on_fail` (ambos contam ciclo).
  - `produced_writes` inclui `writes` de etapas `command`, permitindo que etapas LLM listem `"gate.log"` em `reads`.

### Representação de `Provider` e estado

- O enum `Provider` continua exclusivo para CLIs LLM (`claude`, `agy`, `opencode`, `pi`).
- `Stage.provider`, `Execution.provider` e `ActiveStage.provider` passam a `Option<Provider>` (com `#[serde(default, skip_serializing_if = "Option::is_none")]`).
- Novos campos opcionais em `Execution` (`#[serde(default, skip_serializing_if = "Option::is_none")]`):
  - `command: Option<String>`
  - `fallback_from: Option<String>`
  - `escalated_from_cycle: Option<u32>`
- `loop_progress_from_state`: quando `ActiveStage.provider` é `None`, emite `role: Some(stage_id)` e `provider: Some("command".to_string())`, exibindo `gate: command · 1/3` no card da Fleet.

### Segurança, confirmação e execução

- **Sandbox sem credenciais (`sandbox.rs`):** `wrap_for_command(sandbox, command, workspace)` chama `sandbox.wrap(&["/bin/sh", "-c", command], workspace)` e remove `OPENCODE_API_KEY` do ambiente. Como `argv[0]` é `/bin/sh`, nenhuma credencial de LLM (`.claude/.credentials.json`, `antigravity-oauth-token`, `.pi/agent/auth.json`) é montada no `bwrap`.
- **Confirmação obrigatória (`models.rs`):** quando o workflow vem do repositório (`WorkflowOrigin::Repo`), toda etapa `command` marca `needs_confirmation() == true` e seu comando exato entra em `repo_choices_digest`. Alterar `command` invalida a confirmação anterior. `loop models <wf>` e `loop models confirm <wf>` exibem a etapa e o comando.
- **CLI (`cli.rs`, `preflight.rs`):**
  - `load_roles_for_workflow` e `probe_targets` ignoram etapas `command`.
  - `--use <etapa>=...` em etapa `command` retorna erro de uso claro.
- **Limites no motor (`engine.rs`):** etapa `command` roda com `stall = effective_timeout` e `tool_stall = effective_timeout` (não é cortada por `stall_secs` de LLM durante suíte muda), respeitando `timeout_secs`, `max_duration_secs` e `cancel`.
- **Desfechos:**
  - `Exited(0)`: verifica `edits = false` (reverte e falha com `ERROR` se violado); grava `writes` se definido; registra `Execution` com `outcome = "PASS"`, `verdict = None`, `command = Some(...)`; transita para `on_pass` (`"done"` encerra `RunStatus::Pass`).
  - `Exited(code)` (`code != 0`): verifica `edits = false` (reverte e falha com `ERROR` se violado); grava `writes` se definido; registra `Execution` com `outcome = "FAIL"`, `error = Some("comando retornou código {code}")`; se `current_cycle >= max_cycles` encerra em `RunStatus::Escalate` (resumo = última linha não vazia do log); senão incrementa `current_cycle` e vai para `on_fail`.
  - `TimedOut` → `ESCALATE` (`STAGE_TIMEOUT` ou `MAX_DURATION`); `Cancelled` → `CANCELLED`; `Signaled` → `ERROR`.
- **Captura de `writes`:** lê o arquivo de log da execução (`log_path`), aplica `redact_loop_text(..., extra_secrets)` e, se ultrapassar `65_536` bytes (`MAX_COMMAND_ARTIFACT_BYTES`), trunca mantendo 8 KiB iniciais + marcador `\n[... tchelvis: saída truncada; log completo em <log_rel> ...]\n` + 56 KiB finais em fronteira UTF-8 válida, gravando em `run_dir/<writes>` e `run_dir/c<N>-<writes>`.
- **Relatório (`report.rs`):** `artifact_names` inclui `.md`, `.log` e `.txt` (exceto `report.md`), preservando deduplicação por ciclo. `## Linha do tempo` mostra `command` na coluna Provider e o comando sanitizado/truncado na coluna Modelo.

---

## 2. `fallback` por provider/modelo

### Schema e precedência

Aceito em:
- `[defaults.<role>]` em `~/.config/tchelvis/loops.toml`
- `[defaults.<role>]` e `[stages.<workflow>.<stage>]` em `.loops/models.toml`
- `[[stages]]` no workflow TOML (apenas quando `provider` também estiver definido na etapa)

Formato: array de até 5 strings (`MAX_FALLBACKS = 5`) no formato `"<provider>"` ou `"<provider>:<model>"` (validado com `validate_model_name` e `validate_pi_model`).

Precedência: acompanha os 5 níveis do modelo primário; `--use <etapa>=...` limpa `fallback` daquela etapa nesta run. Qualquer `fallback` vindo do repositório entra em `repo_choices_digest`.

### Acionamento e isolamento em runtime (`engine.rs`)

- Aciona o próximo candidato da lista `[modelo_efetivo_do_ciclo] + stage.fallback` (deduplicada, preservando ordem) quando uma etapa LLM falha com:
  - `StageOutcome::NonZeroExit(_)`
  - `StageOutcome::Ok` com `result.error.is_some()`
  - `StageOutcome::Error`
  - `StageOutcome::Signaled(_)`
  - `StageOutcome::Stalled` **somente** quando `result.stop.as_ref().is_some_and(|s| s.last_output_at_ms.is_none())` (travou sem emitir nenhuma saída desde o início).
- **Nunca** aciona em: `PASS`, `RETRY`, `MALFORMED_VERDICT`, artefato `writes` ausente/inválido, violação de `edits = false`, `Cancelled`, `TimedOut`, `Stalled` após emitir saída (`last_output_at_ms.is_some()`), nem erro interno do motor/git.
- **Restauração antes do reserva:** se `stage.edits == true` e a tentativa falha alterou o workspace (`snapshot != prev_tree`), o motor restaura `prev_tree` antes de rodar o fallback.
- **Memória na run (`failed_models_in_run`):** candidato que falhou por erro de infra/conta/cota é marcado e pulado nos próximos ciclos da mesma run enquanto houver outro candidato disponível.
- **Evidência e registro:** `rec.discard` no candidato que falhou, `rec.record` no que teve sucesso; cada tentativa gera sua linha em `state.executions` (a reserva preenche `fallback_from = Some("<cli>:<modelo>")`). `ActiveStage` atualiza `provider` a cada tentativa.

### Preflight

- `opencode_key_for` e `pi_run_gate` inspecionam também providers de `fallback` (e `escalate`).
- Nível 1 (free check, 0 tokens): roda para todos os providers (primários + `escalate` + `fallback`). Falha em um `fallback` emite aviso em `stderr`, sem bloquear `loop run` se o primário estiver válido.
- Nível 2/3 no `loop run`: testa primários e `escalate`; **não** bloqueia nem gasta probe pago em `fallback`. Em `loop check --live`, testa todos (incluindo `fallback`).

---

## 3. Escada de modelos por ciclo (`escalate`)

### Schema e validação

Aceito em:
- `[[stages]]` no workflow TOML (**mesmo** quando `provider` não está fixado na etapa, para funcionar com presets e defaults)
- `[stages.<workflow>.<stage>]` em `.loops/models.toml`
- `[defaults.<role>]` em `.loops/models.toml` e `~/.config/tchelvis/loops.toml`

```toml
escalate = [
  { from_cycle = 2, use = "agy:gemini-4-hydrogen-medium" },
  { from_cycle = 3, use = "claude:claude-sonnet-5-5" },
]
```

- `from_cycle` inteiro em `2..=20` (`from_cycle < 2` é erro). Sem `from_cycle` duplicado.
- `use` validado por `parse_model_choice` (`validate_model_name` + `validate_pi_model`).
- Ordenado por `from_cycle` crescente.
- Precedência: `--use` (desliga `escalate` nesta run) > `.loops/models.toml` etapa > workflow TOML etapa > `.loops/models.toml` default > `loops.toml` default (nível vencedor por lista não vazia). Entradas vindas do repositório entram em `repo_choices_digest`.

### Seleção em runtime e preflight

- No ciclo `current_cycle`, seleciona a regra com o maior `from_cycle <= current_cycle`.
- Quando aplicada, substitui o modelo primário daquele ciclo e grava `escalated_from_cycle = Some(from_cycle)` em `Execution`.
- O modelo escalado compõe a cabeça da lista de candidatos `[modelo_efetivo_do_ciclo] + stage.fallback`.
- No preflight de `loop run` e `loop check`, modelos de `escalate` são tratados como obrigatórios (nível 1 + nível 2/3).
- `report.md` adiciona a seção `## Trocas de modelo` sempre que houver qualquer execução com `fallback_from` ou `escalated_from_cycle`.
