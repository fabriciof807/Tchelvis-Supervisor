---
id: t-925912
title: histórico durável do chat do assistente
status: backlog
blocked_by: [t-122161]
files: ["src/orch/store.rs", "src/assistant/history.rs", "src/assistant/mod.rs", "src/assistant/context.rs", "src/tui/assistant.rs", "src/tui/mod.rs", "README.md", "ROADMAP.md", "CHANGELOG.md", "docs/DECISIONS.md"]
workflow: planner-worker-reviewer
gate_cmds: ["cargo fmt --check", "cargo clippy --all-targets -- -D warnings", "cargo test"]
run_id:
---
## Goal
O histórico das conversas do assistente (`[3] Assistente`) sobrevive ao fechar o TUI e pode ser retomado.

## Problem
O histórico existe só em memória (M15 Fase A). Fechar o TUI ou reiniciar apaga a conversa. A Fase B do M15 no ROADMAP já prevê histórico durável.

## Decision (usuário, 2026-12-05)
Persistência em Rust com SQLite/JSONL. Sem Pi Durable, sem Node/Bun.

## What needs to be done
- Histórico único e geral, limitado a 1000 mensagens: ao entrar uma nova, a mais antiga é excluída (FIFO).
- Persistir papel, texto, horário, ações propostas e desfecho; retomar a conversa ao abrir o TUI.
- Persistir tudo o que entra em `self.messages` (inclui `/plan` e summarize); não persistir o `tchelvis assistant ask` da CLI.
- `repo_root` gravado só como metadado; ações pendentes só são restauradas no mesmo repo (a mais recente pendente; anteriores viram `discarded`).
- `c` limpa também o histórico guardado.
- Prompt ao LLM continua limitado (`window_history`).
- Sessões, seletor `H`, retenção 50/90 dias e checagem 0600 (aqui só documentada) ficam no ticket t-250541 (adiado).

## Spec
docs/superpowers/specs/2026-12-05-assistant-durable-history-design.md

## Acceptance
- Reabrir o TUI mostra a conversa anterior; nunca mais de 1000 mensagens guardadas.
- Arquivo/tabela corrompido: erro explícito, conversa nova, sem derrubar o TUI.
- Testes determinísticos, sem rede.
