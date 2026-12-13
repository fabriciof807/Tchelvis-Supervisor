# Confiabilidade, custo, observabilidade e coordenação de campanhas nos Loops

**Data:** 2026-12-11.  
**Origem:** diagnóstico operacional de campanhas reais com `planner-worker-reviewer` e `worker-reviewer` em projetos de build rápido e pesado, aliado à necessidade de inicialização local/global de `.loops/`.  
**Relacionados:** [ROADMAP.md](../../../ROADMAP.md) (M11, M13), [GLOSSARY.md](../../../GLOSSARY.md), [2026-11-23-loop-engine-design.md](2026-11-23-loop-engine-design.md), [2026-12-04-loop-resume-and-inspect-design.md](2026-12-04-loop-resume-and-inspect-design.md).

---

## Problema e resultado esperado

Em tarefas com ciclo curto de build e teste, os loops já atingem >90% de `PASS` na primeira tentativa. Porém, em projetos com build pesado e campanhas com dezenas de tickets, quatro gargalos dominam o custo e a taxa de falha:

1. **Timeouts cegos ao progresso real:** `stage_timeout_secs` é um relógio fixo que mata etapas com compilador/linker rodando ativamente, e o modo estritamente headless não permite avisar o agente antes do corte.
2. **Perda de histórico e diagnóstico sem taxonomia:** `loop clean` ou remoção de worktree apaga resultados e relatórios de uso (`.loops/loop-usage/`), e o motivo da falha é texto livre sem categoria fechada.
3. **Custo mecânico de coordenação (~40%):** checar `PASS`, validar `files:`, fazer `merge --no-ff` na branch de integração, marcar o ticket como `merged` e disparar tickets desbloqueados exige ciclos manuais do coordenador LLM — além de falhas de infraestrutura derrubarem tickets saudáveis.
4. **Fricção de setup e verificação:** `tchelvis loop init` hoje sempre mexe em `~/.config/tchelvis/loops.toml` (forçando agentes a copiar `.loops/` de outros projetos), gates unitários verdes não garantem que o artefato abre de verdade, e pequenas lacunas em `files:` / `_common.md` / status de ticket geram retrabalho.

### Resultado esperado
Entregar, em **4 ondas incrementais**, um motor de loops e campanhas que:
- distingue progresso de ferramenta vs travamento e suporta execução **headless** (padrão) e **interativa** (`--interactive`);
- persiste histórico estruturado, `failure_kind` e uso de tokens/custo em `orch.db`, sobrevivendo a `loop clean` e worktrees efêmeras;
- pausa automaticamente em falhas de infraestrutura sem penalizar tickets e automatiza despacho DAG + `auto_merge` seguro em worktree `integration/<campanha>`;
- inicializa `.loops/` localmente sem tocar na configuração global (`loop init` vs `loop init --global`), oferece gate `smoke` com display virtual, roteamento por evidência, `ticket lint` e `loop watch`.

---

## Baseline já existente no repositório

Para evitar retrabalho, esta spec constrói sobre capacidades já implementadas:
- **Caches de build e fila pesada:** `src/loops/build_cache.rs` (overlay `CARGO_TARGET_DIR`, gerações, `warm`/`promote`), `src/loops/caches.rs` (`clone_caches_from_parent_run` no `resume`), `src/loops/home_promote.rs` e `src/loops/heavy_queue.rs`.
- **Medição real de disco e GC:** `tchelvis loop du` (`compsize` / `FS_IOC_FIEMAP` / `st_blocks`), `tchelvis loop gc`, `min_free_disk_bytes` e `[retention]` em `src/loops/disk.rs` e `src/loops/config.rs`.
- **Escopo básico e fallback/escalada:** `find_scope_violations` (prefixos simples) em `src/loops/engine.rs`; `fallback` (até 5 entradas) e `escalate` (`from_cycle`) em `src/loops/workflow.rs`.
- **Detecção de silêncio de ferramenta:** `tool_stall_secs` e amostragem `/proc` em `src/loops/process.rs`.

---

## Invariantes e restrições

1. **Fronteira de segurança Git:** um `tchelvis loop` individual **nunca** faz merge nem push. O `auto_merge` pertence exclusivamente ao orquestrador de campanha (`tchelvis campaign`), opera apenas localmente com `--no-ff` em branch/worktree dedicada `integration/<campanha>`, recusa branches protegidas (`main`, `master`, ou configuradas) e **nunca** executa `git push`.
2. **Retrocompatibilidade:** arquivos `state.json` existentes (incluindo `status = "DISK_LOW"`), workflows/loops `.toml` existentes (`stage_timeout_secs`, `escalate`, `fallback`) e frontmatter de tickets existentes continuam legíveis sem quebra.
3. **Linux-only e local-first:** mantém decisão D2 (`ROADMAP.md`) e estado central único em `orch.db` (SQLite WAL). Logs brutos e `report.md` integrais permanecem em disco (não inflam `orch.db`).
4. **Vocabulário único (`GLOSSARY.md`):** introduz **Campaign** como conceito próprio — execução orientada a DAG de tickets sobre uma worktree `integration/<campanha>` — mantendo **Loop** (ciclo de blocos para 1 tarefa) e **Workflow** (cadeia linear de loops) distintos.
5. **Segurança e redação:** nenhum segredo, token, linha de comando sensível ou variável de ambiente secreta entra em `orch.db`, `loop watch`, `loop stats` ou artefatos `smoke`.

---

## Design por ondas

---

### Onda 1 — Setup local/global, timeouts inteligentes, `failure_kind` e histórico persistente

#### 1.1 `tchelvis loop init` local vs `--global`

Substitui o comportamento atual (que sempre toca e pergunta sobre `~/.config/tchelvis/loops.toml`) por escopos explícitos:

- **`tchelvis loop init` (padrão) e `tchelvis loop init --local`:**
  - Exige estar dentro de um repositório git (erro claro com código de uso `2` fora de um repositório).
  - Inicializa **somente** `<repo>/.loops/` de forma idempotente (nunca sobrescreve arquivos existentes, nunca segue symlinks):
    - diretórios: `loops/`, `workflows/`, `roles/`, `tickets/`, `runs/` (com `.gitignore` contendo `*\n`), `loop-usage/`;
    - presets padrão em `.loops/loops/*.toml` e `.loops/roles/*.md` (apenas os ausentes).
  - **Não** cria, lê para sobrescrita nem faz prompt sobre `~/.config/tchelvis/loops.toml`. Se o arquivo global ainda não existir, exibe uma nota informativa sugerindo `tchelvis loop init --global`.
- **`tchelvis loop init --global`:**
  - Cria/verifica `~/.config/tchelvis/loops.toml` (`0600`, preservando existente salvo confirmação interativa, com aviso de `auto_approve_in_sandbox = true`).
  - Se executado dentro de um repositório git, também inicializa `<repo>/.loops/` com as mesmas regras idempotentes; fora de um repositório git, inicializa apenas a configuração global e informa isso claramente.
- `--local` e `--global` são mutuamente exclusivos (`conflicts_with`).

**Critérios de aceite:**
- Rodar `tchelvis loop init` em projeto novo cria `.loops/` completo e não modifica nem solicita confirmação sobre `~/.config/tchelvis/loops.toml`.
- Rodar `tchelvis loop init --global` cria `~/.config/tchelvis/loops.toml` (se ausente) e `.loops/` (se em repo git).
- Repetir qualquer um dos comandos em projeto já configurado preserva arquivos modificados pelo usuário.

---

#### 1.2 Categorias de falha padronizadas (`failure_kind`) e unificação de `PAUSED`

Unifica status pausáveis e introduz causa raiz tipada e fechada:

- **`RunStatus`:** adiciona `Paused` e unifica o antigo `DiskLow` dentro de `Paused`:
  - `Running`, `Pass`, `Error`, `Escalate`, `Cancelled`, `Paused`.
  - **Exit code:** `Paused` retorna código `5` (preservando compatibilidade com scripts que tratavam `DISK_LOW` como `5`).
  - **Deserialização legada:** `"DISK_LOW"` em `state.json` antigos deserializa como `RunStatus::Paused` com `failure_kind = Some(FailureKind::Infra)` (e detalhe `"disk_low"`).
- **`FailureKind` (enum fechado, `snake_case`):**

| `failure_kind` | Significado | Ação padrão sugerida |
|---|---|---|
| `tool_timeout` | etapa atingiu teto com ferramenta/processo filho ativo | `resume` com prazo maior / cache preservado |
| `model_timeout` | etapa expirou aguardando resposta/turnos do modelo | retry com backoff |
| `stalled` | etapa silenciada/travada (ex.: `sleep`, prompt preso) | retry com diagnóstico/aviso |
| `scope_violation` | arquivos alterados fora de `files:` | `ESCALATE` (revisar ticket ou agente) |
| `gate_failed` | estágio `command`/gate vermelho ao fim dos ciclos | `ESCALATE` |
| `review_rejected` | revisor rejeitou em todos os ciclos | `ESCALATE` |
| `infra` | auth revogada, disco cheio/`DISK_LOW`, rede, falha de sandbox | `PAUSED` + pausar fila (Onda 2) |
| `cancelled` | cancelamento solicitado por humano (`SIGINT`/`loop stop`) | nenhuma |

- **Superfícies:** `failure_kind` (opcional, `None` em `PASS`/`RUNNING`) é gravado em `RunState` (`state.json`), `ResultReceipt` (`loop result --json|--yaml`), `loop inspect --json`, `report.md` e `orch.db`.

**Critérios de aceite:**
- Toda execução que termina fora de `PASS` grava exatamente um `failure_kind` da tabela acima.
- `state.json` legado com `"status": "DISK_LOW"` carrega sem erro como `PAUSED` + `failure_kind = "infra"`.

---

#### 1.3 Timeout sensível a ferramentas e modo interativo (`--interactive`)

##### Orçamento separado (modelo vs ferramenta)
- Em `Workflow` / `.loops/config.toml` / por etapa:
  ```toml
  [stages]
  model_timeout = "30m"      # orçamento para modelo pensando/esperando API (alias/sucessor de stage_timeout_secs)
  tool_timeout_cap = "60m"   # teto absoluto com extensões enquanto ferramenta progride
  tool_extension_slice = "5m"
  ```
  (Compatibilidade: `stage_timeout_secs` continua aceito e mapeia para `model_timeout`; se `tool_timeout_cap` não for definido, assume `model_timeout`.)
- No frontmatter do ticket:
  ```yaml
  expected_build: "15m"
  ```
  Quando presente e maior que o padrão da etapa, amplia o `tool_timeout_cap` efetivo (e ajusta `max_duration_secs` proporcionalmente até o teto configurado) sem editar o TOML do loop.
- **Sinal de progresso:** estende o prazo em fatias de `tool_extension_slice` até `tool_timeout_cap` somente enquanto houver ferramenta/processo filho do passo consumindo CPU acima do limiar configurado (`cpu_delta_ms` entre amostras de `/proc`) **ou** produzindo saída/atividade nova em disco/stdout. O teto absoluto `tool_timeout_cap` impede que loops infinitos (100% CPU) rodem indefinidamente.
- Quando estoura com ferramenta ativa, encerra com `failure_kind = tool_timeout`; quando estoura esperando o modelo sem ferramenta ativa, encerra com `failure_kind = model_timeout`.
- `resume` após `tool_timeout` reaproveita caches/overlays clonados da execução pai (`clone_caches_from_parent_run`) sem rebuild do zero.

##### Dois modos de execução no `tchelvis loop run` (e `resume`)
- **Modo padrão — `headless`:** comportamento atual (print-mode, `stdin` fechado após envio do prompt, stream JSON estruturado). O orçamento de tempo configurado é informado no prompt inicial. Sem injeção de mensagens no meio da etapa.
- **Novo modo — `--interactive` (ou `--mode interactive`):**
  - Invoca o adapter da etapa via protocolo estruturado bidirecional sobre `stdin`/`stdout`, unificado atrás de uma interface interna `InteractiveSession` (`send_message`, `next_event`, `cancel`), com suporte desde a v1 para os 4 providers:
    - **`claude` e `agy`:** `--input-format stream-json --output-format stream-json` (NDJSON bidirecional);
    - **`pi`:** `--mode rpc` (JSON-RPC bidirecional com suporte a *steering*);
    - **`opencode`:** `opencode acp` (Agent Client Protocol — JSON-RPC bidirecional sobre stdio).
  - Permite **avisos proativos do motor ao agente** durante a etapa, em especial o aviso de margem de tempo configurável (ex.: `warn_before_timeout = "5m"` → envia mensagem estruturada: *"Faltam 5 min para o limite da etapa: salve o progresso, evite novos rebuilds completos e rode apenas os testes direcionados"*).
  - Preserva 100% do isolamento de sandbox (`bwrap`), telemetria estruturada (`turns`, tokens, cache hit, custo, `running_tools`), detecção de processos em `/proc`, `--detach` e protocolo de artefatos/veredictos (`.tchelvis-loop/{in,out}`), sem alocar PTY.
  - Em `loop check`, valida que a versão instalada do CLI suporta o modo/subcomando estruturado correspondente antes de gastar tokens.

**Critérios de aceite:**
- Processo filho com CPU ativo estende a etapa em fatias além de `model_timeout` até completar ou atingir `tool_timeout_cap`.
- Processo parado (`sleep`) nunca recebe extensão e cai em `stalled`.
- `loop run` sem flag permanece idêntico ao modo headless atual; `loop run --interactive` injeta aviso de tempo restante via `InteractiveSession` e mantém coleta completa de tokens/custo/`running_tools` (verificado com drivers unitários para `stream-json`, `rpc` e `acp` e adapter fake determinístico).

---

#### 1.4 Diagnóstico e uso de tokens persistentes no `orch.db`

Move a fonte de verdade histórica para o banco central (`orch.db`), preservando a leveza do SQLite:

- **Schema em `orch.db`:**
  - Enriquecer `loop_runs` (via migração aditiva `ALTER TABLE` idempotente) com: `project_root`, `campaign_id`, `ticket_id`, `failure_kind`, `reason`, `summary`, `branch`, `commit_sha`, `current_cycle`, `max_cycles`, `files_json`, `resumed_from`, `execution_mode` (`headless` | `interactive`), `started_at_ms`, `finished_at_ms`, `duration_ms`, `rework_json` (ver Onda 4), `cleaned_at_ms`.
  - Nova tabela `loop_stage_executions`: `(id, run_id, seq, cycle, gate_retry, stage_id, role, provider, model, outcome, verdict, stop_kind, fallback_from, escalated_from_cycle, turns, input_tokens, output_tokens, cache_read_tokens, cost_usd, duration_ms, started_at_ms, finished_at_ms)`.
- **Comportamento de `loop clean`:**
  - `tchelvis loop clean [run_id] [--yes]`: remove apenas workspace, overlays (`home-overlay`, `target-overlay`, `cache-overlays`) e artefatos efêmeros em disco, gravando `cleaned_at_ms` no `orch.db` e preservando o histórico estruturado.
  - `tchelvis loop result <run_id>` e `tchelvis loop stats` continuam funcionando integralmente mesmo após `loop clean` ou deleção da worktree de origem (mostrando resumo, `failure_kind`, branch, arquivos e tokens/custo).
  - `tchelvis loop clean --purge [run_id] [--yes]`: remove também os registros correspondentes em `orch.db` (`loop_runs` e `loop_stage_executions`).
- **`tchelvis loop stats`:**
  - Lê diretamente de `orch.db` (com importação best-effort de `.loops/loop-usage/*.json` legados ainda não presentes no banco).
  - Filtros suportados: `--project <path|name>`, `--campaign <id>`, `--since <data>`, `--until <data>`, `--workflow <nome>`, `--model <modelo>`, `--status <status>`, `--failure-kind <kind>`.
  - Agrupamento: `--by workflow|provider|model|failure_kind|project|campaign`.
  - Exportação: `--json` e `--csv`.

**Critérios de aceite:**
- Após `loop clean --yes`, `loop result <run_id>` ainda retorna status, `failure_kind`, resumo, arquivos alterados e branch; `loop stats` mantém os totais de tokens e custo.
- Após `loop clean --purge --yes`, o registro desaparece de `orch.db` e de `loop stats`.
- `loop stats --csv` e `--json` produzem saída válida filtrada por projeto/campanha/status/modelo mesmo executados fora da worktree original.

---

### Onda 2 — Infraestrutura resiliente, merge automático e campanhas autônomas

#### 2.1 Falha de infraestrutura pausa a fila (`PAUSED`) e checagem prévia

- **Classificador único de `infra`:** unifica as heurísticas hoje dispersas no trigger de `fallback` em um classificador central cobrindo:
  - erro de autenticação/credencial revogada ou expirada do provedor;
  - `ENOSPC` / `min_free_disk_bytes` atingido (`DISK_LOW`);
  - falha de montagem/execução do `bwrap`/sandbox;
  - rede indisponível em etapa LLM que exige API externa.
- **Reação na run:**
  - Se não houver `fallback` disponível (ou o erro for local como disco/sandbox), a run encerra em `RunStatus::Paused` com `failure_kind = infra`.
  - Workspace, branch parcial e caches são preservados para retomada direta.
  - Ticket vinculado **não** é marcado como `failed` (mantém status pausado/retomável sem desperdiçar retry nem virar `ESCALATE`).
- **Latch de pausa de fila em `orch.db`:**
  - Tabela `infra_pauses(scope PRIMARY KEY, reason, provider, paused_at_ms, sample_run_id)` (`scope = "global"` para disco/sandbox/rede ou `"provider:<nome>"` para auth/quota de um provedor).
  - Enquanto existir pausa ativa no escopo aplicável, novos `loop run` e o despachante de campanha recusam iniciar novas runs imediatamente e exibem o comando de retomada.
  - O coordenador recebe **uma única notificação** agregada com a causa e o comando `tchelvis loop resume --all-paused` (que limpa o latch após passar na checagem prévia e retoma as runs `PAUSED`).
- **Checagem prévia (preflight de onda/despacho):**
  - Espaço livre em disco estimado: `max(min_free_disk_bytes, media_disco_por_run * paralelismo_previsto)` (com fallback conservador quando não houver histórico).
  - Credenciais válidas por provedor em uso (reaproveitando o preflight em 3 níveis existente).
  - Resolução e sanidade do sandbox (`bwrap` / mounts / `home_overlay`).

**Critérios de aceite:**
- Simular `ENOSPC` ou erro de auth sem fallback coloca a run em `PAUSED` (`failure_kind = infra`), preserva o workspace, mantém o ticket fora de `failed` e bloqueia o próximo despacho até `tchelvis loop resume --all-paused`.
- Checagem prévia bloqueia o início de uma onda de `N` runs quando o disco disponível é menor que a estimativa para `N` paralelas.

---

#### 2.2 Merge automático de `PASS` limpo (`[campaign.auto_merge]`)

Política opcional em nível de campanha (nunca ativada em `loop run` avulso):

```toml
[campaign.auto_merge]
enabled = true
into = "integration/<campanha>"
require = ["gate_green", "review_approved", "scope_ok", "no_conflicts"]
mark_ticket = "merged"
post_merge_gate = []          # comandos opcionais após o merge
clean_workspace_on_merge = true
```

- **Validações obrigatórias antes do merge:**
  - `into` deve resolver para uma branch local de integração dedicada (recusa explícita de `main`, `master` ou qualquer branch fora do prefixo configurado, padrão `integration/`).
  - Todas as condições listadas em `require` precisam ser verdadeiras (`gate_green`, `review_approved`, `scope_ok`, `no_conflicts` via dry-run/merge-tree ou worktree limpa).
  - Runs executadas com `sandbox = none` (`SEM SANDBOX`) exigem `allow_unsandboxed_auto_merge = true` explícito (padrão `false`, caindo em `needs_decision`).
- **Execução do merge:**
  - Na worktree da branch de integração, executa `git -c core.hooksPath=/dev/null merge --no-ff <loop-branch>`.
  - Se `post_merge_gate` estiver configurado e falhar, reverte o merge (`git merge --abort` / reset ao commit anterior da integração), marca o ticket como `needs_decision` com diagnóstico e notifica.
  - Em sucesso: atualiza o ticket para `merged` em `orch.db` e frontmatter, faz commit da atualização do ticket (se versionado), remove workspace/overlays da run se `clean_workspace_on_merge = true` (preservando histórico em `orch.db`), e libera dependentes (`blocked_by`).
- **Notificações agregadas:** em vez de enviar 1 alerta por run encerrada, agrupa resultados por onda/janela de conclusão (ex.: `"5 PASS mergeados, 1 ESCALATE: ticket 07 (tool_timeout)"`).

**Critérios de aceite:**
- Um `PASS` limpo dentro de campanha com `auto_merge` habilitado é mergeado em `integration/<campanha>` com `--no-ff`, marca o ticket como `merged` e limpa o workspace sem intervenção manual.
- Conflito de merge, violação de escopo ou falha no `post_merge_gate` deixa `integration/<campanha>` intacta, marca o ticket como `needs_decision` e notifica.
- Tentativa de configurar `into = "main"` ou `into = "master"` é recusada na validação da campanha.

---

#### 2.3 Despacho contínuo de campanha (`tchelvis campaign`)

Orquestrador determinístico em Rust para executar o DAG de tickets de uma campanha/feature sem queimar tokens de coordenador LLM em trabalho mecânico:

- **CLI:**
  - `tchelvis campaign run <campanha> [--max-parallel N] [--auto-merge] [--from-ref <ref>] [--interactive] [--detach]`
  - `tchelvis campaign status [campanha] [--json]`
  - `tchelvis campaign pause <campanha>` / `resume <campanha>` / `stop <campanha>`
- **Ciclo do despachante:**
  1. Sincroniza e executa `ticket lint` (Onda 4 / reutilizado aqui se já disponível) nos tickets da campanha.
  2. Garante a worktree e branch `integration/<campanha>` (criada a partir de `--from-ref` ou `HEAD`).
  3. Executa a checagem prévia (2.1) antes de cada onda/despacho.
  4. Identifica tickets `ready` cujos `blocked_by` estejam todos `merged`/`done` e cujo conjunto de `files:` não conflite com nenhum ticket atualmente `running`.
  5. Despacha até `--max-parallel N` runs em paralelo usando a ponta atual de `integration/<campanha>` como `--from-ref`, respeitando `heavy_queue` e pausas de `infra`.
  6. A cada término: aplica `auto_merge` (se habilitado) ou coloca em `needs_decision`; em `tool_timeout`, aplica política configurável de auto-resume (até limite configurado, reaproveitando caches).
  7. Ticket final de integração (identificado por `kind: integration` ou por depender de todos os demais tickets da campanha) só é despachado quando todos os outros estiverem `merged`.
  8. Encerra quando todos os tickets estiverem `merged`/`done` ou quando restarem apenas itens aguardando decisão humana, emitindo um único resumo agregado.
- **Estado persistido em `orch.db`:** tabela `campaigns(id, repo_root, feature, integration_branch, worktree_path, status, max_parallel, config_json, created_at_ms, updated_at_ms)` para retomada após restart/crash.

**Critérios de aceite:**
- Uma campanha com 4 tickets em DAG (`01` e `02` paralelos → `03` bloqueado por ambos → `04` integração) executa `01` e `02` em paralelo, mergeia ambos em `integration/<campanha>`, libera `03` automaticamente e só executa `04` após `03` mergeado.
- Se `02` falha com `ESCALATE`, `01` ainda pode concluir/mergear, `03` permanece bloqueado e a campanha reporta resumo agregado com decisão pendente em `02`.

---

### Onda 3 — Roteamento por evidência e gate de execução real (`smoke`)

#### 3.1 Roteamento de modelos por evidência

- **Escada de modelos (`ladder`) unificada com `escalate`:**
  ```toml
  [stages.worker]
  ladder = ["pi:cheap-model", "pi:mid-model", "claude:sonnet"]
  ```
  `ladder` compila internamente para o modelo primário (`ladder[0]`) + `escalate` automático por ciclo (`from_cycle = 2` → `ladder[1]`, `from_cycle = 3` → `ladder[2]`, etc.). Mutuamente exclusivo com `escalate` explícito na mesma etapa para evitar ambiguidade.
- **Rebaixamento automático (opt-in com freio de segurança):**
  - Configurável em `[routing]` (`auto_demote = true`, `consecutive_failures = 3`, `window_hours = 24`).
  - Consulta `loop_stage_executions` em `orch.db` por `(project_root, stage_id, provider, model)`.
  - Se o modelo primário acumular `N` falhas seguidas dentro da janela **por motivos não-`infra`**, substitui pelo próximo candidato da lista `fallback` **explicitamente aprovada pelo usuário** naquela etapa/role e registra aviso visível em `report.md`, `state.json` e log. Nunca escolhe modelos fora da lista configurada.
- **Relatório de custo-benefício:**
  - `tchelvis loop stats --cost-benefit [--project ...] [--by model]`: exibe taxa de `PASS`, duração mediana, ciclos médios, custo médio por `PASS` e falhas por `failure_kind` para orientar ajustes em `models.toml`.
- **Sugestão de workflow:**
  - Durante `ticket sync` / `ticket lint`, emite aviso consultivo (nunca altera silenciosamente) quando um ticket pequeno (poucos arquivos em `files:`, critérios objetivos) declara `planner-worker-reviewer` num projeto cujo histórico em `orch.db` mostra alta taxa de `PASS` com `worker-reviewer`.

**Critérios de aceite:**
- `ladder` com 3 modelos usa o 1º no ciclo 1, o 2º no ciclo 2 e o 3º no ciclo 3+, registrado em `Trocas de modelo` no `report.md`.
- Com `auto_demote = true` e 3 falhas seguidas não-`infra` registradas em `orch.db`, a próxima run pula o modelo primário para o primeiro `fallback` e emite aviso explícito; falhas `infra` não contam para o contador.

---

#### 3.2 Gate com execução real do artefato (`[[gate.smoke]]`)

Adiciona suporte de primeira classe para smoke tests que executam o binário/serviço produzido:

```toml
# Modo comando único (binário/CLI/app GUI)
[[gate.smoke]]
name = "boot-frames"
cmd = "./target/release/app --smoke-frames=120"
timeout = "2m"
display = "virtual"           # "none" (padrão) | "virtual"
expect_exit = 0               # padrão: 0
fail_on_stderr = ["panicked", "ERROR"]
scope = "integration_only"    # "every_ticket" (padrão) | "integration_only"

# Modo serviço em segundo plano + health check gerenciado
[[gate.smoke]]
name = "api-health"
start_cmd = "./target/release/server --port 18080"
health_cmd = "curl -fsS http://127.0.0.1:18080/health"
ready_timeout = "30s"         # tempo máximo aguardando health_cmd responder com sucesso
health_interval = "500ms"     # intervalo entre tentativas do health_cmd
timeout = "2m"                # tempo total máximo da verificação
expect_exit = 0
fail_on_stderr = ["panicked", "FATAL"]
scope = "every_ticket"
```

- **Modos mutuamente exclusivos:** cada entrada `[[gate.smoke]]` define **ou** `cmd` (execução direta), **ou** o par `start_cmd` + `health_cmd` (serviço + sondagem). Definir ambos ou apenas metade do par é erro de validação no parse/`loop check`.
- **Semântica de avaliação:**
  - **Modo `cmd`:** passa somente se o exit code for igual a `expect_exit`, não expirar `timeout` e `stderr` não contiver nenhum padrão (substring ou regex explícita) de `fail_on_stderr`.
  - **Modo `start_cmd` + `health_cmd`:** inicia `start_cmd` em grupo de processos próprio dentro do sandbox, sonda `health_cmd` a cada `health_interval` até `ready_timeout` (respeitando `timeout` global) e monitora se `start_cmd` morreu prematuramente. Passa quando `health_cmd` retorna `expect_exit` sem disparar `fail_on_stderr` nos logs do serviço ou do health check.
  - **Teardown garantido:** ao terminar (sucesso, falha, timeout ou cancelamento), o motor encerra toda a árvore/grupo de processos de `start_cmd` (`SIGTERM` com grace period seguido de `SIGKILL`), garantindo ausência de processos ou portas órfãs.
  - Captura `stdout` e `stderr` (do comando ou de ambos `start_cmd` e `health_cmd`, sanitizados/redigidos e respeitando limite de bytes) como artefato da run (`.tchelvis-loop/out/smoke-<name>.log`) e referencia no `report.md`.
- **Display virtual e GPU de software (`display = "virtual"`):**
  - Dentro do sandbox `bwrap`, o Tchelvis detecta capacidades disponíveis no host (`xvfb-run` ou compositor headless Wayland + Mesa software rendering via `LIBGL_ALWAYS_SOFTWARE=1` e `VK_ICD_FILENAMES` apontando para lavapipe quando instalado), cria o display virtual efêmero isolado para o comando e encerra o servidor gráfico ao término do comando (garantindo ausência de processos órfãos).
  - `tchelvis loop check` e `tchelvis doctor` verificam explicitamente se as dependências de `display = "virtual"` estão instaladas no host e reportam diagnóstico acionável caso falte algum binário/driver.
- **Escopo de execução (`scope`):**
  - `every_ticket`: roda na etapa de gate de todo ticket.
  - `integration_only`: pulado (com registro explícito `SKIPPED (integration_only)`) em tickets comuns e executado automaticamente no ticket de integração da campanha ou quando `--smoke` for passado manualmente.

**Critérios de aceite:**
- Comando com exit code `0` que imprime `"panicked"` no `stderr` falha o gate `smoke` quando `"panicked"` está em `fail_on_stderr`.
- No modo `start_cmd` + `health_cmd`, um serviço fake que sobe após 1 s passa no `health_cmd` e tem sua árvore de processos encerrada imediatamente após o check; se o serviço cair antes de responder ou estourar `ready_timeout`, o gate falha com diagnóstico claro e sem processos órfãos.
- Com `display = "virtual"` e `xvfb-run` presente no host, um binário/script que exige `$DISPLAY` executa sem tela física dentro do `bwrap`, salva artefato de log e não deixa processo `Xvfb` vivo após encerrar.
- Sem `xvfb-run`/compositor headless, `loop check` falha antes da run explicando qual dependência instalar.

---

### Onda 4 — Robustez de escopo, tickets, disco e observabilidade

#### 4.1 Escopo de arquivos (`files:`) mais robusto e `tchelvis ticket lint`

- **Globs completos em `files:`:** substituir o matching restrito de `find_scope_violations` em `src/loops/engine.rs` por matching completo via `globset` (suportando `assets/**`, `src/**/foo_*.rs`, `*.toml`, diretórios `dir/` e caminhos exatos), preservando o bloqueio fixo de `.gitattributes`/`.gitmodules`.
- **Diagnóstico acionável em `scope_violation`:** incluir no `report.md` e no `result`/`inspect` o `--stat` (e diff resumido/limitado) dos arquivos excedentes + snippet pronto para colar no frontmatter `files:` do ticket caso a edição seja legítima.
- **`tchelvis ticket lint [--feature <nome>] [--json]`:**
  - Verifica antes de gastar tokens:
    1. Conflitos de `files:` entre tickets paralelos (dois tickets cujo `files:` se sobrepõe e que não possuem relação transitiva em `blocked_by`);
    2. Referências `blocked_by` para IDs inexistentes;
    3. Ciclos no grafo `blocked_by`;
    4. `workflow:`/`loop:` inexistente;
    5. Sugestões consultivas de workflow (item 3.1).
  - Retorna exit code não-zero em erros estruturais (ciclos, refs quebradas, sobreposição paralela) e `0` quando apenas houver avisos.

**Critérios de aceite:**
- Ticket com `files: ["src/**/mod_*.rs", "assets/**"]` aprova `src/ui/mod_hud.rs` e `assets/sprites/hero.png`, e reprova `Cargo.toml` com `failure_kind = scope_violation` + diff dos excedentes.
- `tchelvis ticket lint` detecta dois tickets paralelos tocando `src/lib.rs` sem `blocked_by` entre eles e retorna erro antes de iniciar a campanha.

---

#### 4.2 Ciclo de vida consistente do ticket e `_common.md` de primeira classe

- **Guarda monotônica de status:** `record_ticket_loop_final` em `src/orch/store.rs` só atualiza o `status` do ticket quando ele ainda está em estado não-terminal (`running`, `ready`, `backlog`, `needs_decision`, `failed`). Nunca sobrescreve `merged`, `done` ou `cancelled` (atualiza apenas metadados informativos se aplicável, sem regredir status nem reescrever o frontmatter com status inferior).
- **Arquivos de contexto compartilhado (`_common.md` / `kind: context`):**
  - `sync_repo_tickets` ignora arquivos cujo nome comece com `_` (como `_common.md`) ou cujo frontmatter declare `kind: context`, sem emitir avisos de parse.
  - Quando uma run é iniciada para um ticket de uma feature (via `loop run --ticket` ou `campaign run`) e existir `<feature>/_common.md` (ou arquivos `kind: context` na mesma pasta), o motor injeta automaticamente esse conteúdo no contexto de entrada de todas as etapas da run (ex.: arquivo `.tchelvis-loop/in/campaign-context.md` listado automaticamente no prompt), eliminando a necessidade de cada ticket repetir instruções de leitura.

**Critérios de aceite:**
- Finalizar uma run em `PASS` depois de o ticket já ter sido marcado `merged` preserva `status = merged` tanto em `orch.db` quanto no frontmatter `.md`.
- `tchelvis ticket sync` em pasta contendo `_common.md` conclui com 0 warnings e `loop run --ticket` entrega o conteúdo de `_common.md` às etapas.

---

#### 4.3 Disco e limpeza (complemento ao `loop du` / `loop gc` existentes)

- **Limpeza automática no merge:** integrada ao `auto_merge` (2.2) e opcionalmente acionável quando o usuário/script marca ticket como `merged` (via configuração `[retention] clean_on_merge = true`), removendo workspace/overlays e preservando o histórico no `orch.db`.
- **Cota por projeto:** além do global `max_total_size_bytes`, adicionar `max_project_size_bytes` em `[retention]` (e override em `.loops/config.toml`), com aviso/bloqueio pré-despacho se o projeto estiver acima da cota.
- **Runs órfãs:** `tchelvis loop list --runs --all`, `tchelvis loop du` e `tchelvis loop clean <run_id>` operam pelo registro em `orch.db` independentemente do diretório atual ou da existência da worktree original.

---

#### 4.4 Observabilidade da etapa (`loop watch`, timeline e trabalho refeito)

- **`tchelvis loop watch <run_id>`:**
  - Acompanha ao vivo uma run em andamento (lendo `state.json` + arquivo leve de heartbeat/progresso atualizado pelo motor e tail do log da etapa ativa):
    - etapa atual, ciclo, provider/modelo e modo (`headless`/`interactive`);
    - ferramenta em execução detectada (stream + `/proc`);
    - tempo decorrido contra `model_timeout` e `tool_timeout_cap` (incluindo extensões já concedidas);
    - últimas N linhas da saída da etapa.
- **Linha do tempo no `loop report` e `loop inspect`:**
  - Seção cronológica mostrando cada etapa, ciclo, duração, extensões de timeout, pausas (`PAUSED`), retries/fallbacks e trocas de modelo, evidenciando exatamente onde o tempo da run foi gasto.
- **Contadores de "trabalho refeito" (agnósticos de stack):**
  - Registrados por run em `state.json` e `orch.db`:
    - `command_stage_reruns`: quantas vezes estágios `command`/gate reexecutaram dentro da run;
    - `cache_hits` / `cache_misses` / `cold_builds`: contagem de reaproveitamento vs miss de `build_cache` e `caches` (e herança de cache em `resume`);
    - `cycle_retries` e `resume_chain_depth`: quantos ciclos e retomadas encadeadas foram necessários até o resultado final.
  - Exibidos no `loop report` e agregáveis no `loop stats` para medir o ganho real dos caches de build.

**Critérios de aceite:**
- `tchelvis loop watch <run_id>` renderiza etapa ativa, barra/tempo contra orçamento, ferramenta em execução e últimas linhas do log sem interferir na execução do motor, encerrando com o status final quando a run termina.
- `loop report` inclui a linha do tempo e o bloco de contadores de trabalho refeito/cache.

---

## Estratégia de testes

Cada onda exige testes determinísticos sem dependência de rede ou APIs pagas:

- **Onda 1:**
  - Testes unitários e CLI de `loop init` (`--local`, default, `--global`, idempotência, recusa fora de git, preservação de `loops.toml` existente).
  - Testes com `FakeClock` e processo fake (CPU ativo vs `sleep`) validando extensão em fatias até `tool_timeout_cap`, classificação `tool_timeout` vs `model_timeout` vs `stalled`.
  - Testes de modo `--interactive` com drivers unitários para `stream-json` (`claude`/`agy`), `rpc` (`pi`) e `acp` (`opencode`), validando entrega do aviso de tempo restante e preservação de telemetria (`usage`/`running_tools`).
  - Testes de migração de `orch.db`, retrocompatibilidade `"DISK_LOW"` → `PAUSED` + `infra`, persistência pós-`loop clean`, remoção com `--purge` e export `--json`/`--csv` de `loop stats`.
- **Onda 2:**
  - Testes simulando erro de auth e `ENOSPC` verificando `PAUSED`, preservação do workspace/ticket, latch de pausa bloqueando novo despacho e liberação via `resume --all-paused`.
  - Testes com repositório git temporário real validando `auto_merge` (`--no-ff` em `integration/<campanha>`, recusa de `main`/`master`, reversão em conflito ou falha de `post_merge_gate`) e `campaign run` com DAG de múltiplos tickets paralelos + ticket de integração final.
- **Onda 3:**
  - Testes de compilação `ladder` → `escalate`, `auto_demote` consultando `orch.db` (ignorando falhas `infra` e respeitando `fallback` aprovado) e `loop stats --cost-benefit`.
  - Testes de `[[gate.smoke]]` cobrindo `cmd`, `start_cmd` + `health_cmd` (incluindo teardown sem processos órfãos em sucesso/erro/timeout), `expect_exit`, `fail_on_stderr`, `scope = "integration_only"` e `display = "virtual"` (com detecção explícita de ambiente quando `xvfb-run` não estiver disponível, reportando `"not run"` em vez de falso verde).
- **Onda 4:**
  - Testes de `globset` em `find_scope_violations`, `ticket lint` (sobreposição paralela, ciclo, ref ausente), guarda monotônica em `record_ticket_loop_final`, `_common.md` em `ticket sync` + injeção no prompt, cota por projeto, limpeza de órfãs e renderização de `loop watch` / timeline / contadores de trabalho refeito.

---

## Fora do escopo

- `git push`, abertura automática de PR ou merge automático em `main`/`master`.
- Modo interativo via PTY genérico (os 4 providers suportados utilizam protocolos estruturados sobre stdio; PTY fica fora de escopo).
- Empacotamento de servidor X11/Wayland ou drivers Mesa dentro do binário `tchelvis` (o `smoke` usa binários do host detectados).
- Parsers específicos de logs internos de compiladores individuais (Cargo/CMake/Godot) para medir trabalho refeito (os contadores são baseados em estágios, overlays/caches e cadeia de retries/resumes).
- Suporte a macOS ou Windows (mantida a decisão D2 — Linux only).
