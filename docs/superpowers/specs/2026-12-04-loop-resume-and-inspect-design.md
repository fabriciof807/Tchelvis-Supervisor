# Loop: retomada (`resume`), `--from-ref` e diagnóstico estruturado (`inspect --json` / `logs --json`)

**Data:** 2026-12-04. **Origem:** solicitação de feature para integração do `tchelvis loop` com interfaces gráficas/TUIs (ex.: Tchelvis Game Studio).

## Problema

Quando um loop encerra com `ESCALATE`, `ERROR`, `STALLED` ou `CANCELLED`, o motor já preserva os artefatos da execução (`state.json`, `frozen.json`, `review.md`, `logs/`, e a branch parcial `loop/<workflow>-<run_id>`), mas a CLI só permitia iniciar um `tchelvis loop run` novo a partir de `HEAD`. Além disso, `tchelvis loop logs` emitia apenas texto plano, dificultando o consumo estruturado de diagnósticos e caminhos de artefatos por GUIs/TUIs.

## Comportamento

### 1. `tchelvis loop run --from-ref <branch|commit>`

- Nova flag `--from-ref <REF>` em `tchelvis loop run` (mutuamente exclusiva com `--from-head`).
- Permite iniciar um novo loop usando qualquer commit ou branch local válido (por exemplo, `loop/<workflow>-<run_id>`) como `base_commit` no `GitWorkspace`, resolvido via `git rev-parse --verify <ref>^{commit}` (recusando refs vazios ou iniciados com `-`).
- Quando `--from-ref` é informado sem `--strict`, o dirty-tree check usa `DirtyTreeCheck::FromHead` para que mudanças locais não commitadas no working tree não bloqueiem a criação do workspace a partir da ref explícita. Com `--strict`, o working tree limpo continua exigido.

### 2. `tchelvis loop resume <run_id>`

Cria uma **nova execução imutável** (`new_run_id`, novo `run_dir`, nova branch `loop/<workflow>-<new_run_id>`, novo registro em `orch.db`) a partir do estado e dos commits salvos da execução anterior:

- **Validação da execução pai:**
  - Busca `<run_id>` em `orch.db` e recusa se a execução ainda estiver ativa (`is_active`).
  - Carrega `state.json` e `frozen.json` da execução pai.
  - Recusa execuções já finalizadas com `PASS` (orientando usar `tchelvis loop run --from-ref <branch>`).
- **Base Git:**
  - Se `parent_state.branch` existir e a ref `refs/heads/<branch>` existir no repositório, usa-a como `base_ref` (e preserva `parent_branch` caso o resume termine em estágio somente leitura sem novos commits).
  - Caso contrário, usa `parent_state.base_commit` (ou `parent_frozen.base_commit`, ou `HEAD`).
- **Configuração e sobrescrita (`--use`):**
  - Reaproveita `workflow`, `roles`, `input_prompt` e `model_sources` de `frozen.json`.
  - Aceita `--use etapa=cli[:modelo]` para sobrescrever CLI/modelo de estágios LLM (recusando estágios `command`).
  - Executa as mesmas validações de segurança e pré-teste do `loop run`: `auto_approve_in_sandbox`, `max_concurrent`, verificação de sandbox, `agy_gate`, `pi_run_gate` e pré-teste em 3 níveis.
- **Ponto de retomada e ciclos:**
  - `--from-stage <stage_id>` (opcional): retoma explicitamente a partir do estágio indicado (validado contra `workflow.stages`).
  - Sem `--from-stage`, detecta automaticamente a partir da última execução em `state.json`:
    - `RETRY` / `FAIL`: segue `on_retry` / `on_fail` e incrementa `current_cycle` (`parent_cycle + 1`).
    - `STALLED` / `TIMEOUT` / `MAX_DURATION` / `CANCELLED` / `ERROR` / `MALFORMED_VERDICT`: retoma no mesmo estágio e ciclo (`parent_cycle`).
    - `OK` / `PASS`: segue `next` / `on_pass` no mesmo ciclo.
    - Sem execuções registradas: inicia no primeiro estágio, ciclo `1`.
  - `--extra-cycles <N>` (conflita com `--max-cycles`): soma `N >= 1` ciclos ao limite anterior (respeitando o teto de 20 ciclos).
  - `--max-cycles <M>`: define explicitamente o novo limite (`1..=20`, `M >= start_cycle`).
  - Se nenhuma das duas flags for informada e `start_cycle > parent_state.max_cycles`, concede `+1` ciclo automaticamente (`start_cycle`, até o teto de 20).
- **Artefatos e orientação manual (`--note` / `--note-file`):**
  - Copia do `run_dir` pai os últimos artefatos de estágio declarados em `reads`/`writes` (exceto `input.md` e `current.diff`), sem seguir symlinks e respeitando `MAX_ARTIFACT_BYTES`.
  - Aceita `--note "<texto>"` ou `--note-file <path>` (mutuamente exclusivos).
  - Grava `resume.md` no novo `run_dir` com: `run_id` pai, status/ciclos/branch anteriores, `reason`, diagnóstico `StopDiagnostic` (se houver), nota manual do usuário e lista de artefatos preservados.
  - O motor inclui `resume.md` automaticamente em `.tchelvis-loop/in/` para estágios LLM sempre que `resume.md` existir no `run_dir`.
- **Execução destacada:**
  - Aceita `--detach` (retornando o `new_run_id` via Herdr, no mesmo padrão de `loop run --detach`) e `--verbose`.
- **Rastreabilidade:**
  - `RunState`, `ResultReceipt` e `report.md` registram o campo opcional `resumed_from` (compatível com `schema_version = 1` via `#[serde(default)]`).

### 3. Saída estruturada (`loop inspect --json` e `loop logs --json`)

- **`tchelvis loop inspect [run_id] [--json]`:**
  - Retorna resumo completo da execução: `run_id`, `workflow`, `status`, `current_cycle`, `max_cycles`, `sandbox`, `branch`, `base_commit`, `resumed_from`, `run_dir`, `reason`, `summary`, `last_stage`, `last_outcome`, `stop` (`StopDiagnostic`), `stop_hint`, `files`, `artifacts` (`name`, `path`, `bytes`), `logs` (`name`, `path`, `stage_id`, `cycle`, `bytes`), `report_path`, `executions_count` e `resumable`.
  - Sem `--json`, imprime resumo legível para humanos com motivo, dica de parada, contagem de artefatos e logs.
- **`tchelvis loop logs [run_id] [--stage <stage>] [--json]`:**
  - Sem `--json`, mantém exatamente o comportamento atual em texto plano.
  - Com `--json`, retorna JSON estruturado com `run_id`, `run_dir`, `status`, `reason`, `stop`, `stop_hint`, `stage_filter`, `artifacts` e `logs` filtrados.
  - Todos os campos textuais passam por sanitização e redação de segredos; symlinks em diretórios de run são ignorados.

## Fora do escopo

- Mutação in-place do `state.json` da execução pai (cada retomada gera um novo `run_id` imutável).
- Retomada automática em background sem intervenção do usuário ou da GUI.
