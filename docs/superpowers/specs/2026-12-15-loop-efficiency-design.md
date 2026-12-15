# Loop: eficiência de tokens, Reviewer diff-only, Auto-fix/Fast-Gate, Lazy Critic e aviso de silêncio

**Data:** 2026-12-15 · **Status:** rascunho para aprovação · **Origem:** estende `2026-12-01-loop-efficiency-top3-design.md`, `2026-11-26-loop-notify-noise-design.md` e `2026-12-11-loop-reliability-campaigns-design.md`.

---

## 1. Intenção e motivação (o porquê)

Na operação real de loops (`worker-reviewer`, `planner-worker-reviewer`, `worker-reviewer-critic`) e campanhas com `--detach` (Herdr/Tern) ou ferramentas externas (Antigravity Desktop), três problemas concentram o custo e o atrito operacional:

1. **Custo de tokens dominado pelo `reviewer`:** em `worker-reviewer`, o `reviewer` roda como agente completo com acesso irrestrito ao repositório, recebe apenas caminhos em `.tchelvis-loop/in/` (forçando múltiplos turnos de `Read`), recebe `campaign-context.md` inteiro (até 256 KiB) e um `current.diff` de 3 linhas de contexto. Para entender o diff, abre arquivos de 9k–12k linhas (`engine.rs`, `cli.rs`), multiplicando tokens de entrada. Nos ciclos 2+, não recebe o próprio `review.md` anterior, relê tudo do zero e frequentemente muda de critério (*goalpost shifting*).
2. **Retrabalho evitável (`RETRY`):** o `worker` e o `gate` executam build/lint/test em dobro, e falhas puramente mecânicas (formatação, imports) hoje devolvem o fluxo para um cold start inteiro de LLM no `worker`. Além disso, `worker-reviewer-critic` executa o `critic` incondicionalmente até em diffs triviais de 15 linhas.
3. **Verificação manual de loops mudos sem queimar tokens do orquestrador:** loops saudáveis em `--detach` **não devem acordar** o agente chamador. Hoje, porém, quando uma etapa trava sem emitir saída, o loop fica até 10–20 min (`stall_secs = 600` / `tool_stall_secs = 1200`) sem nenhum sinal, obrigando o operador a conferir manualmente. Ao mesmo tempo, matar agressivamente uma etapa ociosa quebraria modelos com *thinking* longo no servidor.

---

## 2. Objetivos, não objetivos e anti-objetivos

### Objetivos
1. **Frente 1 — Reviewer L1 diff-only (1 turno):** entregar `input.md` + `passed_gates` + `current.diff` (`-U8`) + `review.md` anterior (ciclos 2+) inline no prompt, sem `campaign-context.md` por padrão, desabilitando ferramentas em `claude`/`pi`, capturando a resposta direto do stream JSON, e introduzindo `CONFIDENCE: HIGH | LOW`.
2. **Frente 2 — Auto-fix determinístico + Fast-Gate no `bwrap`:** rodar formatadores determinísticos escopados apenas aos arquivos alterados pelo worker antes dos `checks` do `gate` (com rollback automático se tocar fora do escopo), ajustar presets com checks rápido→lento e `gate_retries = 1`, e informar o `worker` dos checks do `gate` seguinte para eliminar duplicação.
3. **Frente 3 — Silêncio saudável + aviso não-destrutivo de travamento:** zero mensagens ao orquestrador enquanto houver progresso (stdout, stderr, disco ou CPU); emitir **no máximo 1 aviso não-destrutivo** mantendo a run viva quando uma etapa ficar muda além de `warn_stall_secs` (padrão `300s`) ou quando o heartbeat do engine congelar, cancelando automaticamente o aviso se a atividade voltar ou a run finalizar.
4. **Frente 4 — Lazy Critic (L2 condicional):** executar `critic` apenas quando algum gatilho disparar (`CONFIDENCE: LOW`, `VERDICT: ESCALATE` via `on_escalate`, diff truncado, caminho sensível por glob, tamanho de diff acima do limite, ou re-verificação obrigatória após `RETRY` do próprio `critic` em ciclo anterior); caso contrário, registrar `SKIPPED` (0 tokens) e concluir.
5. **Frente 5 — Otimizações de infra sem mudança de comportamento:** `WorkspaceSampler` com baseline lazy e execução apenas sob silêncio; cache em memória de `changed_files`/`diff`/`numstat` pela tree atual; e preflight *deferred* (checagem free bloqueante no Level 1, sem probe pago Level 3) para modelos de `escalate` (ciclo 2+) e estágios condicionais.

### Não objetivos
- **Reuso de sessão do `worker` entre `gate_retries`/ciclos:** adiado para especificação própria por acoplar persistência de sessão específica de cada provider e ciclo de vida concorrente com o `gate`.
- **`delta.diff` / `last_reviewed_tree`:** rejeitado nesta fase pela fragilidade com `loop resume` e risco de ocultar regressões líquidas; enviar o `review.md` anterior + `current.diff` resolve *goalpost shifting* sem novo estado de árvore.
- **Execução de formatadores/scripts no host fora do `bwrap`:** vedado pela decisão de `2026-12-10` em `docs/DECISIONS.md`.
- **Montar `--ro-bind` no workspace de estágios `command` (`gate`):** runners (`pytest`, `cargo test` sem `build_cache`, `jest`) escrevem caches gitignored no workspace e falhariam com `EROFS`.
- **Pular o `snapshot()` inicial da run via `base_tree()`:** ganho marginal (~50 ms uma única vez) frente ao risco de divergência em CRLF/LFS/caches clonados no `resume`.

### Anti-objetivos (o que caracteriza falha mesmo se "funcionar")
- Acordar o agente orquestrador com falsos positivos em runs saudáveis ou em avisos atrasados depois que a etapa já recuperou ou terminou.
- Permitir que um erro de formatador ou `.loops/autofix.sh` gere `SCOPE_VIOLATION` fatal culpando o `worker`, ou permita execução de script editado pelo próprio `worker` no workspace.
- Permitir que `outcome = "SKIPPED"` no Lazy Critic acione `auto_demote` em `routing.rs`, marque `partial = true` em `state::sum_usage`, trave `campaign --auto-merge`, ou converta `VERDICT: ESCALATE` em `PASS`.
- Quebrar leitura de `state.json`, `frozen.json`, `orch.db` ou workflows TOML existentes.

---

## 3. Restrições e invariantes

1. **Retrocompatibilidade total:** todos os novos campos em `Workflow`, `Stage`, `RunState` (+ `RunStateRaw`), `Execution`, `FrozenRunConfig` e `RawProjectLoopsConfig` devem usar `#[serde(default)]`. `LOOP_STATE_SCHEMA_VERSION` permanece `1`.
2. **Paridade de registro:** toda nova chave TOML deve ser registrada em `WORKFLOW_KEYS` / `STAGE_KEYS` (`src/loops/workflow.rs`), `UnresolvedWorkflow` / `UnresolvedStage`, ambos os ramos de `models::resolve_workflow` (`src/loops/models.rs` — preservando os campos sem zerá-los), `RunStateRaw -> RunState` (`src/loops/state.rs`) e `RawProjectLoopsConfig` (`src/loops/config.rs`, que tem `#[serde(deny_unknown_fields)]`).
3. **Fronteiras de segurança do sandbox:**
   - Todo comando de `autofix` roda dentro do sandbox via `wrap_for_command` (respeitando `command_network = false` / `--unshare-net` e zero credenciais LLM).
   - Comandos customizados de `autofix` e `.loops/autofix.sh` do repositório entram no digest de confirmação `repo_choices_digest` (`src/loops/models.rs`).
   - Toda gravação em `.tchelvis-loop/in/` usa `prepare_exchange` (`O_NOFOLLOW` + `O_CREAT|O_EXCL`).
4. **Reaproveitamento de infraestrutura existente:** reusar `pattern_matches_path` (`engine.rs:1284`), `prepare_exchange` (`artifacts.rs:198`), `is_noisy_diff_path` e `run_bounded_git_diff` (`workspace.rs:81,139`), `render_passed_gates_section` (`adapters.rs:900`), `floor_char_boundary` (`engine.rs:1866`), `sanitize_multiline` (`report.rs:35`), `parse_cycle_artifact` (`report.rs:109`), `TomlDuration::to_secs_allow_zero` (`config.rs:661`) e `collect_tree_cpu_sample` (`process.rs:709`).

---

## 4. Abordagens consideradas

1. **Abordagem 1 — Modular e incremental no engine atual *(escolhida)*:**
   - Implementa as 5 frentes como capacidades ortogonais e retrocompatíveis no engine existente, entregáveis em ondas independentes (1. Infra + Reviewer L1 → 2. Auto-fix + Fast-Gate → 3. Lazy Critic → 4. Aviso não-destrutivo de silêncio).
   - *Trade-off:* cobre todas as dores prioritárias com baixo risco e zero quebra de campanhas/resume; deixa reuso de sessão do worker como evolução futura isolada.
2. **Abordagem 2 — "Token-First" em duas fases (Frentes 1, 2 e 4 agora; 3 e 5 depois):**
   - Menor escopo inicial focado apenas no custo de tokens, mas adia a solução para acompanhamento de loops mudos e cortes de overhead de I/O/preflight.
3. **Abordagem 3 — Abordagem 1 + reuso de sessão `--interactive` do Worker nos `gate_retries`:**
   - Economia extra quando o `fast-gate` falha por erro de compilação/tipo, mas exige manter `bwrap` + scratch dir + `InteractiveSession` vivos concorrendo com o `gate` e beneficia apenas `--interactive`.

**Motivo da escolha:** a Abordagem 1 resolve as três dores declaradas (custo do reviewer, retrabalho e monitoramento silencioso sem tokens do orquestrador) com superfícies de risco isoladas e testáveis por módulo.

---

## 5. Desenho detalhado

### Frente 1 — Reviewer L1 Diff-Only (1 turno, `CONFIDENCE: HIGH | LOW`)

#### 5.1.1 Schema TOML e validação (`src/loops/workflow.rs`, `assets/loops/workflows/*.toml`)
- Adicionar `#[serde(default, skip_serializing_if = "is_false")] pub diff_only: bool` em `Stage` e `UnresolvedStage` (`STAGE_KEYS` ganha `"diff_only"`).
- **Validação estática:** rejeitar `diff_only = true` quando `stage.is_command()`, quando `stage.edits == true`, ou quando `stage.writes.is_none()`.
- **Presets:** ativar `diff_only = true` no estágio `review` em `worker-reviewer.toml`, `planner-worker-reviewer.toml` e `worker-reviewer-critic.toml`.

#### 5.1.2 Montagem do prompt inline e orçamento por transporte (`src/loops/adapters.rs`, `src/loops/engine.rs`, `src/loops/workspace.rs`)
- **Artefatos incluídos quando `stage.diff_only == true`:**
  - `input.md` (sempre) e `design.md` (se listado em `stage.reads` e existente).
  - `resume.md` (sempre preservado quando existir em `run_dir` — `run_level_reads` passa a filtrar **apenas** `campaign-context.md` quando `diff_only = true`, salvo se `campaign-context.md` constar explicitamente em `stage.reads`).
  - `domain-*.md`: omitido por padrão em `diff_only`, salvo se `"domain"` constar em `stage.reads`.
  - `passed_gates` (via `render_passed_gates_section`).
  - **Histórico de divergência (ciclos 2+):** detectado pela existência de arquivos arquivados `c<k>-<writes>` em `run_dir` via `parse_cycle_artifact` (não por `current_cycle > 1`, evitando falso vazio quando `gate` avançou ciclo antes do 1º review). Injeta o último `c<k>-<writes>` (cap de `8 KiB`) com instrução explícita para conferir se os apontamentos anteriores foram resolvidos sem reabrir código intacto.
  - **`current.diff` com contexto expandido (`-U8`):** gerado via novo método no trait `Workspace` (mantendo `is_noisy_diff_path` para lockfiles/gerados). O arquivo `run_dir/current.diff` continua sendo gravado completo (até `MAX_DIFF_BYTES = 2 MiB`) para consumo do `critic` e `report.md`.
- **Extensão retrocompatível do trait `Workspace` (`src/loops/workspace.rs`):**
  - `fn diff_with_context(&self, tree: &str, context_lines: u32) -> Result<String>` (default delega para `self.diff(tree)`).
  - `fn diff_stat_all(&self, tree: &str) -> Result<String>` (default retorna `Ok(String::new())`; em `GitWorkspace` executa `git diff --stat --no-ext-diff --no-textconv --submodule=short <base_tree> <tree>`).
  - `fn diff_numstat(&self, tree: &str) -> Result<DiffStats>` (retorna `{ added_lines, deleted_lines, non_noisy_files, touched_paths_including_renames }` via `git diff --numstat -z --no-renames`, ignorando binários `-` e `is_noisy_diff_path`).
- **Orçamento de prompt total por transporte (calculado por candidato dentro do loop de fallback em `engine.rs:3405`):**
  - `Provider::Agy` (`argv`): teto **total** de `80 KiB` (garante folga abaixo de `MAX_AGY_PROMPT_BYTES = 100 KiB` inclusive com role + wrappers + orçamento de etapa; se um fallback cair de `claude` para `agy`, o prompt é re-renderizado no teto de `80 KiB`).
  - `Provider::Claude | Provider::Pi | Provider::Opencode` (`stdin`): teto **total** de `200 KiB`.
  - **Ordem de prioridade ao truncar:** (1) contrato/role + `passed_gates` + `resume.md`, (2) `input.md` (cap `24 KiB`) + `design.md` (cap `16 KiB`), (3) último `c<k>-<writes>` (cap `8 KiB`), (4) `diff_stat_all` (sempre preservado), (5) corpo de `current.diff` ocupando o restante do orçamento; se truncado, anexa `[tchelvis: diff truncado]` em fronteira UTF-8/linha e seta `diff_truncated = true` no engine para o ciclo atual.

#### 5.1.3 Execução por provider, sandbox isolado e captura de saída (`src/loops/adapters.rs`, `src/loops/engine.rs`, `src/loops/sandbox.rs`)
- **Sempre headless:** `ProcessStageRunner::run_inner` força execução one-shot (ignora `ExecutionMode::Interactive`) para `stage.diff_only == true`; `interactive_providers()` exclui provedores usados apenas em estágios `diff_only`.
- **`claude` e `pi` (sem tools, isolamento máximo):**
  - `claude`: `--tools ""`, `--system-prompt <system_prompt>` (mesmo padrão validado em `preflight.rs:272-277`, validando ausência de NUL e teto seguro de argv).
  - `pi`: `--no-tools`, `--system-prompt <system_prompt>` (`preflight.rs:278-282`).
  - **Diretório de trabalho isolado:** em vez de montar o workspace, executar com `cwd` em um diretório temporário vazio (`ProbeTempDir` sob `run_dir`/scratch, montado `--ro-bind` no `bwrap`), omitindo `prepare_exchange`, `workspace_cache_overlays` e `snapshot()` pós-etapa. Isso impede carregamento acidental de `.claude/settings.json` (hooks) ou `CLAUDE.md` do workspace e elimina 100% da mutabilidade do workspace em O(1).
- **`agy` e `opencode` (ferramentas ainda presentes no CLI):**
  - Mantêm `prepare_exchange` e `snapshot()` pós-etapa; o prompt inline inclui contrato explícito instruindo resposta direta em 1 turno sem usar ferramentas e sem gravar arquivos.
- **Captura da resposta no `EventParser` (`AdapterResult.response_text: Option<String>` / `StageResult.response_text: Option<String>`):**
  - `claude`: `result.result` somente quando `is_error != Some(true)` (fallback: concatenar blocos `type == "text"` da última mensagem `type == "assistant"`).
  - `agy`: `result.response` somente quando `status == Some("SUCCESS")` (fallback: `text_delta` concatenado do último `step_update` `agent_response`).
  - `pi`: última mensagem `message_end` com `role == "assistant"` e `stopReason` diferente de `"error"|"aborted"`, concatenando **somente** blocos `type == "text"` (ignorando `type == "thinking"`).
  - `opencode`: resetar o buffer de texto a cada `step_start` e concatenar `part.text` de eventos `type == "text"` do último passo não vazio (evita misturar narração pré-tool).
  - **Persistência e fallback de captura:** validar tamanho `<= MAX_ARTIFACT_BYTES` (1 MiB) e redigir segredos antes de salvar em `run_dir/<writes>` e `c{cycle}-<writes>`. Para `claude`/`pi` (`--tools ""`/`--no-tools`), usar exclusivamente `response_text`. Para `agy`/`opencode`, testar `response_text` primeiro; se `parse_verdict()` retornar `None` e `.tchelvis-loop/out/<writes>` existir, fazer fallback para `collect_output()`.
- **Contrato de role (`assets/loops/roles/reviewer.md`):** quando `diff_only == true`, o `build_prompt` omite as seções de leitura/escrita em `.tchelvis-loop/in|out/` e anexa o contrato autoritativo de saída direta em stdout (sobrescrevendo eventuais instruções legadas de `.loops/roles/reviewer.md` antigos).

#### 5.1.4 `CONFIDENCE: HIGH | LOW` e fallback em workflows sem `critic` (`src/loops/verdict.rs`, `src/loops/state.rs`, `src/loops/engine.rs`)
- **Parsing (`verdict.rs`):**
  - Adicionar `pub enum Confidence { High, Low }` e `pub fn parse_confidence(text: &str) -> Confidence` (inspeciona **apenas** a linha não vazia imediatamente acima de `VERDICT:`, aceitando `CONFIDENCE: HIGH` ou `CONFIDENCE: LOW` case-insensitive sem `*`/`_`/`\``; se ausente ou não reconhecida, assume `Confidence::High`).
  - **Corrigir `verdict::summary_line()`:** pular a linha `VERDICT:` **e** qualquer linha `CONFIDENCE:` imediatamente acima dela antes de selecionar a linha de resumo humano.
  - Adicionar `#[serde(default, skip_serializing_if = "Option::is_none")] pub confidence: Option<Confidence>` em `Execution` (`state.rs`).
- **Comportamento em workflows sem `critic` (`worker-reviewer`, `planner-worker-reviewer`):**
  - Se um estágio `diff_only` cuja transição `on_pass` aponta diretamente para `"done"` retornar `VERDICT: PASS` com `Confidence::Low` **ou** tiver `diff_truncated == true`, o engine executa automaticamente **no máximo 1** re-revisão do mesmo estágio com ferramentas somente-leitura habilitadas (repassando a nota L1 em `.tchelvis-loop/in/`), antes de aceitar `PASS`. Em `worker-reviewer-critic` (`on_pass = "critic"`), esse sinal é entregue diretamente ao Lazy Critic (Frente 4).

---

### Frente 2 — Auto-fix determinístico + Fast-Gate no `bwrap` (embutido no `gate`)

#### 5.2.1 Schema TOML e segurança (`src/loops/workflow.rs`, `src/loops/models.rs`)
- Adicionar campo `autofix` em `Stage` / `UnresolvedStage` (`STAGE_KEYS`, permitido **apenas** em etapas `command`):
  - Representação TOML inequívoca (`AutofixMode`, `#[serde(default)]`):
    - `autofix = false` (ou omitido) → `AutofixMode::Off` (padrão retrocompatível para workflows customizados).
    - `autofix = true` → `AutofixMode::Auto` (padrão nos 3 presets).
    - `autofix = "<comando>"` → `AutofixMode::Command(String)` (validado com `MAX_COMMAND_BYTES`, sem NUL e não vazio).
- **Confirmação de repositório (`models.rs`):**
  - Incluir `st.autofix` no `repo_choices_digest` (comandos customizados `autofix = "<cmd>"` em workflows do repo exigem `tchelvis loop models confirm`).
  - Para `.loops/autofix.sh` em workflows **preset** sem `.loops/models.toml`, seguir a mesma UX de `.loops/gate.sh`: **não** forçar bloqueio de `needs_confirmation()` em `--detach`/campanhas; quando a confirmação de repositório já estiver ativa (`models.toml` ou workflow custom), incluir o hash do conteúdo base de `.loops/autofix.sh` no `repo_choices_digest`.
  - **Proteção contra adulteração pelo worker:** em `AutofixMode::Auto`, `.loops/autofix.sh` só tem precedência se existir no repo base, for arquivo regular não-symlink **e não constar em `changed_files`**. Se o worker criou ou modificou `.loops/autofix.sh`, o engine recusa executá-lo e registra aviso no log.

#### 5.2.2 Execução transacional dentro do `bwrap` (`src/loops/engine.rs`, `src/loops/artifacts.rs`, `src/loops/sandbox.rs`)
- Executado no início da etapa `command`, **antes** de rodar `checks`, usando `wrap_for_command` (`--unshare-net` quando `command_network = false`, sem credenciais LLM).
- **Lista segura de arquivos alterados:**
  - Obter `changed_files` da tree atual (via cache da Frente 5) e filtrar no host para **somente arquivos regulares existentes não-symlink** (descarta arquivos deletados e symlinks).
  - Se a lista filtrada estiver vazia, pular `autofix`.
  - Gravar a lista NUL-delimited em `.tchelvis-loop/in/changed-files.nul` via `prepare_exchange` (`O_NOFOLLOW`), e injetar `TCHELVIS_CHANGED_FILES=.tchelvis-loop/in/changed-files.nul` em `SandboxedCommand.env`.
- **Formatadores do modo `Auto` (offline-only, por arquivo, nunca `cargo clippy --fix` nem `npx`/`uvx`):**
  - Rust (`.rs`): `rustfmt --edition <edição detectada em Cargo.toml, padrão 2021> --` via `xargs -0`.
  - Python (`.py`): `ruff format --` (se `ruff` disponível no `PATH`).
  - JS/TS (`.js`, `.ts`, `.jsx`, `.tsx`, `.json`, `.css`): `./node_modules/.bin/biome format --write --` ou `./node_modules/.bin/prettier --write --` (apenas binários locais, sem download).
  - Go (`.go`): `gofmt -w --`.
  - Ferramenta ausente sai com código 0 silenciosamente.
- **Timeout e tratamento de falhas:**
  - Timeout limitado a `min(60s, stage_remaining)`.
  - Log salvo em `logs/c{cycle}-{exec_seq:02}-{stage_id}-autofix.log`.
  - Erro de infraestrutura (`ENOSPC`, falha de mount `bwrap` classificada por `infra::classify_error`) pausa a run (`RunStatus::Paused`). Erro de execução do formatador é não-fatal (segue para `checks`).
- **Rollback transacional de escopo:**
  - Captura `pre_autofix_tree = current_tree`. Após `autofix`, captura `post_autofix_tree = snapshot()`.
  - Se `post_autofix_tree != pre_autofix_tree`: verifica que todo arquivo alterado entre `pre_autofix_tree` e `post_autofix_tree` pertence aos arquivos filtrados do worker, não viola `allowed_files` (`find_scope_violations_with_ignore`), e não alterou `.gitattributes`/`.gitmodules`.
  - **Em caso de violação:** executa `workspace.restore(&pre_autofix_tree)`, registra aviso no `autofix.log` e prossegue com `pre_autofix_tree` — **nunca** gera `SCOPE_VIOLATION` fatal culpando o worker.
  - **Se limpo:** atualiza `current_tree = Some(post_autofix_tree)`, limpa `passed_gates`, usa `post_autofix_tree` como `prev_tree` da checagem pós-`checks` (`edits = false`). Se os `checks` seguintes falharem, anexa 1 linha no topo de `gate.log`: `[tchelvis: autofix formatou N arquivo(s) antes dos checks]`.
- **Contabilização:** `autofix` **não** insere uma `Execution` separada em `state.executions` (evita distorcer `ReworkMetrics::command_stage_reruns` e `campaign_cli.rs` `gate_green`).

#### 5.2.3 Fast-Gate nos presets e desduplicação Worker ↔ Gate (`assets/loops/workflows/*.toml`, `assets/loops/roles/worker.md`, `src/loops/adapters.rs`)
- **Presets (`worker-reviewer.toml`, `planner-worker-reviewer.toml`, `worker-reviewer-critic.toml`):**
  - Configurar `autofix = true` e `gate_retries = 1` (evita até 9 tentativas no modelo mais fraco antes da escalada do ciclo 2; `repeated_root_cause` já corta falhas idênticas consecutivas).
  - Na ramificação JS/TS do comando padrão, ordenar **lint/typecheck antes de test** (`build`/`lint` → `test`) para falha rápida sem duplicar `.loops/gate.sh`.
- **Aviso ao `worker`:**
  - `build_prompt` recebe os checks da próxima etapa quando `stage.edits == true` e `stage.next` aponta para uma etapa `command`: se o `gate` usar `checks` customizados ou `gate_cmds` do ticket, injeta os comandos sanitizados/truncados (até 240 chars); se usar o comando polyglot padrão dos presets, injeta um resumo enxuto de 1 linha (`gate automático do projeto: build/lint/test`) em vez do bloco shell de 600 bytes.
  - `worker.md` instrui o worker a rodar apenas validações focadas/unitárias do que alterou e deixar build completo + suíte inteira pro `gate`.

---

### Frente 3 — Silêncio saudável + Aviso não-destrutivo de travamento

#### 5.3.1 Configuração e sinal unificado de atividade (`src/loops/config.rs`, `src/loops/workflow.rs`, `src/loops/process.rs`, `src/loops/engine.rs`)
- **Limiar único:** `warn_stall_secs: Option<u64>` em `Workflow` (`WORKFLOW_KEYS`, usando `TomlDuration::to_secs_allow_zero`) e `warn_stall_secs: u64` em `LoopsConfig` (padrão `300`, `0` desabilita).
  - **Regra de validação e retrocompatibilidade *(decisão do designer)*:** quando `warn_stall_secs` for declarado **explicitamente** no TOML do workflow com valor `> 0` e `>= stall_secs` (quando `stall_secs > 0`), rejeitar no parse. Quando **omitido** no workflow, herda `LoopsConfig.warn_stall_secs`; se o valor herdado for `>= workflow.stall_secs`, desabilita silenciosamente (`0`) para nunca quebrar workflows legados com `stall_secs <= 300`.
- **Unificação de atividade sem alterar `RunState`/`RunStateRaw`:**
  - `RunState` já persiste `last_activity_at_ms`, `heartbeat_at_ms` e `active_stage` (`stage_id`, `started_at_ms`) a cada 10s via `pulse`.
  - Em `process::run_process_with_budget` (`process.rs:1455-1538`), garantir que **tanto `stderr` (`saw_io_bytes`) quanto progresso de CPU dos filhos (`cpu_progress`)** chamem `pulse(true)` — igualando `run_interactive_stage` (`engine.rs:516-527`). Assim, qualquer trabalho real (compilação silenciosa com CPU, saída em stdout/stderr ou escrita em disco) atualiza `state.last_activity_at_ms`.

#### 5.3.2 Emissão não-destrutiva em Foreground / Antigravity Desktop (`src/loops/engine.rs`, `src/loops/live_watch.rs`)
- Na thread de heartbeat de `Engine::run` (`engine.rs:2296`), quando `caller.is_none()` e `warn_stall_secs > 0`: se `active_stage` estiver ativo e `now_ms - last_activity_at_ms >= warn_stall_secs * 1000`, imprimir **1 única linha** no `stderr` por `(stage_id, active_stage.started_at_ms)`:
  `[tchelvis] aviso: etapa '<id>' (c<N>) sem atividade há <X>s — loop continua rodando (use 'tchelvis loop watch <run_id>' ou 'stop')`.
- Se `last_activity_at_ms` avançar, limpar a flag em memória; a run **permanece viva** até os limites hard (`stall_secs` / `tool_stall_secs`).
- `live_watch::render_snapshot` e `loop status` exibem também o tempo desde `last_activity_at_ms` quando acima de `warn_stall_secs`.

#### 5.3.3 Emissão no Daemon / Herdr (`--detach`) e ciclo de vida no `orch.db` (`src/loops/watch.rs`, `src/orch/store.rs`, `src/loops/cli.rs`)
- `watch_one` (`watch.rs:180`) passa a carregar `state.json` uma vez para runs `RUNNING` cujo `caller_is_alive_for_delivery` é verdadeiro, avaliando duas condições (zero mensagens quando saudável):
  1. **Etapa silenciosa:** `active_stage` presente e `now_ms - state.last_activity_at_ms >= warn_stall_ms` → ID deduplicado `msg_loop_warn_<run_id>_<started_at_ms>`.
  2. **Engine congelado (heartbeat parado):** rastreador em memória no daemon mapeando `run_id -> (last_seen_heartbeat_ms, first_seen_monotonic: Instant)` (imune a saltos de relógio em sleep/suspend do SO e preservando o contrato do teste `live_engine_with_old_heartbeat_is_not_killed`!). Se `heartbeat_at_ms` permanecer inalterado por `>= 120s` de tempo monotônico do daemon enquanto `engine_pid` está vivo e `now_ms - started_at_ms > ENGINE_START_GRACE_MS` → ID deduplicado `msg_loop_warn_<run_id>_hb_<heartbeat_at_ms>`.
- **Ciclo de vida no `orch.db` (`store.rs`):**
  - `record_loop_warning(run_id, msg_id, caller_terminal, body, now_ms)`: faz `INSERT OR IGNORE INTO runs (id, ..., status) VALUES ('loop_' || run_id, ..., 'active')` (respeitando a FK `messages.run_id REFERENCES runs(id)`) e `INSERT OR IGNORE INTO messages` **sem delay de `LOOP_NOTIFY_GRACE_MS`** (a etapa já passou `warn_stall_secs` em silêncio). **Política de entrega com chamador ocupado *(decisão do designer)*:** a mensagem permanece `pending` no `DeliveryScheduler` (`delivery.rs` inalterado) até o chamador ficar ocioso — sendo auto-cancelada por `ack_loop_warnings` se a etapa recuperar ou finalizar antes — e, após a **primeira entrega**, é excluída do requeue de 30s em `requeue_expired_pointers_detailed` (`store.rs`), garantindo no máximo 1 entrega sem spam tardio. **Nunca** altera `loop_runs.notify_state` (reservado para a notificação final).
  - `ack_loop_warnings(run_id, caller_terminal: Option<&str>, now_ms)`: marca como `acknowledged` todas as mensagens `id LIKE 'msg_loop_warn_' || run_id || '_%'` ainda em `pending`/`delivered`/`delivery_stalled`, sem tocar em `loop_runs.notify_state`.
  - **Auto-cancelamento (zero ruído tardio):** chamar `ack_loop_warnings`:
    1. Em `watch_loops`, imediatamente quando uma run `RUNNING` recupera atividade (`now_ms - last_activity_at_ms < warn_stall_ms` e heartbeat voltou a avançar).
    2. Em `record_loop_final` (que também atualiza `runs.status = 'completed'`).
    3. Em `mark_loop_undelivered` quando o terminal chamador morre.
    4. Em `cmd_status`, `cmd_watch`, `cmd_inspect`, `cmd_result` e `cmd_report` quando invocados pelo terminal chamador — **inclusive enquanto `status == Running`** (estendendo `ack_read_notice` em `cli.rs:6643` e adicionando a chamada em `cmd_watch`).

---

### Frente 4 — Lazy Critic (L2 condicional)

#### 5.4.1 Schema TOML e validação de grafo (`src/loops/workflow.rs`, `src/loops/config.rs`, `assets/loops/workflows/worker-reviewer-critic.toml`)
- **Roteamento de `ESCALATE`:** adicionar `#[serde(default, skip_serializing_if = "Option::is_none")] pub on_escalate: Option<String>` em `Stage`/`UnresolvedStage` (`STAGE_KEYS`).
  - Válido apenas em estágios `verdict_gate = true`; proibido apontar para `"done"` ou para si mesmo.
  - Incluído em: validação de alvos desconhecidos, alcançabilidade direta/reversa, **detecção de ciclos sem incremento de ciclo** (DFS sobre `{next, on_pass, on_escalate}`, rejeitando `review -> critic -> review`) e BFS do `preflight.rs`.
  - **Regra de entrada:** chegar a um estágio via `on_escalate` **executa o estágio incondicionalmente** (ignora `[stages.when]`), impedindo que um `ESCALATE` seja pulado e convertido em `PASS`.
- **Condição `[stages.when]` (`StageCondition`, `#[serde(default)]`):**
  - Proibida no primeiro estágio do workflow; exige alvo de saída (`on_pass` ou `next`).
  - Campos (OR lógico — dispara se **qualquer** gatilho configurado bater):
    - `on_low_confidence: bool` (dispara se o estágio de veredito anterior emitiu `Confidence::Low`).
    - `on_truncated_diff: bool` (dispara se o estágio `diff_only` anterior teve `diff_truncated == true`).
    - `paths: Vec<String>` (globs avaliados via `engine::pattern_matches_path` contra todos os caminhos tocados em `base_tree..current_tree`, incluindo ambos os lados em renames).
    - `min_diff_lines: Option<usize>` (dispara quando `added_lines + deleted_lines > min_diff_lines` via `diff_numstat`, excluindo binários e `is_noisy_diff_path`).
    - `min_diff_files: Option<usize>` (dispara quando `non_noisy_files > min_diff_files`).
- **Extensão por projeto (`.loops/config.toml`):** adicionar bloco opcional `[critic] sensitive_paths = [...]` em `RawProjectLoopsConfig` (`src/loops/config.rs`), que **estende** `when.paths` do estágio `critic` (sem substituir o que o workflow já declara).
- **Preset `worker-reviewer-critic.toml`:**
  - `review`: `diff_only = true`, `on_pass = "critic"`, `on_retry = "implement"`, `on_escalate = "critic"`.
  - `critic`: mantém acesso somente-leitura completo ao repo (`diff_only = false`), sem `on_escalate` (o `ESCALATE` do `critic` sempre encerra a run), e bloco `[stages.when]` com `on_low_confidence = true`, `on_truncated_diff = true`, `min_diff_lines = 400`, `min_diff_files = 10`, `paths = []`.

#### 5.4.2 Execução, sticky re-verification e correção de consumidores (`src/loops/engine.rs`, `src/loops/routing.rs`, `src/loops/state.rs`, `src/loops/cli.rs`, `src/loops/campaign_cli.rs`)
- **Invariante *sticky* e continuidade em `loop resume` *(decisão do designer)*:**
  - Se um estágio condicional já emitiu `Verdict::Retry` em algum ciclo anterior da mesma run, ele **não pode ser pulado** nos ciclos seguintes (precisa confirmar que suas próprias objeções arquiteturais foram resolvidas).
  - Em `loop resume`: `FrozenRunConfig` e `Engine::with_resume` propagam `sticky_stages: Vec<String>` (estágios condicionais que emitiram `RETRY` na run pai) e `force_start_stage: bool` (verdadeiro quando o `start_stage` foi alcançado via `on_escalate`, `CONFIDENCE: LOW` ou `diff_truncated` na run pai). Além disso, `compute_resume_point` (`cli.rs`) avança um último resultado `"ESCALATE"` para `stage.on_escalate` quando definido. Assim, retomar uma run pausada/interrompida nunca pula um `critic` obrigatório nem converte `ESCALATE` em `PASS`.
- **Quando pulado:**
  - Registra `Execution` com `outcome = "SKIPPED"`, `provider: None`, `model: None`, `usage: Usage::default()`, `verdict: None`, `error: None` (detalhe `"lazy: nenhum gatilho acionado"` no `report.md`).
  - Transita via `on_pass` (ou `next`). Se o destino for `"done"`, preserva o `last_verdict_summary` (resumo do `review`) em `RunState.summary`.
- **Correções obrigatórias nos consumidores de `state.executions`:**
  - `routing::failure_kind_for_execution` (`routing.rs:47`): retornar `None` para `"SKIPPED"` e para `"ESCALATE"` *(decisão do designer: `VERDICT: ESCALATE` é sinal legítimo de ambiguidade/delegação ao `critic`, não defeito do modelo L1, evitando rebaixamento indevido no `auto_demote`)*.
  - `routing::consecutive_non_infra_failures` (`routing.rs:93`): `continue` em `"SKIPPED"` e em `"ESCALATE"` (não conta falha nem zera sequência).
  - `engine::infra_failure_provider` (`engine.rs:1682`): ignorar `"SKIPPED"`.
  - `state::sum_usage` (`state.rs:652`): pular execuções com `outcome == "SKIPPED"` (não marca `partial = true`).
  - `cli::compute_resume_point` (`cli.rs:4842`): avançar o estágio quando o último resultado for `"SKIPPED"`.
  - `campaign_cli::SubprocessLoopDispatcher::dispatch` (`campaign_cli.rs:691`): calcular `review_approved` acompanhando o último veredito não-`SKIPPED` de estágios `reviewer` **ou** `critic`, de modo que `review (ESCALATE) → critic (PASS)` aprove `[campaign.auto_merge]`.

---

### Frente 5 — Otimizações de infraestrutura (zero mudança de comportamento)

1. **`WorkspaceSampler` lazy e somente sob silêncio (`src/loops/engine.rs`, `src/loops/process.rs`):**
   - Trocar `last_fingerprint` para `Option<WorkspaceFingerprint>` inicializado como `None` (zero walk em `WorkspaceSampler::new()`).
   - Medir silêncio a partir de `stdout` **e** `stderr` (`saw_io_bytes` em `process.rs:1430`). Só executar o 1º walk (capturando baseline, retornando `false`) após `>= 30s` contínuos sem I/O; depois comparar a cada `10s` enquanto persistir o silêncio, e zerar o baseline se novo I/O chegar.
   - Não instanciar `WorkspaceSampler` para estágios `diff_only` sem tools (`claude`/`pi`).
   - Pular recursão em `node_modules`, `.venv`, `dist`, `.next` (e em `target` quando `build_cache` estiver montado fora do workspace; quando `target` for local, checar apenas mtime do diretório ou depender de `cpu_progress`).
2. **Cache de `changed_files` / `diff` / `numstat` pela tree atual (`src/loops/engine.rs`):**
   - Manter um cache de entrada única `Option<TreeDiffCache>` indexado pelo hash de `current_tree` (invalidado automaticamente quando `current_tree` muda), armazenando sob demanda `changed_files`, `diff_stat_all`, `diff_numstat` e `diff_by_context`. Elimina subprocessos `git` repetidos entre `autofix`, `review`, `critic` e finalização da run sem crescimento ilimitado de memória.
3. **Preflight `deferred` para `escalate` (ciclo 2+) e estágios condicionais (`src/loops/preflight.rs`, `src/loops/cli.rs`):**
   - Adicionar `pub deferred: Vec<ProbeTarget>` em `SplitProbeTargets` e parâmetro `start_cycle: u32` em `probe_targets_split` (`1` em `loop run`, `resume_pt.start_cycle` em `loop resume`).
   - Alocam-se em `deferred` (em vez de `required` ou `fallback_only`):
     - Entradas `stage.escalate` com `from_cycle > start_cycle`.
     - Modelos primários de estágios que só executam condicionalmente (`stage.when.is_some()` ou alcançáveis apenas via `on_escalate`), salvo se `start_stage` no `resume` apontar diretamente para eles.
   - Em `run_three_level_preflight`: `deferred` passa pelos **checks gratuitos Level 1 (CLI/auth/modelo) com falha bloqueante** e por `preflight_all_paused`, pulando apenas o probe pago Level 3 em `loop run`. Em `loop check --live`, `deferred` continua sendo sondado.

---

## 6. Mapa de arquivos e plano de ondas

### Arquivos afetados (todos `Modify`, nenhum arquivo novo obrigatório)
- **Frente 1:** `src/loops/workflow.rs`, `src/loops/models.rs`, `src/loops/verdict.rs`, `src/loops/workspace.rs`, `src/loops/adapters.rs`, `src/loops/sandbox.rs`, `src/loops/engine.rs`, `src/loops/state.rs`, `src/loops/cli.rs`, `assets/loops/roles/reviewer.md`, `assets/loops/workflows/{worker-reviewer,planner-worker-reviewer,worker-reviewer-critic}.toml`.
- **Frente 2:** `src/loops/workflow.rs`, `src/loops/models.rs`, `src/loops/engine.rs`, `src/loops/adapters.rs`, `assets/loops/roles/worker.md`, `assets/loops/workflows/{worker-reviewer,planner-worker-reviewer,worker-reviewer-critic}.toml`.
- **Frente 3:** `src/loops/config.rs`, `src/loops/workflow.rs`, `src/loops/models.rs`, `src/loops/process.rs`, `src/loops/engine.rs`, `src/loops/watch.rs`, `src/loops/live_watch.rs`, `src/loops/cli.rs`, `src/orch/store.rs`.
- **Frente 4:** `src/loops/workflow.rs`, `src/loops/config.rs`, `src/loops/models.rs`, `src/loops/engine.rs`, `src/loops/routing.rs`, `src/loops/state.rs`, `src/loops/cli.rs`, `src/loops/campaign_cli.rs`, `src/loops/report.rs`, `assets/loops/workflows/worker-reviewer-critic.toml`.
- **Frente 5:** `src/loops/engine.rs`, `src/loops/process.rs`, `src/loops/preflight.rs`, `src/loops/cli.rs`.

### Ordem recomendada de implementação (ondas independentes)
1. **Onda 1 — Infra + Reviewer L1 (maior retorno imediato em tokens e latência):** Frente 5 (sampler lazy + cache por tree + preflight `deferred`) + Frente 1 (`diff_only`, captura de texto, `CONFIDENCE`, fallback em workflows sem critic).
2. **Onda 2 — Auto-fix + Fast-Gate:** Frente 2 (`autofix` transacional no `bwrap`, `gate_retries = 1`, ordenação rápida nos presets, aviso ao worker).
3. **Onda 3 — Lazy Critic:** Frente 4 (`on_escalate`, `[stages.when]`, sticky re-verification, correções em `routing.rs`/`state.rs`/`cli.rs`/`campaign_cli.rs`).
4. **Onda 4 — Silêncio saudável + Aviso não-destrutivo:** Frente 3 (`cpu_progress -> pulse`, `warn_stall_secs = 300`, `watch.rs` + `orch.db` warnings auto-canceláveis + `stderr` em foreground).

---

## 7. O que fica a cargo do implementador

- Nomes exatos das structs/helpers internos (`TreeDiffCache`, `DiffStats`, `AutofixOutcome`, helper de leitura de `edition` em `Cargo.toml`).
- Texto exato em português das mensagens de log, diagnóstico de `report.md` para etapas `SKIPPED` e formatação do aviso de silêncio em `stderr`/`live_watch`.
- Detalhes de implementação da re-renderização por transporte no loop de fallback de `engine.rs` (desde que `agy` respeite `<= 80 KiB` total e `stdin` providers usem `<= 200 KiB`).
- Estrutura interna dos testes unitários e de integração por onda.

---

## 8. Critérios de aceite

1. **Reviewer L1 (`diff_only`):**
   - `claude` e `pi` executam em 1 turno com `--tools ""`/`--no-tools` em diretório temp vazio `--ro-bind`, sem `campaign-context.md`, preservando `resume.md`, capturando `review.md` direto do stream JSON (sem tool `Write`, ignorando `thinking` no `pi`).
   - `agy` e `opencode` respeitam seus limites de transporte (`80 KiB` total em `agy` inclusive em fallback `claude -> agy`) e fazem fallback para `.tchelvis-loop/out/<writes>` se stdout não trouxer `VERDICT:`.
   - `verdict::summary_line()` retorna o resumo humano correto quando `CONFIDENCE: HIGH|LOW` precede `VERDICT:`.
   - Em `worker-reviewer` (sem `critic`), `CONFIDENCE: LOW` ou diff truncado aciona exatamente 1 re-revisão com tools somente-leitura.
2. **Auto-fix + Fast-Gate:**
   - `autofix` roda dentro do `bwrap` (`--unshare-net`) apenas nos arquivos regulares alterados pelo worker (ignorando deletados e symlinks), e faz rollback silencioso + log se qualquer arquivo fora do escopo for tocado (zero `SCOPE_VIOLATION` falso).
   - `.loops/autofix.sh` alterado pelo worker na run é recusado; `.loops/autofix.sh` do repo base roda sem travar presets em `--detach` (como `.loops/gate.sh`), entrando em `repo_choices_digest` quando a confirmação de repo estiver ativa; `autofix = "<cmd>"` em workflow de repo sempre entra em `repo_choices_digest`.
   - `autofix` não cria linha `Execution` separada nem infla `command_stage_reruns` ou quebra `gate_green`.
3. **Aviso não-destrutivo de silêncio:**
   - Run saudável em `--detach` gera **0 mensagens** no `orch.db` até finalizar; compilação silenciosa com CPU ativa ou saída em `stderr` atualiza `last_activity_at_ms` e não dispara aviso.
   - Etapa silenciosa por `>= warn_stall_secs` gera exatamente 1 `msg_loop_warn_*` (com `runs` criado antes para respeitar FK), mantém a run `RUNNING`, e cancela automaticamente o aviso se a atividade voltar, a run terminar ou o chamador rodar `loop status`/`watch`/`result`.
   - Teste `live_engine_with_old_heartbeat_is_not_killed` continua válido (run não é morta; detecção de heartbeat congelado usa tempo monotônico do daemon).
4. **Lazy Critic:**
   - Diff pequeno fora de `paths` sensíveis com `CONFIDENCE: HIGH` e não truncado pula `critic` (`outcome = "SKIPPED"`, 0 tokens, `sum_usage` sem `partial = true`, `routing.rs` sem `auto_demote`, `RunState.summary` preservado do `review`).
   - `CONFIDENCE: LOW`, `VERDICT: ESCALATE` (`on_escalate`), diff truncado, glob em `paths` (incluindo `.loops/config.toml`), `diff_numstat` acima do limite, ou `RETRY` prévio do `critic` disparam o `critic`.
   - `review (ESCALATE) -> critic (PASS)` satisfaz `review_approved` em `campaign_cli.rs` `--auto-merge`; ciclo `review -> critic -> review` via `on_escalate` é rejeitado na validação de `workflow.rs`.
5. **Infra:**
   - `WorkspaceSampler` faz 0 walks de disco em etapas `< 30s` ou com I/O contínuo (`stdout`/`stderr`).
   - Cache de árvore evita chamadas `git diff`/`changed_files` duplicadas para a mesma tree.
   - Preflight `deferred` falha forte em auth/CLI quebrado no Level 1, pula Level 3 pago para modelos de `escalate` (ciclo 2+) e estágios condicionais, e promove para `required` em `loop resume` com `start_cycle >= from_cycle`.
