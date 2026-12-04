use crate::config::{default_config_toml_template, AssistantConfig, AssistantProvider};
use anyhow::{Context, Result};
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredModel {
    pub backend: &'static str,
    pub base_url: String,
    pub model: String,
}

pub fn parse_ollama_tags(raw_json: &str) -> Vec<String> {
    let Ok(val) = serde_json::from_str::<Value>(raw_json) else {
        return Vec::new();
    };
    val.get("models")
        .and_then(|m| m.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.get("name").and_then(|n| n.as_str()))
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

pub fn parse_openai_models(raw_json: &str) -> Vec<String> {
    let Ok(val) = serde_json::from_str::<Value>(raw_json) else {
        return Vec::new();
    };
    val.get("data")
        .and_then(|d| d.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.get("id").and_then(|n| n.as_str()))
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// Probes common local OpenAI-compatible inference servers (Ollama, LM Studio, llama.cpp)
/// with short timeouts so the TUI never blocks.
pub fn discover_local_models() -> Vec<DiscoveredModel> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_millis(450))
        .timeout_read(Duration::from_millis(800))
        .build();

    let mut found = Vec::new();

    // 1. Ollama (default port 11434)
    if let Ok(resp) = agent.get("http://127.0.0.1:11434/api/tags").call() {
        if let Ok(body) = resp.into_string() {
            for model in parse_ollama_tags(&body) {
                found.push(DiscoveredModel {
                    backend: "Ollama",
                    base_url: "http://127.0.0.1:11434/v1".to_string(),
                    model,
                });
            }
        }
    }

    // 2. LM Studio (default port 1234)
    if let Ok(resp) = agent.get("http://127.0.0.1:1234/v1/models").call() {
        if let Ok(body) = resp.into_string() {
            for model in parse_openai_models(&body) {
                found.push(DiscoveredModel {
                    backend: "LM Studio",
                    base_url: "http://127.0.0.1:1234/v1".to_string(),
                    model,
                });
            }
        }
    }

    // 3. llama.cpp server (default port 8080)
    if let Ok(resp) = agent.get("http://127.0.0.1:8080/v1/models").call() {
        if let Ok(body) = resp.into_string() {
            for model in parse_openai_models(&body) {
                found.push(DiscoveredModel {
                    backend: "llama.cpp",
                    base_url: "http://127.0.0.1:8080/v1".to_string(),
                    model,
                });
            }
        }
    }

    found
}

/// Updates `[assistant]` in `config.toml` while preserving existing comments and other sections.
pub fn save_assistant_config(config_path: &Path, cfg: &AssistantConfig) -> Result<()> {
    if let Some(parent) = config_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let existing = if config_path.exists() {
        fs::read_to_string(config_path)
            .with_context(|| format!("failed to read {}", config_path.display()))?
    } else {
        default_config_toml_template().to_string()
    };

    let mut doc = existing
        .parse::<toml_edit::DocumentMut>()
        .unwrap_or_else(|_| {
            default_config_toml_template()
                .parse::<toml_edit::DocumentMut>()
                .expect("default config template must be valid TOML")
        });

    if !doc.contains_key("assistant") {
        doc["assistant"] = toml_edit::Item::Table(toml_edit::Table::new());
    }
    if let Some(table) = doc["assistant"].as_table_mut() {
        table["provider"] = toml_edit::value(cfg.provider.as_str());
        table["base_url"] = toml_edit::value(cfg.base_url.as_str());
        table["model"] = toml_edit::value(cfg.model.as_str());
        table["timeout_secs"] = toml_edit::value(cfg.timeout_secs as i64);
    }

    fs::write(config_path, doc.to_string())
        .with_context(|| format!("failed to write {}", config_path.display()))?;
    Ok(())
}

pub fn apply_discovered_model(cfg: &mut AssistantConfig, model: &DiscoveredModel) {
    cfg.provider = AssistantProvider::OpenAiCompat;
    cfg.base_url = model.base_url.clone();
    cfg.model = model.model.clone();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CockpitConfig;

    #[test]
    fn parses_ollama_tags_and_openai_models_json() {
        let ollama = r#"{"models":[{"name":"qwen2.5-coder:7b"},{"name":"llama3.2:latest"}]}"#;
        assert_eq!(
            parse_ollama_tags(ollama),
            vec!["qwen2.5-coder:7b", "llama3.2:latest"]
        );

        let lmstudio = r#"{"object":"list","data":[{"id":"deepseek-r1-distill-qwen-7b"}]}"#;
        assert_eq!(
            parse_openai_models(lmstudio),
            vec!["deepseek-r1-distill-qwen-7b"]
        );

        assert!(parse_ollama_tags("not json").is_empty());
        assert!(parse_openai_models("{}").is_empty());
    }

    #[test]
    fn save_assistant_config_updates_assistant_section_preserving_comments() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_path = tmp.path().join("config.toml");
        fs::write(
            &cfg_path,
            "# keep my comment\nschema_version = 1\ntheme = \"kanagawa\"\n",
        )
        .unwrap();

        let mut cfg = AssistantConfig::default();
        apply_discovered_model(
            &mut cfg,
            &DiscoveredModel {
                backend: "LM Studio",
                base_url: "http://127.0.0.1:1234/v1".to_string(),
                model: "qwen2.5-coder-14b".to_string(),
            },
        );
        save_assistant_config(&cfg_path, &cfg).unwrap();

        let saved = fs::read_to_string(&cfg_path).unwrap();
        assert!(saved.contains("# keep my comment"));
        let parsed = CockpitConfig::parse_and_validate(&saved).unwrap();
        assert_eq!(parsed.theme.as_deref(), Some("kanagawa"));
        assert_eq!(parsed.assistant.base_url, "http://127.0.0.1:1234/v1");
        assert_eq!(parsed.assistant.model, "qwen2.5-coder-14b");
    }
}
