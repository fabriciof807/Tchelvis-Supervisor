# Loop: eficiência, economia de tokens e relatório de uso (Top 3 + loop-usage)

**Data:** 2026-12-01 · **Status:** rascunho para revisão (Fase B) · **Origem:** estende `2026-11-30-loop-command-fallback-escalate-design.md`.

## Problema

1. **Retrabalho do `Reviewer` pós-gate:** mesmo após uma etapa `command` aprovar build, testes ou lint com `exit 0`, `build_prompt` e `reviewer.md` não informam que essas verificações já passaram. O `Reviewer` gasta turnos re-executando comandos caros no sandbox e, no `RETRY`, às vezes produz apontamentos vagos ou fora de escopo.
2. **Logs verbosos e sujos devolvidos ao `Worker`:** `capture_command_artifact` em `src/loops/engine.rs` preserva até `64 KiB` (`8 KiB` iniciais + `56 KiB` finais) sem remover sequências ANSI, enviando ~15–18k tokens de ruído e escape codes ao `Worker` a cada falha de gate.
3. **Queima prematura de ciclos e `escalate` por erros mecânicos:** toda transição `on_fail` de uma etapa `command` incrementa `current_cycle` imediatamente. Um erro simples de compilação, import ou formatação pego em poucos segundos consome 1 ciclo inteiro e aciona `escalate` (`from_cycle = 2`) para um modelo mais caro/lento antes mesmo de o `Reviewer` rodar.
4. **Falta de histórico dedicado e persistente de consumo:** `report.md` vive em `.loops/runs/<run-id>/` e é apagado pelo `tchelvis loop clean`, dificultando medir a economia real de tokens antes/depois das otimizações sem poluir o contexto do orquestrador.

## Objetivos e não objetivos

**Objetivos:**
- Sinalizar ao `Reviewer` (e demais etapas somente leitura) quais gates `command` já passaram para o estado atual do workspace, evitando re-execução de build/testes/lint, e exigir apontamentos objetivos no `RETRY`.
- Limpar códigos ANSI na captura de `writes` de etapas `command`, reduzir o teto padrão para `16 KiB` (`16384` bytes) com foco na cauda de erro e permitir ajuste por etapa via `max_output_bytes`.
- Adicionar `gate_retries` em etapas `command` para que falhas determinísticas locais sejam corrigidas pelo `Worker` sem incrementar `current_cycle` nem disparar `escalate` antes do limite configurado.
- Gerar automaticamente ao final de cada loop um relatório dedicado de consumo de tokens em `<repo>/.loops/loop-usage/<run-id>.md` (e `<run-id>.json`), reaproveitando os dados de `Usage` já coletados pelo `EventParser` em `RunState.executions`, preservado pelo `loop clean` e fora do Context Firewall do orquestrador.
- Manter retrocompatibilidade total com workflows, `state.json` e `frozen.json` existentes.

**Não objetivos (registrados no `ROADMAP.md` para lotes seguintes):**
- Filtro de ruído em `current.diff` (excluir ou resumir com `--stat` lockfiles e arquivos gerados).
- Recibo estruturado compacto no `tchelvis loop result` (`--json` / `--yaml`).
- Alinhamento de presets/templates e do `SKILL.md` do coordenador (`implement -> command gate -> reviewer` único).
- Alteração do contrato `VERDICT: PASS` / `VERDICT: RETRY` em `src/loops/verdict.rs` (o formato existente é preservado).

---

## 1. Gates determinísticos aprovados no contexto do `Reviewer` + prompt anti-retrabalho

### Rastreamento no motor (`src/loops/engine.rs`)

- Manter uma lista ordenada `passed_gates: Vec<PassedGate>` (com `stage_id: String` e `command: String`) representando os estágios `command` concluídos com `StageOutcome::Ok` (`exit 0`) para o snapshot `current_tree` atual.
- **Invalidação automática:** sempre que qualquer etapa com `edits = true` alterar o snapshot do workspace (`new_tree != prev_tree`), limpar `passed_gates.clear()`. Assim o motor nunca afirma ao `Reviewer` que um gate passou para código modificado posteriormente.
- Etapas `command` bem-sucedidas (`StageOutcome::Ok`) registram `(stage.id, command)` em `passed_gates` (sem duplicar o mesmo `stage_id`).

### Injeção no prompt (`src/loops/adapters.rs`)

- Estender `build_prompt` para receber `passed_gates: &[PassedGate]` (ou `&[(String, String)]`).
- Quando `!stage.edits && !passed_gates.is_empty()`, injetar a seção:

```markdown
## Verificações determinísticas já aprovadas (exit 0)
As seguintes etapas `command` já passaram para o estado atual do código:
- `<stage_id>`: `<comando sanitizado e truncado em 120 chars>`

Não re-execute build, testes ou linters já cobertos acima. Foque sua análise em bugs lógicos, edge cases, segurança, concorrência e aderência aos requisitos de `input.md`.
```

- O comando exibido é sanitizado com `sanitize_single_line` e `redact_loop_text` e limitado a 120 caracteres para não inflar o prompt nem expor segredos.

### Prompt do `Reviewer` (`assets/loops/roles/reviewer.md`)

Atualizar `assets/loops/roles/reviewer.md` mantendo o contrato `VERDICT: PASS` / `VERDICT: RETRY`:
- Reforçar que verificações já listadas em `## Verificações determinísticas já aprovadas (exit 0)` não devem ser re-executadas.
- Proibir explicitamente reprovação (*nitpicking*) por preferências estéticas, nomenclatura subjetiva ou refatorações fora do escopo de `input.md`.
- Em caso de `VERDICT: RETRY`, exigir lista numerada objetiva no formato:
  `1. arquivo:linha — problema — correção esperada`

---

## 2. Saída enxuta e sem ANSI nos estágios `command`

### Sanitização e truncamento (`src/loops/engine.rs`, `src/loops/report.rs`)

- Em `capture_command_artifact` (`src/loops/engine.rs`):
  1. Ler o log bruto da execução (`log_path` — preservado completo em `logs/` para inspeção humana).
  2. Remover sequências ANSI (OSC/CSI e caracteres de controle, reutilizando `sanitize_multiline` de `src/loops/report.rs`, já `pub(crate)`) e aplicar `redact_loop_text(..., extra_secrets)`.
  3. Se o texto sanitizado couber no limite efetivo `max_output_bytes`, retorná-lo integralmente.
  4. Caso contrário, truncar mantendo proporção `1/8` de cabeçalho + marcador `\n[... tchelvis: saída truncada; log completo em <log_rel> ...]\n` + `7/8` de cauda (para o padrão `16384` bytes: `2048` bytes iniciais + `14336` bytes finais), ajustado em fronteira UTF-8 válida e preferindo alinhar em quebra de linha (`\n`) para não cortar linhas de erro ao meio.

### Schema TOML (`src/loops/workflow.rs`)

- Adicionar `"max_output_bytes"` em `STAGE_KEYS` e `pub max_output_bytes: Option<usize>` em `Stage` / `UnresolvedStage` (`#[serde(default, skip_serializing_if = "Option::is_none")]`).
- **Validação estática:**
  - Permitida **somente** em etapas com `command` (erro explícito se usada em etapa LLM).
  - Faixa válida: `1024..=65536` (`1 KiB` a `64 KiB`).
  - Quando ausente, usa `DEFAULT_COMMAND_ARTIFACT_BYTES = 16 * 1024` (`16 KiB`).
- Retrocompatível com `frozen.json` e `state.json` existentes via `#[serde(default)]`.

---

## 3. Retries locais em etapas `command` (`gate_retries`) sem queimar ciclo nem `escalate`

### Schema TOML (`src/loops/workflow.rs`)

- Adicionar `"gate_retries"` em `STAGE_KEYS` e `#[serde(default)] pub gate_retries: u32` em `Stage` / `UnresolvedStage`.
- **Validação estática:**
  - Permitida **somente** em etapas com `command` (erro explícito se usada em etapa LLM).
  - Faixa válida: `0..=10` (padrão `0`, preservando exatamente o comportamento atual quando omitida).
  - Em `Stage`: pode ser serializada com `skip_serializing_if = "is_zero"` para manter `frozen.json` enxuto.

### Execução e contabilização (`src/loops/engine.rs`)

- Manter `gate_retries_used: BTreeMap<String, u32>` indexado por `stage.id`.
- Quando uma etapa `command` termina com `StageOutcome::NonZeroExit(code)`:
  - Consultar `used = gate_retries_used.get(&stage.id).copied().unwrap_or(0)`.
  - **Caso `used < stage.gate_retries` (retry local de gate):**
    - Incrementa `used += 1` e salva em `gate_retries_used`.
    - **Não** incrementa `current_cycle` (portanto, não aciona `escalate` nem consome o orçamento de ciclos de revisão).
    - Se `writes` estiver definido, grava `run_dir/<writes>` e arquiva como `run_dir/c<current_cycle>-g<used>-<writes>`.
    - Registra `Execution` com `cycle = current_cycle`, `outcome = "FAIL"`, `error = Some("comando retornou código {code}")` e `gate_retry = Some(used)`.
    - Transita para `stage.on_fail`.
  - **Caso `used >= stage.gate_retries` (esgotou retries locais):**
    - Aplica a regra atual: se `current_cycle >= workflow.max_cycles`, encerra em `RunStatus::Escalate`; caso contrário, remove `stage.id` de `gate_retries_used`, incrementa `current_cycle += 1` e transita para `stage.on_fail`.
- Quando uma etapa `command` termina com `StageOutcome::Ok`:
  - Remove `stage.id` de `gate_retries_used` (zera o contador para ciclos futuros).
- **Segurança contra loop infinito:** `workflow.max_duration_secs` e `timeout_secs` da etapa continuam valendo sobre todas as tentativas, e `gate_retries <= 10` impõe teto estático.

### Estado e relatório (`src/loops/state.rs`, `src/loops/report.rs`)

- Em `Execution` (`src/loops/state.rs`): adicionar `#[serde(default, skip_serializing_if = "Option::is_none")] pub gate_retry: Option<u32>`.
- Em `src/loops/report.rs`:
  - Na tabela `## Linha do tempo`, quando `exec.gate_retry` for `Some(n)`, exibir `c<cycle> (g<n>)` (ou `<cycle> (g<n>)`) na coluna `Ciclo` para distinguir retries locais de gate de ciclos completos.
  - Em `artifact_names`, garantir que arquivos arquivados no formato `c<cycle>-g<n>-<writes>` sejam ordenados cronologicamente junto aos demais artefatos de ciclo e deduplicados quando idênticos ao arquivo atual.

---

## 4. Relatório dedicado de consumo de tokens (`.loops/loop-usage/`)

### Sem watcher separado (geração na finalização em `src/loops/engine.rs`)

- Reaproveita integralmente os dados de `Usage` (`turns`, `input_tokens`, `output_tokens`, `cache_read_tokens`, `cost_usd`) que o `EventParser` já captura por etapa em `RunState.executions`.
- Gerado diretamente na etapa de finalização de `Engine::run` (logo após preencher `final_state.finished_at_ms` e renderizar `report.md`, antes de disparar o hook `on_final`), cobrindo todos os desfechos (`PASS`, `ESCALATE`, `ERROR`, `CANCELLED`).
- Escrita *best-effort*: falha ao gravar em `loop-usage` não rebaixa uma run `PASS` para `ERROR` (registra apenas aviso sanitizado se necessário), e toda criação/escrita valida contra symlinks (`no_symlink`, no mesmo padrão de `.loops/runs`).

### Destino, configuração e Context Firewall (`src/loops/engine.rs`, `src/loops/cli.rs`)

- Novo campo opcional `pub usage_dir: Option<PathBuf>` em `EngineConfig` (preenchido com `<repo>/.loops/loop-usage` pelo `cli.rs`; `None` em testes unitários que não precisem persistir).
- Gera dois arquivos por run:
  - `<repo>/.loops/loop-usage/<run-id>.md` (leitura humana e auditoria).
  - `<repo>/.loops/loop-usage/<run-id>.json` (schema versionado `schema_version = 1` com resumo, execuções e agregações, facilitando leitura futura pelo `tchelvis loop stats`).
- **Context Firewall preservado:** o relatório não é impresso no `stdout` do `loop run` / `loop result` nem lido automaticamente pelo coordenador/orquestrador; destina-se exclusivamente a auditoria humana e medição de economia de tokens.

### Persistência e inicialização (`src/loops/cli.rs`)

- `tchelvis loop clean` continua operando exclusivamente sobre `.loops/runs/` e **nunca** apaga `.loops/loop-usage/`.
- `tchelvis loop init` (e a preparação de `loop run` quando o diretório ainda não existir) criam `<repo>/.loops/loop-usage/` via `ensure_dir_no_symlink` e gravam `<repo>/.loops/loop-usage/.gitignore` com `*\n` (via `write_if_absent_nofollow`, igual a `.loops/runs/.gitignore`), evitando commits acidentais dos relatórios locais.

### Conteúdo do relatório (`src/loops/usage_report.rs` ou módulo dedicado em `src/loops/report.rs`)

- **Resumo da run:** `run_id`, `workflow`, `status`, `ciclos` (`current_cycle/max_cycles`), total de `gate_retries` usados, trocas de modelo (`escalate` e `fallback`), e `duração total`.
- **Tabela passo a passo (uma linha por `Execution`):**
  - `Ciclo` (`c<N>` ou `c<N> (g<R>)` em retries locais de gate), `Estágio`, `Role`, `Provider:Modelo` (ou `command`), `Turnos`, `Tokens (In / Out / Cache)`, `% Cache Hit` (`cache_read / (input + cache_read) * 100`, ou `N/A` quando ausente/zero), `Custo`, `Duração`, `Resultado` (incluindo `verdict`, `fallback_from` e `escalated_from_cycle` quando aplicáveis).
- **Totais agregados:**
  1. **Geral:** turnos, tokens de entrada, saída e cache, `% cache hit` global, custo estimado e duração total.
  2. **Por `role`:** tabela agrupada por `role` (incluindo etapas `command` separadamente).
  3. **Por `provider:model`:** tabela agrupada por par efetivo `provider:model` (destacando etapas `command` como `command`).
- Todos os campos de texto passam por sanitização e `redact_loop_text(..., extra_secrets)` (zero segredos ou sequências ANSI).

---

## 5. Retrocompatibilidade e critérios de aceite (testes previstos)

Sem alterar código nesta etapa; ao implementar, validar com os seguintes testes:

1. **Gates aprovados no prompt (`adapters.rs`, `engine.rs`):**
   - `build_prompt` inclui `## Verificações determinísticas já aprovadas (exit 0)` apenas quando `!stage.edits && !passed_gates.is_empty()`, sanitizando e truncando comandos.
   - Uma etapa `edits = true` que modifica o workspace invalida `passed_gates` antes da etapa de leitura seguinte.
2. **Captura limpa e `max_output_bytes` (`workflow.rs`, `engine.rs`):**
   - `capture_command_artifact` remove códigos ANSI CSI/OSC e preserva conteúdo dentro do limite.
   - Quando excede `max_output_bytes` (ou padrão `16384`), trunca mantendo `1/8` head + marcador + `7/8` tail em fronteira UTF-8 válida.
   - `workflow.rs` rejeita `max_output_bytes` em etapa LLM e fora da faixa `1024..=65536`.
3. **Retries locais de gate (`workflow.rs`, `engine.rs`, `report.rs`):**
   - `workflow.rs` rejeita `gate_retries` em etapa LLM e `> 10`.
   - `engine.rs` com `gate_retries = 2` e `escalate` em `from_cycle = 2`: duas falhas do `command` mantêm `current_cycle == 1` (sem `escalate`), gravam `c1-g1-<writes>` / `c1-g2-<writes>`, e a terceira falha incrementa `current_cycle` para `2` (ou `ESCALATE` se `max_cycles == 1`).
   - Sucesso subsequente do `command` limpa `gate_retries_used`.
   - Desserialização de `state.json` / `frozen.json` antigos sem os novos campos continua funcionando.
4. **Relatório `.loops/loop-usage/` (`engine.rs`, `cli.rs`, `report.rs` / `usage_report.rs`):**
   - Ao finalizar uma run (`PASS`, `ESCALATE`, `ERROR`, `CANCELLED`), gera `<run-id>.md` e `<run-id>.json` em `usage_dir` com resumo, tabela passo a passo (`% cache hit` incluso) e totais geral, por `role` e por `provider:model`.
   - `loop init` cria `.loops/loop-usage/` e `.loops/loop-usage/.gitignore` (`*\n`) sem seguir symlinks.
   - `loop clean --yes` remove `.loops/runs/<id>` mas preserva integralmente `.loops/loop-usage/<id>.md` e `.loops/loop-usage/<id>.json`.
   - `loop result` permanece inalterado em 5 linhas (Context Firewall preservado).
