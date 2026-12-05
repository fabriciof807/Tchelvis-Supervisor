use crate::herdr::{GuardedSendMode, GuardedSendOutcome, HcRpcSession, HcTerminal, HerdrClient};
use anyhow::{bail, Context, Result};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Abstraction over terminal runtime operations (backed by `HerdrClient` in production and
/// `FakeRuntime` in tests) to isolate `orch` and `loops` from `hc` CLI/RPC details.
pub trait TerminalRuntime: Send + Sync {
    fn probe_version(&self) -> BoxFuture<'_, Result<String>>;

    fn list_terminals(&self) -> BoxFuture<'_, Result<Vec<HcTerminal>>>;

    fn get_terminal<'a>(&'a self, terminal: &'a str) -> BoxFuture<'a, Result<HcTerminal>>;

    fn read_tail_lines<'a>(
        &'a self,
        terminal: &'a str,
        lines: usize,
    ) -> BoxFuture<'a, Result<String>>;

    fn send_guarded<'a>(
        &'a self,
        terminal: &'a str,
        text: &'a str,
        mode: GuardedSendMode,
        timeout: Duration,
    ) -> BoxFuture<'a, GuardedSendOutcome>;

    fn run_worker_named<'a>(
        &'a self,
        parent_terminal: &'a str,
        cwd: &'a Path,
        labels: &'a [(String, String)],
        agent_argv: &'a [String],
        first_message: &'a str,
        name: Option<&'a str>,
    ) -> BoxFuture<'a, Result<HcTerminal>>;

    fn label_terminal<'a>(
        &'a self,
        terminal: &'a str,
        labels: &'a [(String, String)],
    ) -> BoxFuture<'a, Result<()>>;

    fn close_terminal<'a>(&'a self, terminal: &'a str) -> BoxFuture<'a, Result<()>>;
}

impl TerminalRuntime for HerdrClient {
    fn probe_version(&self) -> BoxFuture<'_, Result<String>> {
        Box::pin(async move { self.probe_version().await })
    }

    fn list_terminals(&self) -> BoxFuture<'_, Result<Vec<HcTerminal>>> {
        Box::pin(async move {
            let mut rpc: Option<HcRpcSession> = None;
            self.list_terminals_full(&mut rpc).await
        })
    }

    fn get_terminal<'a>(&'a self, terminal: &'a str) -> BoxFuture<'a, Result<HcTerminal>> {
        Box::pin(async move {
            let out = tokio::time::timeout(
                Duration::from_secs(5),
                Command::new(self.hc_bin())
                    .args(["get", terminal, "--json"])
                    .stdin(Stdio::null())
                    .output(),
            )
            .await;

            if let Ok(Ok(get_out)) = out {
                if get_out.status.success() {
                    if let Ok(mut term) = serde_json::from_slice::<HcTerminal>(&get_out.stdout) {
                        if term.address.is_empty() {
                            term.address = terminal.to_string();
                        }
                        return Ok(term);
                    }
                }
            }

            let mut rpc: Option<HcRpcSession> = None;
            self.get_terminal(&mut rpc, terminal).await
        })
    }

    fn read_tail_lines<'a>(
        &'a self,
        terminal: &'a str,
        lines: usize,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move { self.read_tail_lines(terminal, lines).await })
    }

    fn send_guarded<'a>(
        &'a self,
        terminal: &'a str,
        text: &'a str,
        mode: GuardedSendMode,
        timeout: Duration,
    ) -> BoxFuture<'a, GuardedSendOutcome> {
        Box::pin(async move {
            self.send_guarded_with_mode(terminal, text, mode, timeout)
                .await
        })
    }

    fn run_worker_named<'a>(
        &'a self,
        parent_terminal: &'a str,
        cwd: &'a Path,
        labels: &'a [(String, String)],
        agent_argv: &'a [String],
        first_message: &'a str,
        name: Option<&'a str>,
    ) -> BoxFuture<'a, Result<HcTerminal>> {
        Box::pin(async move {
            let borrowed: Vec<(&str, &str)> = labels
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            self.run_worker_named(
                parent_terminal,
                cwd,
                &borrowed,
                agent_argv,
                first_message,
                name,
            )
            .await
        })
    }

    fn label_terminal<'a>(
        &'a self,
        terminal: &'a str,
        labels: &'a [(String, String)],
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut cmd = Command::new(self.hc_bin());
            cmd.arg("label").arg(terminal);
            for (k, v) in labels {
                cmd.arg(format!("{k}={v}"));
            }
            let out =
                tokio::time::timeout(Duration::from_secs(5), cmd.stdin(Stdio::null()).output())
                    .await
                    .context("hc label timed out")??;
            if !out.status.success() {
                bail!(
                    "hc label {} failed: {}",
                    terminal,
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            Ok(())
        })
    }

    fn close_terminal<'a>(&'a self, terminal: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let _ = tokio::time::timeout(
                Duration::from_secs(5),
                Command::new(self.hc_bin())
                    .args(["kill", terminal])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status(),
            )
            .await;
            let _ = tokio::time::timeout(
                Duration::from_secs(5),
                Command::new(self.hc_bin())
                    .args(["rm", terminal])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status(),
            )
            .await;
            Ok(())
        })
    }
}

pub mod fake {
    use super::*;
    use std::collections::{BTreeMap, VecDeque};
    use std::sync::{Arc, Mutex};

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
        pub terminals: BTreeMap<String, HcTerminal>,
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

        pub fn insert_terminal(&self, term: HcTerminal) {
            self.state
                .lock()
                .expect("fake runtime mutex poisoned")
                .terminals
                .insert(term.address.clone(), term);
        }

        pub fn set_tail(&self, terminal: &str, tail: impl Into<String>) {
            self.state
                .lock()
                .expect("fake runtime mutex poisoned")
                .tails
                .insert(terminal.to_string(), tail.into());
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

    impl TerminalRuntime for FakeRuntime {
        fn probe_version(&self) -> BoxFuture<'_, Result<String>> {
            Box::pin(async move {
                Ok(self
                    .state
                    .lock()
                    .expect("fake runtime mutex poisoned")
                    .version
                    .clone())
            })
        }

        fn list_terminals(&self) -> BoxFuture<'_, Result<Vec<HcTerminal>>> {
            Box::pin(async move {
                Ok(self
                    .state
                    .lock()
                    .expect("fake runtime mutex poisoned")
                    .terminals
                    .values()
                    .cloned()
                    .collect())
            })
        }

        fn get_terminal<'a>(&'a self, terminal: &'a str) -> BoxFuture<'a, Result<HcTerminal>> {
            Box::pin(async move {
                self.state
                    .lock()
                    .expect("fake runtime mutex poisoned")
                    .terminals
                    .get(terminal)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("terminal '{terminal}' not found"))
            })
        }

        fn read_tail_lines<'a>(
            &'a self,
            terminal: &'a str,
            lines: usize,
        ) -> BoxFuture<'a, Result<String>> {
            Box::pin(async move {
                let raw = self
                    .state
                    .lock()
                    .expect("fake runtime mutex poisoned")
                    .tails
                    .get(terminal)
                    .cloned()
                    .unwrap_or_default();
                let all: Vec<&str> = raw.lines().collect();
                let start = all.len().saturating_sub(lines);
                Ok(all[start..].join("\n"))
            })
        }

        fn send_guarded<'a>(
            &'a self,
            terminal: &'a str,
            text: &'a str,
            mode: GuardedSendMode,
            _timeout: Duration,
        ) -> BoxFuture<'a, GuardedSendOutcome> {
            Box::pin(async move {
                let mut st = self.state.lock().expect("fake runtime mutex poisoned");
                st.sent.push(RecordedSend {
                    terminal: terminal.to_string(),
                    text: text.to_string(),
                    mode,
                });
                st.scripted_sends
                    .pop_front()
                    .unwrap_or(GuardedSendOutcome::Sent {
                        used_plain_send: false,
                    })
            })
        }

        fn run_worker_named<'a>(
            &'a self,
            parent_terminal: &'a str,
            cwd: &'a Path,
            labels: &'a [(String, String)],
            agent_argv: &'a [String],
            first_message: &'a str,
            name: Option<&'a str>,
        ) -> BoxFuture<'a, Result<HcTerminal>> {
            Box::pin(async move {
                let mut st = self.state.lock().expect("fake runtime mutex poisoned");
                st.next_spawn_counter += 1;
                let addr = format!("t-fake-{}", st.next_spawn_counter);
                st.spawned.push(RecordedSpawn {
                    parent_terminal: parent_terminal.to_string(),
                    cwd: cwd.display().to_string(),
                    name: name.map(ToString::to_string),
                    labels: labels.to_vec(),
                    agent_argv: agent_argv.to_vec(),
                    first_message: first_message.to_string(),
                });
                let term = HcTerminal {
                    address: addr.clone(),
                    name: name.map(ToString::to_string),
                    parent: Some(parent_terminal.to_string()),
                    state: "live".to_string(),
                    created_ms: Some(1_000),
                    cwd: Some(cwd.display().to_string()),
                    labels: labels.iter().cloned().collect(),
                    ..Default::default()
                };
                st.terminals.insert(addr, term.clone());
                Ok(term)
            })
        }

        fn label_terminal<'a>(
            &'a self,
            terminal: &'a str,
            labels: &'a [(String, String)],
        ) -> BoxFuture<'a, Result<()>> {
            Box::pin(async move {
                let mut st = self.state.lock().expect("fake runtime mutex poisoned");
                st.labeled.push((terminal.to_string(), labels.to_vec()));
                if let Some(term) = st.terminals.get_mut(terminal) {
                    for (k, v) in labels {
                        if v.is_empty() {
                            term.labels.remove(k);
                        } else {
                            term.labels.insert(k.clone(), v.clone());
                        }
                    }
                }
                Ok(())
            })
        }

        fn close_terminal<'a>(&'a self, terminal: &'a str) -> BoxFuture<'a, Result<()>> {
            Box::pin(async move {
                let mut st = self.state.lock().expect("fake runtime mutex poisoned");
                st.closed.push(terminal.to_string());
                if let Some(term) = st.terminals.get_mut(terminal) {
                    term.state = "finished".to_string();
                }
                Ok(())
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::FakeRuntime;
    use super::*;

    #[tokio::test]
    async fn fake_runtime_supports_lookup_tail_send_label_and_close() {
        let rt = FakeRuntime::new();
        rt.insert_terminal(HcTerminal {
            address: "t7".into(),
            state: "live".into(),
            ..Default::default()
        });
        rt.set_tail("t7", "line 1\nline 2\nline 3");
        rt.push_send_outcome(GuardedSendOutcome::Sent {
            used_plain_send: true,
        });

        assert_eq!(rt.get_terminal("t7").await.unwrap().address, "t7");
        assert_eq!(rt.read_tail_lines("t7", 2).await.unwrap(), "line 2\nline 3");
        let send_res = rt
            .send_guarded(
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
        rt.label_terminal("t7", &[("cockpit.orch.role".into(), "worker".into())])
            .await
            .unwrap();
        assert_eq!(
            rt.get_terminal("t7")
                .await
                .unwrap()
                .labels
                .get("cockpit.orch.role")
                .map(String::as_str),
            Some("worker")
        );
        rt.close_terminal("t7").await.unwrap();
        assert_eq!(rt.get_terminal("t7").await.unwrap().state, "finished");
        assert_eq!(rt.recorded_sends().len(), 1);
        assert_eq!(rt.recorded_labels().len(), 1);
        assert_eq!(rt.recorded_closed(), vec!["t7".to_string()]);
    }
}
