# Board: abas por projeto e fim dos "Runs Avulsos"

**Data:** 2026-12-05. **Ticket:** t-122161. **Status:** decisões aprovadas pelo usuário em 2026-12-05; pronta para plano.

## Intenção

Hoje o board (`src/tui/board.rs`) é uma lista única: tickets do repositório atual (mais legados com `repo_root == ""`) e, no fim, o grupo global "Runs Avulsos" (até 10 runs de `loop_runs` sem ticket vinculado, de qualquer repositório). Não há como separar o trabalho de repositórios diferentes. Definição do usuário: **projeto = repositório** (como em Claude/Codex), ex.: `~/projetos/tchelvis-supervisor` e `~/projetos/Tchelvis-Studio`; **General** agrupa o que não tem projeto.

## Dois conceitos distintos de "general"

- **Feature `general`**: pasta `.loops/tickets/general/` e feature padrão de `create_quick_ticket` (`board.rs`). É só organização de arquivos dentro de um repo; esses tickets têm `repo_root` preenchido e aparecem na aba **do repo**, não na General.
- **Projeto `General`** (aba General): tickets com `repo_root == ""` e runs cujo `dir` não segue `<repo>/.loops/runs/<id>`.
- Regra de UI: todo texto em inglês (decisão 4 do t-67239): `General`, `Runs without ticket`, `read-only outside the current repository`.

## Mudança de comportamento para tickets legados

Hoje tickets com `repo_root == ""` aparecem no board do repo atual e aceitam `[l]` (`board.rs`). Com esta mudança passam à aba General e ficam **somente leitura** para `[l]`/`[x]`. Para reatribuir um ticket legado a um repo: colocar o `.md` do ticket em `.loops/tickets/` do repo certo e rodar `[r]` (ou `tchelvis ticket sync`) nesse repo, que o reimporta com o `repo_root` correto (`ticket update` não altera `repo_root`).

## Goals

- Uma aba por projeto + aba General no board, navegável por teclado e mouse.
- Cada ticket e cada run aparece só na aba do seu repositório; nada some.
- "Runs Avulsos" deixa de existir como grupo global; runs sem ticket passam a ser um subgrupo dentro da aba do projeto.
- Agrupamento por projeto em função pura, coberta por testes.

## Non-goals

- Mudar o schema do `orch.db` (nem migração de dados) na primeira entrega.
- Lançar/parar loop em repositório diferente do atual (primeira entrega é só leitura nas outras abas; ver "Criação e ações").
- Mudar a aba Workflows ou Assistant.

## Como tickets e runs se ligam a um repo hoje

- `tickets.repo_root` (TEXT, caminho canônico; `""` = legado/sem repo), indexado em `idx_tickets_repo_feature` (`src/orch/store.rs`). Preenchido por `sync_repo_tickets` e `ticket create` (`src/tickets/markdown.rs`, `cli.rs`). O board filtra `list_tickets(Some(root))` + legados `Some("")`, ou seja, **só vê o repo atual**.
- `loop_runs` **não tem coluna de repo**: só `run_id`, `dir`, `workflow`... O `dir` é sempre `<repo>/.loops/runs/<run_id>` (`src/loops/cli.rs:3503`, `:4087`; `removable_run_dir` já deriva o repo com três `parent()`). O board hoje lista **todos** os `loop_runs` do db sem filtrar por repo, por isso os avulsos misturam repositórios.
- Ticket -> run: `tickets.active_loop_run_id`. Run sem ticket = avulso.
- Não existe lista de projetos em `config.toml` (`CockpitConfig` em `src/config.rs` tem `schema_version`, `theme` e `assistant`).

## Abordagens de descoberta de projetos

| | A. Lista em `config.toml` | B. Repos conhecidos pelo `orch.db` | C. Varredura de diretórios com `.loops/` |
|---|---|---|---|
| Fonte | `[[projects]] path = "..."` | `DISTINCT tickets.repo_root` ∪ repo derivado de `loop_runs.dir` | `find ~/projetos -maxdepth 2 -name .loops` |
| Prós | Explícita, determinística, sem I/O no refresh | Zero configuração; reflete o que já foi usado; sem mudança de schema | Acha repos novos sem uso prévio |
| Contras | Configuração manual; repo novo some até ser adicionado | Repo nunca sincronizado não aparece; repos apagados persistem como abas fantasma (filtrar por `is_dir`) | Raiz de busca arbitrária, lenta, acha lixo (clones/worktrees em `~/.local/state/.../loops`) |

**Recomendação: B como base, com A como complemento opcional** (`[[projects]]` só para fixar nome/ordem ou adicionar repo ainda sem tickets). B cobre o critério "nenhum item some" sem exigir configuração, e o repo atual é sempre incluído mesmo vazio. C fica fora (custo e ruído).

## Design

### Modelo (puro, testável)

Novo módulo `src/tui/projects.rs` (ou seção em `board.rs`):

```rust
pub struct Project { pub key: ProjectKey, pub label: String }
pub enum ProjectKey { General, Repo(PathBuf) } // Repo = caminho canônico
pub fn discover_projects(current: &Path, ticket_roots: &[String], run_dirs: &[String], configured: &[PathBuf]) -> Vec<Project>;
pub fn project_of_run(dir: &str) -> ProjectKey;      // <repo>/.loops/runs/<id> -> Repo(<repo>); fora do padrão -> General
pub fn project_of_ticket(repo_root: &str) -> ProjectKey; // "" -> General
```

- `label` = `file_name()` do repo; colisão de nomes desambigua com `pai/nome`.
- Ordem (Decisão 2): repo atual primeiro (aba inicial), demais em ordem alfabética, General por último. Abas de repo cujo diretório não existe mais são omitidas se não tiverem itens; com itens, aparecem marcadas (ex.: `nome?`) para nada sumir.
- Caminhos canonicalizados (`fs::canonicalize` com fallback ao valor bruto), como já faz `refresh`.

### Descoberta: casos de borda e plumbing

- **Worktrees e clones de sandbox:** tickets/runs criados dentro de worktrees (`.work/worktrees/...`, `tchelvis orch` isolado) geram uma aba por worktree. Decisão: **aceitar e documentar** (sem normalizar por `git rev-parse --git-common-dir` nesta entrega).
- **`[[projects]]`:** `BoardTuiState::new(repo_root, db_path)` não recebe config e `TuiApp::with_config` só recebe `AssistantConfig` (`src/tui/mod.rs`). Plumbing: adicionar `projects: Vec<ProjectConfig>` com `#[serde(default)]` em `CockpitConfig` (`src/config.rs`), passar a lista até `BoardTuiState` e, opcionalmente, um exemplo comentado em `default_config_toml_template`.

### Estado e dados (`BoardTuiState`)

- Novos campos: `projects: Vec<Project>`, `active_project: usize` (índice), preservado por chave entre refreshes.
- `refresh`: `sync_repo_tickets` continua só para o repo atual (sync de outros repos fica explícito, ver Riscos). Passa a carregar **todos** os tickets (`list_tickets(None, ...)`) em vez de só repo atual + legado; agrupa por `project_of_ticket`. Runs: `list_loops()` agrupados por `project_of_run`.
- `rebuild_rows` filtra `tickets` e `loop_runs` pelo projeto ativo e mantém os grupos In Progress / Ready-Blocked / Backlog / Done. O grupo "Runs Avulsos" é renomeado para **"Runs without ticket"**, escopado ao projeto (mesmo limite de 10 mais recentes, por projeto). `BoardItem::StandaloneRun` pode manter o nome.
- Run cujo ticket vinculado pertence a outro projeto que o do repo do run: segue o ticket (o ticket manda); caso raro, coberto por teste.
- `header_counts` (Decisão 3) conta **todos** os tickets (global): como `self.tickets` passa a conter todos, basta não filtrar.
- **`linked_runs`** (conjunto de runs ligados a ticket) é calculado sobre **todos** os tickets, não só os do projeto ativo; senão um run vinculado a ticket de outro projeto apareceria como "sem ticket".

### UI e teclado

- Barra de abas de projeto no topo do painel esquerdo do board: ` supervisor | Tchelvis-Studio | General ` (aba ativa com `tab_style`, contador opcional `(n)`), renderizada em `render_left_pane`/`render` do board; título "Tickets & DAG" permanece.
- Teclado (modo Normal do board): `Tab` / `Shift+Tab` (que o crossterm entrega como `KeyCode::BackTab`) e `Left`/`Right` alternam projeto. Hoje `Tab` e setas laterais não são usados no board (`[`/`]` e `1/2/3` já trocam as abas de topo; `h`/`l` não servem pois `l` = launch). `selected_row` volta a 0 ao trocar.
- Mouse: novo `HitTarget::ProjectTab(usize)` em `src/tui/mouse.rs`, registrado no `hit_map` ao renderizar a barra; tratado em `src/tui/mod.rs` junto de `ListRow` (a ação só vale com `active_tab == Board`).
- Estado vazio: aba de projeto sem itens mostra a mensagem atual, apontando `[r]`/`[n]`.

### Criação e ações (decisão: primeira entrega só leitura em outros repos)

- `[n]` cria o ticket no projeto da aba ativa: `repo_root` = repo da aba (materializa o `.md` com `materialize_ticket_file(<repo da aba>)`). **Na aba General, `[n]` cria só no DB** (`repo_root = ""`, `source_path = None`): General não tem repo onde gravar arquivo.
- `[r]` sincroniza o repo da aba ativa (se existir no disco); na aba General, só recarrega do `orch.db`.
- `[e]` (abrir ticket no editor) usa **sempre o `repo_root` do ticket**, nunca `self.repo_root`: hoje `open_selected_in_editor` materializa em `self.repo_root` quando `source_path` falta ou o arquivo não existe, o que importaria o ticket no repo atual no próximo sync e o moveria de aba. Em ticket General sem arquivo, `[e]` responde `"no file for General tickets"`. `[o]` (log) funciona em qualquer aba (caminhos já conhecidos).
- `[s]` (seletor de status, t-273224) e `a` (summarize) **funcionam em qualquer aba**: só tocam o `orch.db` e arquivo já existente (o `[s]` grava frontmatter no `source_path` do ticket, que já pertence ao repo dele).
- `[l]` (lançar loop) e `[x]` (parar loop) só atuam quando o repo do item é o repo atual. Em outras abas (inclusive General) respondem em `status_message`: `"read-only outside the current repository"`. Lançar loop em outro repo envolve sandbox e worktree e merece spec própria.

## Estratégia de testes (TDD, sem rede/sleep)

Primeiro testes que falham, em `src/tui/projects.rs` e `board.rs` (`tempfile`, db temporário, como os testes existentes):

1. `project_of_run`: `<repo>/.loops/runs/<id>` -> `Repo(repo)`; caminho fora do padrão -> `General`; barra final/`..` normalizados.
2. `project_of_ticket`: `""` -> `General`; caminho -> `Repo`.
3. `discover_projects`: união dedup de roots de tickets + repos de runs + configurados; repo atual sempre presente; ordem determinística; label com desambiguação.
4. Agrupamento puro (antes do limite de 10 runs sem ticket e do colapso de Done): tickets/runs de dois repos + legado; cada projeto recebe só os seus itens e a soma dos itens de todos os projetos == total (nenhum item some). O limite de 10 runs sem ticket **por projeto** continua valendo na renderização (o 11º run fica fora das `rows`, por desenho). Run sem ticket aparece em "Runs without ticket" do repo certo; ticket legado em General; ticket com feature `general` e `repo_root` preenchido fica na aba do repo.
   - 4b. `linked_runs` sobre todos os tickets: run vinculado a ticket de outro projeto não aparece como sem ticket.
   - 4c. `[n]` na aba General cria sem `source_path`; `[e]` em ticket General sem arquivo responde `no file for General tickets`; `[e]` em ticket de outro repo usa o `repo_root` dele; `[s]` funciona em aba de outro repo; `[l]`/`[x]` respondem `read-only outside the current repository`.
   - 4d. `BackTab` percorre as abas ao contrário; `[[projects]]` ausente no `config.toml` carrega (`serde(default)`).
5. Teclado: `Tab`/`Shift+Tab` percorrem e dão a volta; projeto ativo preservado por chave após `refresh`; seleção resetada.
6. Mouse: `HitTarget::ProjectTab(i)` troca a aba (teste no estilo de `src/tui/mod.rs:685`).
7. Regressão: o teste atual `board_renders_groups_deps_collapsed_done_and_hides_raw_logs_until_o` segue passando com um único projeto.

Validação: `cargo test` do crate + `cargo clippy`/`fmt` conforme comandos do projeto, dentro do ambiente isolado.

## Critérios de aceite

- Tickets e runs de cada repositório aparecem só na aba do seu projeto.
- Nenhum item some: runs antes avulsos aparecem no projeto correto ou em General; tickets sem `repo_root` em General.
- Não existe mais grupo global "Runs Avulsos" (agora "Runs without ticket", por projeto, limite 10 por projeto).
- Alternância por `Tab`/`Shift+Tab`/setas e por clique na aba.
- Testes de agrupamento por projeto (itens 1-7) verdes.

## Docs a atualizar (neste ticket)

- `README.md` ~83-91 (`Runs Avulsos`, teclas de aba, `[l]`/`[x]` só no repo atual) e ROADMAP ~137-141 (M14) alinhados às abas de projeto.
- `CHANGELOG.md` (`[Unreleased]`, Changed/Added): abas por projeto, fim de Runs Avulsos, `[[projects]]`.
- `docs/DECISIONS.md`: decisões 1-4 acima e a mudança de comportamento dos tickets legados.

## Riscos

- **Tickets de outros repos ficam desatualizados:** o sync de arquivos só roda no repo atual; as abas de outros repos refletem o último estado no `orch.db`. Mitigação: `[r]` sincroniza o repo da aba ativa se existir no disco; indicar na `status_message`.
- **Run com `dir` fora do padrão** (clones antigos, db movido) cai em General em vez de sumir.
- **Muitos repos** estouram a largura da barra: rolagem horizontal simples ou truncamento com `…`.
- Falta de coluna `repo_root` em `loop_runs`: a derivação por `dir` é suficiente hoje, mas frágil se o layout de run dir mudar; coluna explícita fica como follow-up.

## Decisões (aprovadas pelo usuário, 2026-12-05)

1. **Descoberta de projetos:** repos conhecidos pelo `orch.db` (B) mais `[[projects]]` opcional no `config.toml` (A).
2. **Ordem das abas:** repo atual primeiro, demais em ordem alfabética, General por último.
3. **Contadores do header:** globais (somam todos os projetos).
4. **Ações e sync fora do repo atual:** primeira entrega só leitura para `[l]`/`[x]`; `[n]` e `[r]` agem no repo da aba ativa.

## Perguntas abertas

Nenhuma.
