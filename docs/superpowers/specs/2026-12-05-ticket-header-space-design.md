# TUI: cabeçalho do ticket usa melhor o espaço do painel de detalhe

**Data:** 2026-12-05. **Status:** aprovada pelo usuário; pronta para plano. **Origem:** ticket `t-165358`.

## Intenção e porquê

No painel de detalhe (direita) do board (`src/tui/board.rs`, ramo `BoardItem::Ticket` de `render_right_pane`), o cabeçalho tem `id título` na linha 1 e `Status: <s>  Workflow: <w>` na linha 2. O status repete o que a lista à esquerda já agrupa, e o rótulo `Workflow:` não acrescenta informação. Hoje, em painel estreito, o `Paragraph` com `Wrap` quebra o cabeçalho em número imprevisível de linhas, consumindo espaço do conteúdo.

## Goals

- Linha 1: `<id> <título>`; linha 2: só o workflow (`(default)` se `None`), em `theme.muted`.
- Cabeçalho com no máximo 2 linhas em qualquer largura; sem estourar o painel (truncar com `…`).
- Montagem do cabeçalho em função pura, testável por largura sem terminal.

## Non-goals

- Lista da esquerda, run avulso (`BoardItem::StandaloneRun`), linhas Depends/Files/Gate cmds, progresso de estágio e descrição não mudam.
- Sem nova dependência (usa contagem por `char`, como o `truncate_chars` existente).

## Decisões já tomadas (usuário)

Painel de detalhe, não a lista; `Status` sai do cabeçalho; resultado esperado:
```
testes/01 Verificar se os loops estão funcionando
implement-gate-review
```

## Abordagens

1. **Deixar o `Wrap` do `Paragraph` quebrar.** Zero código novo, mas o número de linhas é imprevisível e viola "no máximo 2 linhas".
2. **Truncar com `…` em função pura (recomendada).** Altura fixa de 2 linhas, determinística e testável; custo: título muito longo perde o final (o título completo continua visível na lista/descrição).
3. **Quebrar o título em até N linhas.** Preserva mais texto, mas altura variável e mais lógica para ganho marginal; contraria o objetivo de liberar espaço.

Recomendada: **2**.

## Design

Em `src/tui/board.rs`:

```rust
/// Cabeçalho do ticket: exatamente 2 linhas, cada uma <= `width` colunas.
fn ticket_header_lines(
    id: &str, title: &str, workflow: Option<&str>,
    width: usize, theme: &Theme,
) -> Vec<Line<'static>>
```

- Linha 1: span `id` + espaço (accent, bold) e span do título (text, bold). Orçamento do título = `width - (chars(id)+1)`; truncado com `truncate_chars`. Se o id sozinho exceder `width`, trunca o id e omite o título. **Orçamento do título 0** (ex.: `width == chars(id)+1`, id `testes/01` e largura 10): omitir o título e o espaço, a linha 1 é só `id` (`testes/01`).
- Linha 2: `workflow.unwrap_or("(default)")` truncado em `width`, estilo `theme.muted`.
- `width == 0` devolve as 2 linhas vazias (sem panic). O chamador passa `content_width` (já calculado em `render_right_pane`).
- O ramo `BoardItem::Ticket` substitui as duas `lines.push(...)` por `lines.extend(ticket_header_lines(...))`. `status_color` deixa de ser usado ali (remover a variável se ficar sem uso, evitando warning).

## Testes (TDD, sem rede/sleep/terminal)

Unitários de `ticket_header_lines`, extraindo o texto das spans:
- largura 80: linha 1 = `testes/01 Verificar se os loops estão funcionando`, linha 2 = `implement-gate-review`, sem a substring `Status`/`Workflow:`.
- largura 20: ambas as linhas com `chars <= 20`, linha 1 termina em `…`, 2 linhas no total.
- largura 10 e workflow longo: linha 2 truncada com `…`; largura 0: sem panic.
- orçamento 0 (id `testes/01`, largura 10): linha 1 = `testes/01`, sem espaço final;
- `workflow=None` mostra `(default)`; título com acentos (contagem por `char`, sem cortar no meio de byte).

Renderização via `TestBackend` (padrão do teste existente) em 120x30 e 50x30: ticket com `status: Ready`; o buffer não contém `Status:` nem `Workflow:`, contém o workflow, e a linha do workflow aparece imediatamente após a do título. Os testes existentes do board continuam passando.

## Critérios de aceite

- Cabeçalho tem no máximo 2 linhas em painel largo e estreito, sem estouro.
- `Status:` e `Workflow:` não aparecem; workflow em cor discreta; `(default)` quando ausente.
- Run avulso e demais itens do detalhe inalterados.
- Testes em pelo menos duas larguras passam; `cargo fmt`/`clippy`/testes do crate limpos.

## Docs a atualizar (neste ticket)

- `CHANGELOG.md` (`[Unreleased]`, Changed): cabeçalho do ticket sem `Status:` e sem rótulo `Workflow:`.
- `docs/DECISIONS.md`: acrescentar entrada (arquivo criado pelo t-273224) sobre o cabeçalho de 2 linhas fixas truncadas com `…`.
- Textos de UI em inglês (regra do t-67239); `(default)` já atende.

## Riscos

- Largura contada em `char`, não em colunas de display: CJK/emoji largos podem exceder um pouco (mesma limitação do `truncate_chars` atual). Aceito.
- Título truncado esconde o final em painéis muito estreitos; mitigado pelo título completo na lista.

## Perguntas abertas

Nenhuma bloqueante.
