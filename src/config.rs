use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub const CONFIG_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantProvider {
    #[default]
    OpenAiCompat,
    Anthropic,
    HeadlessCli,
}

impl AssistantProvider {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::OpenAiCompat => "open_ai_compat",
            Self::Anthropic => "anthropic",
            Self::HeadlessCli => "headless_cli",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssistantConfig {
    #[serde(default)]
    pub provider: AssistantProvider,
    #[serde(default = "default_assistant_base_url")]
    pub base_url: String,
    #[serde(default = "default_assistant_model")]
    pub model: String,
    #[serde(default)]
    pub cli_command: Option<String>,
    #[serde(default = "default_assistant_timeout_secs")]
    pub timeout_secs: u64,
}

fn default_assistant_base_url() -> String {
    "http://127.0.0.1:11434/v1".to_string()
}

fn default_assistant_model() -> String {
    "qwen2.5-coder:7b".to_string()
}

fn default_assistant_timeout_secs() -> u64 {
    90
}

impl Default for AssistantConfig {
    fn default() -> Self {
        Self {
            provider: AssistantProvider::default(),
            base_url: default_assistant_base_url(),
            model: default_assistant_model(),
            cli_command: None,
            timeout_secs: default_assistant_timeout_secs(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusShimMode {
    #[default]
    Auto,
    Always,
    Never,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeConfig {
    #[serde(default)]
    pub backend: Option<String>,
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default = "default_runtime_poll_interval_ms")]
    pub poll_interval_ms: u64,
    #[serde(default)]
    pub status_shim: StatusShimMode,
}

fn default_runtime_poll_interval_ms() -> u64 {
    1000
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            backend: None,
            profile: None,
            poll_interval_ms: default_runtime_poll_interval_ms(),
            status_shim: StatusShimMode::default(),
        }
    }
}

/// A repository to always show as a board tab (`[[projects]]` in config.toml).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectConfig {
    pub path: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CockpitConfig {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub theme: Option<String>,
    #[serde(default)]
    pub assistant: AssistantConfig,
    #[serde(default)]
    pub runtime: RuntimeConfig,
    #[serde(default)]
    pub projects: Vec<ProjectConfig>,
}

fn default_schema_version() -> u32 {
    CONFIG_SCHEMA_VERSION
}

impl Default for CockpitConfig {
    fn default() -> Self {
        Self {
            schema_version: CONFIG_SCHEMA_VERSION,
            theme: None,
            assistant: AssistantConfig::default(),
            runtime: RuntimeConfig::default(),
            projects: Vec::new(),
        }
    }
}

pub fn default_config_toml_template() -> &'static str {
    r#"# Tchelvis configuration (defaults)
schema_version = 1
# theme = "default" # "default" | "kanagawa" | "gruvbox" | "custom"

[assistant]
provider = "open_ai_compat" # "open_ai_compat" | "anthropic" | "headless_cli"
base_url = "http://127.0.0.1:11434/v1"
model = "qwen2.5-coder:7b"
# cli_command = "claude -p" # used when provider = "headless_cli"
timeout_secs = 90

# Extra repositories to show as board tabs (besides the ones already in orch.db):
# [[projects]]
# path = "/home/you/projects/my-repo"
"#
}

#[derive(Debug, Clone)]
pub struct CockpitPaths {
    pub home_dir: PathBuf,
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub state_dir: PathBuf,
    pub runtime_dir: PathBuf,
}

impl CockpitPaths {
    pub fn resolve() -> Result<Self> {
        let home_dir = std::env::var_os("HOME")
            .map(PathBuf::from)
            .context("HOME environment variable is not set")?;
        Self::resolve_from_env(&home_dir)
    }

    pub fn resolve_from_env(home_dir: &Path) -> Result<Self> {
        let config_base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir.join(".config"));
        let data_base = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir.join(".local/share"));
        let state_base = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir.join(".local/state"));

        let config_dir = config_base.join("tchelvis");
        let data_dir = data_base.join("tchelvis");
        let state_dir = state_base.join("tchelvis");

        let runtime_dir = match std::env::var_os("XDG_RUNTIME_DIR") {
            Some(rt) if !rt.is_empty() => PathBuf::from(rt).join("tchelvis"),
            _ => state_dir.join("run"),
        };

        Ok(Self {
            home_dir: home_dir.to_path_buf(),
            config_dir,
            data_dir,
            state_dir,
            runtime_dir,
        })
    }

    pub fn ensure_dirs(&self) -> Result<()> {
        fs::create_dir_all(&self.config_dir)?;
        fs::create_dir_all(&self.data_dir)?;
        fs::create_dir_all(&self.state_dir)?;
        fs::create_dir_all(&self.runtime_dir)?;
        fs::set_permissions(&self.runtime_dir, fs::Permissions::from_mode(0o700))?;

        let meta = fs::metadata(&self.runtime_dir)?;
        let euid = unsafe { libc::geteuid() };
        if meta.uid() != euid {
            bail!(
                "Runtime directory {} is not owned by current UID {}",
                self.runtime_dir.display(),
                euid
            );
        }
        Ok(())
    }

    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    pub fn theme_file(&self) -> PathBuf {
        self.config_dir.join("theme.toml")
    }

    pub fn hooks_dir(&self) -> PathBuf {
        self.config_dir.join("hooks")
    }

    pub fn orch_db_file(&self) -> PathBuf {
        self.data_dir.join("orch.db")
    }

    pub fn log_file(&self) -> PathBuf {
        self.state_dir.join("tchelvis.log")
    }

    pub fn setup_manifest_file(&self) -> PathBuf {
        self.state_dir.join("setup-manifest.json")
    }

    pub fn socket_file(&self) -> PathBuf {
        let candidate = self.runtime_dir.join("tchelvis.sock");
        if candidate.as_os_str().len() <= 100 {
            return candidate;
        }
        let short_candidate = self.home_dir.join("tchelvis.sock");
        if short_candidate.as_os_str().len() <= 100 {
            return short_candidate;
        }
        let euid = unsafe { libc::geteuid() };
        PathBuf::from(format!("/tmp/tchelvis-{euid}-{}.sock", std::process::id()))
    }

    pub fn lock_file(&self) -> PathBuf {
        self.runtime_dir.join("daemon.lock")
    }
}

impl CockpitConfig {
    pub fn load_or_default(paths: &CockpitPaths) -> Result<Self> {
        let cfg_path = paths.config_file();
        if !cfg_path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(&cfg_path)
            .with_context(|| format!("failed reading {}", cfg_path.display()))?;
        Self::parse_and_validate(&raw)
    }

    pub fn parse_and_validate(raw: &str) -> Result<Self> {
        let val: toml::Value = toml::from_str(raw).context("invalid TOML in config.toml")?;
        Self::reject_plaintext_secrets(&val, "")?;
        let cfg: CockpitConfig =
            toml::from_str(raw).context("failed deserializing CockpitConfig")?;
        if cfg.schema_version > CONFIG_SCHEMA_VERSION {
            tracing::warn!(
                found = cfg.schema_version,
                supported = CONFIG_SCHEMA_VERSION,
                "config.toml has a newer schema_version; proceeding with compatible fields"
            );
        }
        Ok(cfg)
    }

    fn reject_plaintext_secrets(val: &toml::Value, path: &str) -> Result<()> {
        if let Some(table) = val.as_table() {
            for (k, v) in table {
                let lower = k.to_ascii_lowercase();
                let key_path = if path.is_empty() {
                    k.clone()
                } else {
                    format!("{path}.{k}")
                };
                if matches!(
                    lower.as_str(),
                    "token" | "api_key" | "apikey" | "password" | "secret" | "client_secret"
                ) {
                    bail!(
                        "Plaintext credential key '{}' is forbidden in config.toml; use environment variables or secret_command instead",
                        key_path
                    );
                }
                Self::reject_plaintext_secrets(v, &key_path)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rejects_plaintext_token_in_config_toml() {
        let bad = r#"
            schema_version = 1
            [assistant]
            token = "secret-value"
        "#;
        let err = CockpitConfig::parse_and_validate(bad).unwrap_err();
        assert!(err.to_string().contains("Plaintext credential key"));
    }

    #[test]
    fn test_accepts_valid_config_and_unknown_fields() {
        let ok = r#"
            schema_version = 2
            future_flag = true
        "#;
        let cfg = CockpitConfig::parse_and_validate(ok).unwrap();
        assert_eq!(cfg.schema_version, 2);
    }

    #[test]
    fn test_runtime_dir_0700_permissions() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = CockpitPaths {
            home_dir: tmp.path().to_path_buf(),
            config_dir: tmp.path().join("config"),
            data_dir: tmp.path().join("data"),
            state_dir: tmp.path().join("state"),
            runtime_dir: tmp.path().join("state/run"),
        };
        paths.ensure_dirs().unwrap();
        let mode = fs::metadata(&paths.runtime_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700);
    }

    #[test]
    fn default_config_toml_template_parses_to_defaults() {
        let cfg = CockpitConfig::parse_and_validate(default_config_toml_template()).unwrap();
        let def = CockpitConfig::default();
        assert_eq!(cfg.schema_version, def.schema_version);
        assert_eq!(cfg.theme, def.theme);
        assert_eq!(cfg.assistant, def.assistant);
        assert_eq!(cfg.projects, def.projects);
    }

    #[test]
    fn projects_section_is_optional_and_parses_when_present() {
        let none = CockpitConfig::parse_and_validate("schema_version = 1\n").unwrap();
        assert!(none.projects.is_empty());
        let some = CockpitConfig::parse_and_validate(
            "[[projects]]\npath = \"/a/b\"\n[[projects]]\npath = \"/c\"\n",
        )
        .unwrap();
        assert_eq!(
            some.projects,
            vec![
                ProjectConfig {
                    path: PathBuf::from("/a/b")
                },
                ProjectConfig {
                    path: PathBuf::from("/c")
                }
            ]
        );
    }
}
