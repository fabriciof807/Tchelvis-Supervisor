# Histórico do chat com sessões, seletor `H` e retenção (adiado)

**Data:** 2026-12-05. **Ticket:** follow-up de `t-925912`. **Status:** **adiado por decisão do usuário**: a primeira entrega (`2026-12-05-assistant-durable-history-design.md`) é um histórico único de 1000 mensagens. Este desenho fica registrado para ser retomado "se precisar".

## Quando retomar

Se um histórico único e curto se mostrar insuficiente: querer separar conversas, voltar a uma conversa antiga, ou reter por idade em vez de por contagem.

## Desenho (reconstruído da spec original, que o usuário pediu para manter)

**Escopo:** por repositório (`repo_root`), porque o contexto do board já é por repo (`build_board_context`).

**Esquema** (em `OrchStore::init_schema`, aditivo):
```sql
assistant_sessions(
  id TEXT PRIMARY KEY,            -- "s-<ms>-<rand>"
  repo_root TEXT NOT NULL,
  title TEXT NOT NULL DEFAULT '', -- ~60 chars da 1a mensagem do usuário
  created_at_ms INTEGER NOT NULL,
  updated_at_ms INTEGER NOT NULL,
  archived_at_ms INTEGER          -- NULL = ativa
);
assistant_messages(
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id TEXT NOT NULL REFERENCES assistant_sessions(id) ON DELETE CASCADE,
  role TEXT NOT NULL, content TEXT NOT NULL, created_at_ms INTEGER NOT NULL,
  actions_json TEXT, outcome TEXT -- NULL|pending|applied|discarded
);
CREATE INDEX idx_assistant_sessions_repo ON assistant_sessions(repo_root, archived_at_ms, updated_at_ms);
CREATE INDEX idx_assistant_messages_session ON assistant_messages(session_id, id);
```

**API** (`src/assistant/history.rs`): `create_session`, `append_message`, `set_outcome`, `latest_session(repo)`, `list_sessions(repo, limit)`, `load_session`, `archive_session`/`unarchive_session`, `prune(repo, now_ms, policy)`. Sessão criada de forma preguiçosa na primeira mensagem.

**TUI:**
- Retoma a sessão mais recente do repo ao abrir; restaura ações pendentes com aviso.
- `c` **arquiva** a sessão (não apaga) e inicia outra.
- **`H`** abre seletor modal: `j/k`, `Enter` abre (desarquiva se preciso), `d` apaga com confirmação, `Esc` fecha; lista título, data e nº de mensagens. (`H` está livre no modo normal.)

**Retenção:** 50 sessões mais recentes por repo e 90 dias de `updated_at_ms`, aplicada ao abrir o TUI; a sessão aberta nunca é podada.

**Segurança:** verificar que o `orch.db` tem permissão `0600` e avisar caso contrário (a conversa fica em texto claro e pode conter segredos colados).

**Testes:** DB em memória com relógio injetado: isolamento por repo, `latest_session` ignora arquivadas, arquivar/desarquivar, `prune` por contagem e idade preservando a sessão aberta, cascata de `DELETE`; TUI com `LlmClient` falso: retomar, `c` arquiva, `H` + `Enter` retoma antiga.

## Riscos

Mesmos da entrega 1 (texto claro, ações pendentes obsoletas) e `store.rs` já grande (manter em `history.rs`).
