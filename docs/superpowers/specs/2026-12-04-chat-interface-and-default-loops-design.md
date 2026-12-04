# Design: Melhoria da Interface de Chat do Assistente e Enxugamento de Loops/Roles Padrão

**Data:** 2026-12-04  
**Branch:** `improve_chat_interface_and_loops`

## Intenção e Motivação

Duas dores práticas no uso diário do Tchelvis:
1. **Chat do Assistente (`[3] Assistente`)**: a experiência de digitação e leitura está rudimentar — o campo de entrada não tem cursor (só adiciona/apaga no final), ignora setas/`Home`/`End`/clique do mouse, não quebra linha quando o texto passa da largura do terminal (o texto simplesmente desaparece) e ainda usa emoji (`⏳`) em vez de ícones/animações coerentes com o resto da TUI.
2. **Loops e Roles padrão**: os 5 presets e 6 roles padrão atuais têm redundância (`designer` vs `planner`, `reviewer` vs `critic`, e `tester` focado apenas em escrever testes em vez de validação funcional). O padrão deve ser enxuto, previsível e sempre protegido por um `gate` determinístico logo após o `worker`.

## Objetivos, Não-Objetivos e Anti-Objetivos

**Objetivos:**
- Editor de texto completo no chat do assistente: cursor UTF-8 seguro, `←`/`→`/`↑`/`↓`, `Home`/`End`, `Delete`/`Backspace`, `Ctrl+Left`/`Ctrl+Right`, `Ctrl+A`/`Ctrl+E`, `Shift+Enter`/`Alt+Enter` para quebra de linha manual, e clique do mouse para focar e posicionar o cursor no caractere clicado.
- Quebra de linha automática (soft-wrap) no input com altura dinâmica (1 a 6 linhas úteis, com scroll interno acima disso) para o usuário sempre ver o que está digitando.
- Apresentação moderna do chat: remover emojis (`⏳`), usar spinner animado Braille (`⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏`) e glifos Unicode consistentes com o restante da TUI (`◆`, `▸`, `✓`, `✗`, `│`), melhorar separação visual das mensagens, estado vazio informativo e auto-scroll ao enviar/receber mensagens.
- Reduzir `DEFAULT_ROLES` para **3 roles**: `planner`, `worker`, `reviewer` (removendo `designer`, `tester`, `critic` e limpando menções obsoletas nos prompts restantes).
- Reduzir `PRESET_WORKFLOWS` para **3 loops**: `planner-worker-reviewer`, `worker-reviewer`, `worker`, todos com etapa `gate` determinística logo após o `worker` (comando auto-detect de syntax/build/lint/test).
- Adicionar opção opt-in `commit_on_pass` (campo booleano no workflow TOML e flag `--commit-on-pass` no `tchelvis loop run`): quando ativada, a branch separada `loop/<id>` só é commitada/publicada se o loop terminar em `PASS` (em falha/abort/erro, nenhum commit ou branch é criado, mantendo apenas `current.diff` e `report.md` para diagnóstico).

**Não-Objetivos:**
- Alterar o protocolo HTTP do LLM ou adicionar streaming SSE.
- Implementar seleção/arraste de texto com mouse dentro do input (além de posicionar o cursor via clique).
- Alterar workflows já salvos manualmente pelo usuário em `.loops/workflows/` de projetos existentes.

**Anti-Objetivos:**
- Introduzir dependências externas acopladas à versão do `ratatui` que não resolvam soft-wrap + clique de mouse.
- Quebrar `tchelvis loop init`, `tchelvis loop check`, `tchelvis loop run` ou testes existentes.

## Restrições

- Manter zero novas dependências no `Cargo.toml` (`ratatui 0.29`, `crossterm 0.28`).
- Todos os textos em português com acentuação (UTF-8 multibyte) devem ter edição e posicionamento de cursor corretos sem panic em boundaries de byte.
- Os 3 presets devem passar em `parse_workflow` e `validate_workflow` com `DEFAULT_ROLES` (inclusive `worker` encerrando em `gate.on_pass = "done"`).

## Abordagens Consideradas

1. **Abordagem A — Editor leve próprio em `src/tui/text_input.rs` (Escolhida)**
   - *Prós:* zero dependências extras, controle exato do soft-wrap e do mapeamento `(linha_visual, coluna_visual) ↔ char_idx` para setas verticais, `Home`/`End` e clique do mouse; integração direta com `Theme` e testes com `TestBackend`.
   - *Contras:* ~200 linhas de código próprio para manter.
2. **Abordagem B — Crate externa `tui-textarea`**
   - *Prós:* edição básica pronta.
   - *Contras:* acoplamento de versão com `ratatui`, não oferece soft-wrap nativo com mapeamento de clique do mouse (não resolve o bug central de texto sumindo).

**Decisão:** Abordagem A, aprovada pelo usuário.

## Arquitetura e Mudanças

### 1. Editor de Input e Chat (`src/tui/text_input.rs`, `src/tui/assistant.rs`, `src/tui/mod.rs`, `src/tui/mouse.rs`)
- **`TextInput` (`src/tui/text_input.rs`)**:
  - Armazena `text: String` e `cursor: usize` (índice em `char`, não bytes), mais `scroll_row: u16`.
  - Função pura de layout `wrapped_lines(width: usize) -> Vec<WrappedLine>` que divide por `\n` e faz soft-wrap por largura de caracteres, guardando `(start_char, end_char)` de cada linha visual.
  - Navegação: `Left`/`Right`, `Up`/`Down` (entre linhas visuais preservando coluna), `Home`/`End` (início/fim da linha visual atual; `Ctrl+Home`/`Ctrl+End` para início/fim do buffer), `Ctrl+Left`/`Ctrl+Right` (por palavra), `Ctrl+A`/`Ctrl+E`, `Backspace`, `Delete`, `Shift+Enter`/`Alt+Enter` (insere `\n`).
  - Clique do mouse: `click_at(col_offset, row_offset, width)` converte coordenadas relativas ao interior da caixa de input em `char_idx` exato.
  - Renderização: calcula altura dinâmica `wrapped_lines.len().clamp(1, 6) + 2` (bordas), ajusta `scroll_row` para manter o cursor sempre visível, e renderiza o cursor de forma clara (destaque invertido no caractere sob o cursor / bloco no fim da linha).
- **`AssistantTuiState` (`src/tui/assistant.rs`)**:
  - Substitui `input_buf: String` por `input: TextInput`.
  - Remove `⏳` e adiciona animação de spinner Braille (`⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏`) avançada por `tick()` (com poll de 100ms no loop principal enquanto `in_flight` estiver ativo).
  - Apresentação:
    - Cabeçalho compacto com badge de status (spinner animado em `warning` quando consultando, `● Pronto` em `success` quando ocioso, provider/modelo).
    - Mensagens com barra lateral colorida (`│`), cabeçalho com ícone (`▸ Você`, `◆ Assistente`, `◇ Sistema`) e espaçamento limpo.
    - Auto-scroll (`follow_bottom: bool`): desce automaticamente ao enviar/receber; pausa se o usuário rolar para cima; volta ao descer até o fim ou enviar nova mensagem.
    - Registra `HitTarget::AssistantInput(Rect)` no `HitMap` para que clicar na caixa de input ative o modo de edição e posicione o cursor exatamente onde clicou.

### 2. Loops e Roles Padrão (`assets/loops/`, `src/loops/workflow.rs`, referências)
- **Roles (`DEFAULT_ROLES` — 3 arquivos em `assets/loops/roles/`)**:
  - Mantidos e revisados: `planner.md` (remove menção a `tester`/`critic`), `worker.md` (remove menção a `critic.md`/`test-report.md`), `reviewer.md`.
  - Removidos: `designer.md`, `tester.md`, `critic.md`.
- **Workflows (`PRESET_WORKFLOWS` — 3 arquivos em `assets/loops/workflows/`)**:
  - `planner-worker-reviewer.toml`: `plan (planner) -> implement (worker) -> gate (command auto-detect) -> review (reviewer, verdict_gate, on_pass="done", on_retry="implement")`.
  - `worker-reviewer.toml`: `implement (worker) -> gate (command auto-detect) -> review (reviewer, verdict_gate, on_pass="done", on_retry="implement")`.
  - `worker.toml`: `implement (worker) -> gate (command auto-detect, on_pass="done", on_fail="implement")`.
  - Todos os 3 usam etapa `id = "gate"`, `writes = "gate.log"`, `on_fail = "implement"` e o script auto-detect (`.loops/gate.sh` → Cargo/Node/Go/Python/Makefile).
  - Removidos: `worker-reviewer-critic.toml`, `spec-feature.toml`, `planner-worker-tester-critic.toml`, `worker-gate-review.toml`, `implement-gate-review.toml`.
- **Referências e testes**:
  - Atualizar workflow padrão sugerido em `src/assistant/context.rs` e `src/orch/preamble.rs` para os 3 novos presets (`worker-reviewer` como padrão principal).
  - Atualizar testes em `src/loops/workflow.rs`, `src/orch/preamble.rs`, `src/assistant/context.rs` e `tests/loop_integration.rs`.

### 3. Commit Condicional em Sucesso (`commit_on_pass`)
- **Workflow TOML (`src/loops/workflow.rs`)**: novo campo opcional `commit_on_pass = false` (padrão `false`, opt-in) em `Workflow` e `UnresolvedWorkflow`, aceito em `WORKFLOW_KEYS`.
- **CLI (`src/loops/cli.rs`)**: nova flag `--commit-on-pass` em `tchelvis loop run` (repassada também para runs `--detach` e no `RunConfig`). O valor efetivo é `workflow.commit_on_pass || cli_commit_on_pass`.
- **Engine (`src/loops/engine.rs`)**: em `finalize`, quando `commit_on_pass` está ativo e `final_state.status != RunStatus::Pass`, pula `self.workspace.publish(...)` (deixando `final_state.branch = None`), preservando `current.diff` e `report.md`. Quando `final_state.status == RunStatus::Pass`, publica o commit na branch `loop/<id>` normalmente.

## Critérios de Aceite / A Cargo da Implementação
- Testes unitários de `TextInput` cobrindo UTF-8/acentos, `Left`/`Right`/`Up`/`Down`/`Home`/`End`/`Delete`, soft-wrap, altura dinâmica e `click_at`.
- Testes de `AssistantTuiState` verificando ausência de emojis, presença do spinner animado, quebra de linha no input e posicionamento por clique.
- `cargo test` verde em toda a suíte.
