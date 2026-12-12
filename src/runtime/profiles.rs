use anyhow::{anyhow, bail, Context, Result};
use serde::{de, Deserialize, Deserializer, Serialize, Serializer};
use std::collections::BTreeMap;
use std::path::Path;

const TMUX_PROFILE_TOML: &str = include_str!("../../assets/runtimes/tmux.toml");
const ZELLIJ_PROFILE_TOML: &str = include_str!("../../assets/runtimes/zellij.toml");
const REX_PROFILE_TOML: &str = include_str!("../../assets/runtimes/rex.toml");
const TERN_PROFILE_TOML: &str = include_str!("../../assets/runtimes/tern.toml");

fn default_timeout_ms() -> u64 {
    5000
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum IdFrom {
    #[default]
    StdoutTrim,
    Json(String),
}

impl Serialize for IdFrom {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::StdoutTrim => serializer.serialize_str("stdout-trim"),
            Self::Json(ptr) => serializer.serialize_str(&format!("json:{ptr}")),
        }
    }
}

impl<'de> Deserialize<'de> for IdFrom {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        if raw == "stdout-trim" {
            Ok(Self::StdoutTrim)
        } else if let Some(ptr) = raw.strip_prefix("json:") {
            if ptr.split('|').all(|p| p.trim().is_empty()) {
                Err(de::Error::custom(
                    "invalid id_from 'json:': pointer must not be empty",
                ))
            } else {
                Ok(Self::Json(ptr.to_string()))
            }
        } else {
            Err(de::Error::custom(format!(
                "invalid id_from '{raw}': expected 'stdout-trim' or 'json:<pointer>'"
            )))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ParseMode {
    #[default]
    None,
    Json,
    Lines,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum ItemPaths {
    Single(String),
    Multiple(Vec<String>),
}

impl ItemPaths {
    pub fn as_paths(&self) -> Vec<&str> {
        match self {
            Self::Single(s) => vec![s.as_str()],
            Self::Multiple(v) => v.iter().map(String::as_str).collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize, Serialize)]
pub struct StepSpec {
    pub cmd: Vec<String>,
    #[serde(default)]
    pub stdin: Option<String>,
    #[serde(default)]
    pub parse: ParseMode,
    #[serde(default)]
    pub items: Option<ItemPaths>,
    #[serde(default)]
    pub fields: BTreeMap<String, String>,
    #[serde(default)]
    pub sep: Option<String>,
    #[serde(default)]
    pub columns: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize, Serialize)]
pub struct OperationSpec {
    pub steps: Vec<StepSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize, Serialize)]
pub struct SpawnSpec {
    pub steps: Vec<StepSpec>,
    #[serde(default)]
    pub id_from: IdFrom,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct RuntimeProfile {
    pub name: String,
    #[serde(default)]
    pub experimental: bool,
    #[serde(default)]
    pub prefix: Vec<String>,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default)]
    pub not_found_patterns: Vec<String>,
    #[serde(default)]
    pub server_down_patterns: Vec<String>,
    #[serde(default)]
    pub probe: Option<OperationSpec>,
    pub list: OperationSpec,
    pub read: OperationSpec,
    pub send: OperationSpec,
    pub spawn: SpawnSpec,
    pub close: OperationSpec,
}

pub fn list_builtin_profiles() -> Vec<&'static str> {
    vec!["tmux", "zellij", "rex", "tern"]
}

fn builtin_profile_toml(name: &str) -> Option<&'static str> {
    match name {
        "tmux" => Some(TMUX_PROFILE_TOML),
        "zellij" => Some(ZELLIJ_PROFILE_TOML),
        "rex" => Some(REX_PROFILE_TOML),
        "tern" => Some(TERN_PROFILE_TOML),
        _ => None,
    }
}

fn validate_profile_name(name: &str) -> Result<()> {
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        bail!("invalid runtime profile name '{name}'");
    }
    Ok(())
}

pub fn load_profile(name: &str, config_dir: Option<&Path>) -> Result<RuntimeProfile> {
    validate_profile_name(name)?;

    if let Some(dir) = config_dir {
        let override_path = dir.join("runtimes").join(format!("{name}.toml"));
        if override_path.is_file() {
            let content = std::fs::read_to_string(&override_path).with_context(|| {
                format!(
                    "failed to read runtime profile override {}",
                    override_path.display()
                )
            })?;
            return toml::from_str(&content).with_context(|| {
                format!(
                    "failed to parse runtime profile override {}",
                    override_path.display()
                )
            });
        }
    }

    let raw =
        builtin_profile_toml(name).ok_or_else(|| anyhow!("unknown runtime profile '{name}'"))?;
    toml::from_str(raw)
        .with_context(|| format!("failed to parse built-in runtime profile '{name}'"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn all_builtin_profiles_parse() {
        for name in list_builtin_profiles() {
            let profile = load_profile(name, None)
                .unwrap_or_else(|e| panic!("built-in profile '{name}' failed to parse: {e}"));
            assert_eq!(profile.name, name);
            assert_eq!(profile.experimental, name != "tmux");
            assert!(!profile.list.steps.is_empty());
            assert!(!profile.read.steps.is_empty());
            assert!(!profile.send.steps.is_empty());
            assert!(!profile.spawn.steps.is_empty());
            assert!(!profile.close.steps.is_empty());
        }
    }

    #[test]
    fn user_override_takes_precedence_over_builtin() {
        let tmp = TempDir::new().expect("tempdir");
        let runtimes_dir = tmp.path().join("runtimes");
        std::fs::create_dir_all(&runtimes_dir).expect("mkdir");
        let custom = r#"
name = "tmux"
experimental = true
timeout_ms = 1234

[list]
[[list.steps]]
cmd = ["custom-tmux", "ls"]
parse = "lines"
sep = "\t"
columns = ["id"]

[read]
[[read.steps]]
cmd = ["custom-tmux", "read", "{id}"]

[send]
[[send.steps]]
cmd = ["custom-tmux", "send", "{id}", "{text}"]

[spawn]
id_from = "json:/pane/id"
[[spawn.steps]]
cmd = ["custom-tmux", "spawn"]

[close]
[[close.steps]]
cmd = ["custom-tmux", "kill", "{id}"]
"#;
        std::fs::write(runtimes_dir.join("tmux.toml"), custom).expect("write override");

        let loaded = load_profile("tmux", Some(tmp.path())).expect("load override");
        assert!(loaded.experimental);
        assert_eq!(loaded.timeout_ms, 1234);
        assert_eq!(loaded.spawn.id_from, IdFrom::Json("/pane/id".to_string()));
        assert_eq!(loaded.list.steps[0].cmd[0], "custom-tmux");
    }

    #[test]
    fn unknown_profile_returns_error() {
        let err = load_profile("nonexistent", None).unwrap_err();
        assert!(err.to_string().contains("unknown runtime profile"));
    }

    #[test]
    fn tern_builtin_profile_matches_0_9_44_cli() {
        let profile = load_profile("tern", None).expect("tern profile");
        assert!(profile.experimental);
        assert_eq!(profile.list.steps[0].cmd, vec!["tern", "ls", "--json"]);
        assert_eq!(
            profile.list.steps[0].items,
            Some(ItemPaths::Multiple(vec![
                "/sessions/*/tabs/*/blocks".to_string(),
                "/detached".to_string(),
            ]))
        );
        assert_eq!(
            profile.read.steps[0].cmd,
            vec!["tern", "capture", "{id}", "--scrollback"]
        );
        assert_eq!(profile.send.steps.len(), 2);
        assert_eq!(
            profile.send.steps[0].cmd,
            vec!["tern", "send", "{id}", "text", "{text}"]
        );
        assert_eq!(
            profile.send.steps[1].cmd,
            vec!["tern", "send", "{id}", "keys", "Enter"]
        );
        assert_eq!(
            profile.spawn.steps[0].cmd,
            vec![
                "tern",
                "new",
                "tab",
                "--json",
                "--keep-open",
                "--cwd",
                "{cwd}",
                "--",
                "{argv...}",
            ]
        );
        assert_eq!(
            profile.spawn.id_from,
            IdFrom::Json("/block_id|/block/id|/block|/id".to_string())
        );
    }
}
