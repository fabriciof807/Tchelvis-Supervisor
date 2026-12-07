use crate::model::AgentLifecycle;
use crate::runtime::{
    BoxFuture, Capabilities, GuardedSendMode, GuardedSendOutcome, Multiplexer, Pane, RuntimeError,
    RuntimeInfo, SpawnRequest,
};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedSend {
    pub terminal: String,
    pub text: String,
    pub mode: GuardedSendMode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedSpawn {
    pub parent_terminal: String,
    pub cwd: String,
    pub name: Option<String>,
    pub labels: Vec<(String, String)>,
    pub agent_argv: Vec<String>,
    pub first_message: String,
}

#[derive(Debug, Default)]
pub struct FakeRuntimeState {
    pub version: String,
    pub panes: BTreeMap<String, Pane>,
    pub tails: BTreeMap<String, String>,
    pub scripted_sends: VecDeque<GuardedSendOutcome>,
    pub next_spawn_counter: u32,
    pub sent: Vec<RecordedSend>,
    pub labeled: Vec<(String, Vec<(String, String)>)>,
    pub closed: Vec<String>,
    pub spawned: Vec<RecordedSpawn>,
}

#[derive(Clone, Default)]
pub struct FakeRuntime {
    state: Arc<Mutex<FakeRuntimeState>>,
}

impl FakeRuntime {
    pub fn new() -> Self {
        let state = FakeRuntimeState {
            version: "hc-fake 0.1.0".to_string(),
            ..Default::default()
        };
        Self {
            state: Arc::new(Mutex::new(state)),
        }
    }

    pub fn insert_pane(&self, pane: Pane) {
        self.state
            .lock()
            .expect("fake runtime mutex poisoned")
            .panes
            .insert(pane.id.clone(), pane);
    }

    pub fn set_tail(&self, id: &str, tail: impl Into<String>) {
        self.state
            .lock()
            .expect("fake runtime mutex poisoned")
            .tails
            .insert(id.to_string(), tail.into());
    }

    pub fn push_send_outcome(&self, outcome: GuardedSendOutcome) {
        self.state
            .lock()
            .expect("fake runtime mutex poisoned")
            .scripted_sends
            .push_back(outcome);
    }

    pub fn recorded_sends(&self) -> Vec<RecordedSend> {
        self.state
            .lock()
            .expect("fake runtime mutex poisoned")
            .sent
            .clone()
    }

    pub fn recorded_labels(&self) -> Vec<(String, Vec<(String, String)>)> {
        self.state
            .lock()
            .expect("fake runtime mutex poisoned")
            .labeled
            .clone()
    }

    pub fn recorded_closed(&self) -> Vec<String> {
        self.state
            .lock()
            .expect("fake runtime mutex poisoned")
            .closed
            .clone()
    }

    pub fn recorded_spawns(&self) -> Vec<RecordedSpawn> {
        self.state
            .lock()
            .expect("fake runtime mutex poisoned")
            .spawned
            .clone()
    }
}

impl Multiplexer for FakeRuntime {
    fn backend_name(&self) -> &str {
        "fake"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            native_labels: true,
            native_status: true,
            native_events: false,
            native_guarded_send: true,
            native_parent: true,
        }
    }

    fn probe(&self) -> BoxFuture<'_, Result<RuntimeInfo, RuntimeError>> {
        Box::pin(async move {
            let version = self
                .state
                .lock()
                .expect("fake runtime mutex poisoned")
                .version
                .clone();
            Ok(RuntimeInfo {
                backend: "fake".to_string(),
                version,
                experimental: false,
            })
        })
    }

    fn list(&self) -> BoxFuture<'_, Result<Vec<Pane>, RuntimeError>> {
        Box::pin(async move {
            Ok(self
                .state
                .lock()
                .expect("fake runtime mutex poisoned")
                .panes
                .values()
                .cloned()
                .collect())
        })
    }

    fn get<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<Pane, RuntimeError>> {
        Box::pin(async move {
            self.state
                .lock()
                .expect("fake runtime mutex poisoned")
                .panes
                .get(id)
                .cloned()
                .ok_or_else(|| RuntimeError::NotFound(format!("pane '{id}' not found")))
        })
    }

    fn read_tail<'a>(
        &'a self,
        id: &'a str,
        lines: usize,
    ) -> BoxFuture<'a, Result<String, RuntimeError>> {
        Box::pin(async move {
            let raw = self
                .state
                .lock()
                .expect("fake runtime mutex poisoned")
                .tails
                .get(id)
                .cloned()
                .unwrap_or_default();
            let all: Vec<&str> = raw.lines().collect();
            let start = all.len().saturating_sub(lines);
            Ok(all[start..].join("\n"))
        })
    }

    fn send_text<'a>(
        &'a self,
        id: &'a str,
        text: &'a str,
    ) -> BoxFuture<'a, Result<(), RuntimeError>> {
        Box::pin(async move {
            let mut st = self.state.lock().expect("fake runtime mutex poisoned");
            st.sent.push(RecordedSend {
                terminal: id.to_string(),
                text: text.to_string(),
                mode: GuardedSendMode::DoneRecheckThenPlain,
            });
            Ok(())
        })
    }

    fn send_guarded_native<'a>(
        &'a self,
        id: &'a str,
        text: &'a str,
        mode: GuardedSendMode,
        _timeout: Duration,
    ) -> BoxFuture<'a, Option<GuardedSendOutcome>> {
        Box::pin(async move {
            let mut st = self.state.lock().expect("fake runtime mutex poisoned");
            st.sent.push(RecordedSend {
                terminal: id.to_string(),
                text: text.to_string(),
                mode,
            });
            Some(
                st.scripted_sends
                    .pop_front()
                    .unwrap_or(GuardedSendOutcome::Sent {
                        used_plain_send: false,
                    }),
            )
        })
    }

    fn spawn(&self, req: SpawnRequest) -> BoxFuture<'_, Result<Pane, RuntimeError>> {
        Box::pin(async move {
            let mut st = self.state.lock().expect("fake runtime mutex poisoned");
            st.next_spawn_counter += 1;
            let addr = format!("t-fake-{}", st.next_spawn_counter);
            st.spawned.push(RecordedSpawn {
                parent_terminal: req.parent.clone().unwrap_or_default(),
                cwd: req.cwd.display().to_string(),
                name: req.name.clone(),
                labels: req.labels.clone(),
                agent_argv: req.argv.clone(),
                first_message: req.first_message.clone(),
            });
            let pane = Pane {
                id: addr.clone(),
                name: req.name,
                parent: req.parent,
                state_raw: "live".to_string(),
                lifecycle: AgentLifecycle::Live,
                created_ms: Some(1_000),
                cwd: req.cwd.display().to_string(),
                argv: req.argv,
                labels: req.labels.into_iter().collect(),
                ..Default::default()
            };
            st.panes.insert(addr, pane.clone());
            Ok(pane)
        })
    }

    fn set_labels<'a>(
        &'a self,
        id: &'a str,
        labels: &'a [(String, String)],
    ) -> BoxFuture<'a, Result<(), RuntimeError>> {
        Box::pin(async move {
            let mut st = self.state.lock().expect("fake runtime mutex poisoned");
            st.labeled.push((id.to_string(), labels.to_vec()));
            if let Some(pane) = st.panes.get_mut(id) {
                for (k, v) in labels {
                    if v.is_empty() {
                        pane.labels.remove(k);
                    } else {
                        pane.labels.insert(k.clone(), v.clone());
                    }
                }
            }
            Ok(())
        })
    }

    fn close<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), RuntimeError>> {
        Box::pin(async move {
            let mut st = self.state.lock().expect("fake runtime mutex poisoned");
            st.closed.push(id.to_string());
            if let Some(pane) = st.panes.get_mut(id) {
                pane.state_raw = "finished".to_string();
                pane.lifecycle = AgentLifecycle::Finished {
                    exit_code: pane.exit_code,
                    finished_ms: pane.finished_ms,
                    reason: pane.reason.clone(),
                };
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::guarded::send_guarded;

    #[tokio::test]
    async fn fake_runtime_supports_lookup_tail_send_label_and_close() {
        let rt = FakeRuntime::new();
        rt.insert_pane(Pane {
            id: "t7".into(),
            state_raw: "live".into(),
            ..Default::default()
        });
        rt.set_tail("t7", "line 1\nline 2\nline 3");
        rt.push_send_outcome(GuardedSendOutcome::Sent {
            used_plain_send: true,
        });

        assert_eq!(rt.get("t7").await.unwrap().id, "t7");
        assert_eq!(rt.read_tail("t7", 2).await.unwrap(), "line 2\nline 3");
        let send_res = send_guarded(
            &rt,
            "t7",
            "hello",
            GuardedSendMode::IfIdle,
            Duration::from_secs(1),
        )
        .await;
        assert_eq!(
            send_res,
            GuardedSendOutcome::Sent {
                used_plain_send: true
            }
        );
        rt.set_labels("t7", &[("cockpit.orch.role".into(), "worker".into())])
            .await
            .unwrap();
        assert_eq!(
            rt.get("t7")
                .await
                .unwrap()
                .labels
                .get("cockpit.orch.role")
                .map(String::as_str),
            Some("worker")
        );
        rt.close("t7").await.unwrap();
        assert!(rt.get("t7").await.unwrap().is_finished());
        assert_eq!(rt.recorded_sends().len(), 1);
        assert_eq!(rt.recorded_labels().len(), 1);
        assert_eq!(rt.recorded_closed(), vec!["t7".to_string()]);
    }
}
