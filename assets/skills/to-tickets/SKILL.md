---
name: to-tickets
description: Break an approved spec into lean, self-contained implementation tickets with explicit file ownership, invariants, dependencies, and CLI verification gates for deterministic worker -> gate -> reviewer loops.
---

# Spec to Tickets (Lean & Loop-Ready)

Turn an approved spec (file path or conversation) into minimal, self-contained tickets in the language of the spec. Use short, active-voice sentences, exact paths/symbols, and zero filler prose.

## 1. When NOT to use

If the change fits one clean session or one worker loop (1–3 tightly coupled files with one verification command), say tickets are unnecessary and stop.

## 2. Spec-first read

Read the full spec first, then perform targeted spot-checks on disk only:
- Confirm mentioned paths exist (or note new files to create).
- Check shared hotspots (`Cargo.toml`, `mod.rs`, `index.ts`, `go.mod`, `package.json`, `project.godot`, `AndroidManifest.xml`, lockfiles) that could create merge conflicts.
- Verify that every command placed in `Verification` actually exists.

## 3. Open decisions

If the spec leaves an open decision (behavior, naming, interface, scope, or error handling), ask the user and wait. Never invent answers.

## 4. Slicing rules

Divide work into vertical, verifiable slices. Each ticket MUST:
- Deliver something you can demo or verify on its own.
- Fit one clean session without design guesswork.
- List ONLY the exact `files` it creates or modifies.

If builds or tests leave generated files the project does not ignore, Ticket `01` adds the ignore rules and dependent tickets reference it in `blocked_by`. Put preparatory contracts first; for broad changes use **expand -> migrate in batches -> contract**.

## 5. Dependency rules (`blocked_by`)

Use `blocked_by` strictly for real ordering or conflict prevention:
- **Shared-file rule:** If two tickets touch the same file (including lockfiles, `Cargo.toml`, `mod.rs`, `go.mod`, `package.json`, `project.godot`, `AndroidManifest.xml`), serialize them with `blocked_by`.
- **When in doubt:** Add the dependency instead of risking parallel worktree conflicts.

## 6. Integration ticket

- **3+ tickets OR any parallel wave:** Add a final `integration` ticket blocked by every earlier leaf ticket. It runs the full suite and fixes cross-slice breaks; its `files` are the union of every other ticket's `files`.
- **2 sequential tickets:** Skip the extra integration ticket and put the full-suite command in Ticket `02`.

## 7. Review and approve

Before writing files, show:
1. A compact table: `id`, `title`, `blocked_by`, `files`, and what it demos.
2. What in the spec has no ticket (or confirm 100% coverage).

Ask the user to approve before writing files.

## 8. Write & sync

Choose the target directory:
- `.loops/tickets/<feature>/NN-<slug>.md` if `.loops/` exists in the project.
- `.tickets/<feature>/NN-<slug>.md` otherwise.

If that directory already contains tickets, ask first and never overwrite. Write one file per ticket using the template below, run `tchelvis ticket sync` to index into `orch.db`, and print a summary table: `id`, `title`, `blocked_by`, `files`.

## 9. Ticket template

Keep frontmatter keys exact. Every acceptance criterion must fail before work starts and name the exact command or observation that proves it.

```markdown
---
id: "01"
title: Short imperative title
status: ready          # backlog | ready | running | needs_decision | merged | done | failed | cancelled
blocked_by: []
files: [src/a.rs, tests/a.rs]
workflow:              # optional loop (e.g. worker-reviewer | worker-reviewer-critic)
gate_cmds: []          # optional targeted gate commands injected into loop gate stage
domain: []             # optional domain skills (e.g. [godot-shaders]) loaded on demand
run_id:                # filled by the coordinator
---
## Goal
What starts working and how to demo it.

## From the spec
Copied spec excerpt and source (the runner may not have the spec file).

## Start here
Files and contracts to inspect. If a file moved, the contract wins.

## Out of scope
What this ticket must not change.

## Acceptance criteria
- [ ] Criterion that fails before work — proven by `<command or observation>`.

## Verification
`<command>`
```
