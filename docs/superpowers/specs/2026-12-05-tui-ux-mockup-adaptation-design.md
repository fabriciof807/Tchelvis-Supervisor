# TUI: adaptar os mockups de UX e trazer o Workflow de volta

**Data:** 2026-12-05. **Status:** rascunho, aguardando aprovação do usuário.
**Fontes:** proposta "Melhorias de UX/UI para a TUI do Tchelvis" e 8 imagens de mockup em React enviadas pelo usuário em 2026-12-05 (Board de ticket, Board de run, Workflows, Loops, Blocks com role e com gate, Assistant vazio, Assistant com ações pendentes).

## Intenção

Os mockups mostram a TUI atual mais escaneável: estados com ícones claros, detalhes em blocos visuais, ações contextuais clicáveis, cards por estágio e um banner explícito de confirmação no Assistant. O objetivo é **adaptar esse visual ao ratatui no estilo que a TUI já tem** (cores do `Theme`, bordas simples, um caractere por célula), não copiar o React pixel a pixel. Junto, o usuário decidiu **trazer o Workflow** (o antigo "Pipeline": loops encadeados) de volta à TUI com nome novo e execução real.

## Decisões do usuário (2026-12-05, nesta conversa)

Revertem ou ajustam entradas de `docs/DECISIONS.md` do mesmo dia:

1. **Aba `[2] Workflows & Loops`** volta (reverte o rótulo `[2] Loops` da decisão de terminologia).
2. **Workflow = o antigo Pipeline**, só com outro nome. Usa o código de `src/loops/pipeline.rs` (definição, validação, `PipelineRunner`). A sub-aba sai de "Pipelines" e passa a "Workflows".
3. **Três sub-abas:** `[1] Workflows`, `[2] Loops`, `[3] Blocks`, nas teclas `1`/`2`/`3` dentro da aba (reverte "`3` ignorada").
4. **Abas por projeto continuam.** Ao abrir a TUI, a aba do projeto atual é a ativa (já é assim). **`Runs without ticket` sai de cada projeto e passa a existir só na aba `General`**, abaixo dos tickets gerais (reverte "por projeto").
5. **Todo texto de UI em inglês.**
6. **`[e]` abre um modal de edição** do ticket. **`Ctrl+G` abre o `$EDITOR`** (o comportamento antigo de `[e]`), igual ao Assistant.
7. **Ícones de status da proposta** (`● ○ ! ✓ ✗ ◌ –`), mais fáceis de identificar que os atuais.
8. **Sub-aba Loops na forma A:** cards por estágio e diagrama como visão principal; `Enter` num card abre o editor de campos daquele estágio.
9. **Ícones, sem emojis.** Só símbolos tipográficos monoespaçados (regra da M2, `2026-11-18-m2-icons-design.md`). O `⏳` da proposta vira `◌` e o `⚠` vira `▲`.
10. **Novo layout em disco.**
    - Loops passam a `.loops/loops/*.toml` (hoje ficam em `.loops/workflows/`).
    - Workflows passam a `.loops/workflows/*.toml` (hoje ficam em `.loops/pipelines/`).
    - Runs de workflow passam a `.loops/workflow-runs/<id>/` (hoje ficam em `.loops/workflow-runs/`).
    - A migração dos repositórios existentes é feita **uma vez**, por um script avulso. Se o script não der conta, há um prompt curto para um agente fazer o mesmo. Nenhum dos dois é funcionalidade do produto (ver "Migração do layout").
11. **Cabeçalho do detalhe do ticket:** mantém a decisão de duas linhas; a linha 2 é `Loop: <nome>` (+ `Priority` quando diferente de `normal`).
12. **`?` abre uma janela com os atalhos da tela atual** (aba, sub-aba, foco e modal).

## Goals

- Header, abas, rodapé e toasts iguais em todas as abas, com cores do tema (a aba Workflows & Loops hoje usa `Color::*` fixo e ignora o tema).
- Board: grupos, ícones, badges alinhados à direita, banner de ciclo no DAG, detalhe com dependências ✓/◌, pipeline de estágios em caixas, barra de ações contextual e clicável, detalhe de run com execuções por estágio, modais de criar/editar/apagar.
- Workflows & Loops: sub-aba Workflows funcional (listar, ver, editar, **rodar**, retomar, pular, abortar, parar); Loops em cards com validação e diagrama; Blocks com Markdown renderizado.
- Assistant: cabeçalho com atalhos clicáveis, estado vazio com sugestões clicáveis, mensagens em cards, banner de ações pendentes com botões `[A] Apply` e `[D] Discard`.
- Nenhum emoji renderizado na TUI (teste).

## Non-goals

- Lançar um Workflow a partir de um ticket (`[l]` continua lançando o loop do campo `workflow:`).
- Renomear o campo `workflow:` do ticket (continua escolhendo um **loop**) e o diretório de runs de loop `.loops/runs/`.
- Leitura com fallback dos caminhos antigos no código: a migração é feita uma vez pelo script avulso (decisão 10).
- Renomear tipos Rust (`PipelineDefinition`, `PipelineRunner`, módulo `loops::pipeline`): o módulo `loops::workflow` já existe e trata de loops, então renomear agora gera colisão. Só os doc-comments mudam.
- Mudar o motor de loop, `state.json` de loop ou o schema do `orch.db`.
- Lançar loop/workflow fora do repositório atual (continua somente leitura, decisão das abas por projeto).

## Anti-goals

- Visual que só funciona em terminal largo: tudo precisa caber e não entrar em pânico em 80×24.
- Ação clicável sem tecla equivalente, ou o contrário.
- Botão que parece funcionar mas é stub (o "Run" antigo de Pipelines e o `[R] Run` atual de Loops só mostravam uma mensagem).

## Abordagens consideradas (sub-aba Loops)

| | A. Cards + drill-in (escolhida) | B. Cards por cima do editor atual |
|---|---|---|
| Visão | Lista de loops à esquerda; cards, validação e diagrama à direita, como no mockup | Editor campo a campo atual, com cards e diagrama acima |
| Edição | `Enter` num card abre o editor de campos daquele estágio num modal | Igual a hoje |
| Custo | Reescreve a navegação da sub-aba | Menor |
| Trade-off | Fiel ao mockup, sem perder edição | Apertado em telas pequenas, longe do mockup |

O usuário escolheu **A**. O mesmo padrão (visão em cards, `Enter` abre o editor) vale para Workflows e para gate templates em Blocks.

## Linguagem visual (vale para todas as abas)

**Ícones de status de ticket** (decisão 7):

| Status | Ícone | Cor do tema |
|---|---|---|
| `running` | `●` | `info` |
| `ready` | `○` | `accent` |
| `needs_decision` | `!` | `warning` |
| `failed` | `✗` | `danger` |
| `backlog` | `◌` | `muted` |
| `done`, `merged` | `✓` | `success` |
| `cancelled` | `–` | `muted` |

Os outros ícones:

- **Estágio:** `✓` concluído, `●` ativo, `○` pendente, `✗` falhou.
- **Dependência:** `✓ id` satisfeita, `◌ id` pendente.
- **Run:** `⟳`.
- **Banner:** `▲`.
- **Fluxo:** `──▶` (avanço), `↺` (retry/fail volta).
- **Grupo:** `▸`/`▾`.
- **Seleção:** `▶`.

**"Chips" e "botões".** Uma célula de terminal não tem borda inline. Então:

- **Chip** (código inline, badge de role, nome de loop) = texto com `fg` de destaque e `bg` sutil do tema (`selection_bg` ou equivalente).
- **Botão** = rótulo `[k] Label`, colorido pela semântica (`success` para Apply/Run, `danger` para Delete/Discard, `info` para o resto) e registrado no `HitMap`.
- Caixas de bloco (cards, caixa de progresso, banner) usam `Block` com borda.

**Ações clicáveis.** Novo alvo genérico `HitTarget::Action(ActionId)` em `src/tui/mouse.rs`. Cada aba resolve o seu `ActionId` chamando **o mesmo método** que a tecla chama. Teste: para cada ação visível, clique e tecla produzem o mesmo efeito.

## Global (header, navegação, rodapé)

- **Header (já existe, ajustes):**
  - Linha 1: `repo │ branch │ active loops: N │ tickets: X running · Y ready · Z done`.
  - Linha 2: `[1] Board & Runs  [2] Workflows & Loops  [3] Assistant │ [Theme: …] [Mouse: ON]`.
  - Os hit rects das abas são recalculados a partir dos rótulos novos, nunca com larguras fixas.
- **Teclas:**
  - `F1`–`F3`, `Alt+1`–`3`, `[`/`]` trocam de aba em qualquer lugar.
  - `1`–`3` trocam de aba fora de Workflows & Loops; dentro dela, trocam de sub-aba.
  - `T` cicla o tema, `M` alterna o mouse, `y` copia, `q` sai.
- **Sub-aba inicial:** `[2] Loops` *(minha decisão: Workflows tende a começar vazia)*. A sub-aba escolhida é lembrada durante a sessão.
- **Rodapé:** atalhos à esquerda e toast **alinhado à direita**.
  - O `status_message` de cada aba (Board, Workflows, Assistant) vira toast global, em vez de ser anexado à linha de dicas do Board.
  - O toast expira em 5 s. O relógio é injetado, para o teste não depender de tempo real.
  - Exceção: enquanto houver ações pendentes do Assistant, o lado direito mostra fixo `N proposed action(s) — [A] Apply │ [D] Discard`.
  - **Fora do Assistant, esse aviso é só informativo** *(minha decisão)*: `A`/`D` mantêm o sentido local de cada aba (`D` = Delete no Board, `A` = Abort em Workflows). Clicar no aviso leva à aba Assistant.
- **Tema:** `WorkflowTuiState::render` passa a receber `&Theme` e `&mut HitMap`, como Board e Assistant; não sobra nenhum `Color::` fixo em `workflows.rs` (teste por grep no CI de revisão).

### Janela de atalhos `?` (decisão 12)

- **Abrir e fechar:** `?` abre um modal centralizado `Keybindings — <tela>` com os atalhos da tela em que o usuário está: aba + sub-aba + foco (lista ou cards) + modal aberto, se houver. O modal fecha com `?`, `Esc` ou `q`, e rola com `j`/`k`/`PgUp`/`PgDn`.
- **Quando funciona:** só em modo normal. Num campo de texto, `?` continua digitando `?`. Com outro modal aberto, mostra os atalhos desse modal.
- **Seções:** `Global` (abas, `T`, `M`, `y`, `q`, `?`) e, em seguida, a seção da tela. Cada linha tem a tecla em `accent` e a descrição em `text`. Ações indisponíveis no item atual aparecem em `muted`, com o motivo curto (ex.: `read-only outside the current repository`).
- **Fonte única** *(minha decisão)*: uma função pura `keybindings(ctx: KeyContext) -> Vec<KeySection>` por aba alimenta a janela `?` **e** as linhas de dicas dos rodapés. Assim a ajuda não diverge do que a tela aceita.
- **Rodapé global:** passa a mostrar `[?] Keys`.

## [1] Board & Runs

### Layout

- Painel esquerdo "Tickets & DAG" com 42% da largura; painel direito "Details & Progress" com 58%.
- No título esquerdo, à direita: `[n] New [r] Sync`, clicáveis.
- No título direito, à direita: o caminho do arquivo (`source_path` relativo ao repo), truncado pela esquerda com `…`.
- Abaixo do título esquerdo continua a barra de abas de projeto, sem mudança.

### Lista

- **Grupos, nesta ordem:**
  1. `In Progress` (`running`).
  2. `Ready / Blocked` (`ready`, `needs_decision`, `failed`).
  3. `Backlog`.
  4. `Done` recolhível: `▸ Done (N)` / `▾ Done (N)`, alterna com `d`, `Enter` no cabeçalho ou clique, e mostra a dica `[d]` à direita.
  5. Na aba **General**, depois dos tickets: `Runs without ticket (N)`.
- **`Runs without ticket` (decisão 4):**
  - Só existe na aba General. Reúne os runs sem ticket vinculado **de todos os repositórios**, incluindo os lançados por `[Run Loop]`.
  - Mostra os 10 mais recentes no total *(minha decisão: mantém o limite atual)*.
  - O cálculo de `linked_runs` continua sobre todos os tickets.
  - As abas de repo não mostram mais esse grupo.
  - **Ações de run no General:** `[o]` sempre funciona. `[x]` funciona se o run pertence ao repo atual (derivado do `dir`); senão responde `read-only outside the current repository`.
- **Linha de ticket:** `▶` (se selecionada), ícone colorido, **ID em negrito**, título truncado ao espaço que sobrar (não mais 24 caracteres fixos) e um badge alinhado à direita. O badge é o primeiro que se aplicar:
  1. `[waiting: a,b]` (`warning`) se há dependência não satisfeita;
  2. `(c1/3 • implement)` (`info`) se há loop ativo;
  3. `[PASS]`/`[ESCALATE]`/… (cor do veredito) com o último veredito;
  4. nenhum.

  Se não houver espaço para título e badge, o badge cai antes do título.
- **Linha de run:** `⟳` colorido pelo status, `run_id` em negrito, `loop [STATUS]` em `muted`.
- **Banner de ciclo no DAG:** se `detect_ticket_cycles` (sobre os tickets da aba ativa) achar ciclos, a primeira linha da lista vira `▲ DAG cycle detected: A → B → A` (`warning`; com mais de um ciclo, `(+N more)`). O banner não é selecionável.

### Detalhe de ticket

1. **Cabeçalho:** segue a decisão "two-line header", salvo resposta diferente à Pergunta aberta 2.
   - Linha 1: `id` em `accent` negrito + título.
   - Linha 2: `Loop: <nome>`, mais `Priority: <p>` quando diferente de `normal`. O rótulo é `Loop`, não `Workflow`, porque o campo seleciona um loop (`GLOSSARY.md`) *(minha decisão)*.
2. `Files:` e `Gate cmds:` como hoje, com os comandos em `info` separados por ` ; `.
3. **`Depends on:`** com um chip por dependência: `✓ id` (`success`) quando o status da dependência é completo, `◌ id` (`warning`) caso contrário.
4. **Caixa de progresso** (só se o ticket tem run), com borda:
   - linha 1: `[VERDICT] run-id cycle X/Y` à esquerda e o botão `[o] Raw logs (N)` à direita, onde N é o número de arquivos de log do run;
   - linha 2: estágios em caixas `[✓ plan] ─▶ [● implement] ─▶ [○ gate] ─▶ [○ review]`.
   - **Origem dos estágios:** do loop definido, com status vindo do `RunState`. Se a definição não puder ser lida, só os estágios executados, como hoje.
   - Com largura insuficiente, os estágios quebram em mais linhas.
   - Substitui `render_stage_progress_line`; o texto "Ciclo" vira "cycle".
5. **Summary** (destacado, se houver) e **Briefing**, em Markdown renderizado.
   - Os títulos de seção passam de `── Summary ──` a `SUMMARY`/`BRIEFING` em `muted` negrito, com régua abaixo.
   - Os `##` do Markdown ficam em `accent` com régua, como no mockup.

### Detalhe de run (item de `Runs without ticket`)

1. **Cabeçalho:** `⟳ run-id (loop)` + a primeira linha do input do run (`input.md`), em `muted`.
2. **Caixa de progresso:** igual à do ticket.
3. **`STAGE EXECUTIONS`:** um card por `RunState.executions`. Linha 1: `[stage] cycle n` à esquerda e `PASS (3.1s)` à direita (veredito ou `outcome`, mais `duration_ms`). Linha 2: `error` ou o primeiro parágrafo do log/resumo disponível, em uma linha truncada.
4. **Relatório:** se o run tem relatório (`tchelvis loop report`/`report.md`), renderiza `Loop Report: <run-id>` com o Markdown. Senão: `Loop`, `Status (cycle X/Y)` e `Branch` como chips.

### Barra de ações contextual

Rodapé do painel direito. Mostra só o que vale para o item selecionado, com cada ação clicável. A lógica que decide o que aparece fica numa **função pura** `board_actions(item, ctx) -> Vec<ActionId>`, testada.

| Item | Ações |
|---|---|
| Ticket | `[s] Status` (se o picker estiver liberado), `[e] Edit`, `[l] Launch Loop` *ou* `[x] Stop Loop` (pela regra de "loop ativo" das decisões), `[o] Logs` (se há run), `[a] Assistant Summary`, `[D] Delete` alinhado à direita em `danger` |
| Run | `[o] Raw Logs`, `[x] Stop` (se `RUNNING`) |
| Fora do repo atual | sem `[l]`/`[x]` |

### Modais

- **`[n]` New ticket:**
  - Campos:
    - `Title` (obrigatório);
    - `Feature` (padrão `general`);
    - `Loop` (picker com os loops existentes; padrão vazio, que usa o loop padrão);
    - `Blocked by` (IDs separados por vírgula; cada um validado contra os tickets existentes, com erro inline);
    - `Briefing` (multilinha, usando `text_input.rs`).
  - Teclas: `Tab`/`Shift+Tab` trocam de campo, `Ctrl+S` cria, `Esc` cancela. `Ctrl+G` com foco no Briefing abre o `$EDITOR` para esse campo.
  - Mantém as regras atuais: repo da aba ativa; só DB na aba General.
- **`[e]` Edit ticket:** mesmo formulário, com o ticket preenchido, mais `Priority`, `Files` e `Gate cmds`. O status fica fora (é do `[s]`).
  - **ID e `Feature` são somente leitura** *(minha decisão)*: a feature faz parte do ID (`<feature>/<local>`) e da pasta do arquivo. Mudar de feature exigiria nova chave, mover o arquivo e reescrever o `blocked_by` de outros tickets.
  - **Mudar o `Title` não renomeia o arquivo.**
  - **Bloqueado** enquanto o loop vinculado estiver ativo (mesma regra do picker de status), com o toast `ticket is running; stop the loop first`.
  - **Ao salvar:**
    1. `store.update_ticket` com `TicketPatch`;
    2. regravar o frontmatter do `.md` em `source_path`, **preservando chaves desconhecidas e o corpo**. Exige estender `update_ticket_frontmatter_file`, que hoje só aceita status e run id, para um patch de campos;
    3. atualizar o briefing no corpo do arquivo.
  - Ticket General sem arquivo: só o DB.
- **`Ctrl+G`:** abre o `.md` do ticket no `$EDITOR`, com todas as regras atuais do antigo `[e]` (usa o `repo_root` do ticket; responde `no file for General tickets`).
- **`[o]` Logs:** modal rolável, já existe; só o título passa a mostrar `(N files)`.
- **`[D]` Delete:**
  - Confirmação `Delete ticket <id>? [y/N]`. Se outros tickets dependem dele, a mensagem diz `N tickets depend on it`.
  - Ao confirmar: `store.delete_ticket` **e** remove o `.md` (se `source_path` estiver dentro de `<repo>/.loops/tickets/`), para o próximo `[r]` não reimportar.
  - Recusado com loop ativo.
  - *(Minha decisão: tecla `D` maiúscula, para evitar apagar por engano com `d`, que já recolhe o Done.)*

## [2] Workflows & Loops

- **Barra de sub-abas:** `Sub-tabs: [1] Workflows  [2] Loops  [3] Blocks (Roles & Gates)`, com hit rects calculados dos rótulos.
- **Layout das três sub-abas:** lista à esquerda (~35%), inspetor à direita (~65%).
- **Rodapé de dicas:** passa a ser contextual à sub-aba e ao foco, sem repetir os atalhos globais.

### [1] Workflows (decisões 1–3)

- **Lista:**
  - Título `Workflows (N)`, com a ação `+ New` à direita.
  - Cada linha: nome em negrito, `N step(s)` à direita, e o ícone do último run (`●` running, `!` paused, `✓` completed, `✗` aborted, `–` cancelled), quando houver.
  - Origem dos dados: `.loops/workflows/*.toml` via `load_workflows`, que já existe.
- **Inspetor "Workflow Inspector":**
  - Ações no título: `[View TOML]` e `[Run Workflow]`.
  - Corpo: nome (`accent`), descrição (`muted`) e `Path: …`.
  - Um card por step:
    - linha 1: `1. design-and-core → loop: planner-worker-reviewer`, com `on_escalate=pause · on_error=pause` à direita;
    - linha 2: `prompt: "…"` ou `input_file: …`, truncada.
  - O loop inexistente aparece em `danger`, vindo da validação (`workflow_validation_report`).
- **Último run (abaixo dos cards):** `run-id`, status, branch `workflow/<nome>-<run-id>` e um ícone de status por step, ao lado do card correspondente.
  - Ações conforme o estado:

    | Estado | Ações |
    |---|---|
    | `Running` | `[x] Stop` |
    | `Paused` | `[r] Resume` (modal opcional para novo prompt), `[S] Skip`, `[A] Abort` |

- **Edição:** `Enter` num card abre o modal de campos do step:
  - `id`;
  - `loop` (picker);
  - tipo de input (`prompt`/`input_file`);
  - texto ou caminho;
  - `on_escalate` e `on_error` (`pause`/`continue`/`abort`).

  `a` adiciona step, `Delete` remove (com confirmação; `x` fica reservado para Stop), `J`/`K` reordena, `s` salva o `.toml` e `n`/`+ New` cria um workflow. O código de edição removido em `02b91af` é o ponto de partida (`git show 02b91af^:src/tui/workflows.rs`).
- **`[Run Workflow]`:**
  - Modal de confirmação: `Run workflow <nome>? A new branch workflow/<nome>-<run-id> is created; your current branch is not touched. [y/N]`.
  - Bloqueado se a validação tiver erro (`Execution blocked: <primeiro erro>`).
  - Lança `tchelvis workflow run <nome>` pelo mesmo mecanismo do `[l]` do Board (`--detach` dentro do Herdr; senão, processo em segundo plano com stdio nulo).
  - O inspetor relê `state.json` a cada refresh.

### Execução de Workflow (novo, `src/loops/` + CLI)

**Novo subcomando `tchelvis workflow`.** Ajuda e mensagens em inglês.

| Comando | Efeito |
|---|---|
| `list` | definições e últimos runs |
| `run <name> [--detach]` | inicia; imprime o `run-id` |
| `status <run-id> [--json]` | estado do run |
| `resume <run-id> [--prompt <text> \| --prompt-file <path>]` | retoma |
| `skip <run-id>` | pula o step atual |
| `abort <run-id>` | aborta |
| `stop <run-id>` | para o loop do step ativo |

- `run`, `resume`, `skip` e `abort` usam os métodos de `PipelineRunner`, que já existem e estão testados.
- **`stop`:** encerra o loop do step ativo pelo caminho de `tchelvis loop stop`; o executor recebe `Cancelled` e o runner já marca o workflow como `Cancelled`.

**Executor real `LoopEngineExecutor: PipelineLoopExecutor`.** Hoje não existe nenhum, só o fake dos testes. Para cada step:

1. grava o input do step em `.loops/workflow-runs/<id>/step-<n>-input.md`;
2. roda o loop `loop_name` **de forma bloqueante**, partindo de `--from-ref <base_commit>`, com esse input;
3. lê o `RunState` resultante;
4. devolve `loop_run_id`, `status`, `reason` e `final_tree` (a árvore do commit final da branch do loop quando `PASS`; `None` se não houve mudança).

- *Fica para o builder:* chamar a função interna do `loop run` ou um subprocesso `tchelvis loop run`. Também cabe a ele confirmar onde o loop deixa o commit final (branch `loop/<loop>-<run-id>` e `commit_on_pass`).
- **Mudanças no runner e no `state.json` do workflow (permitidas, só aditivas):** *(minha decisão, após revisão)* o `state.json` de `.loops/workflow-runs/<id>/` ganha campos opcionais com `#[serde(default)]`: `active_loop_run_id` e `runner_pid`.
  - **Gravação do `loop_run_id`:** é gravado **antes** de o step bloquear, e não só depois. Para isso, o executor recebe o `run_id` de antemão (gerado pelo runner) ou informa o id assim que o loop o cria. Sem isso, `stop` não acha o loop, e o run do step apareceria em `Runs without ticket` enquanto roda.
  - **Run órfão:** se `status` for `Running` e `runner_pid` não estiver vivo, `status`/`list`/TUI mostram `interrupted`. `abort` passa a aceitar esse caso, além de `Paused`, para liberar a trava de concorrência.
- **Processo em segundo plano** *(minha decisão)*:
  - **Sem `--detach` via Herdr para workflow nesta entrega.** `run`, `resume` e `skip` na TUI geram o `run-id` antes e iniciam o processo em segundo plano (sessão própria, sobrevive ao fechamento da TUI).
  - **Log:** stdout e stderr vão para `.loops/workflow-runs/<id>/runner.log`, que a sub-aba mostra em `[o] Logs`.
  - **Erros:** um loop que exigiria interação (ex.: modelos não confirmados) falha o step com `ERROR` e o motivo do log, sem travar.
- **Política `continue`** *(minha decisão)*: as mudanças do step que falhou são **descartadas**. O próximo step parte do último commit do workflow (`current_head_commit`). Isso corrige o runner, que hoje repassa a árvore do step falho sem commit, coisa que o `--from-ref` não consegue levar adiante.
- **Concorrência:** um workflow por repo de cada vez. `run` recusa se houver run `Running` em `.loops/workflow-runs/` (`a workflow is already running: <id>`).
- **Runs dos steps:** aparecem como runs normais de loop. Ficam fora de `Runs without ticket`, porque o `run_id` é registrado no `state.json` do workflow e o Board os exclui por essa ligação *(minha decisão: evita poluir o General; o detalhe é visto no workflow)*.

### [2] Loops (decisão 8, forma A)

- **Lista "Loops (N)":** ação `+ New Loop`. Cada linha: nome em negrito e badge de origem à direita (`preset`, `project`, … de `ItemOrigin::label`), mais `*` se houver mudança não salva.
  - `j`/`k` navegam. `Tab` alterna o foco entre lista e cards.
  - O antigo `[`/`]` "File" sai, porque `[`/`]` são globais.
- **Inspetor "Loop Inspector & Validator":** ações no título: `+ LLM Stage`, `+ Gate Stage`, `[TOML]` e `[Run Loop]`.
  1. **Cabeçalho:** nome (`accent`) e descrição (`muted`). À direita, `max_cycles: [-] 3 [+]`, clicável e também nas teclas `-`/`+`, limitado a 1..=20, com `dirty` marcado.
     - `Enter` no cabeçalho abre o modal **Loop settings**: `name`, `description`, `stage_timeout_secs`, `stall_secs`, `tool_stall_secs` e `max_duration_secs`.
  2. **Caixa de validação:** borda `success` (válido), `warning` (avisos) ou `danger` (erros).
     - Título: `✓ Valid loop (N reachable stages)` / `▲ Valid loop (N warnings)` / `✗ Invalid loop (N errors)`.
     - À direita: `timeout=1800s · stall=600s`.
     - Corpo: o diagrama ASCII e, abaixo, a lista de erros e avisos (`✗ [stage] …`, `▲ [stage] …`).
     - O painel separado "Live Validation" deixa de existir.
     - **Formato do diagrama:** `render_loop_flow_diagram` passa a gerar, com cores do tema:
       ```
       START ──▶ [plan]
         [plan] (planner)  next ──▶ implement
         [implement] (worker)  next ──▶ gate
         [gate] (GATE)  PASS ──▶ review  │  FAIL ↺ implement
         [review] (reviewer)  PASS ──▶ done  │  RETRY ↺ implement
       ```
  3. **`STAGES (N)`:** um card por estágio.
     - Linha 1: `[id]` (`accent` para LLM, `warning` para gate), chip `ROLE: <role>` ou `COMMAND GATE`, `provider:model` em `info`, `edits=true` em `success` e `verdict_gate` em `warning`.
     - Linha 2: `reads: […] · writes: …` ou `cmd: …` (truncado com `…`).
     - `Remove` à direita, em `danger`, com confirmação.
     - O card selecionado tem borda `border_focus`.
     - `Enter` abre o modal de campos do estágio, com os mesmos campos e regras de `render_inspector` hoje. `J`/`K` reordenam.
- **`+ LLM Stage` / `+ Gate Stage`:** usam o picker atual (`LLM Stage (Role)`, `Gate Stage (Empty)`, `Gate Stage (From Template)`).
- **`[TOML]`** (tecla `v`): modal somente leitura, já existe.
- **`[Run Loop]`** (tecla `R`):
  - Modal com prompt multilinha (vira `input.md`) ou caminho de input file. Bloqueado se a validação tiver erro ou houver mudanças não salvas (`save first`).
  - Lança `tchelvis loop run <nome> <prompt>` / `--input-file` pelo mesmo mecanismo do `[l]`.
  - O run aparece no Board, aba General, em `Runs without ticket`.
  - Substitui o stub atual, que só exibia "validated and ready".

### [3] Blocks (Roles & Gates)

- **Lista unificada** com dois cabeçalhos não selecionáveis:
  - `Roles (N)` em `accent`: cada linha `planner.md` com a origem à direita (`built-in`/`preset`/`project`);
  - `Gate Templates (N)` em `warning`: cada linha `rust-cargo` com `N chk` à direita.
- **Role** (título `Role Prompt: <nome>.md`, ação `[Edit Role Prompt]`, que abre o `$EDITOR` como hoje):
  - uma linha `muted` com `used in: a, b · verdict tag: present`;
  - o prompt em **Markdown renderizado** (`tui::markdown::render_markdown`), não mais em linhas cruas.
- **Gate template** (título `Gate Template: <nome>`):
  - nome (`warning`), descrição (`muted`), `gate_mode: … writes: …` e `Checks:`, com cada comando em uma caixa `$ cmd`;
  - `Enter` abre o modal de campos atual.

## [3] Assistant

- **Cabeçalho:** `On-Demand Assistant` (`accent`) + `provider: <backend> · board-aware` (`muted`). À direita, `[p] /plan`, `[s] Summarize ticket` e `[c] Clear`, clicáveis.
- **Estado vazio:**
  - Título `Tchelvis Board Assistant` e uma frase de uso.
  - Três sugestões clicáveis em caixa:
    - `Ask: "What is blocked right now?"`: envia a pergunta;
    - `Try: /plan <goal>`: preenche o input com `/plan ` e foca;
    - `Summarize selected ticket`: só aparece se houver ticket selecionado no Board.
  - As dicas de `[Ctrl+G]` e `[L]` vão para a linha de dicas do input.
- **Mensagens em cards:**
  - `› You`: borda `accent`.
  - `◈ Assistant`: borda `border`, Markdown renderizado, com código inline como chip.
- **Banner de ações pendentes:** acima do input, com borda `warning`. Substitui o painel "Proposed actions" atual.
  - Título: `N proposed orch.db action(s) pending confirmation:`.
  - Corpo: uma linha de preview por ação (`+ create add/01: "…"`, `~ update id: field`), com rolagem se passar de 4 linhas.
  - À direita, os botões `[A] Apply` (`success`) e `[D] Discard` (`danger`).
  - Nenhuma mutação no `orch.db` sem `A`, como hoje.
- **Input:**
  - Borda `border_focus` e botão `Send` clicável.
  - Linha de dicas: `[i] Type │ [p] /plan │ [s] Summarize selected │ [A] Apply │ [D] Discard │ [c] Clear │ [Ctrl+G] $EDITOR │ [L] Local models`, mostrando `[A]`/`[D]` só quando há ações pendentes.

## Migração do layout em disco (decisão 10)

### Código (parte da fase 3)

- **Leitura e escrita de loops:** passam a usar `.loops/loops/`. Isso inclui `loop new`, `loop init`, `loop run`/`check`/`models`, os presets, `tchelvis setup`, a resolução do campo `workflow:` do ticket e a TUI.
- **Workflows:** passam a `.loops/workflows/`.
- **Runs de workflow:** passam a `.loops/workflow-runs/`, com o `.gitignore` criado lá.
- **Textos:** mensagens de ajuda (`--help`) e docs citam os caminhos novos.
- **Sem fallback de leitura** (non-goal).
- **Aviso de layout antigo** *(minha decisão)*: as duas ações abaixo apontam para o script.
  - Se `.loops/pipelines/` ou `.loops/pipeline-runs/` existir, ou se algum `.loops/workflows/*.toml` só fizer parse como loop (tem `[[stages]]` e não tem `[[steps]]`), a TUI mostra o toast `old .loops layout detected; see docs/migrations/2026-12-loops-layout.md` e a sub-aba Workflows marca esses arquivos como `legacy loop file`.
  - `tchelvis workflow run` recusa esses arquivos com a mesma mensagem.

### Script avulso (não é funcionalidade do produto)

- **Arquivos:**
  - `scripts/migrate-loops-layout.sh` (POSIX `sh`, sem dependências);
  - `docs/migrations/2026-12-loops-layout.md`, com a explicação e um prompt curto para um agente fazer a mesma migração quando o script não servir (layout fora do padrão, conflito de nomes).
- **Não entram** na CLI, no `setup`, nos testes de integração nem no `install.sh`.
- **Uso:** `scripts/migrate-loops-layout.sh [--dry-run] <repo>` (padrão: diretório atual).
- **Ordem obrigatória**, porque `.loops/workflows/` troca de significado:
  1. `.loops/workflows/*.toml` → `.loops/loops/`;
  2. `.loops/pipelines/*.toml` → `.loops/workflows/`;
  3. `.loops/pipeline-runs/` → `.loops/workflow-runs/`.
- **Regras:**
  - É idempotente: rodar de novo não faz nada.
  - Antes de mover qualquer coisa, aborta sem alterar nada se o destino já tiver um arquivo de mesmo nome.
  - Usa `git mv` quando o arquivo é rastreado e `mv` quando não é.
  - Imprime cada movimento.
  - Não toca em `.loops/runs/`, `.loops/tickets/`, `.loops/roles/` nem no `orch.db`. O `orch.db` guarda o `dir` dos runs de **loop**, que não mudam.
- **Verificação manual,** registrada no `.md`: rodar em uma cópia temporária de um repo com o layout antigo; depois, `tchelvis loop list` e `tchelvis workflow list` mostram os mesmos itens de antes.

## Entrega em fases (cada uma utilizável sozinha)

1. **Global + Board:**
   - linguagem visual, `HitTarget::Action` e toast global;
   - ícones, linhas, banner de ciclo, detalhe, barra de ações e detalhe de run;
   - modais `[n]`/`[e]`/`[D]` e `Ctrl+G`;
   - janela `?` com as seções Global e Board (cada fase seguinte acrescenta as suas);
   - `Runs without ticket` no General.
2. **Workflows & Loops (visual):** tema na aba, rótulo `[2] Workflows & Loops`, sub-abas 1–3 (Workflows com estado vazio até a fase 3), Loops em cards com drill-in e `[Run Loop]` real, Blocks.
3. **Workflow:** novo layout em disco, script e prompt de migração, CLI `tchelvis workflow`, `LoopEngineExecutor`, e a sub-aba Workflows completa (lista, inspetor, edição, run, resume/skip/abort/stop).
4. **Assistant.**

## Testes (TDD, determinísticos, sem rede nem sleep)

Para cada item, escrever antes o teste que falha. Render via `TestBackend`; sem tempo real (relógio do toast injetado); git e processos em fakes.

1. **Ícones:** `status_icon_and_color` devolve a tabela acima para cada `TicketStatus`. Um teste de varredura do buffer renderizado (todas as abas, com dados de exemplo) falha se aparecer caractere com `Emoji_Presentation` ou dos blocos `U+1F000–U+1FAFF`, além de `⏳ ⌛ ⚠ ✅ ❌`.
2. **Board:**
   - `board_actions` para ticket parado, com loop ativo, de outro repo, run `RUNNING` e run terminado;
   - clique e tecla equivalentes;
   - badge na ordem de prioridade;
   - truncamento em 80 colunas sem pânico;
   - banner aparece com ciclo e some sem;
   - chips ✓/◌ de dependência;
   - estágios vindos da definição com status do `RunState`;
   - `Runs without ticket` só na aba General, juntando runs de dois repos, limitado a 10, e excluindo runs de steps de workflow.
3. **Modais:**
   - `[n]` valida `Blocked by` desconhecido e cria com feature, loop e briefing;
   - `[e]` atualiza DB e frontmatter preservando chave desconhecida e corpo, e é recusado com loop ativo;
   - `Ctrl+G` mantém as regras do antigo `[e]`;
   - `[D]` apaga DB e arquivo e é recusado com loop ativo;
   - `y`/`N`/`Esc`.
   - **Janela `?`:**
     - abre em modo normal e fecha com `?`/`Esc`/`q`;
     - num campo de texto, `?` digita `?`;
     - o conteúdo muda por aba, sub-aba, foco e modal;
     - cada `ActionId` visível na tela aparece em `keybindings(ctx)`;
     - o rodapé usa a mesma fonte.
4. **Global:**
   - `1`/`2`/`3` dentro de Workflows & Loops trocam sub-aba;
   - hit rects das sub-abas e das abas cobrem exatamente os rótulos;
   - toast expira com relógio injetado;
   - sub-aba lembrada.
5. **Loops:**
   - `-`/`+` limitados a 1..=20 e marcam `dirty`;
   - cor da borda da validação nos três estados;
   - diagrama no formato novo (snapshot de linhas);
   - `Enter` abre o modal de campos do estágio selecionado;
   - `[Run Loop]` monta o comando certo (o spawn fica atrás de uma fronteira injetável) e é bloqueado com erro de validação ou mudança não salva.
6. **Workflow:**
   - `LoopEngineExecutor` com loop fake: PASS com e sem mudança de árvore, ERROR, ESCALATE e CANCELLED;
   - CLI `run`/`status`/`resume`/`skip`/`abort`/`stop` sobre repo git temporário;
   - `active_loop_run_id` gravado antes do step terminar;
   - run com `runner_pid` morto aparece como `interrupted` e aceita `abort`;
   - `continue` descarta as mudanças do step falho;
   - `state.json` antigo, sem os campos novos, carrega;
   - loops são lidos e criados só em `.loops/loops/`, workflows em `.loops/workflows/` e runs em `.loops/workflow-runs/`;
   - um arquivo de loop em `.loops/workflows/` gera o aviso de layout antigo e é recusado por `workflow run`;
   - recusa de segundo run concorrente;
   - a sub-aba lista, valida (loop inexistente em `danger`) e mostra as ações por estado;
   - os testes de parse/validação de `pipeline.rs` continuam verdes.
7. **Assistant:**
   - estado vazio com as três sugestões, sem a terceira se não houver ticket;
   - clique em cada uma;
   - banner com N linhas e botões que chamam apply/discard;
   - rodapé fixo enquanto houver ações pendentes.
8. **Regressão:** testes que assertam `[2] Loops`, ausência de `Workflows & Loops`/`Pipelines` e "`3` ignorada" são **reescritos** para as decisões novas (não apagados).

**Validação:** `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` e `cargo test`, no ambiente isolado do projeto.

## Critérios de aceite

- As 8 telas do mockup têm equivalente na TUI com os rótulos e a estrutura descritos aqui, em 120×30 e sem pânico em 80×24.
- Workflow roda de ponta a ponta: `[Run Workflow]` cria a branch `workflow/<nome>-<id>`, executa os steps encadeados, pausa conforme a política, e Resume/Skip/Abort/Stop funcionam pela TUI e pela CLI.
- `[Run Loop]` e `[Run Workflow]` disparam execução real (sem stub).
- Nenhum emoji na TUI; todas as cores vêm do tema.
- Toda ação visível tem tecla e clique equivalentes.
- Testes 1–8 verdes, junto com `fmt` e `clippy`.

## Docs a atualizar

- **`GLOSSARY.md`:**
  - **Loop** passa a ser definido em `.loops/loops/<nome>.toml`;
  - **Workflow** = loops encadeados em steps, definido em `.loops/workflows/<nome>.toml` e iniciado com `tchelvis workflow run <nome>`;
  - **Pipeline** sai como termo; vira nota "nome antigo de Workflow";
  - a "Note on the word loop" é atualizada: `.loops/workflows/` agora contém workflows de verdade.
- **`docs/DECISIONS.md`:** nova entrada com as decisões 1–9, citando as que revertem.
- **`README.md`:** abas, sub-abas, teclas `[e]`/`Ctrl+G`/`D`/`?`, `tchelvis workflow`, o layout novo de `.loops/` e um link para `docs/migrations/2026-12-loops-layout.md`.
- **`ROADMAP.md`:** M14 e M11.
- **`CHANGELOG.md`** (`[Unreleased]`).
- **`llms.txt`:** o subcomando `workflow`.

## Riscos

- **Tamanho:** é o maior pacote de TUI até agora. As fases acima são independentes e cada uma passa por plano e revisão.
- **Executor de workflow:** depende de onde o loop deixa o resultado (branch e `commit_on_pass`). Se `final_tree` não puder ser derivado de forma confiável, o step precisa falhar com `ERROR` e motivo claro, nunca seguir com a árvore errada.
- **Frontmatter:** regravar campos sem perder formatação manual exige patch por chave; reescrever o arquivo inteiro com `render_loop_ticket_markdown` está proibido.
- **Polissemia:** "workflow" segue nomeando o campo do ticket (que escolhe um loop), agora ao lado de um Workflow real. A UI usa `Loop:` no ticket para reduzir confusão.
- **Repo não migrado:** um repo com loops ainda em `.loops/workflows/` teria esses arquivos lidos como workflows. Mitigação, descrita em "Migração do layout": o aviso de layout antigo e a recusa do `workflow run`.
- **Hit testing:** cada ação clicável precisa de rect calculado a partir do texto renderizado; larguras fixas (como hoje em `register_subtab_hits`) quebram com rótulos novos.

## Perguntas abertas

Nenhuma.
