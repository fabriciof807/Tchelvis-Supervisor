# TUI board: `s` abre seletor de status do ticket (t-273224)

**Data:** 2026-12-05. **Status:** aprovada pelo usuário; pronta para plano. **Ticket:** `general/t-273224`. **Código:** `src/tui/board.rs` (`BoardInputMode`, `handle_key`, `cycle_selected_ticket_status`, `render`), `src/tickets/mod.rs` (`TicketStatus`).

## Intenção

Hoje `s` gira o status às cegas (`cycle_selected_ticket_status`: Backlog→Ready→Running→NeedsDecision→Done→Backlog). Um toque errado marca `done`/`running` algo que não foi feito, e voltar exige girar o ciclo inteiro. Queremos uma escolha explícita e cancelável.

## Goals / Non-goals

- Goals: modal de seleção aberto por `s`; Esc nunca altera; escolha grava em `orch.db` e no frontmatter; ciclo antigo removido.
- Non-goals: mudar o motor de loops; novos status no enum; seletor para `StandaloneRun`; mouse no modal (o mouse já é ignorado nos outros modais).

## Restrições

- Reaproveitar `OrchStore::update_ticket` + `update_ticket_frontmatter_file`.
- `running` e `merged` pertencem ao loop (decisão do ticket). `failed` também é resultado de execução.
- O enum não tem `blocked`: `"blocked"` é alias de `needs_decision` em `FromStr`. Logo, "blocked" da lista do ticket == `needs_decision`.
- Hoje o frontmatter só é sincronizado se `is_macro_transition()` (exclui Backlog/Ready/Running). O critério "cada destino grava no frontmatter" exige remover esse filtro neste fluxo.

## Abordagens

1. **Novo `BoardInputMode::StatusPicker { ticket_id, current, selected }`** seguindo o padrão de `LogModal`/`NewTicketTitle`. Isolado, testável por `handle_key` + `TestBackend`. Recomendada.
2. Reusar `LogModal` com linhas e cursor: mistura rolagem com seleção, frágil.
3. Atalhos diretos por letra (sem modal): contradiz o ticket e é propenso a erro.

## Design (abordagem 1)

**Destinos manuais (ordem fixa):** `backlog`, `ready`, `needs_decision`, `done`, `cancelled`. Constante `MANUAL_STATUS_TARGETS: [TicketStatus; 5]` em `board.rs`. Fora da lista: `running`, `merged` (loop) e `failed` (resultado de execução). O rótulo de `needs_decision` exibe `needs_decision (blocked)`.

**Estado (forma única):** `StatusPicker { ticket_id: String, current: TicketStatus, selected: usize }`; as opções vêm de `MANUAL_STATUS_TARGETS`, não do estado. `selected` inicia no índice do status atual; se o status atual não está na lista (running/merged/failed), inicia em 0. `BoardInputMode` deriva `PartialEq/Eq`: `TicketStatus` já atende.

**Abertura (`s`, modo Normal):** `open_status_picker()`.
- Sem ticket selecionado (header ou `StandaloneRun`): `status_message = "Select a ticket to change status"`, não abre.
- Ticket com **loop ativo**: não abre; mensagem `"Loop running: stop it with [x] before changing status"`. Evita divergência entre DB e loop vivo. **"Loop ativo" = `self.loop_runs` contém um run com `run_id == active_loop_run_id` e `status == "RUNNING"`.** Não basta `active_loop_run_id` preenchido: ele nunca é limpo ao fim do loop (`link_ticket_loop` o grava em `src/orch/store.rs`, `record_ticket_loop_final` não o zera), então um loop morto (crash, reboot) deixaria o ticket preso em `Running`.
- Demais casos (inclui `Running` com run PASS/ERROR/CANCELLED ou ausente de `loop_runs`, que assim pode ser corrigido): abre.
- **Idioma:** todo texto de UI (modal, mensagens, rodapé) em inglês, conforme a decisão 4 do t-67239 ("UI em inglês"). Regra válida para as 5 specs.

**Teclas no modal:** ↑/`k` sobe, ↓/`j` desce (com wrap desabilitado: satura nas pontas); Enter confirma; Esc (e `q`) cancela. Demais teclas ignoradas. O status atual é destacado (negrito + marcador `●`/sufixo `(current)`); o cursor usa o estilo `border_focus`/reverse.

**Confirmação (`apply_status_choice`):**
- Alvo == status atual: fecha o modal, não chama `update_ticket`, `status_message = "Status unchanged"`.
- Alvo ∉ `MANUAL_STATUS_TARGETS`: defesa em profundidade, retorna sem gravar (inalcançável pela UI, mas coberto por teste unitário da função).
- Caso contrário: `update_ticket(id, TicketPatch{status})`; se `source_path` é arquivo, `update_ticket_frontmatter_file(p, Some(status), None)` para todos os destinos (sem `is_macro_transition`). Erro de DB propaga. Erro de frontmatter não é engolido: a mensagem final é `"<id> -> <status> (frontmatter not updated: <err>)"` (sem erro: `"<id> -> <status>"`), nunca sobrescrita depois. Depois `refresh(false)`; modal volta a Normal.
- **Seleção após confirmar:** `refresh` reconstrói as linhas e o índice `selected_row` poderia apontar para outro ticket (o alterado muda de grupo). Após aplicar, reposicionar `selected_row` na linha do `ticket_id` alterado; se o ticket ficou escondido pelo grupo Done colapsado, manter a seleção no cabeçalho do grupo Done. Coberto por teste.
- **Implementação:** `handle_key` faz `match &mut self.input_mode` (`board.rs`); para chamar `apply_status_choice(&mut self)` copie antes `ticket_id` e o alvo (ou troque o modo com `std::mem::take`) para não violar o empréstimo.
- O frontmatter reescrito não altera o `content_hash` no DB; o próximo `sync` verá "Updated" com o mesmo status, o que é inofensivo.
- Ticket `Running` sem loop ativo: ao mudar de status, `active_loop_run_id` não é tocado (pode estar preenchido com um run já terminado; é histórico, não bloqueia).

**Remoção:** apagar `cycle_selected_ticket_status`; atualizar o teste existente (`handle_key('s')` esperando Running).

**Render:** `render_status_picker_modal` com `centered_rect(40, 40, area)`, `Clear`, título ` Status [↑↓ move | Enter confirm | Esc cancel] `, uma linha por destino.

**Rodapé:** trocar `[s] Status` por `[s] Set status`; dentro do modal o título já traz as teclas. (O hint é compartilhado nas duas ramificações com/sem `status_message`.)

## Testes (TDD, determinísticos, sem rede/sleep; tempdir + SQLite local)

1. `s` em ticket Ready abre `StatusPicker` com `selected` = índice de `ready`; nada gravado.
2. ↓/↑/j/k movem e saturam; Enter em cada um dos 5 destinos grava `orch.db` e frontmatter (inclui backlog/ready, que antes não sincronizavam). O teste parte, para cada destino, de um status diferente do destino (ex.: Failed ou Running sem loop ativo para `ready`), pois escolher o status atual é no-op.
3. Esc (e `q`) com cursor movido: status e arquivo inalterados, modo volta a Normal.
4. Escolher o status atual: sem alteração (comparar `updated_at_ms`).
5. Destinos proibidos: `MANUAL_STATUS_TARGETS` não contém running/merged/failed; `apply_status_choice(Running|Merged|Failed)` não altera.
6. Ticket Running cujo `active_loop_run_id` aponta para run `RUNNING` em `loop_runs`: `s` não abre, mensagem presente. Run `PASS`/`ERROR`/`CANCELLED` ou ausente de `loop_runs`: abre.
7. Render com `TestBackend`: modal mostra destinos e marca o atual; rodapé contém `[s] Set status`.
8. Regressão: ciclo antigo ausente (`s` duas vezes seguidas sem Enter não muda nada).
9. Seleção: após confirmar um ticket que muda de grupo, `selected_row` aponta para o mesmo `ticket_id` (ou o cabeçalho Done se colapsado).
10. Erro de frontmatter (arquivo somente leitura/ausente com `source_path`): DB atualizado e mensagem final contém `frontmatter not updated`.

## Critérios de aceite

Os do ticket (Esc nunca altera; cada destino grava no `orch.db` e no frontmatter; testes de abrir/escolher/cancelar/proibidos) mais: ciclo removido, hint atualizado, `cargo fmt/clippy/test` do projeto limpos.

## Docs a atualizar (neste ticket)

- `README.md`: hint `[s]` do board passa a `[s] Set status` (e a descrição do ciclo, se houver).
- `CHANGELOG.md` (`[Unreleased]`, Changed): `s` abre seletor de status; ciclo cego removido.
- `docs/DECISIONS.md`: **este ticket cria o arquivo se não existir** (primeiro da ordem); entrada datada: `failed`/`running`/`merged` fora dos destinos manuais; "blocked" é rótulo de `needs_decision`; "loop ativo" = run `RUNNING`.
- Ordem de implementação (`blocked_by`): t-273224 → t-165358 → t-67239 → t-122161 → t-925912.

## Riscos

- Divergência com loop vivo (mitigada pelo bloqueio de Running ativo).
- Mudar `done`/`cancelled` manualmente não limpa worktree/branch do loop: fora de escopo.
- `refresh` pode reordenar linhas; o seletor guarda `ticket_id`, não índice.

## Decisões (aprovadas pelo usuário, 2026-12-05)

1. `failed` **não** é destino manual (é resultado de execução; para reabrir, usar `ready`/`backlog`).
2. "blocked" é rótulo de `needs_decision`; nenhum status novo.

## Perguntas abertas

Nenhuma.
