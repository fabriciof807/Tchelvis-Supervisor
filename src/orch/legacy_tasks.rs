use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyDailyTask {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub priority: String,
    #[serde(default)]
    pub done: bool,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default)]
    pub completed_at: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct LegacyDailyTaskStore {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub next_id: u64,
    #[serde(default)]
    pub tasks: Vec<LegacyDailyTask>,
}

impl LegacyDailyTaskStore {
    pub fn load(path: &Path) -> Result<Option<Self>> {
        if !path.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(path).with_context(|| {
            format!("failed reading legacy daily tasks from {}", path.display())
        })?;
        if raw.trim().is_empty() {
            return Ok(Some(Self::default()));
        }
        let store: Self = serde_json::from_str(&raw)
            .with_context(|| format!("failed parsing legacy daily tasks at {}", path.display()))?;
        Ok(Some(store))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_missing_returns_none_and_parses_valid_json() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("daily_tasks.json");
        assert_eq!(LegacyDailyTaskStore::load(&p).unwrap(), None);

        fs::write(
            &p,
            r#"{"version":1,"next_id":2,"tasks":[{"id":"t-1","title":"Check","priority":"high","done":false,"created_at":10}]}"#,
        )
        .unwrap();
        let loaded = LegacyDailyTaskStore::load(&p).unwrap().unwrap();
        assert_eq!(loaded.tasks.len(), 1);
        assert_eq!(loaded.tasks[0].id, "t-1");
        assert_eq!(loaded.tasks[0].priority, "high");
    }
}
