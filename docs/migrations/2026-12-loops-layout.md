# Migração do layout `.loops/` (2026-12)

## Por quê

Os termos foram alinhados: **loop** é o ciclo worker/gate/reviewer; **workflow** é a sequência de loops (antes "pipeline"). Como `.loops/workflows/` passa a significar outra coisa, repositórios existentes precisam mover os arquivos uma única vez.

| Antes | Depois |
|---|---|
| `.loops/workflows/*.toml` (loops) | `.loops/loops/*.toml` |
| `.loops/pipelines/*.toml` | `.loops/workflows/*.toml` |
| `.loops/pipeline-runs/` | `.loops/workflow-runs/` |

Não mudam: `.loops/runs/`, `.loops/tickets/`, `.loops/roles/` e o `orch.db`.

A TUI e o `tchelvis workflow run` avisam `old .loops layout detected` quando encontram o layout antigo. Não há fallback de leitura.

## Uso do script

```sh
scripts/migrate-loops-layout.sh --dry-run <repo>   # só mostra o que moveria
scripts/migrate-loops-layout.sh <repo>             # move (padrão: diretório atual)
```

- POSIX `sh`, sem dependências; não faz parte da CLI nem do `setup`.
- A ordem é fixa (1, 2, 3 da tabela), porque `.loops/workflows/` troca de significado.
- Só move de `workflows/` para `loops/` os arquivos que têm `[[stages]]` e não têm `[[steps]]`; é isso que torna a segunda execução um no-op.
- Se algum destino já existir, aborta **antes** de mover qualquer coisa.
- Usa `git mv` para arquivos rastreados e `mv` para os demais; imprime cada movimento.

## Verificação manual

Em uma cópia temporária de um repo com o layout antigo:

1. `--dry-run` imprime os três movimentos e não altera nada.
2. A execução real move na ordem certa.
3. Uma segunda execução imprime `nothing to do`.
4. Com um arquivo de mesmo nome já no destino (ex.: `.loops/workflows/x.toml` e `.loops/pipelines/x.toml`), aborta com `aborted: nothing was moved` e código 1.
5. `tchelvis loop list` e `tchelvis workflow list` mostram os mesmos itens de antes.

Os passos 1–4 foram executados em 2026-12-05 com o script deste repositório; o passo 5 depende da CLI nova (tickets 15–19).

## Prompt para um agente

Use quando o layout fugir do padrão ou houver conflito de nomes:

> Migre o diretório `.loops/` deste repositório para o layout novo, nesta ordem: (1) mova de `.loops/workflows/` para `.loops/loops/` os `.toml` que têm `[[stages]]` e não têm `[[steps]]`; (2) mova `.loops/pipelines/*.toml` para `.loops/workflows/`; (3) renomeie `.loops/pipeline-runs/` para `.loops/workflow-runs/`. Use `git mv` para arquivos rastreados. Não toque em `.loops/runs/`, `.loops/tickets/`, `.loops/roles/` nem em `orch.db`. Se algum destino já existir, pare e me pergunte antes de mover qualquer coisa. Liste cada movimento no final.
