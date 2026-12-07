# Runtime de terminal agnóstico de multiplexer

**Data:** 2026-12-07. **Origem:** permitir que o usuário utilize `tmux`, `zellij`, `Rex`, `Tern` ou outros multiplexers em vez do Herdr (`hc`).

## Problema

O projeto já possui a trait `TerminalRuntime` em `src/runtime.rs` com duas implementações (`HerdrClient` e `FakeRuntime`), consumida por `src/orch/delivery.rs` e `src/orch/reconciler.rs`. Porém, o acoplamento ao Herdr ainda vaza para o restante do sistema:

- `src/orch/cli.rs` recebe `&HerdrClient` em cerca de 15 funções e invoca `hc` diretamente via `herdr.hc_bin()`.
- `src/daemon.rs` depende do stream de eventos do `hc` (`spawn_events_stream`, `HcRpcSession`, `parse_hc_event_line`) e de `FleetTracker`.
- `HerdrClient::default()` é instanciado diretamente em `src/doctor.rs`, `src/main.rs` e `src/loops/cli.rs`.
- O modelo de dados `HcTerminal` em `src/herdr.rs` reflete o esquema específico do Herdr (status, labels, `parent`, `foreground`, `exit_code`, `first_message`).

Além disso, o Herdr fornece recursos que outros multiplexers não oferecem nativamente ou oferecem de forma incompatível: status estruturado do agente (`working`/`blocked`/`done`/`error`), labels por pane, relação pai-filho, stream de eventos em tempo real e exit code de panes encerrados.

## Objetivos e não-objetivos

### Objetivos
- Fazer o núcleo (`orch`, `loops`, `daemon`, `tui`, `doctor`) depender apenas de **5 primitivas universais** de multiplexer.
- Mover tudo o que hoje é acoplado ao Herdr (labels, relação pai-filho, eventos, envio protegido e detecção de status) para serviços próprios do `tchelvis`.
- Permitir adicionar suporte a um novo multiplexer por meio de um perfil **TOML**, sem recompilar o binário.
- Manter o **Herdr como backend padrão** e sem regressões de comportamento.

### Não-objetivos
- Escrever código Rust específico para **Rex** ou **Tern** enquanto estiverem em beta (suporte via perfis experimentais em TOML).
- Implementar um backend headless onde o `tchelvis` é dono direto dos PTYs (fica apenas como ideia futura).
- Suporte a macOS (mantida a decisão D2 — Linux only).

---

## Design

### 1. Modelo neutro

Substituir a exposição de `HcTerminal` e `HcStatus` no núcleo por tipos neutros:

- **`Pane`**:
  - `id: String`
  - `name: Option<String>`
  - `cwd: String`
  - `argv: Vec<String>`
  - `pid: Option<u32>`
  - `labels: BTreeMap<String, String>`
  - `parent: Option<String>`
  - `lifecycle: AgentLifecycle` (`Live` | `Finished { exit_code, finished_ms, reason }`)
  - `status: Option<ProgramStatus>`
  - `created_ms: Option<i64>`
- **`ProgramStatus`** (baseado no **OSC 7501 — Program Status Protocol**):
  - `state`: `idle | working | blocked | done | error`
  - `kind`: `Option<Permission | Question | Auth>` (usado principalmente quando `state = blocked`)
  - `msg: Option<String>`
  - `app: Option<String>`
  - `since_ms: i64`
  - Mantém exatamente a mesma semântica de `HcStatus` e `AttentionState` já usados hoje.
- **Compatibilidade com Herdr:** `HcTerminal` torna-se um DTO interno do backend `herdr`, com `From<HcTerminal> for Pane`. A derivação de `AttentionState` passa a operar sobre `Pane`, preservando o fallback pelos labels `cockpit.state`, `cockpit.msg` e `cockpit.kind`.

### 2. Trait `Multiplexer` (evolução de `TerminalRuntime`)

A trait `TerminalRuntime` evolui para `Multiplexer`, dividida entre operações obrigatórias e opcionais:

- **Obrigatórias** (presentes em qualquer multiplexer suportado):
  - `probe() -> Result<RuntimeInfo>`
  - `list() -> Result<Vec<Pane>>`
  - `read_tail(id, lines) -> Result<String>`
  - `send_text(id, text) -> Result<()>`
  - `spawn(SpawnRequest { cwd, argv, name, env }) -> Result<Pane>`
  - `close(id) -> Result<()>`
- **Opcionais com implementação padrão**:
  - `capabilities() -> Capabilities` (`native_labels`, `native_status`, `native_events`, `native_guarded_send`, `native_parent` — todos `false` por padrão).
  - `set_labels(id, labels) -> Result<()>` (padrão: `Err(RuntimeError::Unsupported)`, sinalizando ao serviço para persistir no `PaneStore`).
  - `events() -> Option<BoxStream<PaneEvent>>` (padrão: `None`, acionando polling no núcleo).
  - `send_guarded_native(id, text, mode, timeout) -> Option<GuardedSendOutcome>` (padrão: `None`, acionando a guarda genérica no núcleo).
- **Envio protegido no núcleo:** a lógica de `classify_terminal_for_send` passa a ser uma função livre sobre `&dyn Multiplexer`, combinando `read_tail` e `status` do `Pane`.
- **Erros tipados (`RuntimeError`):** `NotFound`, `ServerDown`, `Timeout`, `Unsupported`, `Other(anyhow::Error)`, permitindo que o `reconciler` distinga um pane fechado de um servidor indisponível.

### 3. Serviços do `tchelvis`

O que não for fornecido nativamente pelo backend é assumido por serviços internos:

- **`PaneStore` em `orch.db`:**
  - Tabela `runtime_panes(backend TEXT, pane_id TEXT, spawn_token TEXT, labels_json TEXT, parent TEXT, status_json TEXT, status_ms INTEGER, created_ms INTEGER, finished_ms INTEGER, PRIMARY KEY (backend, pane_id))`.
  - **Reconciliação:** quando um `pane_id` deixa de aparecer em `list()`, o registro é marcado com `finished_ms` e removido após um TTL configurável.
- **Eventos por polling (`PollingEventSource`):**
  - Quando `events()` retorna `None`, o daemon consulta `list()` em intervalo configurável (`runtime.poll_interval_ms`, padrão `1000`).
  - O diff entre snapshots consecutivos gera `PaneEvent::{Created, Updated, Removed}`.
  - O `FleetTracker` passa a consumir `PaneEvent`; o stream nativo do Herdr é adaptado para emitir o mesmo tipo.
- **Resolução de status:** ordem de precedência:
  1. Status nativo reportado pelo backend (`capabilities().native_status`).
  2. Status capturado pelo shim OSC 7501 (`PaneStore`).
  3. Labels `cockpit.state` / `cockpit.msg` / `cockpit.kind` (ex.: preenchidos por hooks de agente).
  4. `AttentionState::Idle`.

### 4. Shim `tchelvis exec -- <argv>`

Para multiplexers que não expõem OSC 7501 (como `tmux` e `zellij`), o `spawn` pode envolver o comando do agente em um PTY intermediário:

- **Função do PTY intermediário:** repassar bytes bidirecionalmente, propagar resize (`SIGWINCH`), encaminhar sinais e preservar o exit code do processo filho.
- **Parser incremental de OSC 7501:**
  - Reconhece sequências `ESC ] 7501 ; k=v:k=v ST` (ou terminador `BEL`), decodificando `msg` em Base64.
  - Aplica os limites de segurança da especificação: tamanho total máximo de `4096 B`, `msg` decodificada máxima de `2048 B`, `title` máximo de `192 B` e `app` máximo de `32 B`; sequências acima dos limites são descartadas.
  - Grava o status atualizado no `PaneStore` e **reemite** a sequência original para o terminal externo (para que terminais compatíveis como Herdr, Rex ou Ghostty continuem recebendo-a).
- **Associação token → pane:** o `spawn` injeta `TCHELVIS_SPAWN_TOKEN=<uuid>` no ambiente; o shim grava os eventos usando esse token e o núcleo vincula `spawn_token` ao `pane_id` assim que `spawn()` retorna.
- **Configuração:** `runtime.status_shim = "auto" | "always" | "never"`. No modo `auto` (padrão), o shim só é usado quando `capabilities().native_status == false`.

### 5. Backends

#### `herdr` (nativo, padrão)
- Adapta o `HerdrClient` existente para implementar `Multiplexer`, declarando suporte nativo (`native_labels`, `native_status`, `native_events`, `native_guarded_send`, `native_parent`).

#### `command` (genérico, orientado a TOML)
Executa comandos CLI configurados por perfil para implementar as 5 primitivas obrigatórias, **sempre por `argv` direto (nunca via shell)**:

- **Esquema por operação:** `steps = [{ cmd = [...], stdin = "...", parse = "none" | "json" | "lines" }]`.
- **Placeholders:** `{id}`, `{text}`, `{cwd}`, `{name}`, `{lines}`, `{argv...}` (expande em múltiplos argumentos) e `{step0}` (stdout do passo anterior após `trim()`).
- **Prefixo global:** `prefix = [...]` (ex.: `["tmux", "-L", "meu-socket"]`).
- **Parsers:**
  - `json`: `items` (JSON pointer para a lista) + mapa de campos por JSON pointer.
  - `lines`: `sep` + lista ordenada `fields` para mapear colunas.
- **Identificação no `spawn`:** `spawn.id_from = "stdout-trim" | "json:<pointer>"`.
- **Classificação de erros:** `not_found_patterns` e `server_down_patterns` (regex aplicadas sobre `stderr`).
- **Metadados:** `timeout_ms` e `experimental = true | false`.
- **Carregamento de perfis:** perfis embutidos no binário (via `assets`) podem ser sobrescritos por arquivos do usuário em `~/.config/tchelvis/runtimes/<nome>.toml`.

#### Perfil `tmux` (estável — critério de aceite do backend `command`)
- `list`: `tmux list-panes -a -F "#{pane_id}\t#{pane_title}\t#{pane_current_path}\t#{pane_pid}\t#{pane_dead}\t#{pane_dead_status}\t#{pane_current_command}"` com `parse = "lines"` e `sep = "\t"`.
- `read`: `tmux capture-pane -p -J -t {id} -S -{lines}`.
- `send`: 3 passos em sequência — `tmux load-buffer -b tchelvis-send -` (com `stdin = "{text}"`) → `tmux paste-buffer -p -d -b tchelvis-send -t {id}` → `tmux send-keys -t {id} Enter`.
- `spawn`: `tmux new-window -d -P -F "#{pane_id}" -n {name} -c {cwd} -- {argv...}` → `tmux set-option -p -t {step0} remain-on-exit on`.
  - *Risco documentado:* se o processo filho encerrar antes da execução do segundo passo, o pane pode fechar antes de `remain-on-exit` ser ativado.
- `close`: `tmux kill-pane -t {id}`.
- Erros: `not_found_patterns = ["can't find pane"]`, `server_down_patterns = ["no server running"]`.

#### Perfis experimentais (`zellij`, `rex`, `tern`, `wezterm`, `kitty`)
- Mantidos apenas como perfis TOML com `experimental = true`.
- **Nota de verificação:** os comandos e flags abaixo são esboços baseados em resumos de documentação e **ainda não foram verificados** contra as documentações oficiais/binários reais; devem ser validados antes de entrarem no repositório:
  - **Rex:** possui CLI com saída JSON (`rex ls --json`, `rex send`) e suporte nativo a OSC 7501.
  - **Tern:** possui `tern status --json`, `tern read <sessao> -n <N>`, `tern send <sessao> "<txt>"` e `tern new --agent ... --prompt ...`; seu modelo acopla sessão, worktree e agente, podendo não se encaixar diretamente no `spawn` do `orch`.
  - **Zellij / WezTerm / Kitty:** configurados via seus respectivos subcomandos de listagem/leitura/envio por ID de pane.

#### `tmux` nativo (otimização futura opcional)
- Só será considerado se houver necessidade medida em produção (ex.: latência do polling prejudicando a entrega no `orch` ou falhas de reconciliação de labels no `PaneStore`).
- Caso implementado, adicionaria apenas `events()` via control mode (`tmux -C`) e `set_labels()` via opções `@cockpit.*`, reutilizando o restante do perfil.

### 6. Seleção e diagnóstico

- **Ordem de precedência:**
  1. Variável de ambiente `TCHELVIS_RUNTIME` (`herdr` | `command:<perfil>`).
  2. Configuração em `config.toml` (`[runtime] backend = ...`, `profile = ...`).
  3. Autodetecção: `herdr` se `hc` responder ao `probe()`; caso contrário, `$TMUX` → `command:tmux`; `$ZELLIJ` → `command:zellij` (emitindo aviso de perfil experimental).
  4. Erro explícito orientando o usuário a executar `tchelvis doctor`.
- **Padrão:** `herdr` permanece o backend padrão.
- **`tchelvis doctor`:** exibe o backend ativo, o perfil carregado, indicação de `experimental` (quando aplicável) e a matriz de capacidades (nativo vs. emulado).

### 7. Testes

- **Suíte de contrato única** (ex.: `tests/runtime_contract.rs`) executada contra:
  1. `FakeRuntime`
  2. Backend `command` com script fake (`tests/fixtures/fake-mux.sh`)
  3. `tmux` real em socket isolado (`tmux -L tchelvis-test`). Se `tmux` não estiver instalado no ambiente, o teste deve reportar explicitamente `"not run"` (nunca passar em silêncio).
- **Testes unitários:**
  - Parser OSC 7501 (sequências fragmentadas entre leituras, terminadores `BEL`/`ST`, limites de tamanho, Base64 inválido).
  - Expansão de templates do backend `command` (ausência de injeção via shell, expansão de `{argv...}`).
  - Parsers `json` e `lines`.
  - Cálculo de diff do `PollingEventSource`.

---

## Fases de implementação

1. **Desacoplar:** introduzir `Pane`, `ProgramStatus` e a trait `Multiplexer`; remover `hc_bin()` e `&HerdrClient` de `src/orch/cli.rs`, `src/daemon.rs`, `src/doctor.rs`, `src/main.rs` e `src/loops/cli.rs`. Sem mudança de comportamento; suíte atual verde.
2. **Serviços no núcleo:** implementar `PaneStore` em `orch.db`, `PollingEventSource` e migrar `FleetTracker` para `PaneEvent`.
3. **Backend `command` + perfil `tmux`:** implementar o executor/parsers TOML, o perfil `tmux` e a suíte de contrato.
4. **Shim `tchelvis exec`:** implementar o PTY intermediário e o parser incremental de OSC 7501.
5. **Perfis experimentais:** validar e incluir perfis TOML experimentais (`zellij`, `rex`, `tern`, etc.).
6. **(Opcional) `tmux` nativo:** apenas se métricas de uso justificarem.

## Riscos

- **Shim PTY:** lidar corretamente com raw mode, propagação de `SIGWINCH` e encaminhamento de sinais é a parte mais delicada da arquitetura.
- **Polling:** introduz maior latência e custo por intervalo do que streams nativos; exige intervalo configurável e diff barato.
- **Restrição do backend `command`:** só funciona com multiplexers que permitem endereçar um pane específico por ID via CLI.
- **Instabilidade de betas:** ferramentas como Rex e Tern podem alterar flags e formatos de saída rapidamente — por isso ficam restritas a perfis TOML marcados como experimentais.

## Questões em aberto

- Qual crate de PTY adotar no shim (verificar dependências existentes no `Cargo.toml` antes de escolher).
- O Herdr já consome OSC 7501 nativamente? Se sim, o shim é sempre dispensável sob Herdr.
- Qual a versão mínima do `zellij` que suporta seleção de pane por ID via CLI?
- O Rex possui build/servidor oficial para Linux?
- Como mapear adequadamente o `spawn` do `orch` para o modelo de sessão/worktree do Tern?
