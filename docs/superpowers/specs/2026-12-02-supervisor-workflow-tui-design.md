# Supervisor TUI: Aba Workflows & Loops (Fluxo Sequencial Keyboard-First)

**Data:** 2026-12-02 · **Status:** rascunho para revisão · **Origem:** estende `src/supervisor/tui.rs`. **Spec complementar de domínio e motor:** [`2026-12-02-workflow-engine-and-gates-design.md`](2026-12-02-workflow-engine-and-gates-design.md).

## Problema e Contexto

Atualmente `SupervisorTuiApp` (`src/supervisor/tui.rs`) renderiza apenas o painel de monitoramento de agentes ativos (Dashboard). Para criar, validar e encadear **Workflows**, **Loops** e **Blocos (Roles e Gates)** sem sair da TUI — e com fluxo 100% *keyboard-first* — é necessário adicionar uma nova aba dedicada no supervisor mantendo intactos os atalhos e comportamentos já existentes no Dashboard.

---

## 1. Navegação Superior e Estrutura da Aba

### 1.1 Abas Principais da TUI

O cabeçalho de `SupervisorTuiApp` passa a exibir uma barra de abas navegável por teclado (sem alterar a aparência nem os atalhos internos quando o foco está no Dashboard):
- `[1] Dashboard` (comportamento atual preservado integralmente)
- `[2] Workflows & Loops` (nova aba descrita nesta spec; estrutura preparada para abas futuras)

Alternância entre abas principais: teclas numéricas globais quando fora de edição de texto (`1` / `2` ou `F1` / `F2`, respeitando o contexto de sub-abas abaixo).

### 1.2 Estrutura Interna de `Workflows & Loops`

A aba é dividida em **3 sub-abas navegáveis por teclado**, acompanhadas por um **painel lateral direito de inspeção e validação ao vivo**:

- **Sub-abas:**
  1. `[1] Workflows` (`.loops/pipelines/*.toml`)
  2. `[2] Loops` (`.loops/workflows/*.toml` + presets)
  3. `[3] Blocos (Roles & Gates)` (`.loops/roles/*.md` + `DEFAULT_ROLES` + `.loops/gates/*.toml`)

- **Proporção dos painéis (layout horizontal ~55% / ~45%):**
  - **Painel Esquerdo (~55%):**
    - Topo compacto: seletor do arquivo ativo (`[` / `]` para alternar arquivo salvo, com badge de status de validação `●` / `▲` / `✗`).
    - Corpo principal: lista sequencial *keyboard-first* (Steps do Workflow, Stages do Loop, ou Blocos agrupados em Roles e Templates de Gate).
  - **Painel Direito (~45%), dividido verticalmente (~75% / ~25%):**
    - **Superior (~75%) — Inspector:** edição estruturada de campos do item selecionado (ou preview Markdown somente leitura para Roles), além de modal de visualização do TOML bruto (`v`).
    - **Inferior (~25%) — Validação ao vivo:** badge de resumo (`✓ VALID`, `▲ VALID (N warn)` ou `✗ INVALID (N err)`) e lista rolável de erros bloqueantes e avisos não bloqueantes retornados por `LoopValidationReport`.
- **Rodapé contextual:** exibe o resumo de teclas válidas para o painel e modo de edição atuais, além de mensagens de status/erro transitórias.

---

## 2. Fluxos por Sub-aba

### 2.1 Sub-aba `[1] Workflows`

- **Gerenciamento de arquivos:**
  - `[` / `]` alterna entre Workflows salvos em `<repo>/.loops/pipelines/*.toml`.
  - `n` cria um novo Workflow (solicita `name` slug `[a-z0-9-]+` e cria arquivo inicial com 1 step).
  - `s` persiste alterações no TOML (usando escrita atômica sem seguir symlinks).
  - `v` abre modal somente leitura com o TOML gerado.
- **Lista sequencial de Steps (painel esquerdo):**
  - Cada item exibe: índice (`1.`, `2.`, ...), `loop` vinculado, resumo da tarefa (`prompt` ou `input_file`), políticas (`on_escalate`, `on_error`) e, quando houver execução associada em `.loops/pipeline-runs/`, badge de status (`PASS`, `PAUSED`, `ERROR`, `CANCELLED`, `RUNNING`, `SKIPPED`) e indicador `[auto-commit ✓]` quando `committed_sha.is_some()`.
  - `j`/`k` ou `↑`/`↓` navegam pelos Steps; `J`/`K` (ou `Shift+↓`/`Shift+↑`) reordenam o Step selecionado; `a` adiciona Step; `d` remove Step (com confirmação).
- **Inspector do Step selecionado (painel direito):**
  - `Loop (.toml)`: seletor dentre os Loops disponíveis (projeto, global e presets), exibindo se o Loop tem erros/avisos.
  - `Tarefa / Input`: alterna entre modo **Prompt inline** (`prompt`) e **Arquivo** (`input_file`), com edição de texto no Inspector ou abertura no `$EDITOR` via `e` (reutilizando o protocolo seguro de suspensão/restauração da seção 3):
    - **No modo `input_file`:** se o arquivo `.md` referenciado ainda não existir ou estiver vazio, pré-popula o molde estruturado abaixo antes de abrir no `$EDITOR`.
    - **No modo `prompt` inline:** cria um arquivo temporário `.md` (permissão `0600`) pré-populado com o `prompt` atual — ou com o molde estruturado abaixo caso esteja vazio — abre no `$EDITOR` e, ao retornar, grava o conteúdo de volta em `prompt` (serializado como string multilinha `"""..."""` no TOML).
    - **Molde estruturado de tarefa por Step:**
      ```markdown
      ## Objetivo / Sintoma

      ## Hipótese (opcional)

      ## Critério de pronto

      ## Restrições (o que não alterar)
      ```
  - `Políticas de Desfecho`:
    - `on_escalate`: seletor cíclico `pause (padrão)` / `continue` / `abort`.
    - `on_error`: seletor cíclico `pause (padrão)` / `continue` / `abort`.
    - `on_pass`: campo somente leitura fixo (`auto-commit -> próximo step`, nota: no-op se working tree limpo).
    - `on_cancelled`: campo somente leitura fixo (`stop imediato [bloqueado]`).
- **Execução e Retomada:**
  - `R` inicia a execução do Workflow a partir do Step 1. **Bloqueado** se o Workflow estiver vazio ou se **qualquer** Loop referenciado possuir erro bloqueante de validação (exibe motivo no painel de validação/rodapé).
  - Durante execução (`Running`): `C` (ou `Ctrl+C` com confirmação na aba) solicita cancelamento imediato (`CANCELLED`).
  - Quando `Paused` no Step N: exibe barra/opções de retomada no topo do Inspector:
    - `r` **Retomar Step N** (re-executa Step N do início; permite editar `prompt`/`input_file` do Step N antes de confirmar).
    - `S` **Pular para Step N+1** (pede confirmação `[y/N]`; marca Step N como `Skipped` sem auto-commit).
    - `X` **Abortar Workflow** (pede confirmação `[y/N]`; marca Workflow como `Aborted`).

### 2.2 Sub-aba `[2] Loops`

- **Gerenciamento de arquivos:**
  - `[` / `]` alterna entre Loops salvos em `<repo>/.loops/workflows/*.toml`, `~/.config/tchelvis/loops/workflows/*.toml` e `PRESET_WORKFLOWS` (presets são marcados como `[preset]` e ao serem editados/salvos oferecem cópia para `.loops/workflows/<nome>.toml`).
  - `n` cria um novo Loop; `s` salva no disco; `v` abre preview TOML; `R` executa o Loop avulso (pedindo prompt/input_file) — **estritamente bloqueado** se `LoopValidationReport.errors` não estiver vazio.
- **Lista sequencial de `[[stages]]` (painel esquerdo):**
  - Cada item exibe: índice, `id`, badge do tipo (`role` + provider/modelo efetivo, ou `gate` + `fail-fast`/`collect-all`), flags (`edits`, `verdict_gate`), `reads`/`writes` resumidos e setas de transição (`next`, `on_pass`, `on_retry`/`on_fail`).
  - `j`/`k` ou `↑`/`↓` navegam; `J`/`K` reordenam stages; `a` abre seletor rápido para adicionar **Stage (Role)** ou **Stage (Gate)** (vazio ou a partir de Template de Gate em `.loops/gates/`); `d` remove stage (com confirmação).
- **Inspector do Loop (painel direito):**
  - **Bloco superior — Configurações Globais do Loop:** edição estruturada de `name`, `description`, `max_cycles` (`1..=20`), `stage_timeout_secs`, `stall_secs`, `tool_stall_secs`, `max_duration_secs`.
  - **Bloco inferior — Stage Selecionado:**
    - **Quando Stage LLM (Role):** `id`, `role` (seletor dentre roles disponíveis), `provider`/`model` (opcional, ou herdar default do role), `reads` (lista de chips adicionáveis/removíveis com sugestão de `input.md`, `current.diff` e `writes` anteriores), `writes` (opcional), toggles `[x] edits` e `[x] verdict_gate`, e campos condicionais de transição:
      - Se `!verdict_gate`: `next` (seletor de `stage_id`).
      - Se `verdict_gate`: `on_pass` (`stage_id` ou `done`) e `on_retry` (`stage_id`).
    - **Quando Stage Gate (Determinístico):** `id`, `gate_mode` (`fail_fast` / `collect_all`), toggle `[x] expect_fail` (refletido na lista via badge `expect_fail` quando ativo e serializado como `expect_fail = true` no TOML, omitido quando `false`), lista ordenada de `checks` (adicionar, editar comando, remover, reordenar `J`/`K`), `timeout_secs` (opcional), `writes` (opcional), toggle `edits` (padrão `false`), `on_pass` (`stage_id` ou `done`) e `on_fail` (`stage_id`, com nota indicando contabilização em `max_cycles`, inclusive quando `expect_fail = true` e o comando retorna `0` inesperadamente).
- **Validação ao vivo:** reexecutada a cada alteração em memória (sem precisar salvar primeiro), destacando erros bloqueantes (`✗`) e avisos (`▲`) definidos na Spec 1 — incluindo o aviso de isolamento de contexto caso um estágio `verdict_gate = true` leia em `reads` um artefato narrativo escrito por `worker`/`edits = true`.

### 2.3 Sub-aba `[3] Blocos (Roles & Gates)`

- **Lista agrupada (painel esquerdo):**
  - **Seção `ROLES (.md)`:** lista todos os roles de `.loops/roles/*.md`, `~/.config/tchelvis/loops/roles/*.md` e `DEFAULT_ROLES`, exibindo badge do provedor/modelo default (`claude`, `agy`, `opencode`, `pi` via `[defaults.<role>]`), badge `verdict_gate` quando o `.md` documenta `VERDICT:`, e origem (`projeto` / `global` / `built-in`).
  - **Seção `TEMPLATES DE GATE (.toml)`:** lista templates de `.loops/gates/*.toml` e `~/.config/tchelvis/loops/gates/*.toml`, exibindo `gate_mode` (`fail-fast` / `collect-all`) e resumo dos comandos.
- **Criação e edição de Roles (`.md`):**
  - `n` (na seção Roles ou via seletor): cria novo Role solicitando:
    1. Nome do role (slug `[a-z0-9-]+`, <= 32).
    2. Agente/provedor base (`claude` | `agy` | `opencode` | `pi`) e modelo opcional (gravado em `.loops/models.toml` como `[defaults.<role>]` quando informado).
    3. Suporte a `verdict_gate` (`[y/N]`): se sim, o scaffold gerado inclui:
       - Instrução explícita de cruzar `input.md` com os **comandos exatos e resumos de saída** realmente executados pelo Gate determinístico para identificar requisitos ou casos de borda sem cobertura de teste (em vez de revisar apenas o código presente em `current.diff`).
       - Regra explícita de confiar exclusivamente nas evidências do Gate determinístico, nunca em afirmações textuais do `worker`.
       - Seção `## Saída` documentando o contrato `VERDICT: PASS` / `VERDICT: RETRY` na última linha não vazia.
  - Grava o scaffold em `.loops/roles/<nome>.md` e abre imediatamente no `$EDITOR`.
  - `e` em um Role existente: abre o `.md` no `$EDITOR`. Caso o role selecionado seja `built-in` sem cópia local, cria uma cópia em `.loops/roles/<nome>.md` (com aviso ao usuário) antes de abrir no `$EDITOR`.
  - `d` em um Role: remove o arquivo do projeto (bloqueado se o role for `built-in` puro; exibe aviso/bloqueio se referenciado por algum Loop salvo).
- **Inspector de Role (painel direito):**
  - Metadados: caminho do arquivo, agente/provider base, status da tag `VERDICT:` (`presente` / `ausente`), lista de Loops que utilizam este role.
  - **Preview Markdown (somente leitura):** renderiza o conteúdo do `.md` com rolagem (`PgUp`/`PgDn` ou `Ctrl+U`/`Ctrl+D` quando focado no Inspector).
- **Templates de Gate (`.toml`):**
  - Criados (`n` na seção Gates), editados diretamente no Inspector (`name`, `description`, `gate_mode`, `expect_fail`, `checks`), salvos (`s`) e removidos (`d`) sem abrir `$EDITOR`.

---

## 3. Integração Segura com `$EDITOR`

Invocar um editor externo a partir da TUI (`src/supervisor/tui.rs`) exige suspender e restaurar corretamente o terminal:

1. **Resolução do comando:** ler `$VISUAL`, fallback para `$EDITOR`, fallback para `vi`. Separar executável e argumentos simples (ex.: `code --wait` ou `nvim -u NONE`) por espaços respeitando aspas básicas, **sem** invocar `/bin/sh -c` com string arbitrária.
2. **Suspensão do terminal (antes do `Command::spawn`):**
   - `disable_raw_mode()`
   - `execute!(stdout, LeaveAlternateScreen)`
   - `terminal.show_cursor()`
3. **Execução:** `Command::new(bin).args(args).arg(&role_path).stdin(Stdio::inherit()).stdout(Stdio::inherit()).stderr(Stdio::inherit()).status()`.
4. **Restauração garantida (RAII Guard):** mesmo se o processo falhar ou ocorrer erro, um `Drop` guard restaura:
   - `enable_raw_mode()`
   - `execute!(stdout, EnterAlternateScreen)`
   - `terminal.hide_cursor()`
   - `terminal.clear()` (força redesenho completo do buffer do Ratatui sem artefatos do editor).
5. **Pós-edição:** recarrega o arquivo `.md` do disco e reexecuta a validação de `VERDICT:` e dos Loops que o referenciam.

---

## 4. Mapa de Teclas e Gerenciamento de Foco

### 4.1 Modos de Foco

- `FocusPane`: `LeftList` | `Inspector` | `ValidationLog`
- `InputMode`: `Normal` | `EditingText` | `SelectingOption` | `ConfirmModal` | `TomlModal`
- Enquanto `InputMode != Normal`, atalhos globais (`q`, `1..3`, `j/k`, `n`, `d`, etc.) ficam **desabilitados** para não interferir na digitação.

### 4.2 Tabela de Atalhos (`InputMode::Normal`)

| Escopo | Tecla | Ação |
| --- | --- | --- |
| Global | `F1` / `F2` (ou `Alt+1` / `Alt+2`) | Alterna entre `[1] Dashboard` e `[2] Workflows & Loops` |
| Aba Workflows & Loops | `1` / `2` / `3` | Alterna sub-aba (`Workflows`, `Loops`, `Blocos`) |
| Painel Esquerdo | `[` / `]` | Alterna arquivo salvo ativo (Workflows / Loops) |
| Painel Esquerdo | `↑`/`↓` ou `j`/`k` | Move seleção na lista |
| Painel Esquerdo | `J`/`K` ou `Shift+↑`/`Shift+↓` | Reordena Step / Stage / Check selecionado |
| Painel Esquerdo | `Tab` / `l` / `Enter` | Move foco para o Inspector |
| Inspector | `Esc` / `h` | Retorna foco para a lista esquerda |
| Inspector | `↑`/`↓` ou `j`/`k` | Navega entre campos do Inspector |
| Inspector | `Enter` / `Space` | Edita campo de texto, alterna toggle ou abre seletor |
| Ações comuns | `n` / `a` / `d` | Novo arquivo / Adicionar item / Remover item (com confirmação) |
| Ações comuns | `s` / `v` | Salvar arquivo TOML / Visualizar TOML bruto em modal |
| Sub-aba Blocos / Workflows | `e` | Abre Role `.md` ou tarefa/input do Step no `$EDITOR` |
| Execução | `R` / `r` / `C` | Rodar do início / Retomar pausado / Cancelar execução |

### 4.3 Convivência com Polling do `WatcherEngine`

O loop principal de `src/supervisor/tui.rs` continua executando `engine.tick(...)` em segundo plano no intervalo configurado (`poll_interval_secs`), atualizando o snapshot do Dashboard sem resetar o estado de edição ou foco da aba `Workflows & Loops`.

---

## 5. Fora de Escopo e Critérios de Aceite

### Fora de Escopo (Non-Goals)
- Editor visual em diagrama/canvas 2D com arrastar blocos e conexões gráficas (etapa 2).
- Editor de texto Markdown embutido na TUI para editar o corpo de arquivos de Role.

### Critérios de Aceite (Testes Previstos com `ratatui::backend::TestBackend`)
1. Navegação por teclado entre Dashboard e `Workflows & Loops`, e entre as 3 sub-abas (`Workflows`, `Loops`, `Blocos`).
2. Renderização e reordenação (`J`/`K`) de Steps e Stages mantendo foco e consistência de estado.
3. Painel de validação ao vivo exibindo erros bloqueantes (`✗`) e impedindo início de execução (`R`) quando houver erro; exibindo avisos (`▲`) sem bloquear execução (incluindo aviso de isolamento de contexto quando `verdict_gate = true` lê artefato escrito por `worker`).
4. Toggle `expect_fail` no Inspector de Stage Gate refletido no badge da lista e na serialização/visualização `.toml`.
5. Fluxo de edição de campo no Inspector suprimindo atalhos globais (`q`, `1..3`) durante `EditingText`.
6. Fluxo de pausa e retomada (`r` retomar Step N, `S` pular para N+1, `X` abortar) refletido na UI.
7. Scaffold de Role com `verdict_gate = true` contendo instrução de cruzamento entre `input.md` e comandos/saídas do Gate; pré-população do molde estruturado de tarefa do Step (`Objetivo / Sintoma`, `Hipótese`, `Critério de pronto`, `Restrições`) ao abrir `$EDITOR`.
8. Teste unitário do protocolo de resolução de `$EDITOR` e guarda de suspensão/restauração do terminal.
