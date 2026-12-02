# Loop Fase B (Lote 2): Filtro de diff, recibo compacto, `loop stats` e alinhamento de presets/SKILL

**Data:** 2026-12-02 · **Status:** em implementação (Fase B) · **Origem:** continua `2026-12-01-loop-efficiency-top3-design.md` (`d303cff`).

## Contexto e Problema

Após o Lote 1 da Fase B (contexto de gates aprovados no `Reviewer`, saída limpa de `command`, `gate_retries` e `.loops/loop-usage/`), quatro gargalos práticos permanecem nos itens planejados do `ROADMAP.md`:

1. **Ruído de lockfiles e gerados em `current.diff`:** alterações em `Cargo.lock`, `package-lock.json`, `.snap`, `.min.js` ou arquivos `.generated.` inflam `current.diff`, queimam tokens do `Reviewer` e podem até provocar truncamento precoce do diff do código real (`MAX_DIFF_BYTES`).
2. **Recibo do `tchelvis loop result` limitado a texto livre de 5 linhas:** coordenadores e scripts que consomem `loop result` precisam parsear linhas textuais e perdem a lista completa de arquivos quando há mais de 10 itens (`(+N)`), além de não terem visão estruturada por gate nem caminho direto para `report.md`.
3. **Dados em `.loops/loop-usage/*.json` ainda sem agregação por CLI:** os relatórios por execução já são gravados, mas não há comando `tchelvis loop stats` para comparar consumo/custo/% cache hit por `workflow`, `provider` ou `model`, nem quebrar falhas entre `stall`, `tool_stall` e `zero_output`.
4. **Presets e guia do coordenador (`tchelvis orch skill`) desalinhados:** falta um preset padrão no formato `implement -> command gate -> reviewer` único com `gate_retries`, e o texto em `src/orch/preamble.rs` ainda exige revisão final via `tchelvis orch launch` mesmo quando gates determinísticos e `reviewer` adversarial já aprovaram os tickets.

## Objetivos e não objetivos

**Objetivos:**
- Filtrar arquivos ruidosos de `current.diff` em `GitWorkspace::diff`, substituindo seus hunks por um bloco compacto `--stat` e preservando o diff integral dos arquivos de código.
- Adicionar `--json` e `--yaml` (mutuamente exclusivos) ao `tchelvis loop result`, mantendo a saída padrão de 5 linhas intacta e preservando o Context Firewall (~10–15 linhas estruturadas com todos os `files`, `gates` e `report_path`).
- Implementar `tchelvis loop stats [--since <data>] [--by workflow|provider|model] [--json]` sobre `.loops/loop-usage/*.json`, com retrocompatibilidade para arquivos antigos e detalhamento de `stall` / `tool_stall` / `zero_output`.
- Adicionar o preset `implement-gate-review` em `assets/loops/workflows/implement-gate-review.toml` e atualizar `src/orch/preamble.rs` para recomendar o padrão `implement -> command gate -> reviewer` único e tornar a revisão final via `tchelvis orch launch` opcional quando gates + review do loop já passaram.

**Não objetivos (mantidos para lotes seguintes do `ROADMAP.md`):**
- `loop resume` / `loop run --continue`, `startup_stall_secs`, `.loops/` compartilhado entre worktrees, orçamentos (`max_turns`/`max_tokens`/`max_cost_usd`), `cycle.diff` / `NO_PROGRESS`, caches persistentes, `report.html`, adapter `codex` e sandbox `incus`.

---

## 1. Filtro de ruído em `current.diff` (`src/loops/workspace.rs`)

### Classificação de caminhos (`is_noisy_diff_path`)
Função `pub(crate) fn is_noisy_diff_path(path: &str) -> bool` aplicada sobre o basename (e padrões no nome do arquivo):
- **Basenames exatos:** `Cargo.lock`, `package-lock.json`, `pnpm-lock.yaml`, `yarn.lock`, `bun.lock`, `bun.lockb`, `poetry.lock`, `Pipfile.lock`, `Gemfile.lock`, `composer.lock`, `flake.lock`, `go.sum`, `uv.lock`.
- **Sufixos/padrões no basename:** `.min.js`, `.min.css`, `.map`, `.snap`, `.pb.go`, ou contendo `.generated.`.

### Comportamento de `GitWorkspace::diff(&self, tree: &str)`
1. Chamar `self.changed_files(tree)?` e particionar em `noisy` e `normal` via `is_noisy_diff_path`.
2. Se `noisy.is_empty()`, executar exatamente o fluxo atual de `git diff` sem alterações.
3. Se `!noisy.is_empty()`:
   - Gerar resumo `--stat` para os arquivos ruidosos:
     `git diff --stat --no-ext-diff --no-textconv --submodule=short <base_tree> <tree> -- <:(literal)noisy...>`
     formatado no bloco:
     ```text
     # [tchelvis: arquivos gerados/lockfiles resumidos com --stat]
     <stat_output>
     ```
   - Se `!normal.is_empty()`, executar `git diff --no-ext-diff --no-textconv --submodule=short <base_tree> <tree> -- . <:(literal,exclude)noisy...>` limitado a `MAX_DIFF_BYTES` (preservando `[tchelvis: diff truncado]\n`).
   - Combinar diff normal (quando existir) + separador `\n` (se necessário) + bloco `--stat`, respeitando o teto `MAX_DIFF_BYTES`.

---

## 2. Recibo estruturado compacto em `tchelvis loop result` (`src/loops/state.rs`, `src/loops/cli.rs`)

### CLI
`LoopCommands::Result` recebe:
- `--json` (`conflicts_with = "yaml"`)
- `--yaml` (`conflicts_with = "json"`)
Sem flags, o comportamento padrão de 5 linhas (`format_result`) permanece inalterado.

### Schema (`ResultReceipt` e `ResultGateReceipt`)
- `ResultGateReceipt`:
  - `stage_id: String`
  - `kind: String` (`"command"` quando `exec.command.is_some()`, `"verdict"` quando `exec.verdict.is_some()`)
  - `outcome: String`
  - `verdict: Option<String>` (`skip_serializing_if = "Option::is_none"`)
  - `cycle: u32`
- `ResultReceipt`:
  - `status`, `workflow`, `run_id`, `current_cycle`, `max_cycles`, `sandbox`
  - `branch: Option<String>` (`skip_serializing_if = "Option::is_none"`)
  - `report_path: Option<String>` (`skip_serializing_if = "Option::is_none"`, preenchido quando `<run_dir>/report.md` existe)
  - `gates: Vec<ResultGateReceipt>` — última execução de cada estágio gate (preservando ordem de primeira aparição)
  - `files: Vec<String>` — lista **completa** de `s.files` (sem truncamento em `MAX_RESULT_FILES`)
  - `summary: String` — `s.summary` (fallback `s.reason`), sanitizado e limitado a `MAX_SUMMARY_CHARS`

### Serialização
- `format_result_json(&receipt)` via `serde_json::to_string_pretty`.
- `format_result_yaml(&receipt)` sem novas dependências de crate, emitindo YAML determinístico e escapando strings com aspas duplas quando necessário (vazio, espaços nas bordas, quebras de linha ou caracteres especiais YAML).
- Quando `state.json` estiver ausente no `cmd_result`, construir o recibo a partir do `RunRecord` (`registered_run`), mantendo o mesmo contrato JSON/YAML.

---

## 3. `tchelvis loop stats` (`src/loops/usage_report.rs`, `src/loops/cli.rs`)

### Extensões retrocompatíveis em `UsageReportJson`
Todos os campos novos usam `#[serde(default, skip_serializing_if = "Option::is_none")]`:
- Em `UsageSummaryJson`: `started_at_ms: Option<i64>` e `finished_at_ms: Option<i64>`.
- Em `UsageExecutionJson`: `stop_kind: Option<String>`, preenchido em `build_usage_json` a partir de `exec.stop`:
  - `StopLimit::ToolStall` → `Some("tool_stall")`
  - `StopLimit::Stall` com `last_event.is_none()` → `Some("zero_output")`
  - `StopLimit::Stall` nos demais casos → `Some("stall")`
  - `exec.outcome == "ERROR"` com `exec.error` citando `"sem saída"` / `"zero output"` → `Some("zero_output")`
  - Demais casos → `None`

### Agregação e CLI
- Comando: `tchelvis loop stats [--since <YYYY-MM-DD|RFC3339>] [--by workflow|provider|model] [--json]`
- Leitura em `<repo>/.loops/loop-usage/*.json` ignorando symlinks e contabilizando arquivos inválidos em `skipped_files`.
- `run_started_at_ms` usa `summary.started_at_ms` com fallback para o prefixo `YYYYMMDD-HHMMSS` de `summary.run_id` em UTC (garantindo filtro `--since` para relatórios antigos).
- Métricas por linha (`StatsRow`) e totais (`LoopStats`): `runs`, `pass_runs`, `executions`, `turns`, `input_tokens`, `output_tokens`, `cache_read_tokens`, `cache_hit_pct`, `cost_usd`, `duration_ms`, `gate_retries`, `escalates`, `fallbacks` e `stalls` (`stall`, `tool_stall`, `zero_output`).

---

## 4. Preset `implement-gate-review` e alinhamento de `tchelvis orch skill`

- **Novo preset (`assets/loops/workflows/implement-gate-review.toml`):**
  - `implement` (`worker`, lê `["input.md", "gate.log", "review.md"]`, `edits = true`, `next = "gate"`)
  - `gate` (`command` placeholder claro orientando configurar o build/test do repositório, `writes = "gate.log"`, `gate_retries = 2`, `on_pass = "review"`, `on_fail = "implement"`)
  - `review` (`reviewer`, lê `["input.md", "current.diff"]`, `writes = "review.md"`, `verdict_gate = true`, `on_pass = "done"`, `on_retry = "implement"`, com exemplo comentado de `[[stages.escalate]]` para `from_cycle = 2`)
- **Registro (`src/loops/workflow.rs`):** incluir `implement-gate-review` em `PRESET_WORKFLOWS` (5 presets) e ajustar `presets_validate_with_defaults` para pular a checagem de `DEFAULT_ROLES` quando `st.command.is_some()`.
- **Guia do coordenador (`src/orch/preamble.rs`):**
  - **Context:** mencionar `tchelvis loop result <RUN_ID> --json` / `--yaml` como recibos estruturados compactos.
  - **Team:** recomendar `implement -> command gate -> single adversarial reviewer` (`implement-gate-review` adaptado com o comando do repositório, `gate_retries` e `escalate` opcional no ciclo 2).
  - **Finish:** tornar a revisão final via `tchelvis orch launch` opcional quando gates `command` e `reviewer` adversarial já aprovaram os tickets (reservando-a para mudanças de alto risco ou transversais).

---

## 5. Critérios de aceite e verificação

1. `cargo test --lib loops::` — todos os testes unitários (incluindo filtro `current.diff`, `ResultReceipt` JSON/YAML, `UsageReportJson` retrocompatível + `loop stats`, e os 5 presets).
2. `cargo test --lib orch::` — testes de `preamble.rs` atualizados.
3. `cargo test` e `cargo clippy --tests` — suíte completa limpa sem erros nem warnings novos.
