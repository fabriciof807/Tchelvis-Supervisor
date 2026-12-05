# Distinguir bloco, loop, workflow e pipeline (t-67239)

**Data:** 2026-12-05. **Ticket:** `.loops/tickets/general/t-67239-distinguir-pipeline-workflow-e-loop.md`. **Status:** definições e escopo aprovados pelo usuário; pronta para plano.

## Intenção e porquê

Quatro palavras designavam coisas sobrepostas: a aba `[2] Workflows & Loops` tem a sub-aba `Pipelines`, os arquivos `.loops/workflows/*.toml` descrevem na verdade ciclos (planner→worker→reviewer), o campo `workflow:` do ticket aponta para um deles e o doc-comment de `PipelineDefinition` diz "pipeline (workflow)". Objetivo: um significado por termo, igual na UI, na CLI e nos docs.

## Glossário (decisão do usuário, 2026-12-05)

| Termo | Significado |
|---|---|
| **Bloco** | Peça reutilizável: uma **role** (`worker`, `reviewer`, `planner`; prompt em `.loops/roles/*.md`) ou um **gate** (etapa determinística com comando/checks). |
| **Loop** | Um ciclo de blocos, por exemplo planner → worker → gate → reviewer, repetido até passar ou estourar `max_cycles`. |
| **Workflow** | Loops encadeados, com roles entre eles. **Ainda não existe no código**: reservado para a evolução do motor. |
| **Pipeline** | Em desenvolvimento. **Sai da TUI por enquanto**; código e formato ficam intactos para retomar depois. |

Mapa para o código de hoje: cada arquivo de `.loops/workflows/*.toml` (`planner-worker-reviewer`, `worker-reviewer`, `worker`) é, nesta nomenclatura, um **loop**. O diretório e o comando não são renomeados (ver Decisões).

## Goals / Non-goals

- Goals: `GLOSSARY.md` com os quatro termos (skill `domain-modeling`) linkado do README; rótulos visíveis (aba, sub-abas, `--help`, mensagens, docs) coerentes com o glossário; pipeline invisível na TUI; decisão registrada em `docs/DECISIONS.md` (criar); proposta futura registrada no ROADMAP (já adicionada).
- Non-goals: mudar o motor, `state.json` ou o runner; renomear diretórios, campos persistidos ou subcomandos; implementar workflow (loops encadeados); apagar o código de pipeline.

## Decisões (usuário)

1. **Só rótulos agora.** `.loops/workflows/` e `tchelvis loop run <nome>` ficam como estão (renomear quebra repositórios existentes; pode virar ticket depois).
2. **Campo do ticket** `workflow:` permanece. A documentação diz que ele escolhe o loop a executar. Futuramente passa a `loop:` mantendo `workflow:` como alias de leitura (linha adicionada ao ROADMAP, M11).
3. **Pipeline fora da TUI**, código mantido. Aba `[2]` passa a se chamar **`Loops`** com sub-abas **`Loops`** e **`Blocks`**; o nome é revisto quando `workflow` existir.
4. `Blocos` vira `Blocks`. **Regra geral: todo texto de UI em inglês** (vale para as 5 specs de 2026-12-05: `General`, `Runs without ticket`, `Loop running: ...`, `read-only outside the current repository`).
5. **Sub-abas e teclas:** a aba `[2]` tem duas sub-abas, `[1] Loops` e `[2] Blocks`, com as teclas `1` e `2`. A tecla `3` dentro da aba `[2]` é **ignorada** (não troca de aba de topo). `Loops` é a padrão.
6. **A variante `Pipelines` sai do enum** da sub-aba e todos os braços de UI/`match` que a tratam (navegação, render, atalhos, cópia, mouse, Ctrl+C de cancelar pipeline) são removidos. Ficam o load/parse/validação de pipeline (`load_workflows`, `WorkflowFileDraft`, `src/loops/pipeline.rs`) e seus testes de parse/validação.

## Abordagens

- **A. Só rótulos + esconder pipeline (adotada).** Risco ~zero, sem migração.
- **B. Renomear diretório/comando/campo** para `loops`/`loop:`: coerente, mas quebra repositórios e configs; rejeitada agora.
- **C. Remover o código de pipeline:** rejeitada, o usuário quer retomar depois.

## Design (abordagem A)

1. `GLOSSARY.md` na raiz: os quatro termos, mais estágio, ciclo e run; nota de que "loop" também nomeia o comando `tchelvis loop` e a pasta `.loops/`. README ganha link e tem os trechos "Workflows & Loops", "Pipelines" e "Blocos" ajustados.
2. `docs/DECISIONS.md` (criar): entrada datada com a nomenclatura e o porquê de não renomear persistidos.
3. `src/tui/mod.rs` (pontos que mudam): rótulo da aba `[2]` `Workflows & Loops` → `Loops` (e o teste em torno da linha ~665); `register_subtab_hits` (larguras hardcoded de `" [1] Pipelines "`; passa a 2 sub-abas, `SubTab(0)` = Loops, `SubTab(1)` = Blocks); `active_copy_text` (braços `Pipelines`/`Blocos`); `handle_mouse_event` (`SubTab(0)` deixa de ir a Pipelines); o teste de clique em ~685-699 (`SubTab(1)` agora é Blocks); o repasse das teclas `1/2/3` à aba (`3` ignorada); Ctrl+C (~477-489), que só cancelava execução de pipeline (`running_workflow_cancel`): remover o braço ou manter apenas se ainda servir a outro fluxo.
4. `src/tui/workflows.rs`: remover a variante `Pipelines` e os cerca de 30 braços de `match` de UI que a tratam (teclas `1/2/3` em ~1028-1046, `default`/`new()` em `Pipelines`, render, atalhos); `Loops` vira a primeira e padrão; `Blocos` → `Blocks`. Mantém o estado de parse/validação de pipeline. **Testes:** os de UI de Pipelines (`subtab_navigation_and_rendering_across_all_three_subtabs`, ~4364-4389, que assere `[1] Pipelines` e `Steps (Workflow)`; e o de ~4821-4832) são **reescritos para 2 sub-abas**; só os de parse/validação de pipeline permanecem como estão. `#[allow(dead_code)]` pontual, só se o compilador exigir.
5. `src/loops/pipeline.rs`: corrigir o doc-comment ("pipeline (workflow)") e marcar o módulo como "em desenvolvimento, fora da TUI".
6. `--help`: em `src/tickets/cli.rs` (`--workflow`, ~59 e ~91) o texto passa a "Loop (definition in .loops/workflows/) to run". Em `src/loops/cli.rs` **não existe flag `--workflow`**: o loop é um argumento posicional (`<workflow>`, ~92-134); renomear só o *texto de help* ("Create a new workflow", "Run a multi-agent workflow", `/// Workflow name`) para "loop", sem tocar no nome do argumento.
7. Docs: `docs/TCHELVIS-ORCH.md:4` ("fixed multi-agent pipelines" → "multi-agent loops") e o trecho do README em ~83-91 (`[1] Pipelines`, `[3] Blocos`, "`1`–`3` switch sub-tabs" → `[1] Loops`, `[2] Blocks`, `1`–`2`). O README não contém "fixed multi-agent pipelines".

**Escopo de "mensagens":** a mudança se limita a **help do clap, rótulos visíveis da TUI e docs**. Mensagens de erro de runtime em `src/loops/cli.rs` (muitas mencionam "workflow") ficam fora. Na TUI, as strings "Workflow" que designavam pipelines (`workflows.rs` ~915, 1449, 1463, 1640, 1898, 1906, 2546, 3211, 3426) saem junto com os braços removidos.
8. `src/tui/board.rs`: o rótulo `Workflow:` sai do cabeçalho pelo t-165358; sem outra mudança.

Compatibilidade: nenhum campo persistido muda; `workflow:` no frontmatter, `.loops/workflows/*.toml` e `loop =` nos pipelines continuam lidos como hoje.

## Testes (TDD, determinísticos)

- Atualizar antes os testes de render da TUI (`tui/mod.rs`, `tui/workflows.rs`) para os novos rótulos e a ausência de `Pipelines` (devem falhar), depois o código.
- Novo teste: a aba `[2]` renderiza apenas as sub-abas `Loops` e `Blocks`; teclas `1`/`2` trocam entre elas, `3` é ignorada; nenhuma ação de teclado/mouse alcança o estado de pipeline.
- Compat: frontmatter com `workflow: implement-gate-review` carrega e re-serializa igual; testes existentes de parse de pipeline continuam passando.
- `--help`: asserção de substring do novo texto via `clap` (`render_help`), sem rede.
- Revisão por `grep`: "Workflows & Loops" e "Pipelines" como rótulo de UI retornam zero.

## Critérios de aceite

- `GLOSSARY.md` existe e é linkado do README; decisão acrescentada em `docs/DECISIONS.md` (arquivo criado pelo t-273224; se ausente, criar).
- A TUI não mostra pipeline em nenhum lugar; nenhum rótulo usa termo diferente do glossário.
- Repositórios e frontmatter antigos carregam sem alteração; `cargo test` verde.

## Docs a atualizar (neste ticket)

- `GLOSSARY.md` (novo) e link no `README.md`; README ~83-91.
- `ROADMAP.md` ~137-141 (descrição da M14: `Runs Avulsos`, `[1] Pipelines`, `Blocos`) alinhada aos rótulos novos.
- `CHANGELOG.md` (`[Unreleased]`, Changed): aba `Loops`, sub-abas `Loops`/`Blocks`, Pipelines fora da TUI.
- `docs/DECISIONS.md`: entrada da nomenclatura.

## Riscos

- Usuários habituados a `Workflows & Loops`/`Pipelines`: nota no CHANGELOG.
- Esconder o pipeline deixa código sem caminho de UI: manter testes dele evita apodrecer.
- "Loop" segue polissêmico (ciclo, comando, pasta `.loops/`): documentado no glossário, não renomeado.
- `workflow` fica por um tempo sem existir no código mas presente no campo do ticket; a linha do ROADMAP registra a migração para `loop:`.

## Perguntas abertas

Nenhuma.
