---
id: "01"
title: Primitivas visuais, HitTarget::Action e toast global
status: done
blocked_by: []
files: ["src/tui/ui.rs", "src/tui/mouse.rs", "src/tui/mod.rs", "src/tui/board.rs", "src/tui/workflows.rs", "src/tui/assistant.rs"]
workflow: planner-worker-reviewer
gate_cmds: ["cargo fmt --check", "cargo clippy --all-targets -- -D warnings", "cargo test"]
run_id:
---
## Goal
Base comum para as fases seguintes: helpers de chip/botão, ações clicáveis genéricas e toast global à direita do rodapé que expira.

## Spec Contract
- Source: `docs/superpowers/specs/2026-12-05-tui-ux-mockup-adaptation-design.md#linguagem-visual-vale-para-todas-as-abas` e `#global-header-navegação-rodapé`
- Novo `src/tui/ui.rs`: `chip(text, theme)` (fg destaque + bg sutil), `button(key, label, kind, theme)` com `kind` ∈ {Success, Danger, Info}; ambos devolvem `Span`s e a largura em chars.
- `HitTarget::Action(ActionId)` em `mouse.rs`; `ActionId` é enum com variantes por aba. `mod.rs` despacha o clique para `handle_action(id)` da aba ativa; a tecla equivalente chama o mesmo método.
- Toast global: `status_message` de Board, Workflows e Assistant é movido (`take()`) para `TuiApp` e renderizado **alinhado à direita** no rodapé; expira em 5 s via relógio injetado (trait/closure `now()`), nunca `Instant::now()` direto na lógica testada.
- A linha de dicas do Board deixa de anexar `│ {msg}`.
- Helper de teste `assert_no_emoji(buffer_text)`: falha com `Emoji_Presentation`, blocos U+1F000–U+1FAFF e `⏳ ⌛ ⚠ ✅ ❌`.

## Start Here
- `src/tui/mod.rs` — `render_footer`, `status_toast`, `handle_mouse_event`
- `src/tui/mouse.rs` — `HitTarget`, `HitMap`

## Invariants (Must Not Break)
- Atalhos globais atuais (F1–F3, Alt+1–3, `[`/`]`, `T`, `M`, `y`, `q`) e hit targets existentes.

## Out of Scope
- Mudar layout de qualquer aba (tickets 03+).

## Acceptance Criteria
- [ ] Toast some após 5 s simulados e fica alinhado à direita — teste com relógio fake em `tui::tests`.
- [ ] Clique em `HitTarget::Action(x)` e a tecla de `x` produzem o mesmo estado — teste.
- [ ] `status_message` do Board aparece no rodapé global, não na linha de dicas — teste de render.
- [ ] `assert_no_emoji` reprova uma string com `⏳` e aprova `● ○ ◌ ✓ ✗ ▲ ⟳ ↺` — teste.

## Verification Gate
- Required: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`
- Unavailable: smoke visual em terminal real (fora do sandbox).

## Escalation Rule
- Pare e marque `status: needs_decision` (não adivinhe) se um contrato do Spec Contract conflitar com o código ou exigir trade-off não aprovado.

## Handoff
- Estado / bloqueio / worktree: (preencher só em falha ou `needs_decision`)
