use crate::assistant::key_store;
use crate::config::{AssistantConfig, AssistantProvider, CockpitPaths};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::process::Command;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatRole {
    System,
    User,
    Assistant,
}

impl ChatRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
            Self::Assistant => "assistant",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: ChatRole,
    pub content: String,
}

pub trait LlmClient: Send + Sync {
    fn complete(&self, messages: &[ChatMessage]) -> Result<String>;
}

#[derive(Debug, Clone)]
pub struct HttpLlmClient {
    pub config: AssistantConfig,
    pub api_key: Option<String>,
}

impl HttpLlmClient {
    pub fn new(config: AssistantConfig, api_key: Option<String>) -> Self {
        Self { config, api_key }
    }

    fn redact(&self, text: &str) -> String {
        match &self.api_key {
            Some(key) => key_store::redact_key(text, key),
            None => text.to_string(),
        }
    }

    fn complete_openai(&self, messages: &[ChatMessage]) -> Result<String> {
        let base = self.config.base_url.trim_end_matches('/');
        let url = format!("{base}/chat/completions");
        let payload = build_openai_payload(&self.config.model, messages);
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(self.config.timeout_secs.max(5)))
            .build();
        let mut req = agent.post(&url).set("Content-Type", "application/json");
        if let Some(ref key) = self.api_key {
            req = req.set("Authorization", &format!("Bearer {key}"));
        }
        let resp = match req.send_json(payload) {
            Ok(r) => r,
            Err(e) => bail!(
                "OpenAI-compatible request failed: {}",
                self.redact(&e.to_string())
            ),
        };
        let body: Value = resp
            .into_json()
            .context("failed parsing OpenAI-compatible JSON response")?;
        extract_openai_content(&body)
    }

    fn complete_anthropic(&self, messages: &[ChatMessage]) -> Result<String> {
        let Some(ref key) = self.api_key else {
            bail!(
                "Anthropic API key not configured (run `tchelvis assistant set-key` or set ANTHROPIC_API_KEY)"
            );
        };
        let base = self.config.base_url.trim_end_matches('/');
        let url = if base.ends_with("/v1") {
            format!("{base}/messages")
        } else {
            format!("{base}/v1/messages")
        };
        let payload = build_anthropic_payload(&self.config.model, messages);
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(self.config.timeout_secs.max(5)))
            .build();
        let resp = match agent
            .post(&url)
            .set("Content-Type", "application/json")
            .set("x-api-key", key)
            .set("anthropic-version", "2023-06-01")
            .send_json(payload)
        {
            Ok(r) => r,
            Err(e) => bail!("Anthropic request failed: {}", self.redact(&e.to_string())),
        };
        let body: Value = resp
            .into_json()
            .context("failed parsing Anthropic JSON response")?;
        extract_anthropic_content(&body)
    }

    fn complete_headless_cli(&self, messages: &[ChatMessage]) -> Result<String> {
        let Some(ref cmd_raw) = self.config.cli_command else {
            bail!("assistant.cli_command is not configured for headless_cli provider");
        };
        let parts = shlex::split(cmd_raw)
            .ok_or_else(|| anyhow::anyhow!("invalid shell quoting in assistant.cli_command"))?;
        let Some((bin, args)) = parts.split_first() else {
            bail!("assistant.cli_command cannot be empty");
        };
        let prompt = format_messages_as_prompt(messages);
        let out = Command::new(bin)
            .args(args)
            .arg(prompt)
            .output()
            .with_context(|| format!("failed invoking assistant CLI '{bin}'"))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            bail!(
                "assistant CLI '{bin}' exited with {}: {}",
                out.status,
                stderr.trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }
}

impl LlmClient for HttpLlmClient {
    fn complete(&self, messages: &[ChatMessage]) -> Result<String> {
        match self.config.provider {
            AssistantProvider::OpenAiCompat => self.complete_openai(messages),
            AssistantProvider::Anthropic => self.complete_anthropic(messages),
            AssistantProvider::HeadlessCli => self.complete_headless_cli(messages),
        }
    }
}

pub fn resolve_assistant_key(cfg: &AssistantConfig, paths: &CockpitPaths) -> Option<String> {
    let key_file = key_store::read_key_file(&key_store::assistant_key_path(paths));
    key_store::resolve_primary_key(&cfg.base_url, key_file, |k| std::env::var(k).ok())
}

pub fn build_openai_payload(model: &str, messages: &[ChatMessage]) -> Value {
    let msgs: Vec<Value> = messages
        .iter()
        .map(|m| json!({ "role": m.role.as_str(), "content": m.content }))
        .collect();
    json!({
        "model": model,
        "messages": msgs,
        "temperature": 0.2,
    })
}

pub fn extract_openai_content(body: &Value) -> Result<String> {
    body.get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(|s| s.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!("OpenAI-compatible response missing choices[0].message.content")
        })
}

pub fn build_anthropic_payload(model: &str, messages: &[ChatMessage]) -> Value {
    let mut system_parts = Vec::new();
    let mut non_system = Vec::new();
    for m in messages {
        match m.role {
            ChatRole::System => system_parts.push(m.content.as_str()),
            ChatRole::User | ChatRole::Assistant => {
                non_system.push(json!({ "role": m.role.as_str(), "content": m.content }));
            }
        }
    }
    let mut obj = json!({
        "model": model,
        "max_tokens": 2048,
        "messages": non_system,
    });
    if !system_parts.is_empty() {
        obj["system"] = json!(system_parts.join("\n\n"));
    }
    obj
}

pub fn extract_anthropic_content(body: &Value) -> Result<String> {
    body.get("content")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("text"))
        .and_then(|s| s.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("Anthropic response missing content[0].text"))
}

fn format_messages_as_prompt(messages: &[ChatMessage]) -> String {
    messages
        .iter()
        .map(|m| format!("[{}]\n{}", m.role.as_str().to_uppercase(), m.content))
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openai_and_anthropic_payload_and_response_helpers() {
        let msgs = vec![
            ChatMessage {
                role: ChatRole::System,
                content: "Be concise".to_string(),
            },
            ChatMessage {
                role: ChatRole::User,
                content: "Hello".to_string(),
            },
        ];
        let oai = build_openai_payload("gpt-test", &msgs);
        assert_eq!(oai["messages"].as_array().unwrap().len(), 2);

        let oai_resp = json!({
            "choices": [{ "message": { "content": "Hi there" } }]
        });
        assert_eq!(extract_openai_content(&oai_resp).unwrap(), "Hi there");

        let ant = build_anthropic_payload("claude-test", &msgs);
        assert_eq!(ant["system"], "Be concise");
        assert_eq!(ant["messages"].as_array().unwrap().len(), 1);

        let ant_resp = json!({
            "content": [{ "type": "text", "text": "Claude reply" }]
        });
        assert_eq!(
            extract_anthropic_content(&ant_resp).unwrap(),
            "Claude reply"
        );
    }

    #[test]
    fn headless_cli_client_executes_command_and_redacts_keys() {
        let cfg = AssistantConfig {
            provider: AssistantProvider::HeadlessCli,
            cli_command: Some("/bin/echo".to_string()),
            ..Default::default()
        };
        let client = HttpLlmClient::new(cfg, Some("sk-secret-xyz".to_string()));
        let out = client
            .complete(&[ChatMessage {
                role: ChatRole::User,
                content: "ping".to_string(),
            }])
            .unwrap();
        assert!(out.contains("ping"));
        assert_eq!(
            client.redact("error using sk-secret-xyz"),
            "error using ***"
        );
    }
}
