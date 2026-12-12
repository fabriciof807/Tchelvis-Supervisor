use crate::assets::{asset_sha256, CLAUDE_HOOK_SH, SHELL_SH};
use crate::config::{CockpitConfig, CockpitPaths};
use crate::logging::redact_secrets;
use crate::orch::preamble::{
    orchestration_opencode_command_markdown, orchestration_skill_file_markdown, ORCH_SKILL_NAME,
};
use crate::runtime::select::select_runtime;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorCheck {
    pub name: String,
    pub status: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorReport {
    pub overall_status: String,
    pub tchelvis_version: String,
    pub checks: Vec<DoctorCheck>,
}

pub async fn run_doctor(
    cfg: &CockpitConfig,
    paths: &CockpitPaths,
    bundle_out: Option<&Path>,
) -> Result<DoctorReport> {
    let mut checks = Vec::new();
    let mut has_fail = false;

    // 1. Check multiplexer runtime, profile, experimental flag, and capabilities matrix
    match select_runtime(cfg, paths).await {
        Ok(selected) => {
            let caps = selected.capabilities;
            let cap_mode = |native: bool| if native { "native" } else { "emulated" };
            let profile_desc = selected.profile.as_deref().unwrap_or("-");
            let caps_detail = format!(
                "backend={}, profile={}, experimental={}, labels={}, status={}, events={}, guarded_send={}, parent={}",
                selected.backend,
                profile_desc,
                selected.experimental,
                cap_mode(caps.native_labels),
                cap_mode(caps.native_status),
                cap_mode(caps.native_events),
                cap_mode(caps.native_guarded_send),
                cap_mode(caps.native_parent),
            );
            checks.push(DoctorCheck {
                name: "runtime_caps".into(),
                status: if selected.experimental {
                    "warn".into()
                } else {
                    "ok".into()
                },
                detail: caps_detail,
            });

            match selected.mux.probe().await {
                Ok(info) => {
                    let list_ok = selected.mux.list().await.is_ok();
                    checks.push(DoctorCheck {
                        name: "runtime".into(),
                        status: if list_ok { "ok".into() } else { "warn".into() },
                        detail: format!(
                            "{} {} (list_ok={list_ok}, experimental={})",
                            info.backend, info.version, info.experimental
                        ),
                    });
                }
                Err(e) => {
                    has_fail = true;
                    checks.push(DoctorCheck {
                        name: "runtime".into(),
                        status: "fail".into(),
                        detail: format!("{} not reachable: {e}", selected.mux.backend_name()),
                    });
                }
            }
        }
        Err(e) => {
            has_fail = true;
            checks.push(DoctorCheck {
                name: "runtime".into(),
                status: "fail".into(),
                detail: format!("runtime selection failed: {e}"),
            });
        }
    }

    // 2. Check hooks integrity
    let hooks_dir = paths.hooks_dir();
    let claude_hook = hooks_dir.join("claude-hook.sh");
    let shell_hook = hooks_dir.join("shell.sh");
    if claude_hook.exists() && shell_hook.exists() {
        let c_ok = fs::read_to_string(&claude_hook)
            .map(|s| asset_sha256(&s) == asset_sha256(CLAUDE_HOOK_SH))
            .unwrap_or(false);
        let s_ok = fs::read_to_string(&shell_hook)
            .map(|s| asset_sha256(&s) == asset_sha256(SHELL_SH))
            .unwrap_or(false);
        checks.push(DoctorCheck {
            name: "hooks".into(),
            status: if c_ok && s_ok {
                "ok".into()
            } else {
                "warn".into()
            },
            detail: format!("claude_hook_match={c_ok}, shell_hook_match={s_ok}"),
        });
    } else {
        checks.push(DoctorCheck {
            name: "hooks".into(),
            status: "not_installed".into(),
            detail: "Run `tchelvis setup` to install hook scripts".into(),
        });
    }

    // 2b. Check smoke gate display capabilities (`[[gate.smoke]] display = "virtual"`).
    {
        let caps = crate::loops::smoke::DisplayCapabilities::detect();
        let (available, detail) = caps.diagnose();
        checks.push(DoctorCheck {
            name: "smoke_display".into(),
            status: if available {
                "ok".into()
            } else {
                "warn".into()
            },
            detail,
        });
    }

    // 3. Check Orchestration SQLite store (`orch.db`) & runtime directory
    let _ = paths.ensure_dirs();
    match crate::orch::store::OrchStore::open(&paths.orch_db_file()) {
        Ok(_) => {
            let sock_exists = paths.socket_file().exists();
            checks.push(DoctorCheck {
                name: "orch_db".into(),
                status: "ok".into(),
                detail: format!(
                    "SQLite WAL ready at {}; socket_present={sock_exists}; log={}",
                    paths.orch_db_file().display(),
                    paths.log_file().display()
                ),
            });
        }
        Err(e) => {
            has_fail = true;
            checks.push(DoctorCheck {
                name: "orch_db".into(),
                status: "fail".into(),
                detail: format!("SQLite error: {e}"),
            });
        }
    }

    // 4c. Check /orchestration-tchelvis agent skill installations
    let skill_md = orchestration_skill_file_markdown();
    let skill_command_md = orchestration_opencode_command_markdown();
    let skill_targets: [(PathBuf, &str); 7] = [
        (
            paths
                .home_dir
                .join(format!(".claude/skills/{ORCH_SKILL_NAME}/SKILL.md")),
            skill_md.as_str(),
        ),
        (
            paths.home_dir.join(format!(
                ".config/opencode/skills/{ORCH_SKILL_NAME}/SKILL.md"
            )),
            skill_md.as_str(),
        ),
        (
            paths
                .home_dir
                .join(format!(".config/opencode/commands/{ORCH_SKILL_NAME}.md")),
            skill_command_md.as_str(),
        ),
        (
            paths
                .home_dir
                .join(format!(".pi/agent/skills/{ORCH_SKILL_NAME}/SKILL.md")),
            skill_md.as_str(),
        ),
        (
            paths
                .home_dir
                .join(format!(".agents/skills/{ORCH_SKILL_NAME}/SKILL.md")),
            skill_md.as_str(),
        ),
        (
            paths
                .home_dir
                .join(format!(".codex/skills/{ORCH_SKILL_NAME}/SKILL.md")),
            skill_md.as_str(),
        ),
        (
            paths
                .home_dir
                .join(format!(".gemini/skills/{ORCH_SKILL_NAME}/SKILL.md")),
            skill_md.as_str(),
        ),
    ];
    let mut skill_installed = 0usize;
    let mut skill_matched = 0usize;
    for (path, expected) in skill_targets {
        if path.exists() {
            skill_installed += 1;
            let matches = fs::read_to_string(&path)
                .map(|s| asset_sha256(&s) == asset_sha256(expected))
                .unwrap_or(false);
            if matches {
                skill_matched += 1;
            }
        }
    }
    if skill_installed == 0 {
        checks.push(DoctorCheck {
            name: "orch_skill".into(),
            status: "not_installed".into(),
            detail: format!("Run `tchelvis setup --only skills` to install /{ORCH_SKILL_NAME}"),
        });
    } else {
        checks.push(DoctorCheck {
            name: "orch_skill".into(),
            status: if skill_matched == skill_installed {
                "ok".into()
            } else {
                "warn".into()
            },
            detail: if skill_matched == skill_installed {
                format!(
                    "{skill_matched}/{skill_installed} installed /{ORCH_SKILL_NAME} skill files up to date"
                )
            } else {
                format!(
                    "{skill_matched}/{skill_installed} /{ORCH_SKILL_NAME} skill files match; run `tchelvis setup --only skills`"
                )
            },
        });
    }

    let report = DoctorReport {
        overall_status: if has_fail {
            "degraded".into()
        } else {
            "ok".into()
        },
        tchelvis_version: env!("CARGO_PKG_VERSION").to_string(),
        checks,
    };

    if let Some(out_path) = bundle_out {
        let raw_json = serde_json::to_string_pretty(&report)?;
        let redacted = redact_secrets(&raw_json);
        if let Some(parent) = out_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        fs::write(out_path, redacted + "\n")?;
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setup::{run_setup, SetupOptions};

    #[tokio::test]
    async fn doctor_reports_smoke_display_capabilities() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let paths = CockpitPaths {
            home_dir: home.to_path_buf(),
            config_dir: home.join(".config/tchelvis"),
            data_dir: home.join(".local/share/tchelvis"),
            state_dir: home.join(".local/state/tchelvis"),
            runtime_dir: home.join(".local/state/tchelvis/run"),
        };
        paths.ensure_dirs().unwrap();
        let cfg = CockpitConfig::default();
        let report = run_doctor(&cfg, &paths, None).await.unwrap();
        let check = report
            .checks
            .iter()
            .find(|c| c.name == "smoke_display")
            .expect("smoke_display check present");
        assert!(matches!(check.status.as_str(), "ok" | "warn"));
        assert!(
            check.detail.contains("Xvfb") || check.detail.contains("xvfb"),
            "{}",
            check.detail
        );
    }

    #[tokio::test]
    async fn doctor_reports_orch_skill_install_state() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let paths = CockpitPaths {
            home_dir: home.to_path_buf(),
            config_dir: home.join(".config/tchelvis"),
            data_dir: home.join(".local/share/tchelvis"),
            state_dir: home.join(".local/state/tchelvis"),
            runtime_dir: home.join(".local/state/tchelvis/run"),
        };
        paths.ensure_dirs().unwrap();
        let cfg = CockpitConfig::default();

        let opts = SetupOptions {
            only: Some("skills".into()),
            ..Default::default()
        };
        run_setup(&paths, &opts).unwrap();

        let report = run_doctor(&cfg, &paths, None).await.unwrap();
        let orch_skill = report
            .checks
            .iter()
            .find(|c| c.name == "orch_skill")
            .expect("orch_skill check present");
        assert_eq!(orch_skill.status, "ok");
        assert_eq!(
            orch_skill.detail,
            "1/1 installed /orchestration-tchelvis skill files up to date"
        );

        fs::write(
            home.join(".agents/skills/orchestration-tchelvis/SKILL.md"),
            "stale",
        )
        .unwrap();

        let report = run_doctor(&cfg, &paths, None).await.unwrap();
        let orch_skill = report
            .checks
            .iter()
            .find(|c| c.name == "orch_skill")
            .expect("orch_skill check present");
        assert_eq!(orch_skill.status, "warn");
        assert_eq!(
            orch_skill.detail,
            "0/1 /orchestration-tchelvis skill files match; run `tchelvis setup --only skills`"
        );
    }
}
