# Histórico durável do chat do assistente (`[3] Assistente`)

**Data:** 2026-12-05. **Status:** aprovada pelo usuário; pronta para plano. **Ticket:** `t-925912`. **Marco:** M15 Fase B (ROADMAP).
**Decisões do usuário:** persistência em Rust com SQLite/JSONL (sem Pi Durable, Node ou Bun); histórico **pequeno e único**: ~1000 mensagens gerais, as mais antigas saem quando entram novas.

## Intenção e porquê

Hoje `AssistantTuiState.messages` (`src/tui/assistant.rs`) vive só em memória: fechar o TUI apaga a conversa e as ações propostas (`pending_actions`). O objetivo é a conversa sobreviver a reinícios, de forma simples, sem estourar o contexto enviado ao LLM.

## Goals / Non-goals

**Goals**
- Persistir cada mensagem (papel, texto, horário), as ações propostas e o desfecho (pendente/aplicada/descartada).
- Ao abrir o TUI, retomar a conversa de onde parou.
- Limite fixo de **1000 mensagens** no total; ao entrar uma nova, a mais antiga é excluída.
- Corrupção nunca derruba o TUI; o prompt ao LLM continua limitado.

**Non-goals**
- Sessões, seletor de sessões, arquivamento, escopo por repositório, retenção por idade (removidos nesta versão por decisão do usuário).
- Compactação/resumo em background, multi-cliente, sincronização.
- Persistir o `tchelvis assistant ask` da CLI (continua sem estado). **Tudo o que entra em `self.messages` no TUI é persistido**, inclusive `/plan` e summarize (`s`), pois passam por `start_chat`/`start_summarize_ticket` e chegam pelo mesmo `poll_response`; `/plan` é a principal fonte de ações propostas.
- Criptografia (ver riscos).

## Restrições

- `rusqlite` já presente; nenhuma dependência nova.
- Testes determinísticos: SQLite em memória (`OrchStore::open_in_memory`) ou `tempdir`, relógio injetado (`now_ms` por parâmetro), sem rede nem sleeps.
- Falha de persistência nunca bloqueia o chat.

## Abordagens

| | A. Tabela no `orch.db` | B. JSONL único com rotação |
| :-- | :-- | :-- |
| Limite de 1000 (FIFO) | `DELETE` das mais antigas na mesma transação do `INSERT` | Reescrever o arquivo ao passar de 1000 |
| Desfecho de ação | `UPDATE` direto | Evento append-only + replay |
| Corrupção | Erro de leitura vira "histórico vazio" | Linha ruim pulada |
| Infra nova | Só DDL em `init_schema` | Formato, rotação, lock |

**Recomendada: A.** Com sessão única, o esquema cai para uma tabela; transação, FIFO e `UPDATE` de desfecho são nativos em SQL e seguem o padrão de `tickets`.

## Design

### Esquema (em `OrchStore::init_schema`, `CREATE TABLE IF NOT EXISTS`)

```sql
assistant_messages(
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  role TEXT NOT NULL,            -- user|assistant
  content TEXT NOT NULL,
  created_at_ms INTEGER NOT NULL,
  actions_json TEXT,             -- Vec<AssistantAction> proposto nesta mensagem
  outcome TEXT,                  -- NULL | pending | applied | discarded
  repo_root TEXT                 -- repo da sessão que gerou a mensagem; só metadado
);
```
`repo_root` é **apenas metadado** (sem escopo de leitura): o histórico continua geral, como pedido. Serve para só restaurar ações pendentes no mesmo repo (ver Integração). O contexto do board continua sendo reconstruído a cada pergunta a partir do repo atual.

### API (novo `src/assistant/history.rs`)

`OrchStore.conn` é privado ao módulo `orch::store`; por isso `store.rs` ganha um acessor `pub(crate) fn conn(&self) -> &Connection` (ou `with_conn`), e `history.rs` implementa as funções sobre ele (`impl OrchStore` ou funções livres que recebem `&OrchStore`). Só o DDL fica em `init_schema`.

- `append_message(&ChatMessage, actions: Option<&[AssistantAction]>, outcome: Option<Outcome>, repo_root, now_ms) -> msg_id`: delega para `append_message_with_limit(..., limit)` (interno, usado pelos testes com limite pequeno); `INSERT` e, na mesma transação, `DELETE FROM assistant_messages WHERE id NOT IN (SELECT id FROM assistant_messages ORDER BY id DESC LIMIT limit)` (`limit = MAX_HISTORY_MESSAGES`). Se a mesma transação grava resposta com ações, as linhas `pending` anteriores passam a `discarded`.
- `set_outcome(msg_id, Outcome)`
- `load_history() -> Vec<StoredMessage>` (ordem cronológica)
- `clear_history()`
- `pub const MAX_HISTORY_MESSAGES: usize = 1000;`

### Integração no TUI (`src/tui/assistant.rs`, `src/tui/mod.rs`)

- `AssistantTuiState::new()` continua infalível. Novo método `AssistantTuiState::load_persisted_history(&mut self)` chama `load_history()` (tolerante a erro), guarda `history_error: Option<String>` e o `msg_id` de cada mensagem; é chamado por `TuiApp::with_config` (`mod.rs`) e pelos testes (que recriam o estado sobre o mesmo DB dentro de `assistant.rs`).
- `start_chat` e `start_summarize_ticket` gravam a mensagem do usuário; ao responder, grava a do assistente com `actions_json` e `outcome=pending` quando houver ações. `A` (aplicar) e `D` (descartar) chamam `set_outcome`; a mensagem "Applied to orch.db" também é gravada.
- **Pendentes (mesma semântica da execução em memória, em que `pending_actions` só é sobrescrito por resposta com ações):** ao retomar, restaura a mensagem **mais recente** com `outcome=pending`, com aviso "pending actions restored; review before applying". Ao gravar nova resposta com ações, as `pending` anteriores viram `discarded`. Se o FIFO apagar a mensagem pendente, não há o que restaurar.
- **Repo:** só restaura `pending_actions` se o `repo_root` gravado for o do repo atual (`apply_assistant_actions(&store, &self.repo_root, ...)` cria tickets no repo da sessão); caso contrário, mostra aviso e deixa a linha `pending`/marca `discarded` sem restaurar.
- `c` (limpar) apaga também o histórico persistido (`clear_history`), como o `c` de hoje apaga a conversa visível. **Decisão minha** (o usuário só falou do limite FIFO); reversível na revisão.
- Sem nova tecla (`H` não é mais necessária).

### Limite de contexto enviado ao LLM

O histórico persistido pode ter 1000 mensagens; o **prompt** é limitado por uma função pura `window_history(history, max_chars, max_msgs)` em `src/assistant/context.rs`, usada por `build_chat_messages` (hoje envia tudo). Ela devolve também o **índice de corte** (`(janela, cut_index)`); o estado guarda o último corte usado e a UI desenha o separador nessa posição. Mantém as mais recentes, descartando as mais antigas inteiras até caber em `MAX_HISTORY_CHARS` (24 000) e `MAX_HISTORY_MSGS` (40); a última é sempre mantida, truncada com `truncate_chars` se sozinha exceder. A UI mostra um separador "mensagens anteriores não enviadas ao modelo" quando o corte ocorre. Isso também corrige um risco latente da Fase A.

### Corrupção e erros

- Erro ao abrir/ler (DB corrompido, `actions_json` inválido, papel desconhecido): `history_error` visível na barra de status, conversa nova em memória, **persistência desligada nessa execução** até reabrir.
- `actions_json` inválido em uma linha: mensagem carregada sem ações, sem abortar.
- Erro de escrita: aviso na status bar; o chat continua em memória; nada de `unwrap`/panic.

## Estratégia de testes (TDD, determinísticos)

- `history.rs` (DB em memória, relógio injetado): round-trip de mensagem e ações; `set_outcome`; resposta nova com ações marca `pending` anteriores como `discarded`; **FIFO**: com `append_message_with_limit(..., limit)` pequeno, a (limit+1)ª mensagem remove a mais antiga e preserva a ordem; `clear_history`.
- `window_history`: abaixo do limite não altera; corta as mais antigas; mantém e trunca a última; limite de mensagens.
- TUI: **não há injeção de `LlmClient`** (`start_chat` cria um `HttpLlmClient` real numa thread), então os testes seguem o padrão existente `in_flight` + `poll_response` (injetam `in_flight` direto, sem chamar `start_chat`). Casos: simular envio/resposta, recriar o estado sobre o mesmo DB e chamar `load_persisted_history` e ver a conversa; `c` limpa o disco; ações pendentes restauradas (mesmo repo) e `A` aplica; repo diferente: aviso e sem restauro; DB com bytes lixo (`tempdir`) gera `history_error`, conversa nova e nenhum panic.
- Gate: `cargo fmt --check`, `cargo clippy`, `cargo test` no ambiente isolado.

## Critérios de aceite

1. Reabrir o TUI mostra a conversa anterior, com a ação pendente mais recente restaurada (mesmo repo).
2. Nunca há mais de 1000 mensagens persistidas; a mais antiga sai quando entra uma nova.
3. Histórico longo não aumenta o prompt além do orçamento definido.
4. Arquivo/tabela corrompido: erro explícito, conversa nova, TUI não cai.
5. Testes passam sem rede nem sleeps.

## Riscos

- Conteúdo da conversa (pode incluir segredos colados) fica em texto claro no `orch.db`; **só documentar**; a verificação de permissões 0600 fica no t-250541 (adiado).
- Ações pendentes restauradas podem estar obsoletas; `apply_assistant_actions` precisa continuar validando ao aplicar.
- Histórico geral mistura conversas de repositórios diferentes; aceito por decisão do usuário. O LLM recebe só as últimas mensagens e o contexto do board atual.
- `store.rs` já é grande: código novo em `history.rs`, só o DDL em `init_schema`.
- Tabela nova é aditiva (`IF NOT EXISTS`), sem migração.

## Docs a atualizar (neste ticket)

- `README.md` ~91: `c` limpa também o histórico guardado; descrever a retomada da conversa.
- `ROADMAP.md` M15 ~146-155: Fase B ("Pi Durable or native SQLite") passa a "SQLite nativo, histórico único de 1000 mensagens".
- `CHANGELOG.md` (`[Unreleased]`, Added).
- `docs/DECISIONS.md`: SQLite no `orch.db` em vez de JSONL; FIFO de 1000; persistir tudo de `self.messages`; `repo_root` só metadado.

## Perguntas abertas

Nenhuma bloqueante.
