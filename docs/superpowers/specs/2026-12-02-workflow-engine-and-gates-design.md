# Workflow Engine: Encadeamento Determinístico de Loops, Gates Generalistas e Validação Estática

**Data:** 2026-12-02 · **Status:** rascunho para revisão · **Origem:** estende `2026-11-23-loop-engine-design.md`, `2026-11-30-loop-command-fallback-escalate-design.md` e `2026-12-01-loop-efficiency-top3-design.md`. **Spec complementar de interface:** [`2026-12-02-supervisor-workflow-tui-design.md`](2026-12-02-supervisor-workflow-tui-design.md).

## Problema e Contexto

O motor atual (`src/loops/`) executa **um único Loop** por vez (`tchelvis loop run <loop>`), com estágios `[[stages]]` definidos em `.loops/workflows/<nome>.toml`, roles em `.loops/roles/<role>.md` e estágios determinísticos `command` de comando único. Faltam três peças para orquestrar entregas maiores de forma previsível:

1. **Encadeamento determinístico de múltiplos Loops (Workflows):** hoje o operador precisa disparar manualmente um loop após o outro, gerenciar diffs intermediários e lidar com pausas/falhas sem retomada persistida.
2. **Bloco de Gate determinístico generalista:** criar um estágio separado para cada verificação (`build`, `test`, `lint`) gera boilerplate ou obriga encadear comandos manualmente com `&&` sem escolha estruturada entre *fail-fast* e consolidação de todas as falhas.
3. **Validação estática diferenciada (erros bloqueantes vs avisos):** a TUI precisa validar Loops em tempo real antes de iniciar qualquer execução, distinguindo erros estruturais bloqueantes de avisos informativos.

---

## 1. Mapeamento de Terminologia e Convenções de Diretório

Na camada de usuário e na TUI:
- **Loop** = template reutilizável agnóstico de tarefa contendo `[[stages]]` (ex.: `fast-worker-reviewer.toml`).
- **Workflow** = plano executável salvo no projeto que encadeia **Steps** ordenados, onde cada Step vincula um Loop a uma tarefa/input e políticas de desfecho.
- **Blocos** = **Roles (`.md`)** e **Templates de Gate (`.toml`)** reutilizáveis na montagem de Loops.

No disco, o CLI existente (`tchelvis loop run/check/list/new`, `src/loops/workflow.rs`, `src/loops/cli.rs`) já utiliza `.loops/workflows/<nome>.toml` para os Loops. Para preservar **100% de retrocompatibilidade** sem colisão de schema nem quebra de comandos existentes:

| Conceito (TUI / Usuário) | Localização no Projeto | Localização Global / Embutida | Formato |
| --- | --- | --- | --- |
| **Loops** | `<repo>/.loops/workflows/<nome>.toml` | `~/.config/tchelvis/loops/workflows/<nome>.toml` e `PRESET_WORKFLOWS` (`worker-reviewer-critic`, `designer-worker-reviewer`, `planner-worker-tester-critic`, `fast-worker-reviewer`) | TOML (`[[stages]]`) |
| **Roles** | `<repo>/.loops/roles/<role>.md` | `~/.config/tchelvis/loops/roles/<role>.md` e `DEFAULT_ROLES` (`designer`, `planner`, `worker`, `tester`, `reviewer`, `critic`) | Markdown |
| **Templates de Gate** | `<repo>/.loops/gates/<nome>.toml` | `~/.config/tchelvis/loops/gates/<nome>.toml` | TOML |
| **Workflows (Steps)** | `<repo>/.loops/pipelines/<nome>.toml` | — (escopo do projeto) | TOML (`[[steps]]`) |
| **Execuções de Workflow** | `<repo>/.loops/pipeline-runs/<pipeline-run-id>/state.json` | — (ignorado via `.loops/pipeline-runs/.gitignore` com `*\n`) | JSON (`schema_version = 1`) |

- **Provedores suportados (`Provider` em `src/loops/workflow.rs`):** `claude`, `agy`, `opencode`, `pi`.
- **Defaults por role:** `<repo>/.loops/models.toml` e `~/.config/tchelvis/loops.toml` (`[defaults.<role>]`).
- **Segurança de caminhos:** toda criação de diretório e escrita em `.loops/` deve usar `ensure_dir_no_symlink` e `write_if_absent_nofollow` / escrita atômica (`*.tmp` -> `sync_all` -> `rename`), seguindo o padrão de `src/loops/cli.rs` e `src/loops/state.rs`.

---

## 2. Bloco de Gate Determinístico Generalista

Estende o estágio `command` existente em `src/loops/workflow.rs` e `src/loops/engine.rs` mantendo retrocompatibilidade integral com `command = "..."`.

### 2.1 Schema TOML em `[[stages]]`

```toml
[[stages]]
id = "checks"
checks = [
  "cargo build",
  "cargo test",
  "cargo clippy -- -D warnings",
]
gate_mode = "fail_fast"   # opcional: "fail_fast" (padrão) | "collect_all"
expect_fail = false       # opcional: padrão false (quando true, sucesso = exit != 0)
timeout_secs = 600        # opcional (1..=604800); padrão = workflow.stage_timeout_secs
max_output_bytes = 16384  # opcional (1024..=65536); padrão = 16384
writes = "checks.log"     # opcional; captura saída consolidada/sanitizada
edits = false             # opcional; padrão false
on_pass = "review"        # obrigatório (gate aprovado): stage_id ou "done"
on_fail = "implement"     # obrigatório (gate reprovado): stage_id (nunca "done")
```

Regras de schema:
- `checks`: array não vazio de strings. Cada comando deve ser não vazio, sem byte nulo (`\0`) e respeitar `MAX_COMMAND_BYTES` (`4096`).
- `command` e `checks` são **mutuamente exclusivos** em um mesmo estágio (definir ambos é erro de validação).
- `gate_mode`: opcional (`"fail_fast"` por padrão, ou `"collect_all"`). Permitido somente em estágio de gate (`command` ou `checks`).
- `expect_fail`: booleano opcional (padrão `false`). Aplicado no **nível do estágio de Gate inteiro** (ideal para estágios dedicados como `repro-gate` em fluxos Red-Green/bugfix); permitido somente em estágio de gate (`command` ou `checks`).
- As mesmas chaves proibidas em `command` permanecem proibidas em `checks`: `role`, `provider`, `model`, `reads`, `verdict_gate`, `next`, `on_retry`, `fallback`, `escalate`.
- `gate_retries`: opcional (`0..=10`), padrão `0`. Na criação pela TUI, o padrão é `0` para que toda falha de gate contabilize diretamente em `max_cycles`.

### 2.2 Execução no Sandbox e Modos de Gate

- **Isolamento sem credenciais LLM:** cada comando da lista `checks` executa dentro do sandbox via `wrap_for_command(sandbox, cmd, workspace)` (`/bin/sh -c`), sem `OPENCODE_API_KEY` nem arquivos de credencial de provedores montados.
- **Modo `fail_fast` (padrão):**
  - Executa os comandos de `checks` em ordem sequencial.
  - Quando `expect_fail = false` (padrão): interrompe imediatamente no primeiro comando com `exit != 0` (ou `TimedOut`/`Signaled`); sucesso somente se todos retornarem `exit 0`.
  - Quando `expect_fail = true`: sucesso quando o comando retorna `exit != 0`; falha do gate (`on_fail`) se retornar `exit 0` inesperadamente (ou `TimedOut`/`Signaled`).
- **Modo `collect_all` (rodar todos e consolidar):**
  - Executa **todos** os comandos da lista `checks` em ordem, mesmo após falhas anteriores (salvo `Cancelled` ou estouro de `max_duration_secs` / `timeout_secs` total do estágio).
  - Agrega a saída de cada comando com cabeçalho explícito:
    - `=== [PASS] <cmd> ===` (ou `=== [PASS expect_fail exit <code>] <cmd> ===` quando `expect_fail = true` e `exit != 0`)
    - `=== [FAIL exit <code>] <cmd> ===` (ou `=== [FAIL expect_fail got exit 0] <cmd> ===` quando `expect_fail = true` e `exit == 0`)
  - A saída de cada check passa por `sanitize_multiline` (remoção de ANSI) e `redact_loop_text(..., extra_secrets)`.
  - Quando `expect_fail = false`: o estágio é reprovado se **ao menos um** comando retornar `exit != 0`.
  - Quando `expect_fail = true`: o estágio é aprovado somente se **todos** os comandos da lista retornarem `exit != 0`; se qualquer comando retornar `exit 0`, o gate falha (`on_fail`).
  - Em ambos os casos, grava o relatório consolidado em `writes` (respeitando `max_output_bytes` e mantendo o log completo em `logs/`).

### 2.3 Contabilização em `max_cycles` e Integração com `passed_gates`

- **Limite `max_cycles`:**
  - Com `gate_retries = 0` (padrão), toda falha de gate (`on_fail`) — **incluindo** falhas de um gate com `expect_fail = true` que retornou `exit 0` inesperadamente — verifica `current_cycle >= workflow.max_cycles`: se atingido, encerra o Loop em `RunStatus::Escalate`; caso contrário, incrementa `current_cycle += 1` e transita para `on_fail`. Isso garante estritamente que falhas de gate nunca gerem loops infinitos.
  - TOMLs legados que explicitamente definam `gate_retries > 0` preservam o comportamento de retry local antes de incrementar `current_cycle`, sempre limitados por `gate_retries <= 10` e `max_duration_secs`.
- **Evidência completa e integração com verificações já aprovadas (`passed_gates`):**
  - Quando um estágio de gate é aprovado, o motor registra cada verificação aprovada em `passed_gates` (`src/loops/engine.rs`), estendendo `PassedGate` (`src/loops/adapters.rs`) para carregar:
    - `stage_id: String`
    - `command: String`
    - `exit_code: i32`
    - `expect_fail: bool`
    - `output_summary: String`
  - **Extração de resumo objetivo (`output_summary`):** após `sanitize_multiline` e `redact_loop_text`, extrair linhas-resumo objetivas (totais de testes rodados/passados/filtrados, avisos ou erros de build/lint; fallback para as últimas 3 linhas não vazias).
  - **Limites no prompt para não inflar o contexto do `reviewer`:**
    - `MAX_PASSED_GATE_CMD_CHARS = 240` caracteres por comando (preserva comandos completos com filtros de teste, ex.: `cargo test --test foo -- bar`).
    - `MAX_PASSED_GATE_SUMMARY_CHARS = 300` caracteres (até 3 linhas compactas) por comando em `output_summary`.
    - `MAX_PASSED_GATES_PROMPT_BYTES = 4096` bytes (`4 KiB`) no total da seção; ao exceder, preservar todos os comandos exatos + status (`exit <code>` / `[expect_fail: OK, exit <code>]`) e truncar resumos mais antigos com o marcador `[... resumo omitido; ver artefato/log do gate ...]`.
  - `build_prompt` (`src/loops/adapters.rs`) injeta `## Verificações determinísticas já aprovadas` nos estágios subsequentes somente leitura (`!stage.edits`, como `reviewer`), listando `stage_id`, comando exato, status e `output_summary`, evitando reexecução redundante.
  - Sempre que qualquer estágio com `edits = true` altera o snapshot do workspace (`new_tree != prev_tree`), `passed_gates.clear()` invalida imediatamente os registros anteriores.

### 2.4 Confirmação de Repositório e Templates de Gate (`.loops/gates/<nome>.toml`)

- **Confirmação (`src/loops/models.rs`):** quando o Loop vem do repositório (`WorkflowOrigin::Repo`), `checks`, `gate_mode` e `expect_fail` entram no cálculo de `repo_choices_digest`, exigindo confirmação explícita quando alterados.
- **Schema de Template de Gate (`.loops/gates/<nome>.toml`):**

```toml
name = "rust-standard-gate"
description = "Build, testes e clippy estrito"
gate_mode = "fail_fast"
expect_fail = false  # opcional
checks = [
  "cargo build",
  "cargo test",
  "cargo clippy -- -D warnings",
]
timeout_secs = 600   # opcional
writes = "gate.log"  # opcional
```

Ao adicionar um gate a um Loop a partir de um template na TUI, o template preenche os campos do novo `[[stages]]` (cópia editável no Loop; alterações posteriores no template não quebram Loops já salvos).

---

## 3. Validação Estática de Loops (Erros Bloqueantes vs Avisos)

Substitui o retorno simples `Vec<String>` na camada de inspeção por um relatório estruturado `LoopValidationReport` (mantendo a compatibilidade da CLI com erros bloqueantes via `parse_workflow_unresolved`):

```rust
pub struct ValidationIssue {
    pub code: &'static str,
    pub stage_id: Option<String>,
    pub field: Option<String>,
    pub message: String,
}

pub struct LoopValidationReport {
    pub errors: Vec<ValidationIssue>,   // Bloqueantes: impedem execução
    pub warnings: Vec<ValidationIssue>, // Não bloqueantes: exibidos com aviso (▲)
}
```

### 3.1 Erros Bloqueantes (impedem iniciar execução pela TUI)

1. **Sintaxe / Metadados:** TOML inválido, chave desconhecida no root ou em `[[stages]]`, `name` ausente ou inválido (`[a-z0-9-]`, <= 48), `[[stages]]` vazio, `id` duplicado ou inválido (`[a-z0-9-]`, <= 32, `!= "done"`).
2. **Role inexistente:** `role` de estágio LLM não encontrado em `.loops/roles/<role>.md`, `~/.config/tchelvis/loops/roles/<role>.md` nem `DEFAULT_ROLES`.
3. **Referência de transição inválida:** `next`, `on_pass`, `on_retry` ou `on_fail` apontando para `stage_id` inexistente; ou `next`/`on_retry`/`on_fail` apontando para `"done"` (apenas `on_pass` de `verdict_gate = true` ou estágio gate pode ir para `"done"`).
4. **Contrato de transição inconsistente:**
   - `verdict_gate = true` sem `on_pass`, `on_retry` ou `writes`, ou definindo `next`.
   - `verdict_gate = false` (estágio LLM) sem `next`, ou definindo `on_pass` / `on_retry`.
   - Estágio gate (`command` ou `checks`) sem `on_pass` ou `on_fail`, definindo `command` e `checks` simultaneamente, ou definindo campos LLM proibidos (`role`, `next`, `verdict_gate`, etc.).
5. **Grafo sem saída ou inalcançável:** estágio inalcançável a partir do primeiro estágio, ou estágio alcançável sem nenhum caminho até `"done"`.
6. **Ciclo sem contagem / `max_cycles` inválido:** ciclo no grafo que não passa por `on_retry` nem `on_fail`, ou `max_cycles < 1` (ou `> 20`).
7. **Timeouts incoerentes:**
   - `stall_secs > stage_timeout_secs`
   - `tool_stall_secs < stall_secs`
   - `stage_timeout_secs > max_duration_secs`
   - `stage.timeout_secs > max_duration_secs`
   - Valores `<= 0` ou acima de `LIMIT_SECS` (`604800`).
8. **Artefatos inválidos:** nome em `reads`/`writes` fora do padrão seguro ou reservado (`state.json`, `report.md`, `report.html`, `logs`, prefixo `c<n>-`, ou `writes` em `input.md` / `current.diff`).
9. **Artefato nunca produzido (erro estrutural):** `reads` referencia arquivo não built-in que **nenhum** estágio do Loop declara em `writes` (preserva a validação estática já existente em `src/loops/workflow.rs`).

### 3.2 Avisos Não Bloqueantes (permitido executar, exibido com `▲`)

1. **Leitura de artefato produzido apenas em estágio posterior:** `reads` referencia um arquivo não built-in (ex.: `review.md`) que **existe** em `writes` de outro estágio, porém apenas em estágio posterior na ordem sequencial (padrão válido de retry como `implement` lendo `review.md` no ciclo 2+, mas sinalizado como aviso para clareza no ciclo 1).
2. **`verdict_gate = true` sem contrato `VERDICT:` documentado no `.md`:** o arquivo `.md` do role referenciado por um estágio com `verdict_gate = true` não contém o marcador `VERDICT:` (ex.: `VERDICT: PASS` / `VERDICT: RETRY`, esperado por `src/loops/verdict.rs`).
3. **Isolamento de contexto do revisor:** um estágio com `verdict_gate = true` lista em `reads` um artefato narrativo produzido em `writes` por um estágio LLM de escrita (`edits = true` ou `role == "worker"`). Preservar a revisão baseada apenas em requisitos (`input.md`), diff (`current.diff`) e evidências determinísticas de Gate evita viés de confirmação; artefatos de estágios Gate (`command`/`checks`) e de planejamento/design (`edits = false`) **não** disparam este aviso.
4. **Confirmação de repositório pendente:** Loop de origem repositório com `command`/`checks` ou modelos ainda não confirmados (`needs_confirmation()`).

---

## 4. Workflows (`.loops/pipelines/<nome>.toml`) e Motor Determinístico

### 4.1 Schema TOML do Workflow

```toml
name = "feature-completa"
description = "Fluxo completo: especificação, implementação revisada e hardening"

[[steps]]
id = "spec"
loop = "spec-and-plan"
prompt = "Gerar plano de arquitetura"
on_escalate = "pause"   # opcional: "pause" (padrão) | "continue" | "abort"
on_error = "pause"      # opcional: "pause" (padrão) | "continue" | "abort"

[[steps]]
id = "impl"
loop = "fast-worker-reviewer"
input_file = ".work/specs/feature.md"
on_escalate = "pause"
on_error = "abort"
```

Regras do schema:
- `name`: slug `[a-z0-9-]`, até 48 caracteres (obrigatório).
- `description`: string opcional.
- `[[steps]]`: lista ordenada não vazia.
  - `id`: slug `[a-z0-9-]`, único dentro do Workflow (se omitido na criação manual, gerado/normalizado pela TUI como `step-1`, `step-2`, ...).
  - `loop`: nome (slug) de um Loop válido.
  - **Tarefa / Input:** aceita **`prompt`** (texto inline no TOML) **ou** **`input_file`** (caminho relativo ao repositório, sem `..` nem path absoluto). São **mutuamente exclusivos** e exatamente um deles é obrigatório — espelhando `tchelvis loop run`.
  - **`on_escalate`** e **`on_error`**: `"pause"` (padrão quando omitido) | `"continue"` | `"abort"`.
  - **`on_pass`** e **`on_cancelled`** não são configuráveis no TOML (chaves desconhecidas são rejeitadas com `deny_unknown_fields`).

### 4.2 Integração com os 4 Retornos do Executor Atual (`RunStatus`)

O motor de Loop atual (`src/loops/state.rs`, `src/loops/engine.rs`) retorna exatamente quatro estados finais em `RunStatus`:
- `RunStatus::Pass` (exit code `0`)
- `RunStatus::Error` (exit code `1`)
- `RunStatus::Escalate` (exit code `3`)
- `RunStatus::Cancelled` (exit code `4`)

O orquestrador do Workflow é **100% determinístico** (sem LLM) e reage a cada retorno conforme a tabela abaixo:

| Retorno do Loop | Auto-commit | Transição |
| --- | --- | --- |
| **`PASS`** | **Sim**, se o working tree tiver alterações (`new_tree != base_tree`). **No-op silencioso** se o working tree estiver limpo. | Avança para o próximo Step (`N + 1`), ou finaliza Workflow como `Completed` se for o último Step. |
| **`ERROR`** | **Nunca** | Conforme `step.on_error`: `pause` (padrão: salva estado `Paused` no Step N e para), `continue` (avança para `N + 1` sem commit), `abort` (salva `Aborted` e para). |
| **`ESCALATE`** | **Nunca** | Conforme `step.on_escalate`: `pause` (padrão: salva estado `Paused` no Step N e para), `continue` (avança para `N + 1` sem commit), `abort` (salva `Aborted` e para). |
| **`CANCELLED`** | **Nunca** | **Parada imediata e não configurável:** salva estado `Cancelled` e encerra o Workflow sem avançar. |

### 4.3 Isolamento de `current.diff` e Padrão de Commit Automático

- Ao iniciar uma execução de Workflow, o motor cria uma branch dedicada `workflow/<name>-<pipeline-run-id>` a partir do `HEAD` inicial do repositório, **sem alterar a branch atual de trabalho do usuário** e **sem executar `git push`** (seguindo o modelo de segurança de `GitWorkspace::publish` em `src/loops/workspace.rs`, usando `commit-tree` + `update-ref` e `GIT_AUTHOR_*` / `GIT_COMMITTER_*` fallback quando não configurados).
- O estado mantém `current_head_commit` (inicializado com o `base_commit` do `HEAD` inicial).
- Cada Step N é executado usando `current_head_commit` como base do seu workspace isolado.
- **Em `PASS`:**
  - Compara o snapshot final do workspace do Step N com o `base_tree` de `current_head_commit`.
  - Se houver mudanças (`cur_tree != base_tree`), cria um commit em `workflow/<name>-<pipeline-run-id>` com pai `current_head_commit` e mensagem padronizada:
    `workflow(<workflow_name>): step <N>/<total> (<loop_name>) [PASS]`
  - Atualiza `current_head_commit` para o SHA do novo commit. Dessa forma, o Step N+1 parte desse commit e enxerga um `current.diff` **100% isolado** às alterações do próprio Step N+1.
  - Se `cur_tree == base_tree` (working tree limpo), executa **no-op silencioso**: nenhum commit vazio é criado e `current_head_commit` permanece inalterado.
- **Em `ERROR` / `ESCALATE` com política `continue`:**
  - **Não** cria commit automático.
  - Se o Step N deixou alterações no workspace e `continue` foi configurado explicitamente, o snapshot resultante é passado como tree inicial do Step N+1 (sem poluir o histórico Git com commit quebrado).

### 4.4 Persistência e Retomada após Pausa

Estado salvo atomicamente em `<repo>/.loops/pipeline-runs/<pipeline-run-id>/state.json`:

```rust
pub enum WorkflowRunStatus {
    Running,
    Paused,
    Completed,
    Aborted,
    Cancelled,
}

pub enum StepOutcomeStatus {
    Pending,
    Running,
    Pass,
    Error,
    Escalate,
    Cancelled,
    Skipped,
}
```

Campos principais do `WorkflowRunState`:
- `schema_version: u32` (`1`)
- `pipeline_run_id: String`
- `workflow_name: String`
- `status: WorkflowRunStatus`
- `branch: String`
- `base_commit: String`
- `current_head_commit: String`
- `current_step_index: usize` (0-based)
- `started_at_ms: i64`
- `finished_at_ms: Option<i64>`
- `steps: Vec<StepRunRecord>` (`step_index`, `step_id`, `loop_name`, `loop_run_id: Option<String>`, `status: StepOutcomeStatus`, `committed_sha: Option<String>`, `prompt_override: Option<String>`, `reason: Option<String>`)

**Fluxo de Retomada quando `status == Paused` no Step N:**
O operador pode escolher explicitamente na TUI:
1. **Retomar Step N (padrão):** re-executa o Step N do início a partir do `current_head_commit` atual. Permite editar o `prompt` ou `input_file` do Step N antes de retomar (gravado em `prompt_override` ou salvo no TOML do Workflow).
2. **Pular para Step N+1 (com confirmação):** marca Step N como `Skipped` (sem commit automático), avança `current_step_index` para `N + 1` e retoma a execução (se N era o último step, conclui como `Completed`).
3. **Abortar (com confirmação):** marca o Workflow como `Aborted` e grava `finished_at_ms`.

---

## 5. Invariantes e Fora de Escopo

### Invariantes
- Nenhum Loop com erro bloqueante em `LoopValidationReport.errors` pode iniciar execução pela TUI (seja execução avulsa ou como Step de um Workflow).
- Um Workflow **nunca** cria commit automático quando o working tree está limpo (no-op) nem quando um Step termina em `ERROR`, `ESCALATE` ou `CANCELLED`.
- `CANCELLED` interrompe imediatamente a execução do Workflow sem avançar para o próximo Step.
- Falhas de Gate — inclusive quando `expect_fail = true` e o comando retorna `0` inesperadamente — respeitam estritamente `max_cycles` do Loop para impedir loops infinitos.
- Estágios revisores baseiam a confiança de verificação exclusivamente nos comandos e saídas registrados pelo Gate determinístico, nunca em afirmações textuais do `worker`.

### Fora de Escopo (Non-Goals)
- Desvios condicionais `if/else` em Workflows roteando `ESCALATE`/`ERROR` para branches alternativos (etapa 2).
- Uso de LLM local pequena para decidir transições do Workflow.
- Execução paralela de Steps dentro de um mesmo Workflow.

---

## 6. Critérios de Aceite (Testes Previstos)

Ao implementar, validar com testes determinísticos (usando `TempDir`, `FakeWorkspace` e `FakeStageRunner`, sem rede nem sleeps):
1. **Gate multi-check (`workflow.rs`, `engine.rs`, `adapters.rs`):**
   - `fail_fast` interrompe no primeiro check com `exit != 0` sem rodar os seguintes.
   - `collect_all` executa todos os checks, agrega saídas sanitizadas sem ANSI em `writes`, e falha se qualquer check falhar.
   - `expect_fail = true` aprova quando comandos retornam `exit != 0` e falha (consumindo `max_cycles` até `ESCALATE`) quando algum comando retorna `exit 0`.
   - Gate aprovado popula `PassedGate` com comando exato (`<= 240` chars), `exit_code`, `expect_fail` e `output_summary` (`<= 300` chars), respeitando o teto global de `4 KiB` no prompt do `reviewer`; estágio `edits = true` subsequente limpa `passed_gates`.
2. **Validação estática (`workflow.rs`):**
   - Cada regra bloqueante (role inexistente, destino inválido, `verdict_gate` inconsistente, sem caminho até `done`, ciclo sem contagem, `max_cycles < 1`, timeouts incoerentes) produz `errors` não vazio.
   - Casos de aviso (`reads` de artefato escrito por stage posterior; `verdict_gate = true` sem `VERDICT:` no `.md`; `verdict_gate = true` lendo artefato narrativo escrito por estágio `worker`/`edits = true`) produzem `warnings` com `errors` vazio.
3. **Motor de Workflow (`pipeline.rs` / `workflow_runner.rs`):**
   - Sequência de Steps em `PASS` cria commit automático somente quando `cur_tree != base_tree`, isola `current.diff` do Step N+1 e executa no-op silencioso quando o working tree está limpo.
   - `ERROR` e `ESCALATE` respeitam `pause` (padrão), `continue` (avança sem commit) e `abort` (encerra sem avançar).
   - `CANCELLED` para imediatamente sem commit e sem avançar, independente de configuração.
   - Retomada de estado `Paused` suporta re-executar Step N (com ou sem `prompt_override`), pular para N+1 e abortar.
