---
id: "02"
title: Janela de atalhos '?' e keybindings por contexto
status: done
blocked_by: ["01"]
files: ["src/tui/keys.rs", "src/tui/mod.rs", "src/tui/board.rs", "src/tui/workflows.rs", "src/tui/assistant.rs"]
workflow: planner-worker-reviewer
gate_cmds: ["cargo fmt --check", "cargo clippy --all-targets -- -D warnings", "cargo test"]
run_id:
---
## Goal
`?` abre um modal com os atalhos da tela atual; o rodapé usa a mesma fonte.

## Spec Contract
- Source: `docs/superpowers/specs/2026-12-05-tui-ux-mockup-adaptation-design.md#janela-de-atalhos--decisão-12`
- `src/tui/keys.rs`: `KeyContext` (aba, sub-aba, foco, modal), `KeySection { title, entries: Vec<KeyEntry { key, desc, available: bool, reason: Option<String> }> }`, `keybindings(ctx) -> Vec<KeySection>` = seção `Global` + seção da aba.
- Cada aba expõe `fn keybindings(&self) -> Vec<KeySection>`: Board completo agora; Workflows e Assistant com o conteúdo atual dos seus rodapés (os tickets 10–23 enriquecem no próprio arquivo da aba, sem tocar `keys.rs`).
- Modal `Keybindings — <tela>`: tecla em `accent`, descrição em `text`, indisponível em `muted` com motivo. Fecha com `?`/`Esc`/`q`; rola com `j`/`k`/`PgUp`/`PgDn`.
- Só em modo normal; com campo de texto ativo, `?` digita `?`. Com modal de aba aberto, mostra os atalhos desse modal.
- Rodapé global ganha `[?] Keys`; a linha de dicas do Board é gerada de `keybindings`.

## Start Here
- `src/tui/mod.rs` — `handle_key_event`, `is_normal_mode`
- `src/tui/board.rs` — `render_right_pane` (linha de dicas)

## Invariants (Must Not Break)
- `?` no input do Assistant e nos modais de texto continua inserindo `?`.

## Out of Scope
- Novas ações de Board (tickets 03–09).

## Acceptance Criteria
- [ ] `?` abre e `?`/`Esc`/`q` fecham o modal — teste em `tui::tests`.
- [ ] No input do Assistant em modo edição, `?` é inserido no texto — teste.
- [ ] Conteúdo difere entre Board, Workflows (cada sub-aba) e Assistant — teste de render.
- [ ] Rodapé contém `[?] Keys` — teste de render.

## Verification Gate
- Required: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`
- Unavailable: smoke visual em terminal real (fora do sandbox).

## Escalation Rule
- Pare e marque `status: needs_decision` (não adivinhe) se um contrato do Spec Contract conflitar com o código ou exigir trade-off não aprovado.

## Handoff
- Estado / bloqueio / worktree: (preencher só em falha ou `needs_decision`)
