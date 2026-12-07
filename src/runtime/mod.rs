pub mod command;
pub mod exec_shim;
pub mod fake;
pub mod guarded;
pub mod model;
pub mod osc7501;
pub mod polling;
pub mod profiles;
pub mod select;
pub mod store;

pub use model::{
    Capabilities, GuardedSendMode, GuardedSendOutcome, Pane, PaneEvent, ProgramState,
    ProgramStatus, RuntimeError, RuntimeInfo, SpawnRequest,
};

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;
use tokio::sync::mpsc;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Abstraction over terminal multiplexer operations (`HerdrClient`, `FakeRuntime`, and future
/// command/profile-based backends).
pub trait Multiplexer: Send + Sync {
    fn backend_name(&self) -> &str;

    fn probe(&self) -> BoxFuture<'_, Result<RuntimeInfo, RuntimeError>>;

    fn list(&self) -> BoxFuture<'_, Result<Vec<Pane>, RuntimeError>>;

    fn read_tail<'a>(
        &'a self,
        id: &'a str,
        lines: usize,
    ) -> BoxFuture<'a, Result<String, RuntimeError>>;

    fn send_text<'a>(
        &'a self,
        id: &'a str,
        text: &'a str,
    ) -> BoxFuture<'a, Result<(), RuntimeError>>;

    fn spawn(&self, req: SpawnRequest) -> BoxFuture<'_, Result<Pane, RuntimeError>>;

    fn close<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), RuntimeError>>;

    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }

    fn get<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<Pane, RuntimeError>> {
        Box::pin(async move {
            let panes = self.list().await?;
            panes
                .into_iter()
                .find(|p| p.id == id)
                .ok_or_else(|| RuntimeError::NotFound(format!("pane '{id}' not found")))
        })
    }

    fn set_labels<'a>(
        &'a self,
        _id: &'a str,
        _labels: &'a [(String, String)],
    ) -> BoxFuture<'a, Result<(), RuntimeError>> {
        Box::pin(async move {
            Err(RuntimeError::Unsupported(
                "native labels not supported by this backend".to_string(),
            ))
        })
    }

    fn events(&self) -> Option<mpsc::Receiver<PaneEvent>> {
        None
    }

    fn send_guarded_native<'a>(
        &'a self,
        _id: &'a str,
        _text: &'a str,
        _mode: GuardedSendMode,
        _timeout: Duration,
    ) -> BoxFuture<'a, Option<GuardedSendOutcome>> {
        Box::pin(async move { None })
    }
}
