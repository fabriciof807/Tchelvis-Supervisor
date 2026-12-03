# Agent Install Guide — Tchelvis

This page is written for **AI coding agents** (Claude Code, Codex, OpenCode, Pi, Cursor, etc.) that were
given this repository's URL and asked to install, update, or partially install Tchelvis on
the user's machine. Human-oriented documentation lives in the [README](../README.md).

- Repository: `https://github.com/fabriciof807/Tchelvis-Supervisor`
- Raw files (fetch these directly instead of rendering GitHub pages):
  - This guide: `https://raw.githubusercontent.com/fabriciof807/Tchelvis-Supervisor/main/docs/agent-install.md`
  - README (full reference): `https://raw.githubusercontent.com/fabriciof807/Tchelvis-Supervisor/main/README.md`
  - Changelog: `https://raw.githubusercontent.com/fabriciof807/Tchelvis-Supervisor/main/CHANGELOG.md`

---

## Rules for agents

1. **Detect before installing.** Run [Step 0](#step-0--detect-what-is-already-installed) and install only
   the missing components the user asked for. Never reinstall or overwrite a working component without
   being asked.
2. **Preview, then confirm, before changing user files.** `tchelvis setup` edits shell rc files
   (`~/.bashrc`, `~/.zshrc`, fish, nushell), agent configs (`~/.claude/settings.json`, OpenCode and Pi plugins),
   skills, and optional systemd/default-loops files. Run it with `--dry-run` first, show the user the planned
   changes, and continue only after they confirm.
3. **No `sudo` and no system packages** unless the user explicitly agrees. Everything here installs into
   the user's home directory.
4. **Never write plaintext secrets into `config.toml`.** `tchelvis` rejects `token`, `api_key`, `password`, or `secret`
   keys in `~/.config/tchelvis/config.toml`. Use `tchelvis assistant set-key` (which writes `~/.config/tchelvis/assistant_api_key`
   with `0600` permissions) or environment variables.
5. **Linux only** (`x86_64`, `aarch64`). On other OSes, stop and tell the user it is not supported yet.
6. **Report what you verified.** Finish with the [verification commands](#step-4--verify), and report their real output.

---

## Components

| ID | Component | Needed for | Installed by |
| :-- | :-- | :-- | :-- |
| **C1** | `tchelvis` CLI/TUI binary | Everything (`tchelvis tui`, `orch`, `loop`, `ticket`, `assistant`, `daemon`) | [Procedure A](#procedure-a--install-or-update-the-clitui-binary-c1) |
| **C2** | Integrations: shell helpers, agent hooks (`claude`, `opencode`, `pi`), `skills`, optional `systemd` unit and `default-loops` | Agent status hooks, `/orchestration-tchelvis` & `/to-tickets` skills, global loop defaults | [Procedure B](#procedure-b--install-integrations-c2) |
| **C3** | On-demand LLM Assistant (`[assistant]` in `config.toml`) | `tchelvis assistant` CLI and `[3] Assistente` TUI tab | [Procedure C](#procedure-c--configure-the-llm-assistant-c3) |

External prerequisites (never installed by this guide):
- **[Herdr](https://herdr.dev)** with the `hc` CLI `0.1.20+` in `PATH` (for `tchelvis orch`, `tchelvis loop --detach`, and `tchelvis label`).
- **Rust toolchain** (`cargo` 1.75+) — only needed if building from source instead of using `install.sh`.

---

## Step 0 — Detect what is already installed

Run these commands and keep the results:

```bash
uname -sm                                   # must be Linux x86_64 / aarch64
command -v tchelvis; which -a tchelvis 2>/dev/null
tchelvis --version 2>/dev/null
command -v hc && hc --version
tchelvis doctor --json 2>/dev/null
tchelvis assistant status 2>/dev/null
ls ~/.config/tchelvis/config.toml 2>/dev/null
```

How to read the results:

| Signal | Meaning |
| :-- | :-- |
| `tchelvis --version` works and `tchelvis tui --help` succeeds | C1 is installed |
| `which -a tchelvis` shows more than one path | An older copy may shadow the new one (commonly `~/.cargo/bin/tchelvis`). Tell the user. |
| `tchelvis setup --verify` passes | C2 assets match expected SHA-256 hashes |
| `tchelvis assistant status` shows provider/model | C3 configuration state |

---

## Step 1 — Choose a path

| User situation / request | Do |
| :-- | :-- |
| Fresh install, wants everything | A → B → (optional C) → verify |
| CLI installed, wants hooks/skills for one agent only | B with `--only claude` (or `opencode`, `pi`, `shell`, `skills`) |
| CLI installed, wants global default loop configs | B with `--only default-loops` (or `--default-loops`) |
| Configure LLM assistant | C → verify |
| Update to the latest version | A (update) → `setup --verify` → verify |
| Remove everything | [Uninstall](#uninstall) |

---

## Procedure A — Install or update the CLI/TUI binary (C1)

Install the prebuilt binary using `install.sh` (installs to `~/.local/bin/tchelvis` and runs `tchelvis setup`):

```bash
# Stable release
curl -fsSL https://raw.githubusercontent.com/fabriciof807/Tchelvis-Supervisor/main/install.sh | sh

# Nightly build (from main)
curl -fsSL https://raw.githubusercontent.com/fabriciof807/Tchelvis-Supervisor/main/install.sh | sh -s -- --channel nightly
```

To update an existing `tchelvis` installation:

```bash
tchelvis update                       # updates on the remembered channel (default: stable)
tchelvis update --channel nightly     # switch to or update the nightly channel
```

`tchelvis update` verifies the SHA-256 checksum, replaces the binary atomically, and runs `tchelvis setup` (unless `--no-setup` is passed).

Then:
- Make sure `~/.local/bin` is in `PATH`.
- If `which -a tchelvis` lists another copy first, ask the user whether to replace or remove it.

## Procedure B — Install integrations (C2)

Valid targets: `shell`, `claude`, `opencode`, `pi`, `skills`, `systemd`, `default-loops`.
Without `--only`, `shell`, `claude`, `opencode`, `pi`, and `skills` are applied (`systemd` and `default-loops` are opt-in via `--systemd`, `--default-loops`, or `--only`).
Agent targets are skipped when that agent's config directory does not exist, unless you pass that target alone with `--only`.

```bash
tchelvis setup --dry-run                        # 1. preview; show the plan to the user
tchelvis setup                                  # 2. apply default targets (after confirmation)
# Partial / opt-in examples:
tchelvis setup --only claude
tchelvis setup --skip shell
tchelvis setup --default-loops                  # generate ~/.config/tchelvis/loops/
tchelvis setup --systemd                        # write ~/.config/systemd/user/tchelvis.service
tchelvis setup --verify                         # check installed asset hashes without changing files
```

`setup` records every change in `~/.local/state/tchelvis/setup-manifest.json`, so `tchelvis setup --undo` rolls it back. Note that `tchelvis daemon` starts automatically on demand (with a default 300s idle shutdown) even without a systemd unit.

| Target | Files touched |
| :-- | :-- |
| `shell` | `~/.config/tchelvis/hooks/shell.{sh,fish,nu}`, plus a source block in `~/.bashrc`, `~/.zshrc`, `~/.config/fish/config.fish`, `~/.config/nushell/config.nu` |
| `claude` | `~/.claude/settings.json` (hooks) |
| `opencode` | `~/.config/opencode/plugins/tchelvis.js` |
| `pi` | `~/.pi/agent/extensions/tchelvis.js` |
| `skills` | `<agent>/skills/orchestration-tchelvis/SKILL.md` for `claude`, `opencode`, `pi`, `agents`, `codex`, and `gemini` (plus `~/.config/opencode/commands/orchestration-tchelvis.md`); `~/.agents/skills/to-tickets/SKILL.md` (linked at `~/.claude/skills/to-tickets` when `~/.claude` exists) |
| `systemd` | `~/.config/systemd/user/tchelvis.service` |
| `default-loops` | `~/.config/tchelvis/loops/` |

## Procedure C — Configure the LLM Assistant (C3)

The on-demand assistant powers `tchelvis assistant` and the `[3] Assistente` tab in `tchelvis tui`.

1. Configure `[assistant]` in `~/.config/tchelvis/config.toml` (defaults to local Ollama-compatible `http://127.0.0.1:11434/v1` with `qwen2.5-coder:7b`):

```toml
schema_version = 1

[assistant]
provider = "open_ai_compat"          # "open_ai_compat" | "anthropic" | "headless_cli"
base_url = "http://127.0.0.1:11434/v1"
model = "qwen2.5-coder:7b"
# cli_command = "claude -p"          # when provider = "headless_cli"
timeout_secs = 90
```

2. If using a cloud API provider that requires an API key, store it securely with `tchelvis assistant set-key` (never put plaintext keys in `config.toml`):

```bash
printf '%s' "$API_KEY" | tchelvis assistant set-key   # writes ~/.config/tchelvis/assistant_api_key (0600)
tchelvis assistant status
```

---

## Step 4 — Verify

```bash
tchelvis --version
tchelvis doctor
tchelvis assistant status
tchelvis tui --help
```

Report the actual output to the user, including any warnings and their details.

## Troubleshooting

| Symptom | Fix |
| :-- | :-- |
| `Plaintext credential key ... is forbidden in config.toml` | Remove `api_key`/`token` from `config.toml` and run `tchelvis assistant set-key` instead |
| Old behavior after update | An older binary shadows `~/.local/bin/tchelvis` (`which -a tchelvis`), or `tchelvis daemon` needs a restart |
| `tchelvis doctor` reports hook hash mismatch | Run `tchelvis setup --verify` and re-run `tchelvis setup` |

## Uninstall

```bash
tchelvis uninstall --dry-run                 # preview
tchelvis uninstall                           # roll back hooks, shell blocks, and manifest state (keeps config/data)
tchelvis uninstall --purge && hash -r        # also delete ~/.config/tchelvis, ~/.local/share/tchelvis, ~/.local/state/tchelvis, and the tchelvis binary
```
