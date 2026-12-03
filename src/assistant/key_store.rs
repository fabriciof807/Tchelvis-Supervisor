use crate::config::CockpitPaths;
use anyhow::{bail, Context, Result};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Extracts the lowercase hostname from a base URL (scheme, userinfo, port and path removed).
fn hostname_of(host: &str) -> String {
    let lower = host.trim().to_ascii_lowercase();
    let rest = lower.split_once("://").map(|(_, r)| r).unwrap_or(&lower);
    let authority = rest.split(['/', '\\', '?', '#']).next().unwrap_or("");
    let without_user = authority.rsplit('@').next().unwrap_or("");
    without_user.split(':').next().unwrap_or("").to_string()
}

/// Provider key env var for a host. Matches the hostname exactly or as a subdomain, so a
/// provider key is never sent to a look-alike host (`openai.com.example.io`).
pub fn provider_env_for_host(host: &str) -> Option<&'static str> {
    const PROVIDERS: [(&str, &str); 5] = [
        ("openai.com", "OPENAI_API_KEY"),
        ("anthropic.com", "ANTHROPIC_API_KEY"),
        ("openrouter.ai", "OPENROUTER_API_KEY"),
        ("deepseek.com", "DEEPSEEK_API_KEY"),
        ("opencode.ai", "OPENCODE_API_KEY"),
    ];
    let name = hostname_of(host);
    PROVIDERS
        .iter()
        .find(|(domain, _)| name == *domain || name.ends_with(&format!(".{domain}")))
        .map(|(_, env)| *env)
}

fn non_blank(val: Option<String>) -> Option<String> {
    val.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

pub fn resolve_primary_key(
    host: &str,
    key_file: Option<String>,
    get: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    non_blank(get("TCHELVIS_LLM_API_KEY"))
        .or_else(|| non_blank(key_file))
        .or_else(|| provider_env_for_host(host).and_then(|env_key| non_blank(get(env_key))))
}

pub fn assistant_key_path(paths: &CockpitPaths) -> PathBuf {
    paths.config_dir.join("assistant_api_key")
}

pub fn read_key_file(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    non_blank(Some(raw))
}

pub fn write_key_file(path: &Path, key: &str) -> Result<()> {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        bail!("Assistant API key cannot be empty");
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create directory {}", parent.display()))?;
    }
    let tmp = PathBuf::from(format!("{}.tmp.{}", path.display(), std::process::id()));
    let _ = fs::remove_file(&tmp);
    {
        let mut f = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)
            .with_context(|| format!("Failed to create temp key file {}", tmp.display()))?;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
        f.write_all(trimmed.as_bytes())?;
        f.write_all(b"\n")?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)
        .with_context(|| format!("Failed to install key file {}", path.display()))?;
    Ok(())
}

pub fn redact_key(text: &str, key: &str) -> String {
    if key.is_empty() {
        text.to_string()
    } else {
        text.replace(key, "***")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn provider_env_matches_exact_or_subdomain_only() {
        assert_eq!(
            provider_env_for_host("https://api.openai.com/v1"),
            Some("OPENAI_API_KEY")
        );
        assert_eq!(
            provider_env_for_host("https://api.anthropic.com"),
            Some("ANTHROPIC_API_KEY")
        );
        assert_eq!(provider_env_for_host("https://openai.com.example.io"), None);
    }

    #[test]
    fn write_and_read_key_file_sets_0600_and_redacts() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("assistant_api_key");
        write_key_file(&path, "sk-secret-123").unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(read_key_file(&path).as_deref(), Some("sk-secret-123"));
        assert_eq!(
            redact_key("failed with sk-secret-123", "sk-secret-123"),
            "failed with ***"
        );
    }
}
