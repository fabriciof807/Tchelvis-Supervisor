use crate::config::{CockpitConfig, CockpitPaths, StatusShimMode};
use crate::herdr::HerdrClient;
use crate::orch::store::OrchStore;
use crate::runtime::command::CommandRuntime;
use crate::runtime::model::{
    Capabilities, GuardedSendMode, GuardedSendOutcome, Pane, PaneEvent, RuntimeError, RuntimeInfo,
    SpawnRequest,
};
use crate::runtime::profiles::load_profile;
use crate::runtime::store::{PaneRecord, PaneStore};
use crate::runtime::{BoxFuture, Multiplexer};
use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

pub const CALLER_PANE_ENV_VARS: &[&str] = &[
    "TCHELVIS_PANE_ID",
    "HC_TERMINAL_ID",
    "TMUX_PANE",
    "ZELLIJ_PANE_ID",
    "TERN_PANE",
];

pub fn resolve_caller_pane_env_with<F>(mut lookup: F) -> Option<String>
where
    F: FnMut(&str) -> Option<String>,
{
    for var in CALLER_PANE_ENV_VARS {
        if let Some(val) = lookup(var) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

pub fn resolve_caller_pane_env() -> Option<String> {
    resolve_caller_pane_env_with(|var| std::env::var(var).ok())
}

const PANE_STORE_RECONCILE_TTL_MS: i64 = 5 * 60 * 1000;
static SPAWN_TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_spawn_token() -> String {
    let seq = SPAWN_TOKEN_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
    format!("tok-{}-{}-{}", std::process::id(), nanos, seq)
}

pub struct SelectedRuntime {
    pub mux: Arc<dyn Multiplexer>,
    pub backend: String,
    pub profile: Option<String>,
    pub experimental: bool,
    pub capabilities: Capabilities,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RuntimeChoice {
    Herdr,
    Command(String),
}

fn parse_env_runtime_spec(raw: &str) -> Result<RuntimeChoice> {
    let trimmed = raw.trim();
    if trimmed == "herdr" {
        return Ok(RuntimeChoice::Herdr);
    }
    if let Some(profile) = trimmed.strip_prefix("command:") {
        let profile = profile.trim();
        if profile.is_empty() {
            bail!("invalid TCHELVIS_RUNTIME '{trimmed}': missing profile name after 'command:'");
        }
        return Ok(RuntimeChoice::Command(profile.to_string()));
    }
    if matches!(trimmed, "tmux" | "zellij" | "rex" | "tern") {
        return Ok(RuntimeChoice::Command(trimmed.to_string()));
    }
    bail!("invalid TCHELVIS_RUNTIME '{trimmed}': expected 'herdr' or 'command:<profile>'")
}

fn resolve_configured_choice(cfg: &CockpitConfig) -> Result<Option<RuntimeChoice>> {
    match cfg.runtime.backend.as_deref().map(str::trim) {
        Some("") | None => match cfg.runtime.profile.as_deref().map(str::trim) {
            Some("") | None => Ok(None),
            Some(profile) => Ok(Some(RuntimeChoice::Command(profile.to_string()))),
        },
        Some("herdr") => Ok(Some(RuntimeChoice::Herdr)),
        Some("command") => {
            let profile = cfg
                .runtime
                .profile
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .context("runtime.backend = \"command\" requires runtime.profile to be set")?;
            Ok(Some(RuntimeChoice::Command(profile.to_string())))
        }
        Some(other) => bail!("unknown runtime.backend '{other}' (expected 'herdr' or 'command')"),
    }
}

fn open_pane_store(paths: &CockpitPaths) -> Option<PaneStore> {
    let _ = paths.ensure_dirs();
    let orch = OrchStore::open(&paths.orch_db_file()).ok()?;
    let store = PaneStore::new(orch);
    if let Err(err) = store.ensure_schema() {
        tracing::warn!(error = %err, "failed ensuring runtime_panes schema");
        return None;
    }
    Some(store)
}

fn current_self_exe() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("tchelvis"))
}

fn wrap_runtime(
    inner: Arc<dyn Multiplexer>,
    backend: String,
    profile: Option<String>,
    experimental: bool,
    cfg: &CockpitConfig,
    paths: &CockpitPaths,
) -> SelectedRuntime {
    let capabilities = inner.capabilities();
    let needs_service = cfg.runtime.status_shim == StatusShimMode::Always
        || !capabilities.native_labels
        || !capabilities.native_status
        || !capabilities.native_parent;

    let mux: Arc<dyn Multiplexer> = if needs_service {
        let store = open_pane_store(paths);
        Arc::new(RuntimeService::new(
            inner,
            store,
            cfg.runtime.status_shim,
            current_self_exe(),
        ))
    } else {
        inner
    };

    SelectedRuntime {
        mux,
        backend,
        profile,
        experimental,
        capabilities,
    }
}

/// Selects and initializes the active terminal multiplexer runtime.
///
/// Precedence:
/// 1. `TCHELVIS_RUNTIME` (`"herdr"` or `"command:<profile>"`)
/// 2. `cfg.runtime.backend` / `cfg.runtime.profile`
/// 3. Autodetect: `HerdrClient::probe()`, then `$TMUX`, then `$ZELLIJ`, then `$TERN_PANE`
pub async fn select_runtime(cfg: &CockpitConfig, paths: &CockpitPaths) -> Result<SelectedRuntime> {
    let choice = if let Ok(raw) = std::env::var("TCHELVIS_RUNTIME") {
        if !raw.trim().is_empty() {
            Some(parse_env_runtime_spec(&raw)?)
        } else {
            None
        }
    } else {
        None
    };

    let choice = match choice {
        Some(c) => c,
        None => match resolve_configured_choice(cfg)? {
            Some(c) => c,
            None => autodetect_choice().await?,
        },
    };

    build_selected_runtime(choice, cfg, paths)
}

async fn autodetect_choice() -> Result<RuntimeChoice> {
    let herdr = HerdrClient::default();
    if herdr.probe().await.is_ok() {
        return Ok(RuntimeChoice::Herdr);
    }

    if std::env::var_os("TMUX").is_some_and(|v| !v.is_empty()) {
        return Ok(RuntimeChoice::Command("tmux".to_string()));
    }

    if std::env::var_os("ZELLIJ").is_some_and(|v| !v.is_empty()) {
        tracing::warn!(
            "autodetected experimental runtime profile 'zellij' from $ZELLIJ; tmux or herdr is recommended"
        );
        return Ok(RuntimeChoice::Command("zellij".to_string()));
    }

    if std::env::var_os("TERN_PANE").is_some_and(|v| !v.is_empty()) {
        tracing::warn!(
            "autodetected experimental runtime profile 'tern' from $TERN_PANE; tmux or herdr is recommended"
        );
        return Ok(RuntimeChoice::Command("tern".to_string()));
    }

    bail!(
        "no supported terminal multiplexer detected (checked herdr, $TMUX, $ZELLIJ, $TERN_PANE); run `tchelvis doctor` for diagnostics"
    )
}

fn build_selected_runtime(
    choice: RuntimeChoice,
    cfg: &CockpitConfig,
    paths: &CockpitPaths,
) -> Result<SelectedRuntime> {
    match choice {
        RuntimeChoice::Herdr => {
            let herdr = Arc::new(HerdrClient::default());
            Ok(wrap_runtime(
                herdr,
                "herdr".to_string(),
                None,
                false,
                cfg,
                paths,
            ))
        }
        RuntimeChoice::Command(profile_name) => {
            let profile = load_profile(&profile_name, Some(&paths.config_dir))?;
            let experimental = profile.experimental;
            if experimental {
                tracing::warn!(
                    profile = %profile.name,
                    "using experimental runtime profile"
                );
            }
            let cmd_runtime = Arc::new(CommandRuntime::new(profile)?);
            Ok(wrap_runtime(
                cmd_runtime,
                "command".to_string(),
                Some(profile_name),
                experimental,
                cfg,
                paths,
            ))
        }
    }
}

/// Decorator around a [`Multiplexer`] that emulates labels, parent links, and OSC 7501 status
/// tracking via [`PaneStore`] and `tchelvis exec` when the underlying backend lacks native support.
pub struct RuntimeService {
    inner: Arc<dyn Multiplexer>,
    store: Option<PaneStore>,
    status_shim: StatusShimMode,
    self_exe: PathBuf,
}

impl RuntimeService {
    pub fn new(
        inner: Arc<dyn Multiplexer>,
        store: Option<PaneStore>,
        status_shim: StatusShimMode,
        self_exe: PathBuf,
    ) -> Self {
        Self {
            inner,
            store,
            status_shim,
            self_exe,
        }
    }

    fn should_wrap_spawn(&self, req: &SpawnRequest) -> bool {
        if req.argv.is_empty() {
            return false;
        }
        match self.status_shim {
            StatusShimMode::Always => true,
            StatusShimMode::Never => false,
            StatusShimMode::Auto => !self.inner.capabilities().native_status,
        }
    }

    fn needs_store_merge(&self) -> bool {
        let caps = self.inner.capabilities();
        !caps.native_labels
            || !caps.native_parent
            || !caps.native_status
            || self.status_shim == StatusShimMode::Always
    }
}

fn merge_pane_with_record(
    pane: &mut Pane,
    rec: &PaneRecord,
    caps: Capabilities,
    allow_shim_status: bool,
) {
    if !caps.native_labels {
        for (k, v) in &rec.labels {
            pane.labels.entry(k.clone()).or_insert_with(|| v.clone());
        }
    }
    if !caps.native_parent && pane.parent.is_none() {
        pane.parent = rec
            .parent
            .clone()
            .or_else(|| rec.labels.get("cockpit.parent").cloned());
    }
    if (!caps.native_status || allow_shim_status) && pane.status.is_none() {
        if let Some(status) = &rec.status {
            pane.status = Some(status.clone());
            if pane.status_ms.is_none() {
                pane.status_ms = rec.status_ms;
            }
        }
    }
    if pane.created_ms.is_none() {
        pane.created_ms = rec.created_ms;
    }
}

impl Multiplexer for RuntimeService {
    fn backend_name(&self) -> &str {
        self.inner.backend_name()
    }

    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }

    fn probe(&self) -> BoxFuture<'_, Result<RuntimeInfo, RuntimeError>> {
        self.inner.probe()
    }

    fn list(&self) -> BoxFuture<'_, Result<Vec<Pane>, RuntimeError>> {
        Box::pin(async move {
            let mut panes = self.inner.list().await?;
            let Some(store) = &self.store else {
                return Ok(panes);
            };
            if !self.needs_store_merge() {
                return Ok(panes);
            }

            let backend = self.inner.backend_name();
            let caps = self.inner.capabilities();
            let allow_shim_status = self.status_shim == StatusShimMode::Always;
            let live_ids: Vec<String> = panes.iter().map(|p| p.id.clone()).collect();
            let now_ms = chrono::Utc::now().timestamp_millis();
            let _ =
                store.reconcile_missing(backend, &live_ids, now_ms, PANE_STORE_RECONCILE_TTL_MS);

            if let Ok(records) = store.list_panes(backend) {
                let by_id: HashMap<String, PaneRecord> = records
                    .into_iter()
                    .map(|r| (r.pane_id.clone(), r))
                    .collect();
                for pane in &mut panes {
                    if let Some(rec) = by_id.get(&pane.id) {
                        merge_pane_with_record(pane, rec, caps, allow_shim_status);
                    }
                    if !pane.is_finished() && pane.created_ms.is_none() {
                        if let Ok(ts) = store.ensure_seen(backend, &pane.id, now_ms) {
                            pane.created_ms = Some(ts);
                        }
                    }
                }
            }

            Ok(panes)
        })
    }

    fn get<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<Pane, RuntimeError>> {
        Box::pin(async move {
            let mut pane = self.inner.get(id).await?;
            let Some(store) = &self.store else {
                return Ok(pane);
            };
            if !self.needs_store_merge() {
                return Ok(pane);
            }
            let backend = self.inner.backend_name();
            if let Ok(Some(rec)) = store.get_pane(backend, &pane.id) {
                merge_pane_with_record(
                    &mut pane,
                    &rec,
                    self.inner.capabilities(),
                    self.status_shim == StatusShimMode::Always,
                );
            }
            if !pane.is_finished() && pane.created_ms.is_none() {
                let now_ms = chrono::Utc::now().timestamp_millis();
                if let Ok(ts) = store.ensure_seen(backend, &pane.id, now_ms) {
                    pane.created_ms = Some(ts);
                }
            }
            Ok(pane)
        })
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

    fn spawn(&self, mut req: SpawnRequest) -> BoxFuture<'_, Result<Pane, RuntimeError>> {
        Box::pin(async move {
            let parent = req.parent.clone();
            let labels = req.labels.clone();
            let spawn_token = if self.should_wrap_spawn(&req) {
                let tok = next_spawn_token();
                let backend = self.inner.backend_name().to_string();
                req.env
                    .insert("TCHELVIS_SPAWN_TOKEN".to_string(), tok.clone());
                req.env
                    .insert("TCHELVIS_BACKEND".to_string(), backend.clone());

                let orig_argv = std::mem::take(&mut req.argv);
                let mut wrapped = Vec::with_capacity(7 + orig_argv.len());
                wrapped.push(self.self_exe.to_string_lossy().into_owned());
                wrapped.push("exec".to_string());
                wrapped.push("--token".to_string());
                wrapped.push(tok.clone());
                wrapped.push("--backend".to_string());
                wrapped.push(backend);
                wrapped.push("--".to_string());
                wrapped.extend(orig_argv);
                req.argv = wrapped;
                Some(tok)
            } else {
                None
            };

            let mut pane = self.inner.spawn(req).await?;

            if let Some(store) = &self.store {
                let backend = self.inner.backend_name();
                let now_ms = chrono::Utc::now().timestamp_millis();
                if let Err(err) = store.upsert_spawn(
                    backend,
                    &pane.id,
                    spawn_token.as_deref(),
                    parent.as_deref(),
                    &labels,
                    now_ms,
                ) {
                    tracing::warn!(backend, pane_id = %pane.id, error = %err, "failed persisting spawned pane metadata");
                }
                if let Some(tok) = &spawn_token {
                    if let Err(err) = store.bind_spawn_token(backend, tok, &pane.id) {
                        tracing::warn!(backend, pane_id = %pane.id, error = %err, "failed binding spawn token");
                    }
                }
                if self.needs_store_merge() {
                    if let Ok(Some(rec)) = store.get_pane(backend, &pane.id) {
                        merge_pane_with_record(
                            &mut pane,
                            &rec,
                            self.inner.capabilities(),
                            self.status_shim == StatusShimMode::Always,
                        );
                    }
                }
            }

            Ok(pane)
        })
    }

    fn close<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), RuntimeError>> {
        Box::pin(async move {
            self.inner.close(id).await?;
            if let Some(store) = &self.store {
                let now_ms = chrono::Utc::now().timestamp_millis();
                let _ = store.mark_finished(self.inner.backend_name(), id, now_ms);
            }
            Ok(())
        })
    }

    fn set_labels<'a>(
        &'a self,
        id: &'a str,
        labels: &'a [(String, String)],
    ) -> BoxFuture<'a, Result<(), RuntimeError>> {
        Box::pin(async move {
            if self.inner.capabilities().native_labels {
                return self.inner.set_labels(id, labels).await;
            }
            let Some(store) = &self.store else {
                return Err(RuntimeError::Unsupported(
                    "PaneStore unavailable for emulated labels".to_string(),
                ));
            };
            let _ = self.inner.get(id).await?;
            store
                .set_labels(self.inner.backend_name(), id, labels)
                .map_err(RuntimeError::Other)
        })
    }

    fn events(&self) -> Option<mpsc::Receiver<PaneEvent>> {
        self.inner.events()
    }

    fn send_guarded_native<'a>(
        &'a self,
        id: &'a str,
        text: &'a str,
        mode: GuardedSendMode,
        timeout: Duration,
    ) -> BoxFuture<'a, Option<GuardedSendOutcome>> {
        self.inner.send_guarded_native(id, text, mode, timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::fake::FakeRuntime;
    use crate::runtime::model::{ProgramState, ProgramStatus};
    use tempfile::TempDir;

    struct NonNativeMux {
        inner: FakeRuntime,
    }

    impl Multiplexer for NonNativeMux {
        fn backend_name(&self) -> &str {
            "fake-non-native"
        }

        fn capabilities(&self) -> Capabilities {
            Capabilities::default()
        }

        fn probe(&self) -> BoxFuture<'_, Result<RuntimeInfo, RuntimeError>> {
            self.inner.probe()
        }

        fn list(&self) -> BoxFuture<'_, Result<Vec<Pane>, RuntimeError>> {
            Box::pin(async move {
                let mut panes = self.inner.list().await?;
                for p in &mut panes {
                    p.labels.clear();
                    p.parent = None;
                    p.status = None;
                }
                Ok(panes)
            })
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

    fn make_store() -> (TempDir, PaneStore) {
        let dir = tempfile::tempdir().unwrap();
        let orch = OrchStore::open(&dir.path().join("orch.db")).unwrap();
        let store = PaneStore::new(orch);
        store.ensure_schema().unwrap();
        (dir, store)
    }

    #[test]
    fn parse_env_runtime_spec_handles_herdr_and_command_profiles() {
        assert_eq!(
            parse_env_runtime_spec("herdr").unwrap(),
            RuntimeChoice::Herdr
        );
        assert_eq!(
            parse_env_runtime_spec("command:tmux").unwrap(),
            RuntimeChoice::Command("tmux".to_string())
        );
        assert_eq!(
            parse_env_runtime_spec("tmux").unwrap(),
            RuntimeChoice::Command("tmux".to_string())
        );
        assert!(parse_env_runtime_spec("command:").is_err());
        assert!(parse_env_runtime_spec("unknown").is_err());
    }

    #[test]
    fn resolve_configured_choice_respects_backend_and_profile() {
        let mut cfg = CockpitConfig::default();
        assert_eq!(resolve_configured_choice(&cfg).unwrap(), None);

        cfg.runtime.backend = Some("herdr".to_string());
        assert_eq!(
            resolve_configured_choice(&cfg).unwrap(),
            Some(RuntimeChoice::Herdr)
        );

        cfg.runtime.backend = Some("command".to_string());
        assert!(resolve_configured_choice(&cfg).is_err());

        cfg.runtime.profile = Some("tmux".to_string());
        assert_eq!(
            resolve_configured_choice(&cfg).unwrap(),
            Some(RuntimeChoice::Command("tmux".to_string()))
        );
    }

    #[tokio::test]
    async fn runtime_service_emulates_labels_parent_and_wraps_spawn_argv() {
        let (_dir, store) = make_store();
        let fake = FakeRuntime::new();
        let inner = Arc::new(NonNativeMux {
            inner: fake.clone(),
        });
        let svc = RuntimeService::new(
            inner,
            Some(store.clone()),
            StatusShimMode::Auto,
            PathBuf::from("/usr/local/bin/tchelvis"),
        );

        let pane = svc
            .spawn(SpawnRequest {
                cwd: PathBuf::from("/tmp"),
                argv: vec!["claude".to_string(), "--print".to_string()],
                name: Some("worker-1".to_string()),
                env: Default::default(),
                parent: Some("parent-0".to_string()),
                labels: vec![("cockpit.orch.role".to_string(), "worker".to_string())],
                first_message: "hello".to_string(),
            })
            .await
            .unwrap();

        let spawns = fake.recorded_spawns();
        assert_eq!(spawns.len(), 1);
        assert_eq!(spawns[0].agent_argv[0], "/usr/local/bin/tchelvis");
        assert_eq!(spawns[0].agent_argv[1], "exec");
        assert_eq!(spawns[0].agent_argv[2], "--token");
        let token = spawns[0].agent_argv[3].clone();
        assert_eq!(spawns[0].agent_argv[4], "--backend");
        assert_eq!(spawns[0].agent_argv[5], "fake-non-native");
        assert_eq!(spawns[0].agent_argv[6], "--");
        assert_eq!(&spawns[0].agent_argv[7..], &["claude", "--print"]);

        store
            .upsert_status_by_token(
                &token,
                &ProgramStatus {
                    state: ProgramState::Working,
                    msg: Some("busy".to_string()),
                    ..Default::default()
                },
                1234,
            )
            .unwrap();

        svc.set_labels(
            &pane.id,
            &[("cockpit.state".to_string(), "idle".to_string())],
        )
        .await
        .unwrap();

        let fetched = svc.get(&pane.id).await.unwrap();
        assert_eq!(fetched.parent.as_deref(), Some("parent-0"));
        assert_eq!(
            fetched.labels.get("cockpit.orch.role").map(String::as_str),
            Some("worker")
        );
        assert_eq!(
            fetched.labels.get("cockpit.state").map(String::as_str),
            Some("idle")
        );
        assert_eq!(
            fetched.status.as_ref().map(|s| s.state),
            Some(ProgramState::Working)
        );
    }

    #[test]
    fn resolve_caller_pane_env_with_checks_tern_pane_and_precedence() {
        let tern_only = resolve_caller_pane_env_with(|k| match k {
            "TERN_PANE" => Some(" 25769803802 ".to_string()),
            _ => None,
        });
        assert_eq!(tern_only.as_deref(), Some("25769803802"));

        let hc_wins = resolve_caller_pane_env_with(|k| match k {
            "HC_TERMINAL_ID" => Some("t1".to_string()),
            "TERN_PANE" => Some("25769803802".to_string()),
            _ => None,
        });
        assert_eq!(hc_wins.as_deref(), Some("t1"));
    }

    #[tokio::test]
    async fn runtime_service_populates_stable_created_ms_for_preexisting_live_panes() {
        let (_dir, store) = make_store();
        let fake = FakeRuntime::new();
        let spawned = fake
            .spawn(SpawnRequest {
                cwd: PathBuf::from("/tmp"),
                argv: vec!["bash".to_string()],
                name: Some("coord".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();

        struct NoCreatedMsMux {
            inner: FakeRuntime,
        }
        impl Multiplexer for NoCreatedMsMux {
            fn backend_name(&self) -> &str {
                "command"
            }
            fn capabilities(&self) -> Capabilities {
                Capabilities::default()
            }
            fn probe(&self) -> BoxFuture<'_, Result<RuntimeInfo, RuntimeError>> {
                self.inner.probe()
            }
            fn list(&self) -> BoxFuture<'_, Result<Vec<Pane>, RuntimeError>> {
                Box::pin(async move {
                    let mut panes = self.inner.list().await?;
                    for p in &mut panes {
                        p.created_ms = None;
                    }
                    Ok(panes)
                })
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

        let svc = RuntimeService::new(
            Arc::new(NoCreatedMsMux { inner: fake }),
            Some(store),
            StatusShimMode::Auto,
            PathBuf::from("tchelvis"),
        );

        let first = svc.get(&spawned.id).await.unwrap();
        let created = first.created_ms.expect("created_ms should be populated");
        let second = svc.list().await.unwrap();
        let listed = second.into_iter().find(|p| p.id == spawned.id).unwrap();
        assert_eq!(listed.created_ms, Some(created));
    }
}
