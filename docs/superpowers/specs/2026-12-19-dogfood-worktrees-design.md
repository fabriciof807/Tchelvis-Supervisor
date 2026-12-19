# Dogfooding: Worktrees (`.loops/` via `--git-common-dir`), chave `loop:`, `[l]` no Board TUI e limpeza do `ROADMAP.md`

**Data:** 2026-12-19 · **Status:** aprovado · **Origem:** estende `2026-12-05-tui-ux-mockup-adaptation-design.md` e `2026-12-loops-layout.md`.

---

## 1. Intenção e motivação (o porquê)

Na operação diária com `tchelvis orch`, `tchelvis campaign` e sessões em linked worktrees do próprio repositório, quatro atritos acumulam fricção e escondem o estado real do projeto:

1. **Worktrees isoladas sem `.loops/` compartilhado:** `tchelvis orch`, `tchelvis campaign` e agentes criam linked worktrees; hoje `--git-common-dir` só é consultado para Git LFS (`src/loops/workspace.rs:710`), deixando definições e configurações locais ou não commitadas em `<main_repo>/.loops/` invisíveis nas worktrees secundárias.
2. **Terminologia `loop:` nos tickets:** `parse_ticket_markdown` (`src/tickets/markdown.rs:271`) e `patch_ticket_file` (`src/tickets/markdown.rs:622`) já aceitam `loop:` / `workflow:`, mas `render_loop_ticket_markdown` (`src/tickets/markdown.rs:777-782`) e as flags de `tchelvis ticket create|update` (`src/tickets/cli.rs:64,96`) ainda só emitem e expõem `workflow`.
3. **Falha silenciosa e preset inexistente no `[l]` da TUI:** `BoardState::launch_selected_loop` (`src/tui/board.rs:1279-1310`) faz fallback para `"implement-gate-review"` (inexistente; os presets reais em `assets/loops/workflows/` são `worker-reviewer`, `worker-reviewer-critic`, `planner-worker-reviewer` e `worker`), ignora `Spawner` (`src/tui/launch.rs`) e descarta `stderr` com `Stdio::null()`, exibindo `"Loop ... launched"` mesmo quando o processo filho aborta imediatamente (loop inexistente, `agy_warning` sem TTY, dirty tree ou latch `PAUSED`).
4. **Higiene do próprio repositório e `ROADMAP.md`:** `.loops/workflows/*.toml` deste repositório ainda está no layout legado pré-`docs/migrations/2026-12-loops-layout.md`; tickets antigos já entregues em `.loops/tickets/general/` continuam com `status: backlog`; e `ROADMAP.md` está defasado em relação ao `v0.5.0` e aos cortes aprovados.

---

## 2. Objetivos, não objetivos e anti-objetivos

### Objetivos
1. **Fallback em camadas `.loops/` via `--git-common-dir`:** definições e configurações (`loops/`, `workflows/`, `roles/`, `gates/`, `models.toml`, `config.toml`) buscam primeiro em `<worktree>/.loops/` e fazem fallback para `<main_repo>/.loops/`, com aviso não-fatal de divergência em `tchelvis loop check`.
2. **Chave canônica `loop:` nos tickets:** emitir `loop:` na criação de novos tickets (`render_loop_ticket_markdown`), preservar a chave existente ao editar com `patch_ticket_file`, e expor `--loop` com alias `--workflow` em `tchelvis ticket create|update`.
3. **`[l]` do Board TUI confiável:** usar `"worker-reviewer"` como preset padrão, delegar o disparo para `Spawner` (`src/tui/launch.rs`) e capturar `stderr` de forma não bloqueante para exibir falhas precoces na barra de status da TUI.
4. **Migração e higiene do repositório:** migrar `.loops/workflows/` deste repo para `.loops/loops/`, atualizar tickets já entregues em `.loops/tickets/general/` para `done`, e alinhar `ROADMAP.md` + `docs/DECISIONS.md` ao estado real do `v0.5.0`.

### Não objetivos
- Compartilhar `runs/`, `workflow-runs/` ou `loop-usage/` entre worktrees (continuam locais à worktree ativa e indexados no `orch.db`).
- Remover suporte de leitura ou patch à chave legada `workflow:` em tickets existentes.

### Anti-objetivos (o que caracteriza falha mesmo se "funcionar")
- Bloquear a thread de renderização do Ratatui aguardando subprocessos (`loop check` síncrono antes do `spawn`).
- Seguir symlinks fora de `.loops/` ao ler definições ou configs (manter `O_NOFOLLOW` obrigatório).
- Mutar `<main_repo>/.loops/` a partir de `loop init`, `loop new` ou `models set|confirm` executados em uma worktree secundária.

---

## 3. Restrições e invariantes

1. **Leitura symlink-safe:** toda leitura de `.loops/` (primária ou fallback) deve usar `open_dir_nofollow_from_root` / `read_regular_file_at` e recusar `.loops` que seja symlink.
2. **Compatibilidade de schemas:** preservar `LOOP_STATE_SCHEMA_VERSION = 1`, o formato de `state.json`/`frozen.json` e o schema SQLite de `orch.db`.
3. **Sem regressão em tickets legados:** `workflow:` continua sendo lido em `parse_ticket_markdown` e preservado in-place por `patch_ticket_file` quando já existir no arquivo.

---

## 4. Abordagens consideradas

1. **Abordagem 1 — Resolução em camadas (`worktree` → `main_repo` via `--git-common-dir`) por arquivo + `ProcessSpawner` com captura não bloqueante de `stderr` *(escolhida)*:**
   - Definições e configs fazem fallback para `<main_repo>/.loops/`, enquanto estado de execução (`runs/`, `workflow-runs/`) e escritas permanecem locais à worktree ativa. No TUI, `ProcessSpawner` lê `stderr` em uma thread leve e entrega falhas via `drain_failures()` no tick.
   - *Trade-off:* resolve worktrees sem symlinks frágeis e sem corrida de escrita em `runs/`.
2. **Abordagem 2 — Redirecionar todo `.loops/` (incluindo `runs/`) para o repositório principal:**
   - Descartada porque mistura branches/diretórios de runs concorrentes entre worktrees e quebra a semântica atual de `project_of_run` nas abas do Board.
3. **Abordagem 3 — Rodar `tchelvis loop check` síncrono na thread da UI antes de `spawn` no `[l]`:**
   - Descartada porque `loop check` invoca subprocessos git/CLI que congelariam o loop de eventos do Ratatui por centenas de milissegundos.

---

## 5. Desenho detalhado

### 5.1 Fallback de `.loops/` via `--git-common-dir` (`src/loops/layout.rs`, `src/loops/mod.rs`, `src/loops/cli.rs`, `src/loops/config.rs`, `src/tui/workflows.rs`, `src/tickets/lint.rs`)
- **Descoberta da raiz comum (`resolve_common_repo_root(repo_root: &Path) -> Option<PathBuf>`):**
  - Executa `git -C <repo_root> rev-parse --path-format=absolute --git-common-dir` (limpando variáveis `GIT_*` do ambiente).
  - Obtém `common_dir.parent()` canonicalizado, confirma que difere de `repo_root` canonicalizado e que `<parent>/.loops` é um diretório real (não symlink).
- **Estrutura `LoopsRoots { primary: PathBuf, fallback: Option<PathBuf> }`:**
  - **Catálogos por item (`loops/*.toml`, `workflows/*.toml`, `roles/*.md`, `gates/*.toml`):** carrega `fallback` primeiro e sobrescreve com `primary` (`worktree` vence `main_repo`; ambos vencem `Global` e `Preset`).
  - **Singletons (`models.toml`, `config.toml`):** lê `<primary>/.loops/<file>` se existir; caso contrário, lê `<fallback>/.loops/<file>`.
  - **Escrita e estado (`runs/`, `workflow-runs/`, `loop-usage/`, `loop init`, `loop new`, `models set|confirm`):** operam exclusivamente sobre `primary`.
- **Detecção de divergência (`detect_worktree_divergences`):**
  - Compara SHA-256 quando o mesmo caminho relativo (`loops/<loop_name>.toml`, `roles/<role>.md`, `models.toml`, `config.toml`) existe em `primary` e `fallback` com bytes distintos.
  - `tchelvis loop check` imprime aviso não-fatal listando cada arquivo divergente e informando que a versão da worktree prevaleceu.
- **`tickets::lint::workflow_exists` (`src/tickets/lint.rs:111`):**
  - Passa a aceitar loops presentes em `fallback/.loops/loops/` (e legado `fallback/.loops/workflows/`).

### 5.2 Chave canônica `loop:` nos tickets (`src/tickets/markdown.rs`, `src/tickets/cli.rs`)
- **`render_loop_ticket_markdown` (`src/tickets/markdown.rs:777-782`):** passa a emitir `loop: <valor>` (ou `loop:` quando `None`/vazio) em novos tickets criados via CLI ou TUI.
- **`patch_ticket_file` (`src/tickets/markdown.rs:620-625`):** mantém atualização in-place para qualquer chave já presente dentre `["loop", "workflow", "loop_profile"]`, colocando `"loop"` primeiro para que, caso nenhuma chave exista e um valor seja inserido, a nova linha use `loop:`.
- **CLI (`src/tickets/cli.rs:64,96`):** `TicketCommands::Create` e `TicketCommands::Update` expõem `--loop <NAME>` com `#[arg(long = "loop", visible_alias = "workflow")]`, preservando compatibilidade total com chamadas `--workflow`.

### 5.3 `[l]` do Board TUI com `"worker-reviewer"` e erro precoce visível (`src/tui/launch.rs`, `src/tui/board.rs`, `src/tui/mod.rs`)
- **`src/tui/launch.rs`:**
  - Adicionar `pub fn run_ticket_args(loop_name: &str, ticket_id: &str) -> Vec<String>` retornando `["loop", "run", loop_name, "--ticket", ticket_id]`.
  - Adicionar `fn drain_failures(&self) -> Vec<String> { Vec::new() }` ao trait `Spawner`.
  - `ProcessSpawner`: mantém fila compartilhada `Arc<Mutex<Vec<String>>>`; configura `stderr(Stdio::piped())` (mantendo `stdin`/`stdout` nulos) e dispara thread leve que lê até `4 KiB` de `stderr` e chama `child.wait()`. Se `!status.success()`, extrai a última linha não vazia de `stderr` (strip de ANSI, redação de segredos e truncamento seguro em 160 chars; fallback `"exit code <N>"`) e empilha na fila.
- **`src/tui/board.rs` e `src/tui/mod.rs`:**
  - Adicionar `pub spawner: Arc<dyn Spawner>` em `BoardState` (padrão `Arc::new(ProcessSpawner::default())`).
  - Substituir `"implement-gate-review"` por `"worker-reviewer"` em `launch_selected_loop` (`line 1290`) e no fallback de exibição/edição (`line 1085`).
  - Delegar o disparo em `launch_selected_loop` para `self.spawner.spawn(&self.repo_root, &run_ticket_args(&workflow, &ticket.id))`.
  - Expor `poll_spawn_failures(&mut self)` chamado no loop de tick de `src/tui/mod.rs` para exibir `"Loop launch failed: <msg>"` em `status_message`.

### 5.4 Migração de `.loops/` do repo, limpeza de tickets e atualização do `ROADMAP.md`
- Executar `scripts/migrate-loops-layout.sh` movendo `.loops/workflows/{fast-worker-reviewer,planner-worker-reviewer,worker-reviewer,worker}.toml` para `.loops/loops/*.toml`.
- Atualizar para `status: done` os tickets já entregues em `.loops/tickets/general/`: `t-122161`, `t-165358`, `t-171361`, `t-273224`, `t-426383`, `t-67239`, `t-925912` (mantendo `t-250541` em `backlog` adiado e `t-500379` em `cancelled`).
- Atualizar `ROADMAP.md` e `docs/DECISIONS.md`: registrar entregas do `v0.5.0` (Loop Efficiency, caches persistentes `BuildCacheConfig`/`home_overlay`, `loop prune`), congelar/arquivar itens de baixo ROI (`report.html`, `startup_stall_secs` dedicado, M15 compactação/multi-cliente, M16 `tmux` nativo em Rust) e alinhar os itens ativos remanescentes (`loop-guardrails`, `Provider::Codex` opcional, `--continue` opcional, `incus` futuro e `M5b` sob demanda externa).

---

## 6. Mapa de arquivos e ondas

### Arquivos afetados
- **Ticket 01 (Worktree fallback):** `src/loops/mod.rs`, `src/loops/layout.rs` *(novo)*, `src/loops/cli.rs`, `src/loops/config.rs`, `src/tui/workflows.rs`, `src/tickets/lint.rs`.
- **Ticket 02 (Tickets `loop:`):** `src/tickets/markdown.rs`, `src/tickets/cli.rs`.
- **Ticket 03 (TUI `[l]`):** `src/tui/board.rs`, `src/tui/launch.rs`, `src/tui/mod.rs`.
- **Ticket 04 (Migração & integração):** `.loops/workflows/**`, `.loops/loops/**`, `.loops/tickets/general/**`, `ROADMAP.md`, `CHANGELOG.md`, `docs/DECISIONS.md`, e ajustes finais em `src/loops/**/*.rs`, `src/tickets/**/*.rs`, `src/tui/**/*.rs`.

### Ordem de execução
- `01`, `02` e `03` têm arquivos disjuntos e podem rodar em paralelo.
- `04` (`kind: integration`) depende de `["01", "02", "03"]`.

---

## 7. O que fica a cargo do implementador

- Nomes internos de helpers e organização modular dentro de `src/loops/layout.rs`.
- Texto exato das mensagens de aviso em `detect_worktree_divergences` (mantendo indicação clara de que a versão da worktree prevaleceu).
- Detalhes da sanitização/truncamento de `stderr` no `ProcessSpawner` (reaproveitando helpers existentes de redação e limite UTF-8 seguro).

---

## 8. Critérios de aceite

1. Em uma linked worktree sem `.loops/` próprio (ou sem um arquivo específico), `tchelvis loop list`, `loop check`, `loop run` e `ticket lint` resolvem definições e configs de `<main_repo>/.loops/`, enquanto `runs/` e escritas permanecem locais à worktree.
2. Quando um arquivo existe na worktree e no repositório principal com conteúdo diferente, a worktree vence e `tchelvis loop check` exibe aviso não-fatal de divergência.
3. `tchelvis ticket create` grava `loop:` no frontmatter e aceita `--loop` e `--workflow`; `patch_ticket_file` preserva `workflow:` em tickets legados.
4. `[l]` no Board TUI usa `"worker-reviewer"` por padrão e exibe `"Loop launch failed: ..."` em `status_message` quando o processo filho falha logo após o `spawn`.
5. O próprio repositório usa `.loops/loops/*.toml` sem aviso de layout legado, tickets entregues em `.loops/tickets/general/` estão em `done`, `ROADMAP.md` reflete o `v0.5.0`, e `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test` passa sem erros.
