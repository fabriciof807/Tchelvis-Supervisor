# Loop: guardrails anti-estagnação (`NO_PROGRESS`), orçamentos (`max_turns`/`max_tokens`/`max_cost_usd`) e `cycle.diff`

**Data:** 2026-12-19 · **Status:** aprovado · **Origem:** estende `2026-12-11-loop-reliability-campaigns-design.md` e `2026-12-15-loop-efficiency-design.md`.

---

## 1. Intenção e motivação (o porquê)

Com `tchelvis campaign` executando ondas paralelas de tickets e `escalate` trocando para modelos mais caros a partir do ciclo 2, dois riscos concentram desperdício de créditos e tempo:

1. **Estagnação pós-`RETRY` e oscilação de árvores:** `engine.rs:4224` (`repeated_root_cause`) já interrompe duas falhas idênticas consecutivas do `gate`, mas quando o `worker` (`edits = true`) sai de um `VERDICT: RETRY` ou de uma falha do `gate` sem alterar a árvore (`post_tree == pre_tree`) ou volta exatamente a uma árvore já reprovada (`A -> B -> A`), o loop continua queimando os ciclos restantes e escalando modelos sem convergência.
2. **Ausência de teto de consumo (`turns`, `tokens`, `cost_usd`):** `state.rs` já registra `turns`, `input_tokens`, `output_tokens` e `cost_usd` por etapa, mas não há limite configurável por stage, por workflow ou na linha de comando (`loop run`) capaz de interromper uma sessão `--interactive` descontrolada ou um loop longo antes de estourar o orçamento.

*(Nota sobre `cycle.diff`: a spec `2026-12-15-loop-efficiency-design.md` (§2) manteve `current.diff` `-U8` + `c<k>-review.md` para reviewers `diff_only` para não ocultar regressões líquidas entre ciclos. Portanto, `cycle.diff` entra apenas como artefato somente-leitura opt-in em `stage.reads` para etapas com tools.)*

---

## 2. Objetivos, não objetivos e anti-objetivos

### Objetivos
1. **Taxonomia `FailureKind::{NoProgress, BudgetExceeded}`:** encerrar estagnação e estouro de orçamento com `RunStatus::Escalate` (código de saída `3`), persistidos em `state.json`, `orch.db`, `report.md`, `inspect` e `loop stats`.
2. **Curto-circuito `NO_PROGRESS`:** detectar após etapa `edits = true` tanto `post_tree == pre_tree` após `RETRY`/`gate` falho quanto retorno a qualquer árvore em `rejected_trees` (propagado também via `FrozenRunConfig` no `loop resume`).
3. **`cycle.diff` opt-in para etapas com tools:** gerar o diff incremental `cycle_start_tree..current_tree` (com filtro `is_noisy_diff_path`) sob demanda quando `"cycle.diff"` constar em `stage.reads` de etapa com `diff_only == false`.
4. **Orçamentos por stage, por workflow e via CLI:** suportar `max_turns`, `max_tokens` (`input_tokens + output_tokens`) e `max_cost_usd` com checagem pré-stage, corte **mid-turn em `--interactive`** e checagem pós-stage em one-shot, além de aviso em `loop check` quando `max_cost_usd` incide sobre provider sem telemetria USD (`Provider::Agy`).

### Não objetivos
- Substituir `current.diff` por `cycle.diff` em etapas `diff_only = true`.
- Estimar custo USD sintético por tabela hardcoded para providers que não reportam `cost_usd`.

### Anti-objetivos (o que caracteriza falha mesmo se "funcionar")
- Permitir que `FailureKind::BudgetExceeded` conte como falha do modelo e dispare `auto_demote` em `routing.rs`.
- Converter `no_progress` ou `budget_exceeded` em `RunStatus::Paused` ou abrir latch de infraestrutura.
- Quebrar leitura de `state.json` (`LOOP_STATE_SCHEMA_VERSION = 1`) ou `frozen.json` existentes.

---

## 3. Restrições e invariantes

1. **Retrocompatibilidade total:** novos campos em `Workflow`, `Stage`, `UnresolvedWorkflow`, `UnresolvedStage` e `FrozenRunConfig` devem usar `#[serde(default)]`. `LOOP_STATE_SCHEMA_VERSION` permanece `1`.
2. **Paridade de registro:** `max_turns`, `max_tokens` e `max_cost_usd` devem constar em `WORKFLOW_KEYS` e `STAGE_KEYS` (`src/loops/workflow.rs`) e ser preservados nos dois ramos de `models::resolve_workflow` (`src/loops/models.rs`), atualizando literais de teste em `src/loops/{agy_notice,adapters,cli,preflight,workflow,models}.rs`.
3. **Troca segura em `.tchelvis-loop/in/`:** a gravação de `.tchelvis-loop/in/cycle.diff` deve usar `prepare_exchange` (`O_NOFOLLOW`).

---

## 4. Abordagens consideradas

1. **Abordagem 1 — Guardrails no `Engine` + corte mid-turn em `--interactive` + `cycle.diff` opt-in *(escolhida)*:**
   - Reaproveita `Usage` já coletado por `state.rs` e `InteractiveSession`, corta sessões `--interactive` no momento em que o turno excede o orçamento e preserva a decisão de `2026-12-15` no reviewer `diff_only`.
   - *Trade-off:* mínimo acoplamento com providers e proteção real contra estouros intra-etapa.
2. **Abordagem 2 — Checar budgets apenas após o término da etapa (pós-stage):**
   - Descartada porque deixa uma única sessão `--interactive` gastar dezenas de turnos antes de o motor perceber o estouro.
3. **Abordagem 3 — Trocar `current.diff` por `cycle.diff` também em `diff_only = true`:**
   - Descartada porque contradiz `2026-12-15-loop-efficiency-design.md` (§2) e pode ocultar regressões líquidas entre ciclos.

---

## 5. Desenho detalhado

### 5.1 `FailureKind::{NoProgress, BudgetExceeded}` (`src/loops/state.rs`, `src/loops/routing.rs`, `src/loops/report.rs`, `src/loops/usage_report.rs`)
- **`src/loops/state.rs`:**
  - Adicionar `FailureKind::NoProgress` (`as_str() => "no_progress"`) e `FailureKind::BudgetExceeded` (`as_str() => "budget_exceeded"`).
  - Expor `pub fn from_db_str(raw: &str) -> Option<Self>` para centralizar o parse usado em `routing.rs` e `cli.rs:6925`.
  - Novos valores de `Execution.outcome`: `"NO_PROGRESS"` e `"BUDGET_EXCEEDED"`.
- **`src/loops/routing.rs`:**
  - `failure_kind_for_execution`: `"NO_PROGRESS" => Some(FailureKind::NoProgress)`, `"BUDGET_EXCEEDED" => Some(FailureKind::BudgetExceeded)`.
  - `consecutive_non_infra_failures`: `Some(FailureKind::Infra | FailureKind::Cancelled | FailureKind::BudgetExceeded)` e legado `rec.outcome == "BUDGET_EXCEEDED"` executam `continue` (não contam contra o modelo nem zeram a sequência). `FailureKind::NoProgress` incrementa `count` normalmente para `auto_demote`.
- **`src/loops/report.rs` e `src/loops/usage_report.rs`:**
  - Exibir os novos `FailureKind` em relatórios e garantir compatibilidade em `loop stats --by failure_kind` e `--failure-kind`.

### 5.2 Schema TOML de budgets, reserva de `cycle.diff` e aviso em `loop check` (`src/loops/workflow.rs`, `src/loops/models.rs`, `src/loops/preflight.rs`)
- **Campos em `Workflow` / `UnresolvedWorkflow` (`WORKFLOW_KEYS`) e `Stage` / `UnresolvedStage` (`STAGE_KEYS`):**
  - `#[serde(default, skip_serializing_if = "Option::is_none")] pub max_turns: Option<u64>` (erro se `Some(0)`).
  - `#[serde(default, skip_serializing_if = "Option::is_none")] pub max_tokens: Option<u64>` (erro se `Some(0)`).
  - `#[serde(default, skip_serializing_if = "Option::is_none")] pub max_cost_usd: Option<f64>` (erro se `!v.is_finite() || v <= 0.0`).
- **Validação estática em `src/loops/workflow.rs`:**
  - Rejeitar qualquer `max_*` definido em etapa `command` (`stage.is_command()`).
  - Incluir `"cycle.diff"` na lista de artefatos somente-leitura reservados: proibir em `stage.writes`, permitir em `stage.reads` sem etapa produtora anterior e rejeitar quando `stage.diff_only == true`.
- **Preservação em `src/loops/models.rs`:**
  - Propagar `max_turns`, `max_tokens` e `max_cost_usd` (de workflow e de stage) nos dois ramos de `resolve_workflow`.
- **Aviso em `src/loops/preflight.rs` (`loop check`):**
  - Helper que verifica se `max_cost_usd` (no workflow ou na etapa) incide sobre etapa com `Provider::Agy` (primário, `fallback` ou `escalate`), retornando aviso não-bloqueante informando que `agy` não reporta `cost_usd`.

### 5.3 `Workspace::diff_between_trees` (`src/loops/workspace.rs`)
- Adicionar `fn diff_between_trees(&self, from_tree: &str, to_tree: &str) -> Result<String>` ao trait `Workspace` (implementação padrão delega para `self.diff(to_tree)` para compatibilidade com fakes de teste).
- Em `GitWorkspace`: se `from_tree == to_tree`, retorna `Ok(String::new())`; caso contrário, executa `run_bounded_git_diff` entre `from_tree` e `to_tree` aplicando `is_noisy_diff_path` e o limite `MAX_DIFF_BYTES` (`2 MiB`).

### 5.4 Curto-circuito `NO_PROGRESS` e artefato `cycle.diff` (`src/loops/engine.rs`)
- **Estado do `Engine` e `FrozenRunConfig` (`#[serde(default)]`):**
  - `rejected_trees: BTreeSet<String>` (serializado deduplicado em `FrozenRunConfig` para continuidade em `loop resume`): toda `current_tree` que falha definitivamente num `gate` (pós-`autofix`) ou recebe `VERDICT: RETRY` em um `verdict_gate` é adicionada a `rejected_trees`.
  - `cycle_start_tree: Option<String>`: inicia em `base_tree` no ciclo 1 e é atualizado para a `current_tree` vigente sempre que o engine avança para `current_cycle + 1`.
  - `had_prior_retry: bool`: verdadeiro quando a etapa `edits = true` foi precedida por falha de `gate` (inclusive `gate_retries`), `VERDICT: RETRY`, ou histórico equivalente herdado em `Engine::with_resume`.
- **Checagem pós-snapshot de etapa `edits = true`:**
  1. Se `had_prior_retry && post_tree == pre_tree`: marca `exec.outcome = "NO_PROGRESS"` e finaliza a run com `RunStatus::Escalate`, `FailureKind::NoProgress`.
  2. Se `rejected_trees.contains(&post_tree)`: marca `exec.outcome = "NO_PROGRESS"` e finaliza a run com `RunStatus::Escalate`, `FailureKind::NoProgress` indicando regressão para árvore já rejeitada.
- **Injeção de `cycle.diff`:**
  - Antes de despachar etapa com `diff_only == false` cujo `stage.reads` contenha `"cycle.diff"`, calcula `workspace.diff_between_trees(cycle_start_tree.unwrap_or(base_tree), active_tree)`, grava `run_dir/cycle.diff` e expõe em `.tchelvis-loop/in/cycle.diff` via `prepare_exchange`.

### 5.5 Enforcement de budgets em one-shot, `--interactive` e CLI (`src/loops/engine.rs`, `src/loops/interactive.rs`, `src/loops/cli.rs`)
- **Fórmula de consumo:**
  - `turns = usage.turns.unwrap_or(0)`
  - `tokens = usage.input_tokens.unwrap_or(0).saturating_add(usage.output_tokens.unwrap_or(0))` (não soma `cache_read_tokens` bruto).
  - `cost_usd = usage.cost_usd` (comparado apenas quando `Some(cost)` está presente, com epsilon `1e-9`).
- **CLI (`src/loops/cli.rs`):**
  - Flags em `tchelvis loop run`: `--max-turns <N>`, `--max-tokens <N>`, `--max-cost-usd <F>` (validados `>= 1` / `> 0.0`, sobrescrevendo os campos do `Workflow` e salvos em `FrozenRunConfig` para `loop resume`).
  - Atualizar `cli.rs:6925` (`failure_kind_from_db`) para usar `FailureKind::from_db_str` e exibir os avisos de `max_cost_usd` em `cmd_check`.
- **3 pontos de corte no `Engine`:**
  1. **Pré-stage (nível workflow):** antes de iniciar etapa LLM, se o acumulado de `state.executions` já atingiu `>= workflow.max_*`, encerra com `RunStatus::Escalate` + `FailureKind::BudgetExceeded` sem despachar o modelo.
  2. **Mid-stage em `--interactive` (`src/loops/interactive.rs`):** recebe `StageBudgetLimits` (`min(stage.max_*, saldo_restante_workflow)`). A cada evento de `Usage` no stream, se ultrapassar qualquer teto (`> limit`), interrompe a sessão com cleanup limpo (fechar stdin, drenar e fazer reap do processo filho, redigir erros), executa `snapshot()`, registra `exec.outcome = "BUDGET_EXCEEDED"` e encerra a run com `RunStatus::Escalate` + `FailureKind::BudgetExceeded`.
  3. **Pós-stage (one-shot e fallback geral):** ao consolidar `exec.usage`, valida `stage.max_*` e o novo acumulado contra `workflow.max_*`; se `> limit`, registra `exec.outcome = "BUDGET_EXCEEDED"` e encerra com `RunStatus::Escalate` + `FailureKind::BudgetExceeded`.

---

## 6. Mapa de arquivos e ondas

### Arquivos afetados
- **Ticket 01 (Schema & check):** `src/loops/workflow.rs`, `src/loops/models.rs`, `src/loops/preflight.rs`, `src/loops/agy_notice.rs`, `src/loops/adapters.rs`, `src/loops/cli.rs`.
- **Ticket 02 (`FailureKind` & observabilidade):** `src/loops/state.rs`, `src/loops/routing.rs`, `src/loops/report.rs`, `src/loops/usage_report.rs`.
- **Ticket 03 (`Workspace` diff):** `src/loops/workspace.rs`.
- **Ticket 04 (`Engine` `NO_PROGRESS` + `cycle.diff`):** `src/loops/engine.rs`.
- **Ticket 05 (Enforcement budgets + CLI):** `src/loops/engine.rs`, `src/loops/interactive.rs`, `src/loops/cli.rs`.
- **Ticket 06 (Integração & docs):** `src/loops/**/*.rs`, `tests/**/*.rs`, `README.md`, `ROADMAP.md`, `CHANGELOG.md`, `docs/DECISIONS.md`.

### Ordem de execução
- `01`, `02` e `03` têm arquivos disjuntos e podem rodar em paralelo.
- `04` depende de `["01", "02", "03"]`.
- `05` depende de `["04"]`.
- `06` (`kind: integration`) depende de `["05"]`.

---

## 7. O que fica a cargo do implementador

- Nomes internos de structs/helpers (`StageBudgetLimits`, acumuladores de uso, formatação exata de razão em `state.json` / `report.md`).
- Mensagens exatas em português para `NO_PROGRESS`, `BUDGET_EXCEEDED` e avisos de `max_cost_usd` em `loop check`.
- Estrutura interna dos novos testes unitários e E2E.

---

## 8. Critérios de aceite

1. Worker (`edits = true`) que sai de `RETRY` ou `gate` falho com `post_tree == pre_tree` ou volta a uma árvore em `rejected_trees` encerra imediatamente com `RunStatus::Escalate` e `FailureKind::NoProgress` (inclusive após `loop resume`).
2. Etapa com tools (`diff_only = false`) declarando `"cycle.diff"` em `reads` recebe o diff `cycle_start_tree..current_tree` sem arquivos ruidosos; `diff_only = true` com `"cycle.diff"` ou `writes = "cycle.diff"` é rejeitado na validação de workflow.
3. `max_turns`, `max_tokens` (`input + output`) e `max_cost_usd` interrompem execuções excedentes no pré-stage, pós-stage (one-shot) e **mid-turn em `--interactive`** com `RunStatus::Escalate` e `FailureKind::BudgetExceeded`.
4. `FailureKind::BudgetExceeded` nunca aciona `auto_demote` em `routing.rs`; `FailureKind::NoProgress` conta normalmente.
5. `tchelvis loop check` avisa quando `max_cost_usd` é usado com `Provider::Agy`, e `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test` passa integralmente.
