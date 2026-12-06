---
id: "23"
title: Assistant - banner de ações pendentes e aviso no rodapé
status: needs_decision
blocked_by: ["22", "13"]
files: ["src/tui/assistant.rs", "src/tui/mod.rs", "src/tui/mouse.rs"]
workflow: planner-worker-reviewer
gate_cmds: ["cargo fmt --check", "cargo clippy --all-targets -- -D warnings", "cargo test"]
run_id: 20261206-003400-19ab
---
## Goal
Ações propostas aparecem num banner acima do input com botões Apply/Discard; o rodapé avisa em todas as abas enquanto houver pendências.

## Spec Contract
- Source: `docs/superpowers/specs/2026-12-05-tui-ux-mockup-adaptation-design.md#3-assistant` e `#global-header-navegação-rodapé`
- Banner com borda warning substitui o painel "Proposed actions": título `N proposed orch.db action(s) pending confirmation:`; uma linha por ação (`+ create id: "title"`, `~ update id: field`), rolagem acima de 4 linhas; à direita `[A] Apply` success e `[D] Discard` danger, clicáveis.
- Nenhuma mutação no `orch.db` sem `A`.
- Rodapé global (`mod.rs`): enquanto houver pendências, lado direito fixo `N proposed action(s) — [A] Apply │ [D] Discard`. Fora do Assistant é só informativo: `A`/`D` mantêm o sentido local; clicar leva à aba Assistant.

## Start Here
- `src/tui/assistant.rs` — `pending_actions`, `apply_pending_actions`, render do preview
- `src/tui/mod.rs` — `render_footer`

## Invariants (Must Not Break)
- Restauração de pendências do histórico (testes `reopening_restores_*`, `discard_persists_outcome_*`).

## Out of Scope
- Mudar o formato das ações.

## Acceptance Criteria
- [ ] Banner com N linhas e botões que chamam apply/discard — teste.
- [ ] No Board com pendências, `D` não descarta (abre Delete) e o rodapé mostra o aviso — teste.
- [ ] Clique no aviso fora do Assistant troca para a aba Assistant — teste.

## Verification Gate
- Required: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`
- Unavailable: smoke visual em terminal real (fora do sandbox).

## Escalation Rule
- Pare e marque `status: needs_decision` (não adivinhe) se um contrato do Spec Contract conflitar com o código ou exigir trade-off não aprovado.

## Handoff
- Estado / bloqueio / worktree: (preencher só em falha ou `needs_decision`)
