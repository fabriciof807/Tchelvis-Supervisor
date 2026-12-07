use crate::runtime::model::{Pane, PaneEvent};
use crate::runtime::Multiplexer;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::MissedTickBehavior;

const EVENT_CHANNEL_CAPACITY: usize = 256;

/// Computes `PaneEvent`s between the previous snapshot (keyed by pane ID) and the next pane list.
pub fn diff_snapshots(prev: &BTreeMap<String, Pane>, next: &[Pane]) -> Vec<PaneEvent> {
    let mut events = Vec::new();
    let mut seen = HashSet::with_capacity(next.len());

    for pane in next {
        seen.insert(pane.id.as_str());
        match prev.get(&pane.id) {
            None => events.push(PaneEvent::Created(pane.clone())),
            Some(prev_pane) if prev_pane != pane => {
                events.push(PaneEvent::Updated(pane.clone()));
            }
            Some(_) => {}
        }
    }

    for id in prev.keys() {
        if !seen.contains(id.as_str()) {
            events.push(PaneEvent::Removed(id.clone()));
        }
    }

    events
}

/// Polls `Multiplexer::list()` on a fixed interval and emits `PaneEvent` diffs.
pub struct PollingEventSource;

impl PollingEventSource {
    pub fn spawn(
        mux: Arc<dyn Multiplexer>,
        interval: Duration,
    ) -> (mpsc::Receiver<PaneEvent>, tokio::task::JoinHandle<()>) {
        let (tx, rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
        let handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
            let mut prev: BTreeMap<String, Pane> = BTreeMap::new();

            loop {
                tokio::select! {
                    _ = tx.closed() => break,
                    _ = ticker.tick() => {
                        let panes = match mux.list().await {
                            Ok(panes) => panes,
                            Err(err) => {
                                tracing::warn!(
                                    backend = mux.backend_name(),
                                    error = %err,
                                    "polling multiplexer list failed"
                                );
                                continue;
                            }
                        };

                        let events = diff_snapshots(&prev, &panes);
                        prev = panes
                            .into_iter()
                            .map(|pane| (pane.id.clone(), pane))
                            .collect();

                        for event in events {
                            if tx.send(event).await.is_err() {
                                return;
                            }
                        }
                    }
                }
            }
        });
        (rx, handle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::fake::FakeRuntime;
    use crate::runtime::{BoxFuture, RuntimeError, RuntimeInfo, SpawnRequest};
    use std::sync::atomic::{AtomicBool, Ordering};

    fn pane(id: &str, name: Option<&str>) -> Pane {
        Pane {
            id: id.to_string(),
            name: name.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn diff_snapshots_emits_created_updated_removed_and_skips_unchanged() {
        let mut prev = BTreeMap::new();
        prev.insert("p1".to_string(), pane("p1", Some("alpha")));
        prev.insert("p2".to_string(), pane("p2", Some("beta")));
        prev.insert("p3".to_string(), pane("p3", Some("gamma")));

        let next = vec![
            pane("p1", Some("alpha")),        // unchanged
            pane("p2", Some("beta-updated")), // updated
            pane("p4", Some("delta")),        // created
        ];

        let events = diff_snapshots(&prev, &next);
        assert_eq!(
            events,
            vec![
                PaneEvent::Updated(pane("p2", Some("beta-updated"))),
                PaneEvent::Created(pane("p4", Some("delta"))),
                PaneEvent::Removed("p3".to_string()),
            ]
        );
    }

    #[tokio::test]
    async fn polling_event_source_emits_lifecycle_events_and_stops_on_drop() {
        let runtime = Arc::new(FakeRuntime::new());
        runtime.insert_pane(pane("p1", Some("initial")));

        let (mut rx, handle) =
            PollingEventSource::spawn(runtime.clone(), Duration::from_millis(15));

        let ev1 = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("timed out waiting for Created")
            .expect("channel closed unexpectedly");
        assert_eq!(ev1, PaneEvent::Created(pane("p1", Some("initial"))));

        runtime.insert_pane(pane("p1", Some("renamed")));
        let ev2 = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("timed out waiting for Updated")
            .expect("channel closed unexpectedly");
        assert_eq!(ev2, PaneEvent::Updated(pane("p1", Some("renamed"))));

        runtime.close("p1").await.unwrap();
        let ev3 = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("timed out waiting for Updated after close")
            .expect("channel closed unexpectedly");
        match ev3 {
            PaneEvent::Updated(p) => assert!(p.is_finished()),
            other => panic!("expected Updated(finished), got {other:?}"),
        }

        drop(rx);
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("polling task did not stop after receiver drop")
            .expect("polling task panicked");
    }

    struct ControllableMux {
        fail: AtomicBool,
        removed: std::sync::Mutex<HashSet<String>>,
        inner: FakeRuntime,
    }

    impl Multiplexer for ControllableMux {
        fn backend_name(&self) -> &str {
            "controllable"
        }
        fn probe(&self) -> BoxFuture<'_, Result<RuntimeInfo, RuntimeError>> {
            self.inner.probe()
        }
        fn list(&self) -> BoxFuture<'_, Result<Vec<Pane>, RuntimeError>> {
            if self.fail.load(Ordering::SeqCst) {
                Box::pin(async { Err(RuntimeError::ServerDown("down".to_string())) })
            } else {
                let removed = self.removed.lock().unwrap().clone();
                Box::pin(async move {
                    let panes = self.inner.list().await?;
                    Ok(panes
                        .into_iter()
                        .filter(|p| !removed.contains(&p.id))
                        .collect())
                })
            }
        }
        fn read_tail<'a>(
            &'a self,
            id: &'a str,
            lines: usize,
        ) -> BoxFuture<'a, Result<String, RuntimeError>> {
            self.inner.read_tail(id, lines)
        }
        fn send_text<'a>(
            &'a self,
            id: &'a str,
            text: &'a str,
        ) -> BoxFuture<'a, Result<(), RuntimeError>> {
            self.inner.send_text(id, text)
        }
        fn spawn(&self, req: SpawnRequest) -> BoxFuture<'_, Result<Pane, RuntimeError>> {
            self.inner.spawn(req)
        }
        fn close<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), RuntimeError>> {
            self.inner.close(id)
        }
    }

    #[tokio::test]
    async fn polling_event_source_keeps_prev_snapshot_on_list_error_and_emits_removed() {
        let mux = Arc::new(ControllableMux {
            fail: AtomicBool::new(false),
            removed: std::sync::Mutex::new(HashSet::new()),
            inner: FakeRuntime::new(),
        });
        mux.inner.insert_pane(pane("p1", Some("ok")));

        let (mut rx, handle) = PollingEventSource::spawn(mux.clone(), Duration::from_millis(15));

        let ev1 = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev1, PaneEvent::Created(pane("p1", Some("ok"))));

        mux.fail.store(true, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(45)).await;
        assert!(rx.try_recv().is_err());

        mux.fail.store(false, Ordering::SeqCst);
        mux.inner.insert_pane(pane("p2", Some("recovered")));
        let ev2 = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev2, PaneEvent::Created(pane("p2", Some("recovered"))));

        mux.removed.lock().unwrap().insert("p1".to_string());
        let ev3 = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev3, PaneEvent::Removed("p1".to_string()));

        drop(rx);
        let _ = tokio::time::timeout(Duration::from_secs(1), handle).await;
    }
}
