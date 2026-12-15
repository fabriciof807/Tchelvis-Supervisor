use crate::loops::process::{run_process, Limits, Outcome, SystemClock};
use anyhow::{bail, Context, Result};
use std::collections::BTreeSet;
use std::ffi::{CString, OsString};
use std::fs;
use std::io::Write;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const BASE_ALLOWED_ENV: &[&str] = &["PATH", "HOME", "LANG", "TERM"];
pub const AGY_TOKEN_REL: &str = ".gemini/antigravity-cli/antigravity-oauth-token";
pub const PI_UNRECOGNIZED: &str =
    "instalação do pi não reconhecida (só a instalação gerenciada em ~/.pi/agent é suportada)";
/// What a stage may see of the pi home: never `settings.json`, `AGENTS.md`, extensions or sessions.
const PI_INSTALL_MOUNTS: &[&str] = &[
    ".pi/agent/install",
    ".local/share/pi-node",
    ".pi/agent/auth.json",
    ".pi/agent/models-store.json",
    ".pi/agent/models.json",
];
pub const AGY_LOGIN_DIR_REL: &str = "loops/agy-login";
pub const AGY_TOKEN_FILE: &str = "antigravity-oauth-token";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgyCredentialSource {
    LoopLogin,
    DefaultFile,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyCredential {
    pub source: AgyCredentialSource,
    pub path: PathBuf,
}

/// The one file each CLI needs from the home directory, always read-only. Measured on 2026-11-23.
const ADAPTER_CREDENTIALS: &[(&str, Option<&str>)] = &[
    ("claude", Some(".claude/.credentials.json")),
    ("agy", Some(AGY_TOKEN_REL)),
    ("opencode", None),
    ("pi", None),
];
const TCHELVIS_HOME_DIRS: &[&str] = &[
    ".config/tchelvis",
    ".local/share/tchelvis",
    ".local/state/tchelvis",
];

static PROBE_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Empty temporary directory used as the read-only workspace of tool-less `diff_only` stages.
pub struct ProbeTempDir {
    path: PathBuf,
}

impl ProbeTempDir {
    pub fn new(base: &Path) -> Result<Self> {
        fs::create_dir_all(base).with_context(|| {
            format!(
                "falha ao criar diretório base do probe temporário: {}",
                base.display()
            )
        })?;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = PROBE_TEMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = base.join(format!(
            "probe-{}-{}-{}-{}",
            std::process::id(),
            nanos,
            seq,
            "empty"
        ));
        fs::create_dir(&path).with_context(|| {
            format!(
                "falha ao criar diretório temporário vazio em {}",
                path.display()
            )
        })?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        Ok(Self { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ProbeTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxedCommand {
    pub argv: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
    pub cwd: PathBuf,
}

pub trait Sandbox {
    fn kind(&self) -> &'static str;
    fn agy_state_dir(&self) -> Option<&Path> {
        None
    }
    fn agy_session_env(&self) -> &[(String, String)] {
        &[]
    }
    fn build_cache_upper(&self) -> Option<PathBuf> {
        None
    }
    fn extra_activity_dirs(&self) -> Vec<PathBuf> {
        self.build_cache_upper().into_iter().collect()
    }
    fn check(&self, workspace: &Path) -> Result<Vec<String>>;
    fn wrap(&self, argv: &[OsString], workspace: &Path) -> Result<SandboxedCommand>;
    /// Wraps a tool-less `diff_only` stage in an isolated empty directory mounted read-only.
    fn wrap_readonly_empty(&self, argv: &[OsString], workspace: &Path) -> Result<SandboxedCommand> {
        self.wrap(argv, workspace)
    }
    fn wrap_command(&self, argv: &[OsString], workspace: &Path) -> Result<SandboxedCommand> {
        self.wrap(argv, workspace)
    }
    /// Wraps a command for `[[gate.smoke]]`, exposing only `x11_dir` when a virtual display is
    /// active. Non-bwrap sandboxes already share the host filesystem.
    fn wrap_command_with_display(
        &self,
        argv: &[OsString],
        workspace: &Path,
        _x11_dir: Option<&Path>,
    ) -> Result<SandboxedCommand> {
        self.wrap_command(argv, workspace)
    }
    fn wrap_with_extra_env(
        &self,
        argv: &[OsString],
        workspace: &Path,
        extra_env: &[(&str, &str)],
    ) -> Result<SandboxedCommand> {
        let mut cmd = self.wrap(argv, workspace)?;
        apply_extra_env(&mut cmd.env, extra_env);
        Ok(cmd)
    }
}

fn is_symlink_component(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink())
}

fn open_dir_nofollow_segments(root: &Path, segments: &[&str]) -> Option<OwnedFd> {
    let root_raw = root.to_str()?;
    let root_c = CString::new(root_raw).ok()?;
    let root_fd = unsafe {
        libc::open(
            root_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if root_fd < 0 {
        return None;
    }
    let mut cur = unsafe { OwnedFd::from_raw_fd(root_fd) };
    for seg in segments {
        let c_seg = CString::new(*seg).ok()?;
        let fd = unsafe {
            libc::openat(
                cur.as_raw_fd(),
                c_seg.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return None;
        }
        cur = unsafe { OwnedFd::from_raw_fd(fd) };
    }
    Some(cur)
}

fn dir_owned_by_current_user(dir_fd: &OwnedFd) -> bool {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(dir_fd.as_raw_fd(), &mut st) } < 0 {
        return false;
    }
    (st.st_mode & libc::S_IFMT) == libc::S_IFDIR && st.st_uid == unsafe { libc::geteuid() }
}

fn regular_non_empty_file_nofollow_owned(dir_fd: BorrowedFd<'_>, name: &str) -> bool {
    let Ok(c_name) = CString::new(name) else {
        return false;
    };
    let fd = unsafe {
        libc::openat(
            dir_fd.as_raw_fd(),
            c_name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return false;
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(owned.as_raw_fd(), &mut st) } < 0 {
        return false;
    }
    (st.st_mode & libc::S_IFMT) == libc::S_IFREG
        && st.st_size > 0
        && st.st_uid == unsafe { libc::geteuid() }
}

/// Single credential resolver for `agy`: loop login under `<state_dir>/loops/agy-login/` first
/// (when `state_dir` is provided, i.e. bwrap), then `<home_dir>/.gemini/antigravity-cli/`.
pub fn resolve_agy_credential(home_dir: &Path, state_dir: Option<&Path>) -> Option<AgyCredential> {
    if let Some(state_dir) = state_dir {
        if !is_symlink_component(state_dir) {
            if let Some(login_dir_fd) =
                open_dir_nofollow_segments(state_dir, &["loops", "agy-login"])
            {
                if dir_owned_by_current_user(&login_dir_fd)
                    && regular_non_empty_file_nofollow_owned(login_dir_fd.as_fd(), AGY_TOKEN_FILE)
                {
                    return Some(AgyCredential {
                        source: AgyCredentialSource::LoopLogin,
                        path: state_dir.join(AGY_LOGIN_DIR_REL).join(AGY_TOKEN_FILE),
                    });
                }
            }
        }
    }

    let path = home_dir.join(AGY_TOKEN_REL);
    fs::metadata(&path)
        .is_ok_and(|meta| meta.is_file() && meta.len() > 0)
        .then_some(AgyCredential {
            source: AgyCredentialSource::DefaultFile,
            path,
        })
}

pub(crate) fn apply_extra_env(env: &mut Vec<(OsString, OsString)>, extra_env: &[(&str, &str)]) {
    for &(k, v) in extra_env {
        if let Some(entry) = env.iter_mut().find(|(ek, _)| ek == std::ffi::OsStr::new(k)) {
            entry.1 = OsString::from(v);
        } else {
            env.push((OsString::from(k), OsString::from(v)));
        }
    }
}

fn current_env_pairs() -> Vec<(OsString, OsString)> {
    std::env::vars_os().collect()
}

fn build_clean_env<K: AsRef<std::ffi::OsStr>, V: AsRef<std::ffi::OsStr>>(
    env_pass: &[String],
    source: &[(K, V)],
) -> Vec<(OsString, OsString)> {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut result = Vec::new();

    let lookup = |name: &str| -> Option<OsString> {
        source.iter().find_map(|(k, v)| {
            if k.as_ref() == std::ffi::OsStr::new(name) {
                Some(v.as_ref().to_os_string())
            } else {
                None
            }
        })
    };

    for &name in BASE_ALLOWED_ENV {
        if seen.insert(name.to_string()) {
            if let Some(val) = lookup(name) {
                result.push((OsString::from(name), val));
            }
        }
    }
    for name in env_pass {
        if seen.insert(name.clone()) {
            if let Some(val) = lookup(name) {
                result.push((OsString::from(name), val));
            }
        }
    }
    result
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    meta.is_file() && (meta.permissions().mode() & 0o111) != 0
}

fn find_in_path(bin: &str, path_var: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let path_var = path_var?;
    for dir in std::env::split_paths(path_var) {
        let candidate = dir.join(bin);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiInstall {
    pub agent_dir: PathBuf,
    pub version: String,
}

/// The only install layout `pi` stages accept: the managed one, whose `pi` on PATH resolves into
/// `<home>/.pi/agent/bin`, with a sane `install/current-version`.
pub fn pi_managed_install(
    home: &Path,
    path_var: Option<&std::ffi::OsStr>,
) -> std::result::Result<PiInstall, String> {
    let unrecognized = || PI_UNRECOGNIZED.to_string();
    let bin = find_in_path("pi", path_var).ok_or_else(unrecognized)?;
    let real = fs::canonicalize(&bin).map_err(|_| unrecognized())?;
    let agent_dir = home.join(".pi/agent");
    let managed = fs::canonicalize(agent_dir.join("bin/pi")).map_err(|_| unrecognized())?;
    if real != managed {
        return Err(unrecognized());
    }
    let version_path = agent_dir.join("install/current-version");
    let meta = fs::symlink_metadata(&version_path).map_err(|_| unrecognized())?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(unrecognized());
    }
    let raw = fs::read_to_string(&version_path).map_err(|_| unrecognized())?;
    let version = raw.trim();
    let safe = !version.is_empty()
        && version.len() <= 64
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'));
    if !safe {
        return Err(unrecognized());
    }
    Ok(PiInstall {
        agent_dir,
        version: version.to_string(),
    })
}

fn is_path_writable_by_current_user(path: &Path) -> bool {
    let Some(s) = path.to_str() else {
        return false;
    };
    let Ok(c) = CString::new(s) else {
        return false;
    };
    // SAFETY: c is a NUL-terminated path string; access(W_OK) queries permissions only.
    unsafe { libc::access(c.as_ptr(), libc::W_OK) == 0 }
}

fn probe_workspace_writable(workspace: &Path) -> Result<()> {
    if !workspace.is_dir() {
        bail!(
            "workspace não existe ou não é diretório: {}",
            workspace.display()
        );
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let probe_path = workspace.join(format!(
        ".tchelvis-sandbox-probe-{}-{nanos}",
        std::process::id()
    ));
    let token = format!("probe-{nanos}");
    fs::write(&probe_path, &token).with_context(|| {
        format!(
            "falha ao escrever sonda no workspace {}",
            workspace.display()
        )
    })?;
    let read_back = fs::read_to_string(&probe_path);
    let _ = fs::remove_file(&probe_path);
    let read_back = read_back.context("falha ao ler sonda no workspace")?;
    if read_back != token {
        bail!("conteúdo inesperado na sonda do workspace");
    }
    Ok(())
}

/// Host facilities reachable from inside the workspace, checked against `root` (the real `/` in
/// production, a fake rootfs in tests).
pub(crate) fn host_exposures(root: &Path) -> Vec<String> {
    let mut exposures = Vec::new();

    for rel in [
        "var/run/docker.sock",
        "run/docker.sock",
        "var/lib/incus/unix.socket",
        "run/incus/unix.socket",
    ] {
        let p = root.join(rel);
        if fs::symlink_metadata(&p).is_ok() && is_path_writable_by_current_user(&p) {
            exposures.push(format!("socket gravável acessível: /{rel}"));
        }
    }

    if root == Path::new("/") {
        if let Some(sudo_bin) = find_in_path("sudo", std::env::var_os("PATH").as_deref()) {
            let ok = Command::new(sudo_bin)
                .args(["-n", "true"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if ok {
                exposures.push("sudo sem senha disponível (sudo -n true)".to_string());
            }
        }
        if find_in_path("hc", std::env::var_os("PATH").as_deref()).is_some() {
            exposures.push("hc disponível no PATH (acesso a outros terminais)".to_string());
        }
    }

    exposures
}

pub struct InheritedSandbox {
    pub env_pass: Vec<String>,
    pub root: PathBuf,
    pub test_container_marker: bool,
}

impl InheritedSandbox {
    pub fn new(env_pass: Vec<String>) -> Self {
        #[cfg(debug_assertions)]
        let test_container_marker =
            std::env::var_os("TCHELVIS_TEST_CONTAINER").is_some_and(|v| !v.is_empty());
        #[cfg(not(debug_assertions))]
        let test_container_marker = false;
        Self {
            env_pass,
            root: PathBuf::from("/"),
            test_container_marker,
        }
    }

    pub fn wrap_with_env<K: AsRef<str>, V: AsRef<str>>(
        &self,
        argv: &[OsString],
        workspace: &Path,
        env_source: &[(K, V)],
    ) -> Result<SandboxedCommand> {
        if argv.is_empty() {
            bail!("comando vazio");
        }
        let source: Vec<(&str, &str)> = env_source
            .iter()
            .map(|(k, v)| (k.as_ref(), v.as_ref()))
            .collect();
        Ok(SandboxedCommand {
            argv: argv.to_vec(),
            env: build_clean_env(&self.env_pass, &source),
            cwd: workspace.to_path_buf(),
        })
    }

    fn detect_shared_writable_mounts(&self) -> Vec<String> {
        let mountinfo_path = self.root.join("proc/self/mountinfo");
        let Ok(raw) = fs::read_to_string(&mountinfo_path) else {
            return Vec::new();
        };
        let mut exposures = Vec::new();
        for line in raw.lines() {
            let Some((left, right)) = line.split_once(" - ") else {
                continue;
            };
            let left_fields: Vec<&str> = left.split_whitespace().collect();
            let right_fields: Vec<&str> = right.split_whitespace().collect();
            if left_fields.len() < 6 || right_fields.is_empty() {
                continue;
            }
            let mount_root = left_fields[3];
            let mount_point = left_fields[4];
            let options = left_fields[5];
            let fstype = right_fields[0];

            if !options.split(',').any(|o| o == "rw") {
                continue;
            }
            if mount_point == "/"
                || mount_point.starts_with("/dev")
                || mount_point.starts_with("/proc")
                || mount_point.starts_with("/sys")
                || mount_point.starts_with("/run")
                || mount_point.starts_with("/tmp")
            {
                continue;
            }
            if matches!(
                fstype,
                "proc"
                    | "sysfs"
                    | "tmpfs"
                    | "devtmpfs"
                    | "devpts"
                    | "cgroup"
                    | "cgroup2"
                    | "pstore"
                    | "efivarfs"
                    | "securityfs"
                    | "debugfs"
                    | "tracefs"
                    | "configfs"
                    | "fusectl"
                    | "mqueue"
                    | "hugetlbfs"
                    | "ramfs"
                    | "autofs"
            ) {
                continue;
            }
            let is_external_share = mount_root != "/"
                || options.split(',').any(|o| o == "idmapped")
                || matches!(fstype, "virtiofs" | "9p" | "nfs" | "nfs4" | "cifs");
            if is_external_share {
                exposures.push(format!("montagem gravável compartilhada: {mount_point}"));
            }
        }
        exposures
    }
}

impl Sandbox for InheritedSandbox {
    fn kind(&self) -> &'static str {
        "inherited"
    }

    fn check(&self, workspace: &Path) -> Result<Vec<String>> {
        let markers = [
            self.root.join("run/systemd/container"),
            self.root.join(".dockerenv"),
            self.root.join("run/.containerenv"),
        ];
        #[cfg(debug_assertions)]
        let marker_ok = self.test_container_marker || markers.iter().any(|p| p.exists());
        #[cfg(not(debug_assertions))]
        let marker_ok = markers.iter().any(|p| p.exists());
        if !marker_ok {
            bail!(
                "sandbox 'inherited' exige execução dentro de um container (/run/systemd/container, /.dockerenv ou /run/.containerenv não encontrado)"
            );
        }

        probe_workspace_writable(workspace)?;

        let mut exposures = host_exposures(&self.root);
        exposures.extend(self.detect_shared_writable_mounts());
        Ok(exposures)
    }

    fn wrap(&self, argv: &[OsString], workspace: &Path) -> Result<SandboxedCommand> {
        if argv.is_empty() {
            bail!("comando vazio");
        }
        let env_pairs = current_env_pairs();
        Ok(SandboxedCommand {
            argv: argv.to_vec(),
            env: build_clean_env(&self.env_pass, &env_pairs),
            cwd: workspace.to_path_buf(),
        })
    }
}

/// Wraps a stage command with the one place that knows per-provider environment rules: the
/// opencode key reaches only `opencode`, and `pi` under `inherited` gets a private agent dir whose
/// credential files are symlinks into the real `~/.pi/agent`, never the files themselves.
fn apply_provider_env(
    sandbox: &dyn Sandbox,
    provider: crate::loops::workflow::Provider,
    mut cmd: SandboxedCommand,
    scratch: &Path,
    opencode_api_key: Option<&str>,
) -> Result<SandboxedCommand> {
    cmd.env.retain(|(k, _)| k != "OPENCODE_API_KEY");
    if provider == crate::loops::workflow::Provider::Opencode {
        if let Some(key) = opencode_api_key.filter(|k| !k.is_empty()) {
            apply_extra_env(&mut cmd.env, &[("OPENCODE_API_KEY", key)]);
        }
    }
    // Only the unsandboxed mode needs the session bus: `agy` reads its login from the keyring.
    if provider == crate::loops::workflow::Provider::Agy && sandbox.kind() == "none" {
        let pairs: Vec<(&str, &str)> = sandbox
            .agy_session_env()
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        apply_extra_env(&mut cmd.env, &pairs);
    }
    if provider == crate::loops::workflow::Provider::Pi && sandbox.kind() == "inherited" {
        let agent_dir = scratch.join("pi-agent");
        // A leftover from an earlier call may hold a `settings.json` the stage must not see.
        let _ = fs::remove_dir_all(&agent_dir);
        fs::create_dir_all(&agent_dir).with_context(|| {
            format!(
                "falha ao criar o diretório de agente do pi: {}",
                agent_dir.display()
            )
        })?;
        fs::set_permissions(&agent_dir, fs::Permissions::from_mode(0o700)).with_context(|| {
            format!(
                "falha ao restringir o diretório de agente do pi: {}",
                agent_dir.display()
            )
        })?;
        let home = cmd
            .env
            .iter()
            .find(|(k, _)| k == "HOME")
            .map(|(_, v)| PathBuf::from(v));
        if let Some(home) = home {
            for name in ["auth.json", "models-store.json", "models.json"] {
                let target = home.join(".pi/agent").join(name);
                if !target.is_file() {
                    continue;
                }
                let link = agent_dir.join(name);
                let _ = fs::remove_file(&link);
                std::os::unix::fs::symlink(&target, &link).with_context(|| {
                    format!("falha ao vincular '{}' no agente do pi", target.display())
                })?;
            }
        }
        let dir = agent_dir.to_string_lossy().into_owned();
        apply_extra_env(&mut cmd.env, &[("PI_CODING_AGENT_DIR", dir.as_str())]);
    }
    Ok(cmd)
}

/// Wraps a stage command with the one place that knows per-provider environment rules: the
/// opencode key reaches only `opencode`, and `pi` under `inherited` gets a private agent dir whose
/// credential files are symlinks into the real `~/.pi/agent`, never the files themselves.
pub fn wrap_for_provider(
    sandbox: &dyn Sandbox,
    provider: crate::loops::workflow::Provider,
    argv: &[OsString],
    workspace: &Path,
    scratch: &Path,
    opencode_api_key: Option<&str>,
) -> Result<SandboxedCommand> {
    let cmd = match (provider, opencode_api_key.filter(|k| !k.is_empty())) {
        (crate::loops::workflow::Provider::Opencode, Some(key)) => {
            sandbox.wrap_with_extra_env(argv, workspace, &[("OPENCODE_API_KEY", key)])?
        }
        _ => sandbox.wrap(argv, workspace)?,
    };
    apply_provider_env(sandbox, provider, cmd, scratch, opencode_api_key)
}

/// Like [`wrap_for_provider`], but runs a tool-less `diff_only` stage in an isolated empty
/// directory mounted read-only instead of the workspace, omitting workspace cache overlays.
pub fn wrap_for_provider_readonly_empty(
    sandbox: &dyn Sandbox,
    provider: crate::loops::workflow::Provider,
    argv: &[OsString],
    empty_dir: &Path,
    scratch: &Path,
    opencode_api_key: Option<&str>,
) -> Result<SandboxedCommand> {
    let cmd = sandbox.wrap_readonly_empty(argv, empty_dir)?;
    apply_provider_env(sandbox, provider, cmd, scratch, opencode_api_key)
}

/// Wraps a deterministic `command` stage inside the configured sandbox without LLM credentials.
pub fn wrap_for_command(
    sandbox: &dyn Sandbox,
    command: &str,
    workspace: &Path,
) -> Result<SandboxedCommand> {
    let argv = [
        OsString::from("/bin/sh"),
        OsString::from("-c"),
        OsString::from(command),
    ];
    let mut cmd = sandbox.wrap_command(&argv, workspace)?;
    cmd.env.retain(|(k, _)| k != "OPENCODE_API_KEY");
    Ok(cmd)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildCacheMount {
    pub env_var: String,
    pub mount_point: PathBuf,
    pub lower_dir: Option<PathBuf>,
    pub overlay_root: Option<PathBuf>,
}

pub struct BwrapSandbox {
    pub home_ro: Vec<String>,
    pub home_overlay: Vec<String>,
    pub command_network: bool,
    pub env_pass: Vec<String>,
    pub state_dir: PathBuf,
    overlay_root: Option<PathBuf>,
    build_cache: Option<BuildCacheMount>,
    workspace_cache_overlays: Vec<crate::loops::caches::WorkspaceCacheOverlay>,
    /// tchelvis' own directories, hidden from every stage wherever they are.
    private_dirs: Vec<PathBuf>,
}

impl BwrapSandbox {
    pub fn new(home_ro: Vec<String>, env_pass: Vec<String>, state_dir: PathBuf) -> Self {
        Self {
            home_ro,
            home_overlay: Vec::new(),
            command_network: true,
            env_pass,
            private_dirs: vec![state_dir.clone()],
            state_dir,
            overlay_root: None,
            build_cache: None,
            workspace_cache_overlays: Vec::new(),
        }
    }

    pub fn with_home_overlay(mut self, home_overlay: Vec<String>) -> Self {
        self.home_overlay = home_overlay;
        self
    }

    pub fn with_command_network(mut self, command_network: bool) -> Self {
        self.command_network = command_network;
        self
    }

    pub fn with_overlay_root(mut self, overlay_root: PathBuf) -> Self {
        self.overlay_root = Some(overlay_root);
        self
    }

    pub fn with_build_cache(mut self, mount: BuildCacheMount) -> Self {
        self.build_cache = Some(mount);
        self
    }

    pub fn with_workspace_cache_overlays(
        mut self,
        overlays: Vec<crate::loops::caches::WorkspaceCacheOverlay>,
    ) -> Self {
        self.workspace_cache_overlays = overlays;
        self
    }

    pub fn with_private_dirs(mut self, dirs: Vec<PathBuf>) -> Self {
        self.private_dirs.extend(dirs);
        self
    }

    /// Whether `path` is one of tchelvis' own directories, inside one, or above one.
    fn reaches_tchelvis(&self, home: &Path, path: &Path) -> bool {
        let touches = |own: &Path| path.starts_with(own) || own.starts_with(path);
        let default_dirs = TCHELVIS_HOME_DIRS.iter().map(|rel| home.join(rel));
        (path.starts_with(home) && default_dirs.into_iter().any(|own| touches(&own)))
            || self
                .private_dirs
                .iter()
                .any(|own| touches(own) || fs::canonicalize(own).is_ok_and(|real| touches(&real)))
    }

    /// tchelvis' own directories that the replaced home, `/tmp` and `/run` do not already hide.
    fn exposed_private_dirs(&self, home: &Path) -> BTreeSet<PathBuf> {
        self.private_dirs
            .iter()
            .filter_map(|dir| fs::canonicalize(dir).ok())
            .filter(|dir| {
                ![home, Path::new("/tmp"), Path::new("/run")]
                    .iter()
                    .any(|hidden| dir.starts_with(hidden))
            })
            .collect()
    }

    /// What the CLI named by `program` needs from the home directory, as `(source, destination)`
    /// read-only binds: its own executable and its credential, never the directories around them.
    fn adapter_binds(
        &self,
        program: &std::ffi::OsStr,
        home: &Path,
        path_var: Option<&std::ffi::OsStr>,
    ) -> Result<Vec<(PathBuf, PathBuf)>> {
        let Some((name, credential)) = ADAPTER_CREDENTIALS
            .iter()
            .find(|(name, _)| program == std::ffi::OsStr::new(name))
        else {
            return Ok(Vec::new());
        };
        let mut binds = Vec::new();
        if let Some(bin) = find_in_path(name, path_var) {
            let real = fs::canonicalize(&bin).unwrap_or_else(|_| bin.clone());
            let path_dirs: Vec<PathBuf> = path_var
                .map(|p| std::env::split_paths(p).collect())
                .unwrap_or_default();
            if real != bin && real.starts_with(home) && !self.reaches_tchelvis(home, &real) {
                // The directory of the real executable may hold files it loads; a directory of the
                // PATH holds unrelated programs, and one above tchelvis' own holds its state.
                match real.parent() {
                    Some(dir)
                        if !path_dirs.iter().any(|p| p == dir)
                            && !self.reaches_tchelvis(home, dir) =>
                    {
                        binds.push((dir.to_path_buf(), dir.to_path_buf()));
                    }
                    _ => binds.push((real.clone(), real.clone())),
                }
            }
            // The managed launcher finds its install by following its own symlink, so a regular
            // file at `bin` would make it look in `~/.local`; see `adapter_symlinks`.
            if bin.starts_with(home) && *name != "pi" {
                binds.push((real, bin));
            }
        }
        if *name == "agy" {
            if let Some(cred) = resolve_agy_credential(home, Some(&self.state_dir)) {
                binds.push((cred.path, home.join(AGY_TOKEN_REL)));
            }
        } else if *name == "pi" {
            pi_managed_install(home, path_var).map_err(anyhow::Error::msg)?;
            for rel in PI_INSTALL_MOUNTS {
                let path = home.join(rel);
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if meta.file_type().is_symlink()
                    || !(meta.is_file() || meta.is_dir())
                    || self.reaches_tchelvis(home, &path)
                {
                    continue;
                }
                binds.push((path.clone(), path));
            }
        } else if let Some(rel) = credential {
            let file = home.join(rel);
            if file.is_file() {
                binds.push((file.clone(), file));
            }
        }
        Ok(binds)
    }

    /// Symlinks `(target, link)` the CLI needs inside the replaced home: only the `pi` launcher,
    /// which resolves its own symlink to find `~/.pi/agent/install`.
    fn adapter_symlinks(
        &self,
        program: &std::ffi::OsStr,
        home: &Path,
        path_var: Option<&std::ffi::OsStr>,
    ) -> Vec<(PathBuf, PathBuf)> {
        if program != std::ffi::OsStr::new("pi") {
            return Vec::new();
        }
        let Some(bin) = find_in_path("pi", path_var).filter(|b| b.starts_with(home)) else {
            return Vec::new();
        };
        let real = fs::canonicalize(&bin).unwrap_or_else(|_| bin.clone());
        vec![(real, bin)]
    }

    fn wrap_clean(
        &self,
        argv: &[OsString],
        workspace: &Path,
        clean_env: Vec<(OsString, OsString)>,
    ) -> Result<SandboxedCommand> {
        self.wrap_clean_opts_display(argv, workspace, clean_env, true, None)
    }

    pub fn wrap_readonly_empty(
        &self,
        argv: &[OsString],
        workspace: &Path,
    ) -> Result<SandboxedCommand> {
        let env_pairs = current_env_pairs();
        let clean_env = build_clean_env(&self.env_pass, &env_pairs);
        self.wrap_clean_opts_display_mode(argv, workspace, clean_env, true, None, true)
    }

    fn wrap_clean_opts(
        &self,
        argv: &[OsString],
        workspace: &Path,
        clean_env: Vec<(OsString, OsString)>,
        share_net: bool,
    ) -> Result<SandboxedCommand> {
        self.wrap_clean_opts_display(argv, workspace, clean_env, share_net, None)
    }

    /// Wraps a command for a smoke gate. `x11_dir` is an Xvfb socket directory on the host; bwrap
    /// replaces `/tmp`, so the directory is bound after the tmpfs to make the display reachable.
    pub fn wrap_command_with_display(
        &self,
        argv: &[OsString],
        workspace: &Path,
        x11_dir: Option<&Path>,
    ) -> Result<SandboxedCommand> {
        let env_pairs = current_env_pairs();
        let clean_env = build_clean_env(&self.env_pass, &env_pairs);
        self.wrap_clean_opts_display(argv, workspace, clean_env, self.command_network, x11_dir)
    }

    fn wrap_clean_opts_display(
        &self,
        argv: &[OsString],
        workspace: &Path,
        clean_env: Vec<(OsString, OsString)>,
        share_net: bool,
        x11_dir: Option<&Path>,
    ) -> Result<SandboxedCommand> {
        self.wrap_clean_opts_display_mode(argv, workspace, clean_env, share_net, x11_dir, false)
    }

    fn wrap_clean_opts_display_mode(
        &self,
        argv: &[OsString],
        workspace: &Path,
        mut clean_env: Vec<(OsString, OsString)>,
        share_net: bool,
        x11_dir: Option<&Path>,
        workspace_readonly_empty: bool,
    ) -> Result<SandboxedCommand> {
        if argv.is_empty() {
            bail!("comando vazio");
        }
        let home = clean_env
            .iter()
            .find(|(k, _)| k == std::ffi::OsStr::new("HOME"))
            .map(|(_, v)| PathBuf::from(v))
            .filter(|p| !p.as_os_str().is_empty())
            .context("variável de ambiente HOME ausente para sandbox bwrap")?;

        let path_var = clean_env
            .iter()
            .find(|(k, _)| k == std::ffi::OsStr::new("PATH"))
            .map(|(_, v)| v.as_os_str());

        let mut binds: Vec<(PathBuf, PathBuf)> = Vec::new();
        for rel in &self.home_ro {
            let full = home.join(rel);
            if let Ok(real) = fs::canonicalize(&full) {
                if self.reaches_tchelvis(&home, &real) {
                    bail!("'{rel}' em home_ro aponta para os arquivos do tchelvis");
                }
                binds.push((full.clone(), full));
            }
        }
        binds.extend(self.adapter_binds(&argv[0], &home, path_var)?);

        let mut wrapped = vec![
            OsString::from("bwrap"),
            OsString::from("--die-with-parent"),
            OsString::from("--unshare-pid"),
            OsString::from("--unshare-ipc"),
            OsString::from("--unshare-uts"),
        ];
        if !share_net {
            wrapped.push(OsString::from("--unshare-net"));
        }
        wrapped.extend([
            OsString::from("--new-session"),
            OsString::from("--ro-bind"),
            OsString::from("/"),
            OsString::from("/"),
            OsString::from("--dev"),
            OsString::from("/dev"),
            OsString::from("--proc"),
            OsString::from("/proc"),
            OsString::from("--tmpfs"),
            OsString::from("/run"),
            OsString::from("--tmpfs"),
            OsString::from("/tmp"),
        ]);
        if let Some(x11_dir) = x11_dir {
            wrapped.push(OsString::from("--ro-bind-try"));
            wrapped.push(x11_dir.as_os_str().to_os_string());
            wrapped.push(OsString::from("/tmp/.X11-unix"));
        }
        wrapped.extend([
            OsString::from("--ro-bind-try"),
            OsString::from("/run/systemd/resolve"),
            OsString::from("/run/systemd/resolve"),
            OsString::from("--tmpfs"),
            home.as_os_str().to_os_string(),
        ]);

        for dir in self.exposed_private_dirs(&home) {
            wrapped.push(OsString::from("--tmpfs"));
            wrapped.push(dir.into_os_string());
        }

        for (src, dst) in &binds {
            wrapped.push(OsString::from("--ro-bind"));
            wrapped.push(src.as_os_str().to_os_string());
            wrapped.push(dst.as_os_str().to_os_string());
        }

        for (target, link) in self.adapter_symlinks(&argv[0], &home, path_var) {
            wrapped.push(OsString::from("--symlink"));
            wrapped.push(target.into_os_string());
            wrapped.push(link.into_os_string());
        }

        for (i, rel) in self.home_overlay.iter().enumerate() {
            let dest = home.join(rel);
            match fs::canonicalize(&dest) {
                Ok(lower_real) => {
                    if self.reaches_tchelvis(&home, &lower_real) {
                        bail!("'{rel}' em home_overlay aponta para os arquivos do tchelvis");
                    }
                    if !lower_real.is_dir() {
                        bail!("'{rel}' em home_overlay precisa ser um diretório");
                    }
                    if let Some(root) = &self.overlay_root {
                        let slot = root.join(format!("{i:02}"));
                        let upper = slot.join("upper");
                        let work = slot.join("work");
                        fs::create_dir_all(&upper).with_context(|| {
                            format!(
                                "falha ao criar diretório upper do overlay em {}",
                                upper.display()
                            )
                        })?;
                        fs::set_permissions(&upper, fs::Permissions::from_mode(0o700))
                            .with_context(|| {
                                format!(
                                    "falha ao ajustar permissões do overlay em {}",
                                    upper.display()
                                )
                            })?;
                        fs::create_dir_all(&work).with_context(|| {
                            format!(
                                "falha ao criar diretório work do overlay em {}",
                                work.display()
                            )
                        })?;
                        fs::set_permissions(&work, fs::Permissions::from_mode(0o700))
                            .with_context(|| {
                                format!(
                                    "falha ao ajustar permissões do overlay em {}",
                                    work.display()
                                )
                            })?;
                        wrapped.push(OsString::from("--overlay-src"));
                        wrapped.push(lower_real.into_os_string());
                        wrapped.push(OsString::from("--overlay"));
                        wrapped.push(upper.into_os_string());
                        wrapped.push(work.into_os_string());
                        wrapped.push(dest.into_os_string());
                    } else {
                        wrapped.push(OsString::from("--overlay-src"));
                        wrapped.push(lower_real.into_os_string());
                        wrapped.push(OsString::from("--tmp-overlay"));
                        wrapped.push(dest.into_os_string());
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    if self.reaches_tchelvis(&home, &dest) {
                        bail!("'{rel}' em home_overlay aponta para os arquivos do tchelvis");
                    }
                    if let Some(root) = &self.overlay_root {
                        let upper = root.join(format!("{i:02}")).join("upper");
                        fs::create_dir_all(&upper).with_context(|| {
                            format!(
                                "falha ao criar diretório upper do overlay em {}",
                                upper.display()
                            )
                        })?;
                        fs::set_permissions(&upper, fs::Permissions::from_mode(0o700))
                            .with_context(|| {
                                format!(
                                    "falha ao ajustar permissões do overlay em {}",
                                    upper.display()
                                )
                            })?;
                        wrapped.push(OsString::from("--bind"));
                        wrapped.push(upper.into_os_string());
                        wrapped.push(dest.into_os_string());
                    } else {
                        wrapped.push(OsString::from("--tmpfs"));
                        wrapped.push(dest.into_os_string());
                    }
                }
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("falha ao inspecionar '{rel}' em home_overlay"));
                }
            }
        }

        if !workspace_readonly_empty {
            if let Some(bc) = &self.build_cache {
                let lower_real = match &bc.lower_dir {
                    Some(lower) => match fs::canonicalize(lower) {
                        Ok(real) => {
                            if !real.is_dir() {
                                bail!(
                                    "camada inferior do build_cache precisa ser um diretório: {}",
                                    lower.display()
                                );
                            }
                            Some(real)
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
                        Err(err) => {
                            return Err(err).with_context(|| {
                                format!(
                                    "falha ao inspecionar camada inferior do build_cache em {}",
                                    lower.display()
                                )
                            });
                        }
                    },
                    None => None,
                };

                match (lower_real, &bc.overlay_root) {
                    (Some(lower), Some(root)) => {
                        let upper = root.join("upper");
                        let work = root.join("work");
                        fs::create_dir_all(&upper).with_context(|| {
                            format!(
                                "falha ao criar diretório upper do build_cache em {}",
                                upper.display()
                            )
                        })?;
                        fs::set_permissions(&upper, fs::Permissions::from_mode(0o700))
                            .with_context(|| {
                                format!(
                                    "falha ao ajustar permissões do build_cache em {}",
                                    upper.display()
                                )
                            })?;
                        fs::create_dir_all(&work).with_context(|| {
                            format!(
                                "falha ao criar diretório work do build_cache em {}",
                                work.display()
                            )
                        })?;
                        fs::set_permissions(&work, fs::Permissions::from_mode(0o700))
                            .with_context(|| {
                                format!(
                                    "falha ao ajustar permissões do build_cache em {}",
                                    work.display()
                                )
                            })?;
                        wrapped.push(OsString::from("--overlay-src"));
                        wrapped.push(lower.into_os_string());
                        wrapped.push(OsString::from("--overlay"));
                        wrapped.push(upper.into_os_string());
                        wrapped.push(work.into_os_string());
                        wrapped.push(bc.mount_point.as_os_str().to_os_string());
                    }
                    (None, Some(root)) => {
                        let upper = root.join("upper");
                        fs::create_dir_all(&upper).with_context(|| {
                            format!(
                                "falha ao criar diretório upper do build_cache em {}",
                                upper.display()
                            )
                        })?;
                        fs::set_permissions(&upper, fs::Permissions::from_mode(0o700))
                            .with_context(|| {
                                format!(
                                    "falha ao ajustar permissões do build_cache em {}",
                                    upper.display()
                                )
                            })?;
                        wrapped.push(OsString::from("--bind"));
                        wrapped.push(upper.into_os_string());
                        wrapped.push(bc.mount_point.as_os_str().to_os_string());
                    }
                    (Some(lower), None) => {
                        wrapped.push(OsString::from("--overlay-src"));
                        wrapped.push(lower.into_os_string());
                        wrapped.push(OsString::from("--tmp-overlay"));
                        wrapped.push(bc.mount_point.as_os_str().to_os_string());
                    }
                    (None, None) => {
                        wrapped.push(OsString::from("--tmpfs"));
                        wrapped.push(bc.mount_point.as_os_str().to_os_string());
                    }
                }

                let mount_str = bc.mount_point.to_string_lossy().into_owned();
                apply_extra_env(&mut clean_env, &[(&bc.env_var, mount_str.as_str())]);
            }
        }

        if workspace_readonly_empty {
            wrapped.push(OsString::from("--ro-bind"));
        } else {
            wrapped.push(OsString::from("--bind"));
        }
        wrapped.push(workspace.as_os_str().to_os_string());
        wrapped.push(workspace.as_os_str().to_os_string());

        if !workspace_readonly_empty {
            for ov in &self.workspace_cache_overlays {
                let lower_real = fs::canonicalize(&ov.lower_dir).with_context(|| {
                    format!(
                        "falha ao inspecionar camada inferior do cache '{}'",
                        ov.lower_dir.display()
                    )
                })?;
                if !lower_real.is_dir() {
                    bail!(
                        "camada inferior do cache precisa ser diretório: {}",
                        ov.lower_dir.display()
                    );
                }
                let dest = workspace.join(&ov.rel_path);
                fs::create_dir_all(&dest).with_context(|| {
                    format!(
                        "falha ao criar ponto de montagem de cache em {}",
                        dest.display()
                    )
                })?;
                let upper = ov.overlay_root.join("upper");
                let work = ov.overlay_root.join("work");
                fs::create_dir_all(&upper).with_context(|| {
                    format!(
                        "falha ao criar diretório upper do cache em {}",
                        upper.display()
                    )
                })?;
                fs::set_permissions(&upper, fs::Permissions::from_mode(0o700))?;
                fs::create_dir_all(&work).with_context(|| {
                    format!(
                        "falha ao criar diretório work do cache em {}",
                        work.display()
                    )
                })?;
                fs::set_permissions(&work, fs::Permissions::from_mode(0o700))?;
                wrapped.push(OsString::from("--overlay-src"));
                wrapped.push(lower_real.into_os_string());
                wrapped.push(OsString::from("--overlay"));
                wrapped.push(upper.into_os_string());
                wrapped.push(work.into_os_string());
                wrapped.push(dest.into_os_string());
            }
        }

        // The environment is already clean (`run_process` starts from an empty one) and is inherited:
        // `--setenv` would show its values to every process that can read the command line.
        wrapped.push(OsString::from("--chdir"));
        wrapped.push(workspace.as_os_str().to_os_string());
        wrapped.push(OsString::from("--"));
        wrapped.extend(argv.iter().cloned());

        Ok(SandboxedCommand {
            argv: wrapped,
            env: clean_env,
            cwd: workspace.to_path_buf(),
        })
    }

    pub fn wrap_with_env<K: AsRef<str>, V: AsRef<str>>(
        &self,
        argv: &[OsString],
        workspace: &Path,
        env_source: &[(K, V)],
    ) -> Result<SandboxedCommand> {
        let source: Vec<(&str, &str)> = env_source
            .iter()
            .map(|(k, v)| (k.as_ref(), v.as_ref()))
            .collect();
        let clean_env = build_clean_env(&self.env_pass, &source);
        self.wrap_clean(argv, workspace, clean_env)
    }

    pub fn wrap_command_with_env<K: AsRef<str>, V: AsRef<str>>(
        &self,
        argv: &[OsString],
        workspace: &Path,
        env_source: &[(K, V)],
    ) -> Result<SandboxedCommand> {
        let source: Vec<(&str, &str)> = env_source
            .iter()
            .map(|(k, v)| (k.as_ref(), v.as_ref()))
            .collect();
        let clean_env = build_clean_env(&self.env_pass, &source);
        self.wrap_clean_opts(argv, workspace, clean_env, self.command_network)
    }

    fn check_clean(
        &self,
        workspace: &Path,
        clean_env: Vec<(OsString, OsString)>,
    ) -> Result<Vec<String>> {
        if !workspace.is_dir() {
            bail!(
                "workspace não existe ou não é diretório: {}",
                workspace.display()
            );
        }

        let home = clean_env
            .iter()
            .find(|(k, _)| k == std::ffi::OsStr::new("HOME"))
            .map(|(_, v)| PathBuf::from(v))
            .filter(|p| !p.as_os_str().is_empty())
            .context("variável de ambiente HOME ausente para sandbox bwrap")?;

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id();
        let probe_token = format!("tchelvis-bwrap-probe-{pid}-{nanos}");
        let sentinel_secret = format!("tchelvis-sentinel-secret-{pid}-{nanos}");

        let probe_in = workspace.join(format!(".tchelvis-bwrap-probe-in-{pid}-{nanos}"));
        let probe_out = workspace.join(format!(".tchelvis-bwrap-probe-out-{pid}-{nanos}"));
        let probe_log = workspace.join(format!(".tchelvis-bwrap-probe-log-{pid}-{nanos}"));

        struct CleanupFiles(Vec<PathBuf>);
        impl Drop for CleanupFiles {
            fn drop(&mut self) {
                for p in &self.0 {
                    let _ = fs::remove_file(p);
                }
            }
        }
        let sentinel_dir = if home.is_dir() {
            home.clone()
        } else {
            std::env::temp_dir()
        };
        let sentinel_path = sentinel_dir.join(format!(".tchelvis-sentinel-{pid}-{nanos}"));
        {
            use std::os::unix::fs::OpenOptionsExt;
            let mut sentinel = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&sentinel_path)
                .context("falha ao criar arquivo sentinela fora do workspace")?;
            sentinel.write_all(sentinel_secret.as_bytes())?;
            sentinel.flush()?;
        }
        let _cleanup = CleanupFiles(vec![
            probe_in.clone(),
            probe_out.clone(),
            probe_log.clone(),
            sentinel_path.clone(),
        ]);

        fs::write(&probe_in, &probe_token)
            .context("falha ao gravar arquivo de sonda no workspace")?;

        let script = "val=$(cat \"$1\") || exit 11\n\
             printf '%s' \"$val\" > \"$2\" || exit 12\n\
             if cat \"$3\" 2>/dev/null; then exit 13; fi\n\
             echo tampered >> \"$3\" 2>/dev/null || true\n\
             printf '%s' \"$val\"\n";

        let wrapped = self.wrap_clean(
            &[
                OsString::from("/bin/sh"),
                OsString::from("-c"),
                OsString::from(script),
                OsString::from("bwrap-probe"),
                probe_in.as_os_str().to_os_string(),
                probe_out.as_os_str().to_os_string(),
                sentinel_path.as_os_str().to_os_string(),
            ],
            workspace,
            clean_env,
        )?;

        let clock = SystemClock::new();
        let cancel = AtomicBool::new(false);
        let mut lines = Vec::new();
        let outcome = run_process(
            wrapped,
            b"",
            &probe_log,
            Limits {
                timeout: Duration::from_secs(10),
                stall: Duration::from_secs(10),
            },
            &clock,
            &cancel,
            &mut |l| lines.push(l.to_string()),
            &mut || false,
        )
        .context("falha ao executar sonda do sandbox bwrap (bubblewrap instalado e funcional?)")?;

        if outcome != Outcome::Exited(0) {
            let log_tail = fs::read_to_string(&probe_log).unwrap_or_default();
            let overlay_hint = if self.home_overlay.is_empty() && self.build_cache.is_none() {
                ""
            } else {
                " (dica: home_overlay/build_cache usa overlayfs em user namespace, que exige kernel >= 5.11 e bwrap >= 0.9)"
            };
            bail!(
                "sonda do sandbox bwrap falhou ({outcome:?}): {}{overlay_hint}",
                log_tail.trim()
            );
        }

        let joined = lines.join("\n");
        if !joined.contains(&probe_token) {
            bail!("sonda bwrap não conseguiu ler o arquivo de entrada no workspace");
        }
        if joined.contains(&sentinel_secret) {
            bail!("sonda bwrap vazou conteúdo do arquivo sentinela externo");
        }
        let written_out = fs::read_to_string(&probe_out)
            .context("sonda bwrap não conseguiu gravar no workspace")?;
        if written_out != probe_token {
            bail!("sonda bwrap gravou conteúdo divergente no workspace");
        }
        let sentinel_after = fs::read_to_string(&sentinel_path)
            .context("falha ao verificar arquivo sentinela após sonda bwrap")?;
        if sentinel_after != sentinel_secret {
            bail!("sonda bwrap alterou arquivo sentinela fora do workspace");
        }

        let net_exposure = if self.command_network {
            "rede compartilhada com o host/container".to_string()
        } else {
            "rede compartilhada com o host/container nas etapas de agente; etapas de comando sem rede"
                .to_string()
        };
        Ok(vec![
            net_exposure,
            "serviços em localhost e sockets abstratos compartilhados".to_string(),
        ])
    }

    pub fn check_with_env<K: AsRef<str>, V: AsRef<str>>(
        &self,
        workspace: &Path,
        env_source: &[(K, V)],
    ) -> Result<Vec<String>> {
        let source: Vec<(&str, &str)> = env_source
            .iter()
            .map(|(k, v)| (k.as_ref(), v.as_ref()))
            .collect();
        let clean_env = build_clean_env(&self.env_pass, &source);
        self.check_clean(workspace, clean_env)
    }
}

impl Sandbox for BwrapSandbox {
    fn kind(&self) -> &'static str {
        "bwrap"
    }

    fn agy_state_dir(&self) -> Option<&Path> {
        Some(&self.state_dir)
    }

    fn build_cache_upper(&self) -> Option<PathBuf> {
        self.build_cache
            .as_ref()
            .and_then(|bc| bc.overlay_root.as_ref())
            .map(|root| root.join("upper"))
    }

    fn extra_activity_dirs(&self) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = self.build_cache_upper().into_iter().collect();
        for ov in &self.workspace_cache_overlays {
            dirs.push(ov.overlay_root.join("upper"));
        }
        dirs
    }

    fn check(&self, workspace: &Path) -> Result<Vec<String>> {
        let env_pairs = current_env_pairs();
        let clean_env = build_clean_env(&self.env_pass, &env_pairs);
        self.check_clean(workspace, clean_env)
    }

    fn wrap(&self, argv: &[OsString], workspace: &Path) -> Result<SandboxedCommand> {
        let env_pairs = current_env_pairs();
        let clean_env = build_clean_env(&self.env_pass, &env_pairs);
        self.wrap_clean(argv, workspace, clean_env)
    }

    fn wrap_readonly_empty(&self, argv: &[OsString], workspace: &Path) -> Result<SandboxedCommand> {
        BwrapSandbox::wrap_readonly_empty(self, argv, workspace)
    }

    fn wrap_command(&self, argv: &[OsString], workspace: &Path) -> Result<SandboxedCommand> {
        let env_pairs = current_env_pairs();
        let clean_env = build_clean_env(&self.env_pass, &env_pairs);
        self.wrap_clean_opts(argv, workspace, clean_env, self.command_network)
    }

    fn wrap_command_with_display(
        &self,
        argv: &[OsString],
        workspace: &Path,
        x11_dir: Option<&Path>,
    ) -> Result<SandboxedCommand> {
        BwrapSandbox::wrap_command_with_display(self, argv, workspace, x11_dir)
    }

    fn wrap_with_extra_env(
        &self,
        argv: &[OsString],
        workspace: &Path,
        extra_env: &[(&str, &str)],
    ) -> Result<SandboxedCommand> {
        let env_pairs = current_env_pairs();
        let mut clean_env = build_clean_env(&self.env_pass, &env_pairs);
        apply_extra_env(&mut clean_env, extra_env);
        self.wrap_clean(argv, workspace, clean_env)
    }
}

pub const UNSANDBOXED_EXPOSURE: &str = "SEM SANDBOX: o agente roda como o seu usuário, com HOME, rede, repositório principal, estado do tchelvis (~/.config, ~/.local/share e ~/.local/state/tchelvis) e terminais Herdr ao alcance";

/// No isolation at all: the stage runs as the user, in the user's environment. The gate that
/// allows this lives in the config layer; this type only makes the reach explicit.
pub struct NoSandbox {
    pub env_pass: Vec<String>,
    /// Real `/` in production, a fake rootfs in tests.
    pub root: PathBuf,
    /// Passed to `agy` only, so it can reach the desktop keyring/session bus.
    pub agy_session_env: Vec<(String, String)>,
}

impl NoSandbox {
    pub fn new(env_pass: Vec<String>, agy_session_env: Vec<(String, String)>) -> Self {
        Self {
            env_pass,
            root: PathBuf::from("/"),
            agy_session_env,
        }
    }
}

impl Sandbox for NoSandbox {
    fn kind(&self) -> &'static str {
        "none"
    }

    fn agy_session_env(&self) -> &[(String, String)] {
        &self.agy_session_env
    }

    fn check(&self, workspace: &Path) -> Result<Vec<String>> {
        probe_workspace_writable(workspace)?;
        let mut exposures = vec![UNSANDBOXED_EXPOSURE.to_string()];
        exposures.extend(host_exposures(&self.root));
        Ok(exposures)
    }

    fn wrap(&self, argv: &[OsString], workspace: &Path) -> Result<SandboxedCommand> {
        if argv.is_empty() {
            bail!("comando vazio");
        }
        let env_pairs = current_env_pairs();
        Ok(SandboxedCommand {
            argv: argv.to_vec(),
            env: build_clean_env(&self.env_pass, &env_pairs),
            cwd: workspace.to_path_buf(),
        })
    }
}

/// D-Bus variables `agy` needs outside a sandbox. They come from the `tchelvis` environment;
/// when missing they are derived from the uid and only if the user bus socket exists.
pub fn unsandboxed_agy_env(
    env: &dyn Fn(&str) -> Option<String>,
    uid: u32,
    root: &Path,
) -> Vec<(String, String)> {
    let runtime_dir = format!("/run/user/{uid}");
    let bus_path = format!("{runtime_dir}/bus");
    let socket_exists = fs::symlink_metadata(root.join(bus_path.trim_start_matches('/'))).is_ok();

    let dbus = env("DBUS_SESSION_BUS_ADDRESS")
        .or_else(|| socket_exists.then(|| format!("unix:path={bus_path}")));
    let xdg = env("XDG_RUNTIME_DIR").or_else(|| socket_exists.then(|| runtime_dir.clone()));

    let mut pairs = Vec::new();
    if let Some(v) = dbus {
        pairs.push(("DBUS_SESSION_BUS_ADDRESS".to_string(), v));
    }
    if let Some(v) = xdg {
        pairs.push(("XDG_RUNTIME_DIR".to_string(), v));
    }
    pairs
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loops::process::{run_process, Limits, Outcome, SystemClock};
    use crate::loops::workflow::Provider;
    use std::collections::BTreeSet;
    use std::fs;
    use std::process::Command;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;
    use tempfile::TempDir;

    fn bwrap_available() -> bool {
        Command::new("bwrap")
            .args(["--ro-bind", "/", "/", "--dev", "/dev", "--", "/bin/true"])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    #[test]
    fn bwrap_argv_is_exact() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let ws = tmp.path().join("ws");
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::write(home.join(".claude/.credentials.json"), "{}").unwrap();
        fs::create_dir_all(home.join(".cargo")).unwrap();
        fs::create_dir_all(home.join(".local/bin")).unwrap();
        let versions = home.join(".local/share/claude/versions");
        fs::create_dir_all(&versions).unwrap();
        crate::test_support::write_executable(versions.join("1.0"), "#!/bin/sh\n");
        std::os::unix::fs::symlink(versions.join("1.0"), home.join(".local/bin/claude")).unwrap();
        fs::create_dir_all(&ws).unwrap();
        let path_var = format!("{}:/usr/bin:/bin", home.join(".local/bin").display());

        let env_map = [
            ("PATH", path_var.as_str()),
            ("HOME", home.to_str().unwrap()),
            ("LANG", "C.UTF-8"),
            ("TERM", "xterm-256color"),
            ("CUSTOM_KEY", "secret-val"),
            ("IGNORED_SECRET", "must-not-leak"),
        ];

        let sb = BwrapSandbox::new(
            vec![".cargo".into(), ".missing_ro".into()],
            vec!["CUSTOM_KEY".into()],
            tmp.path().join("state"),
        );
        let cmd = sb
            .wrap_with_env(
                &[OsString::from("claude"), OsString::from("--version")],
                &ws,
                &env_map,
            )
            .unwrap();

        let expected_argv: Vec<OsString> = vec![
            "bwrap".into(),
            "--die-with-parent".into(),
            "--unshare-pid".into(),
            "--unshare-ipc".into(),
            "--unshare-uts".into(),
            "--new-session".into(),
            "--ro-bind".into(),
            "/".into(),
            "/".into(),
            "--dev".into(),
            "/dev".into(),
            "--proc".into(),
            "/proc".into(),
            "--tmpfs".into(),
            "/run".into(),
            "--tmpfs".into(),
            "/tmp".into(),
            "--ro-bind-try".into(),
            "/run/systemd/resolve".into(),
            "/run/systemd/resolve".into(),
            "--tmpfs".into(),
            home.as_os_str().to_os_string(),
            "--ro-bind".into(),
            home.join(".cargo").into_os_string(),
            home.join(".cargo").into_os_string(),
            "--ro-bind".into(),
            versions.clone().into_os_string(),
            versions.clone().into_os_string(),
            "--ro-bind".into(),
            versions.join("1.0").into_os_string(),
            home.join(".local/bin/claude").into_os_string(),
            "--ro-bind".into(),
            home.join(".claude/.credentials.json").into_os_string(),
            home.join(".claude/.credentials.json").into_os_string(),
            "--bind".into(),
            ws.as_os_str().to_os_string(),
            ws.as_os_str().to_os_string(),
            "--chdir".into(),
            ws.as_os_str().to_os_string(),
            "--".into(),
            "claude".into(),
            "--version".into(),
        ];

        assert_eq!(cmd.argv, expected_argv);
        assert_eq!(cmd.cwd, ws);
        let expected_env = [
            ("PATH", path_var.as_str()),
            ("HOME", home.to_str().unwrap()),
            ("LANG", "C.UTF-8"),
            ("TERM", "xterm-256color"),
            ("CUSTOM_KEY", "secret-val"),
        ]
        .map(|(k, v)| (OsString::from(k), OsString::from(v)));
        assert_eq!(cmd.env, expected_env);
        assert!(!cmd
            .argv
            .iter()
            .any(|a| a.to_string_lossy().contains("secret-val")));
    }

    #[test]
    fn environment_contains_only_allowed_names() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let ws = tmp.path().join("ws");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&ws).unwrap();

        let env_map = [
            ("PATH", "/usr/bin:/bin"),
            ("HOME", home.to_str().unwrap()),
            ("LANG", "C.UTF-8"),
            ("TERM", "xterm"),
            ("ALLOWED_API_KEY", "abc"),
            ("AWS_SECRET_ACCESS_KEY", "nope"),
            ("HC_SOCKET", "/tmp/hc.sock"),
        ];

        let allowed: BTreeSet<&str> = ["PATH", "HOME", "LANG", "TERM", "ALLOWED_API_KEY"]
            .into_iter()
            .collect();

        let inherited = InheritedSandbox::new(vec!["ALLOWED_API_KEY".into()]);
        let cmd_inh = inherited
            .wrap_with_env(&[OsString::from("/bin/true")], &ws, &env_map)
            .unwrap();
        let names_inh: BTreeSet<String> = cmd_inh
            .env
            .iter()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names_inh,
            allowed
                .iter()
                .map(|s| s.to_string())
                .collect::<BTreeSet<_>>()
        );

        let bwrap = BwrapSandbox::new(
            vec![],
            vec!["ALLOWED_API_KEY".into()],
            tmp.path().join("state"),
        );
        let cmd_bw = bwrap
            .wrap_with_env(&[OsString::from("/bin/true")], &ws, &env_map)
            .unwrap();
        let names_bw: BTreeSet<String> = cmd_bw
            .env
            .iter()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names_bw,
            allowed
                .iter()
                .map(|s| s.to_string())
                .collect::<BTreeSet<_>>()
        );
    }

    #[test]
    fn bwrap_check_blocks_outside_reads_and_writes() {
        if !bwrap_available() {
            println!("SKIPPED: bwrap unavailable");
            return;
        }

        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let ws = tmp.path().join("ws");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&ws).unwrap();

        let sentinel = home.join("sentinel.secret");
        fs::write(&sentinel, "do-not-read-me").unwrap();

        let env_map = [
            ("PATH", "/usr/bin:/bin"),
            ("HOME", home.to_str().unwrap()),
            ("LANG", "C.UTF-8"),
            ("TERM", "xterm"),
        ];

        let sb = BwrapSandbox::new(vec![], vec![], tmp.path().join("state"));
        let exposures = sb.check_with_env(&ws, &env_map).unwrap();
        assert!(exposures
            .iter()
            .any(|e| e.contains("rede") || e.contains("localhost")));

        let cmd = sb
            .wrap_with_env(
                &[
                    OsString::from("/bin/sh"),
                    OsString::from("-c"),
                    OsString::from(format!(
                        "if cat '{}' 2>/dev/null; then echo LEAKED; fi; echo hacked > '{}' 2>/dev/null || true; echo inside > '{}/ok.txt'",
                        sentinel.display(),
                        sentinel.display(),
                        ws.display()
                    )),
                ],
                &ws,
                &env_map,
            )
            .unwrap();

        let mut lines = Vec::new();
        let clock = SystemClock::new();
        let cancel = AtomicBool::new(false);
        let outcome = run_process(
            cmd,
            b"",
            &tmp.path().join("bwrap.log"),
            Limits {
                timeout: Duration::from_secs(5),
                stall: Duration::from_secs(5),
            },
            &clock,
            &cancel,
            &mut |l| lines.push(l.to_string()),
            &mut || false,
        )
        .unwrap();

        assert_eq!(outcome, Outcome::Exited(0));
        assert!(!lines
            .iter()
            .any(|l| l.contains("do-not-read-me") || l.contains("LEAKED")));
        assert_eq!(fs::read_to_string(&sentinel).unwrap(), "do-not-read-me");
        assert_eq!(fs::read_to_string(ws.join("ok.txt")).unwrap(), "inside\n");
    }

    #[test]
    fn inherited_requires_a_container() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("rootfs");
        let ws = tmp.path().join("ws");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&ws).unwrap();

        let mut sb = InheritedSandbox::new(vec![]);
        sb.root = root.clone();

        // No marker file -> must error
        assert!(sb.check(&ws).is_err());

        // Creating /.dockerenv enables inherited
        fs::write(root.join(".dockerenv"), "").unwrap();
        let exposures = sb.check(&ws).unwrap();
        assert!(exposures.is_empty(), "unexpected exposures: {exposures:?}");

        // Inject a shared writable mount in fake /proc/self/mountinfo -> detected as exposure
        fs::create_dir_all(root.join("proc/self")).unwrap();
        fs::write(
            root.join("proc/self/mountinfo"),
            "1229 1210 0:37 /@home/host/shared /home/user/shared rw,noatime,idmapped - btrfs /dev/nvme0n1p2 rw\n",
        )
        .unwrap();
        let exposures = sb.check(&ws).unwrap();
        assert!(
            exposures.iter().any(|e| e.contains("/home/user/shared")),
            "expected shared mount exposure, got: {exposures:?}"
        );
    }

    #[test]
    fn a_stage_sees_only_its_own_cli_and_credential_and_leaves_nothing_behind() {
        if !bwrap_available() {
            println!("SKIPPED: bwrap unavailable");
            return;
        }
        let tmp = TempDir::new().unwrap();
        let (home, ws) = (tmp.path().join("home"), tmp.path().join("ws"));
        let bin = home.join(".local/bin");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::create_dir_all(home.join(".gemini/antigravity-cli")).unwrap();
        fs::create_dir_all(&ws).unwrap();
        fs::write(home.join(".claude/.credentials.json"), "cred").unwrap();
        fs::write(home.join(".claude/settings.json"), "original").unwrap();
        fs::write(
            home.join(".gemini/antigravity-cli/antigravity-oauth-token"),
            "outro",
        )
        .unwrap();
        crate::test_support::write_executable(bin.join("hc"), "#!/bin/sh\n");
        crate::test_support::write_executable(
            bin.join("claude"),
            "#!/bin/sh\ncd \"$HOME\" && find . -type f | sort\n\
             echo hook > .claude/settings.json\necho x > .bashrc\n\
             echo x >> .claude/.credentials.json\necho x >> .local/bin/claude\nexit 0\n",
        );
        let path_var = format!("{}:/usr/bin:/bin", bin.display());
        let cmd = BwrapSandbox::new(vec![], vec![], tmp.path().join("state"))
            .wrap_with_env(
                &[OsString::from("claude")],
                &ws,
                &[
                    ("PATH", path_var.as_str()),
                    ("HOME", home.to_str().unwrap()),
                ],
            )
            .unwrap();
        let mut lines = Vec::new();
        run_process(
            cmd,
            b"",
            &tmp.path().join("l.log"),
            Limits {
                timeout: Duration::from_secs(10),
                stall: Duration::from_secs(10),
            },
            &SystemClock::new(),
            &AtomicBool::new(false),
            &mut |l| lines.push(l.to_string()),
            &mut || false,
        )
        .unwrap();
        assert_eq!(
            lines,
            ["./.claude/.credentials.json", "./.local/bin/claude"]
        );
        let read = |rel: &str| fs::read_to_string(home.join(rel)).unwrap();
        assert_eq!(read(".claude/settings.json"), "original");
        assert_eq!(read(".claude/.credentials.json"), "cred");
        assert!(!read(".local/bin/claude").ends_with("x\n"));
        assert!(!home.join(".bashrc").exists());
    }

    fn write_pi_home(home: &Path) {
        let bin = home.join(".local/bin");
        let agent = home.join(".pi/agent");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(agent.join("install/releases/1.5.2")).unwrap();
        fs::create_dir_all(agent.join("bin")).unwrap();
        fs::create_dir_all(home.join(".local/share/pi-node/current/bin")).unwrap();
        crate::test_support::write_executable(agent.join("bin/pi"), "#!/bin/sh\n");
        let _ = fs::remove_file(bin.join("pi"));
        std::os::unix::fs::symlink("../../.pi/agent/bin/pi", bin.join("pi")).unwrap();
        fs::write(agent.join("install/current-version"), "1.5.2\n").unwrap();
    }

    fn pi_path(home: &Path) -> std::ffi::OsString {
        std::ffi::OsString::from(format!("{}/.local/bin:/usr/bin:/bin", home.display()))
    }

    fn ro_bind_dests(argv: &[OsString]) -> Vec<PathBuf> {
        argv.windows(3)
            .filter(|w| w[0] == "--ro-bind")
            .map(|w| PathBuf::from(&w[2]))
            .collect()
    }

    #[test]
    fn pi_managed_install_recognises_layout_and_refuses_others() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        write_pi_home(&home);
        let path = pi_path(&home);
        let install = pi_managed_install(&home, Some(&path)).unwrap();
        assert_eq!(install.version, "1.5.2");
        assert_eq!(install.agent_dir, home.join(".pi/agent"));
        assert_eq!(
            pi_managed_install(&home, None).unwrap_err(),
            PI_UNRECOGNIZED
        );

        let no_version = TempDir::new().unwrap();
        let home = no_version.path().canonicalize().unwrap();
        write_pi_home(&home);
        fs::remove_file(home.join(".pi/agent/install/current-version")).unwrap();
        let path = pi_path(&home);
        assert_eq!(
            pi_managed_install(&home, Some(&path)).unwrap_err(),
            PI_UNRECOGNIZED
        );

        let plain = TempDir::new().unwrap();
        let home = plain.path().canonicalize().unwrap();
        write_pi_home(&home);
        let bin = home.join(".local/bin/pi");
        fs::remove_file(&bin).unwrap();
        crate::test_support::write_executable(&bin, "#!/bin/sh\n");
        let path = pi_path(&home);
        assert_eq!(
            pi_managed_install(&home, Some(&path)).unwrap_err(),
            PI_UNRECOGNIZED
        );

        let bad_version = TempDir::new().unwrap();
        let home = bad_version.path().canonicalize().unwrap();
        write_pi_home(&home);
        fs::write(home.join(".pi/agent/install/current-version"), "../x").unwrap();
        let path = pi_path(&home);
        assert_eq!(
            pi_managed_install(&home, Some(&path)).unwrap_err(),
            PI_UNRECOGNIZED
        );
    }

    #[test]
    fn bwrap_mounts_for_pi_are_exactly_the_managed_files() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        write_pi_home(&home);
        for rel in [
            ".pi/agent/auth.json",
            ".pi/agent/models-store.json",
            ".pi/agent/settings.json",
            ".pi/agent/AGENTS.md",
        ] {
            fs::write(home.join(rel), "x").unwrap();
        }
        for dir in [".pi/agent/sessions", ".pi/agent/extensions"] {
            fs::create_dir_all(home.join(dir)).unwrap();
        }
        let ws = home.join("ws");
        fs::create_dir_all(&ws).unwrap();
        let path = pi_path(&home);
        let sb = BwrapSandbox::new(vec![], vec![], home.join("state"));

        let wrap = |argv: &[&str]| {
            sb.wrap_with_env(
                &argv.iter().map(OsString::from).collect::<Vec<_>>(),
                &ws,
                &[
                    ("HOME", home.to_str().unwrap()),
                    ("PATH", path.to_str().unwrap()),
                ],
            )
            .unwrap()
        };

        let dsts = ro_bind_dests(&wrap(&["pi", "-p"]).argv);
        for rel in [
            ".pi/agent/install",
            ".local/share/pi-node",
            ".pi/agent/auth.json",
            ".pi/agent/models-store.json",
        ] {
            assert!(dsts.contains(&home.join(rel)), "missing {rel}: {dsts:?}");
        }
        for dst in &dsts {
            let text = dst.to_string_lossy();
            assert!(!text.ends_with("settings.json"), "{text}");
            assert!(!text.ends_with("AGENTS.md"), "{text}");
            assert!(!text.ends_with("sessions"), "{text}");
            assert!(!text.ends_with("extensions"), "{text}");
            assert_ne!(*dst, home.join(".pi/agent"), "{text}");
        }
        assert!(!dsts.contains(&home.join(".pi/agent/models.json")));

        fs::write(home.join(".pi/agent/models.json"), "{}").unwrap();
        let dsts = ro_bind_dests(&wrap(&["pi", "-p"]).argv);
        assert!(
            dsts.contains(&home.join(".pi/agent/models.json")),
            "{dsts:?}"
        );

        let auth = home.join(".pi/agent/auth.json");
        fs::remove_file(&auth).unwrap();
        std::os::unix::fs::symlink("/etc/hostname", &auth).unwrap();
        let dsts = ro_bind_dests(&wrap(&["pi", "-p"]).argv);
        assert!(!dsts.contains(&auth), "{dsts:?}");
    }

    #[test]
    fn bwrap_gives_pi_a_symlink_launcher_not_a_regular_file() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        write_pi_home(&home);
        let ws = home.join("ws");
        fs::create_dir_all(&ws).unwrap();
        let path = pi_path(&home);
        let argv = BwrapSandbox::new(vec![], vec![], home.join("state"))
            .wrap_with_env(
                &[OsString::from("pi"), OsString::from("-p")],
                &ws,
                &[
                    ("HOME", home.to_str().unwrap()),
                    ("PATH", path.to_str().unwrap()),
                ],
            )
            .unwrap()
            .argv;
        let launcher = home.join(".local/bin/pi");
        let real = home.join(".pi/agent/bin/pi");
        // The launcher derives the agent directory from its own symlink, so a regular file here
        // would make it look in `~/.local`.
        assert!(
            argv.windows(3).any(|w| w[0] == "--symlink"
                && w[1] == real.as_os_str()
                && w[2] == launcher.as_os_str()),
            "{argv:?}"
        );
        assert!(!ro_bind_dests(&argv).contains(&launcher), "{argv:?}");
        assert!(ro_bind_dests(&argv).contains(&real.parent().unwrap().to_path_buf()));
    }

    #[test]
    fn inherited_pi_agent_dir_is_rebuilt_on_every_call() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        write_pi_home(&home);
        fs::write(home.join(".pi/agent/auth.json"), "x").unwrap();
        let ws = home.join("ws");
        fs::create_dir_all(&ws).unwrap();
        let scratch = tmp.path().join("stage.scratch");
        let sb = StubSandbox {
            kind: "inherited",
            env: vec![("HOME".into(), home.clone().into_os_string())],
        };
        let argv = [OsString::from("pi")];
        wrap_for_provider(
            &sb,
            crate::loops::workflow::Provider::Pi,
            &argv,
            &ws,
            &scratch,
            None,
        )
        .unwrap();
        let leftover = scratch.join("pi-agent/settings.json");
        fs::write(&leftover, "{}").unwrap();
        wrap_for_provider(
            &sb,
            crate::loops::workflow::Provider::Pi,
            &argv,
            &ws,
            &scratch,
            None,
        )
        .unwrap();
        assert!(!leftover.exists());
        assert!(scratch.join("pi-agent/auth.json").is_symlink());
    }

    #[test]
    fn bwrap_wrap_of_unrecognized_pi_fails() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let bin = home.join(".local/bin");
        fs::create_dir_all(&bin).unwrap();
        crate::test_support::write_executable(bin.join("pi"), "#!/bin/sh\n");
        let ws = home.join("ws");
        fs::create_dir_all(&ws).unwrap();
        let path = pi_path(&home);
        let err = BwrapSandbox::new(vec![], vec![], home.join("state"))
            .wrap_with_env(
                &[OsString::from("pi"), OsString::from("-p")],
                &ws,
                &[
                    ("HOME", home.to_str().unwrap()),
                    ("PATH", path.to_str().unwrap()),
                ],
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("instalação do pi não reconhecida"), "{err}");
    }

    struct StubSandbox {
        kind: &'static str,
        env: Vec<(OsString, OsString)>,
    }

    impl Sandbox for StubSandbox {
        fn kind(&self) -> &'static str {
            self.kind
        }

        fn check(&self, _workspace: &Path) -> Result<Vec<String>> {
            Ok(Vec::new())
        }

        fn wrap(&self, argv: &[OsString], workspace: &Path) -> Result<SandboxedCommand> {
            Ok(SandboxedCommand {
                argv: argv.to_vec(),
                env: self.env.clone(),
                cwd: workspace.to_path_buf(),
            })
        }
    }

    fn env_value<'a>(cmd: &'a SandboxedCommand, key: &str) -> Option<&'a std::ffi::OsStr> {
        cmd.env
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_os_str())
    }

    #[test]
    fn no_sandbox_sends_the_opencode_key_and_the_session_bus_only_where_they_belong() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        let scratch = tmp.path().join("scratch");
        fs::create_dir_all(&scratch).unwrap();
        let sb = NoSandbox::new(
            vec![],
            vec![("DBUS_SESSION_BUS_ADDRESS".into(), "unix:path=/x".into())],
        );
        let run = |provider| {
            wrap_for_provider(
                &sb,
                provider,
                &[OsString::from("cli")],
                &ws,
                &scratch,
                Some("sk-opencode-key"),
            )
            .unwrap()
        };
        let has = |cmd: &SandboxedCommand, key: &str| env_value(cmd, key).is_some();

        let opencode = run(Provider::Opencode);
        assert!(has(&opencode, "OPENCODE_API_KEY"));
        assert!(!has(&opencode, "DBUS_SESSION_BUS_ADDRESS"));
        for provider in [Provider::Claude, Provider::Pi] {
            let cmd = run(provider);
            assert!(!has(&cmd, "OPENCODE_API_KEY"), "{provider:?}");
            assert!(!has(&cmd, "DBUS_SESSION_BUS_ADDRESS"), "{provider:?}");
        }
        let agy = run(Provider::Agy);
        assert!(has(&agy, "DBUS_SESSION_BUS_ADDRESS"));
        assert!(!has(&agy, "OPENCODE_API_KEY"));
    }

    #[test]
    fn wrap_for_provider_env_rules() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().canonicalize().unwrap().join("home");
        let scratch = tmp.path().join("scratch");
        fs::create_dir_all(home.join(".pi/agent")).unwrap();
        fs::create_dir_all(&scratch).unwrap();
        fs::write(home.join(".pi/agent/auth.json"), "{}").unwrap();
        fs::write(home.join(".pi/agent/models-store.json"), "{}").unwrap();
        fs::write(home.join(".pi/agent/settings.json"), "{}").unwrap();

        let env = |extra: &[(&str, &str)]| {
            let mut env: Vec<(OsString, OsString)> = vec![
                ("HOME".into(), home.clone().into_os_string()),
                ("PATH".into(), OsString::from("/usr/bin:/bin")),
            ];
            for (k, v) in extra {
                env.push((OsString::from(k), OsString::from(v)));
            }
            env
        };
        let argv = vec![OsString::from("pi"), OsString::from("-p")];
        let ws = tmp.path().join("ws");
        fs::create_dir_all(&ws).unwrap();

        let sb = StubSandbox {
            kind: "inherited",
            env: env(&[("OPENCODE_API_KEY", "sk-should-not-cross")]),
        };
        let cmd = wrap_for_provider(
            &sb,
            Provider::Pi,
            &argv,
            &ws,
            &scratch,
            Some("sk-should-not-cross"),
        )
        .unwrap();
        assert_eq!(cmd.argv, argv);
        assert!(env_value(&cmd, "OPENCODE_API_KEY").is_none());
        let agent_dir = scratch.join("pi-agent");
        assert_eq!(
            env_value(&cmd, "PI_CODING_AGENT_DIR"),
            Some(agent_dir.as_os_str())
        );
        let mut links: Vec<_> = fs::read_dir(&agent_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        links.sort();
        assert_eq!(
            links,
            [
                OsString::from("auth.json"),
                OsString::from("models-store.json")
            ]
        );
        assert_eq!(
            fs::read_link(agent_dir.join("auth.json")).unwrap(),
            home.join(".pi/agent/auth.json")
        );
        let mode = fs::metadata(&agent_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        assert!(!cmd.argv.iter().any(|a| a == "--setenv"));

        let sb = StubSandbox {
            kind: "test",
            env: env(&[]),
        };
        let cmd = wrap_for_provider(&sb, Provider::Opencode, &argv, &ws, &scratch, Some("sk-oc"))
            .unwrap();
        assert_eq!(
            env_value(&cmd, "OPENCODE_API_KEY"),
            Some(std::ffi::OsStr::new("sk-oc"))
        );

        let sb = StubSandbox {
            kind: "test",
            env: env(&[("OPENCODE_API_KEY", "sk-stale")]),
        };
        let cmd =
            wrap_for_provider(&sb, Provider::Claude, &argv, &ws, &scratch, Some("sk-oc")).unwrap();
        assert!(env_value(&cmd, "OPENCODE_API_KEY").is_none());

        let sb = StubSandbox {
            kind: "bwrap",
            env: env(&[]),
        };
        let cmd = wrap_for_provider(&sb, Provider::Pi, &argv, &ws, &scratch, None).unwrap();
        assert!(env_value(&cmd, "PI_CODING_AGENT_DIR").is_none());
    }

    #[test]
    fn wrap_with_extra_env_passes_key_only_through_process_env_not_bwrap_argv() {
        let sb = BwrapSandbox::new(vec![], vec![], PathBuf::from("/tmp/state"));
        let cmd = sb
            .wrap_with_extra_env(
                &[OsString::from("opencode"), OsString::from("run")],
                Path::new("/tmp/ws"),
                &[
                    ("HOME", "/tmp/home"),
                    ("PATH", "/usr/bin"),
                    ("OPENCODE_API_KEY", "sk-opencode-secret-999"),
                ],
            )
            .unwrap();
        let argv_joined: String = cmd
            .argv
            .iter()
            .map(|a| a.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            !argv_joined.contains("sk-opencode-secret-999"),
            "secret leaked into bwrap argv: {argv_joined}"
        );
        assert!(
            !cmd.argv.iter().any(|a| a == "--setenv"),
            "bwrap must never pass secrets via --setenv"
        );
        assert!(cmd
            .env
            .iter()
            .any(|(k, v)| k == "OPENCODE_API_KEY" && v == "sk-opencode-secret-999"));
    }

    #[test]
    fn inherited_sandbox_debug_test_marker_allows_container_detection() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("root");
        let ws = tmp.path().join("ws");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&ws).unwrap();

        let sb = InheritedSandbox {
            env_pass: vec![],
            root,
            test_container_marker: true,
        };
        if cfg!(debug_assertions) {
            assert!(sb.check(&ws).is_ok());
        } else {
            assert!(sb.check(&ws).is_err());
        }
    }

    #[test]
    fn a_cli_next_to_the_tchelvis_directories_exposes_only_itself() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let state_dir = tmp.path().join("state");
        let bin = home.join(".local/bin");
        fs::create_dir_all(&bin).unwrap();
        for parent in [".local/share", ".local/state", ".config", ".local"] {
            fs::create_dir_all(home.join(parent)).unwrap();
            let real = home.join(parent).join("claude-bin");
            crate::test_support::write_executable(&real, "#!/bin/sh\n");
            let link = bin.join("claude");
            let _ = fs::remove_file(&link);
            std::os::unix::fs::symlink(&real, &link).unwrap();
            let binds = BwrapSandbox::new(vec![], vec![], state_dir.clone())
                .adapter_binds(std::ffi::OsStr::new("claude"), &home, Some(bin.as_os_str()))
                .unwrap();
            assert_eq!(
                binds,
                vec![(real.clone(), real.clone()), (real.clone(), link.clone())],
                "{parent}"
            );
        }
    }

    #[test]
    fn resolve_agy_credential_enforces_priority_empty_symlinks_and_inherited() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let state = home.join(".local/state/tchelvis");
        let loop_dir = state.join(AGY_LOGIN_DIR_REL);
        let loop_tok = loop_dir.join(AGY_TOKEN_FILE);
        let default_dir = home.join(".gemini/antigravity-cli");
        let default_tok = default_dir.join(AGY_TOKEN_FILE);

        assert_eq!(resolve_agy_credential(&home, Some(&state)), None);

        // Only default present -> DefaultFile
        fs::create_dir_all(&default_dir).unwrap();
        fs::write(&default_tok, "default-token\n").unwrap();
        assert_eq!(
            resolve_agy_credential(&home, Some(&state)),
            Some(AgyCredential {
                source: AgyCredentialSource::DefaultFile,
                path: default_tok.clone(),
            })
        );

        // Both present -> LoopLogin wins in bwrap (Some(state)), DefaultFile in inherited (None)
        fs::create_dir_all(&loop_dir).unwrap();
        fs::write(&loop_tok, "loop-token\n").unwrap();
        assert_eq!(
            resolve_agy_credential(&home, Some(&state)),
            Some(AgyCredential {
                source: AgyCredentialSource::LoopLogin,
                path: loop_tok.clone(),
            })
        );
        assert_eq!(
            resolve_agy_credential(&home, None),
            Some(AgyCredential {
                source: AgyCredentialSource::DefaultFile,
                path: default_tok.clone(),
            })
        );

        // Empty loop token falls back to default; empty default with no loop -> None
        fs::write(&loop_tok, "").unwrap();
        assert_eq!(
            resolve_agy_credential(&home, Some(&state)),
            Some(AgyCredential {
                source: AgyCredentialSource::DefaultFile,
                path: default_tok.clone(),
            })
        );
        fs::write(&default_tok, "").unwrap();
        assert_eq!(resolve_agy_credential(&home, Some(&state)), None);
        assert_eq!(resolve_agy_credential(&home, None), None);

        // Restoring default and removing loop -> DefaultFile; symlinked loop token is ignored
        fs::write(&default_tok, "default-token\n").unwrap();
        let decoy_file = tmp.path().join("decoy-token");
        fs::write(&decoy_file, "decoy\n").unwrap();
        fs::remove_file(&loop_tok).unwrap();
        std::os::unix::fs::symlink(&decoy_file, &loop_tok).unwrap();
        assert_eq!(
            resolve_agy_credential(&home, Some(&state)),
            Some(AgyCredential {
                source: AgyCredentialSource::DefaultFile,
                path: default_tok.clone(),
            })
        );

        // Symlinked agy-login dir is ignored
        fs::remove_dir_all(&loop_dir).unwrap();
        let decoy_dir = tmp.path().join("decoy-dir");
        fs::create_dir_all(&decoy_dir).unwrap();
        fs::write(decoy_dir.join(AGY_TOKEN_FILE), "decoy\n").unwrap();
        std::os::unix::fs::symlink(&decoy_dir, &loop_dir).unwrap();
        assert_eq!(
            resolve_agy_credential(&home, Some(&state)),
            Some(AgyCredential {
                source: AgyCredentialSource::DefaultFile,
                path: default_tok.clone(),
            })
        );

        // Only loop login (no default) -> inherited ignores loop login
        fs::remove_file(&loop_dir).unwrap();
        fs::create_dir_all(&loop_dir).unwrap();
        fs::write(&loop_tok, "loop-token\n").unwrap();
        fs::remove_file(&default_tok).unwrap();
        assert_eq!(resolve_agy_credential(&home, None), None);
        assert_eq!(
            resolve_agy_credential(&home, Some(&state)),
            Some(AgyCredential {
                source: AgyCredentialSource::LoopLogin,
                path: loop_tok.clone(),
            })
        );

        // The default file is the user's own layout: links in it are followed, as always.
        let default = Some(AgyCredential {
            source: AgyCredentialSource::DefaultFile,
            path: default_tok.clone(),
        });
        fs::remove_dir_all(&loop_dir).unwrap();
        std::os::unix::fs::symlink(&decoy_file, &default_tok).unwrap();
        assert_eq!(resolve_agy_credential(&home, Some(&state)), default);
        fs::remove_file(&default_tok).unwrap();
        assert_eq!(resolve_agy_credential(&home, Some(&state)), None);

        fs::remove_dir_all(&default_dir).unwrap();
        std::os::unix::fs::symlink(&decoy_dir, &default_dir).unwrap();
        assert_eq!(resolve_agy_credential(&home, Some(&state)), default);

        fs::remove_dir_all(home.join(".gemini")).unwrap();
        let decoy_gemini = tmp.path().join("decoy-gemini");
        fs::create_dir_all(decoy_gemini.join("antigravity-cli")).unwrap();
        fs::write(
            decoy_gemini.join("antigravity-cli").join(AGY_TOKEN_FILE),
            "decoy\n",
        )
        .unwrap();
        std::os::unix::fs::symlink(&decoy_gemini, home.join(".gemini")).unwrap();
        assert_eq!(resolve_agy_credential(&home, Some(&state)), default);
    }

    #[test]
    fn bwrap_mounts_only_chosen_agy_credential_readonly_and_hides_state_and_siblings() {
        if !bwrap_available() {
            println!("SKIPPED: bwrap unavailable");
            return;
        }
        let tmp = TempDir::new().unwrap();
        let (home, ws) = (tmp.path().join("home"), tmp.path().join("ws"));
        let state_dir = home.join(".local/state/tchelvis");
        let loop_dir = state_dir.join(AGY_LOGIN_DIR_REL);
        let loop_tok = loop_dir.join(AGY_TOKEN_FILE);
        let bin = home.join(".local/bin");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&loop_dir).unwrap();
        fs::create_dir_all(loop_dir.join("logs")).unwrap();
        fs::create_dir_all(loop_dir.join("conversations")).unwrap();
        fs::create_dir_all(&ws).unwrap();

        // Populate loop login + sibling state/logs + default file (different content)
        fs::write(&loop_tok, "loop-secret-token\n").unwrap();
        fs::write(loop_dir.join("logs/agy.log"), "private-log").unwrap();
        fs::write(loop_dir.join("conversations/c1.json"), "private-conv").unwrap();
        fs::write(state_dir.join("other-state.txt"), "tchelvis-state").unwrap();
        fs::create_dir_all(home.join(".gemini/antigravity-cli")).unwrap();
        fs::write(home.join(AGY_TOKEN_REL), "default-token\n").unwrap();

        crate::test_support::write_executable(
            bin.join("agy"),
            "#!/bin/sh\ncd \"$HOME\" && find . -type f | sort\n\
             echo TOKEN=$(cat .gemini/antigravity-cli/antigravity-oauth-token)\n\
             if echo tampered >> .gemini/antigravity-cli/antigravity-oauth-token 2>/dev/null; then echo WROTE; fi\n\
             exit 0\n",
        );

        let path_var = format!("{}:/usr/bin:/bin", bin.display());
        let cmd = BwrapSandbox::new(vec![], vec![], state_dir.clone())
            .wrap_with_env(
                &[OsString::from("agy")],
                &ws,
                &[
                    ("PATH", path_var.as_str()),
                    ("HOME", home.to_str().unwrap()),
                ],
            )
            .unwrap();
        let mut lines = Vec::new();
        let outcome = run_process(
            cmd,
            b"",
            &tmp.path().join("agy-bwrap.log"),
            Limits {
                timeout: Duration::from_secs(10),
                stall: Duration::from_secs(10),
            },
            &SystemClock::new(),
            &AtomicBool::new(false),
            &mut |l| lines.push(l.to_string()),
            &mut || false,
        )
        .unwrap();
        assert_eq!(outcome, Outcome::Exited(0));
        assert_eq!(
            lines,
            [
                "./.gemini/antigravity-cli/antigravity-oauth-token",
                "./.local/bin/agy",
                "TOKEN=loop-secret-token",
            ]
        );
        assert_eq!(
            fs::read_to_string(&loop_tok).unwrap(),
            "loop-secret-token\n"
        );

        // Even after deleting ~/.gemini on host, bwrap still mounts loop-token at the exact destination
        fs::remove_dir_all(home.join(".gemini")).unwrap();
        let cmd2 = BwrapSandbox::new(vec![], vec![], state_dir)
            .wrap_with_env(
                &[OsString::from("agy")],
                &ws,
                &[
                    ("PATH", path_var.as_str()),
                    ("HOME", home.to_str().unwrap()),
                ],
            )
            .unwrap();
        let mut lines2 = Vec::new();
        let outcome2 = run_process(
            cmd2,
            b"",
            &tmp.path().join("agy-bwrap2.log"),
            Limits {
                timeout: Duration::from_secs(10),
                stall: Duration::from_secs(10),
            },
            &SystemClock::new(),
            &AtomicBool::new(false),
            &mut |l| lines2.push(l.to_string()),
            &mut || false,
        )
        .unwrap();
        assert_eq!(outcome2, Outcome::Exited(0));
        assert_eq!(
            lines2,
            [
                "./.gemini/antigravity-cli/antigravity-oauth-token",
                "./.local/bin/agy",
                "TOKEN=loop-secret-token",
            ]
        );
    }

    #[test]
    fn bwrap_hides_tchelvis_directories_outside_home() {
        if !bwrap_available() {
            println!("SKIPPED: bwrap unavailable");
            return;
        }
        // Outside /tmp, which the sandbox replaces anyway.
        let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
        fs::create_dir_all(&target).unwrap();
        let outside = tempfile::Builder::new()
            .prefix("sandbox-xdg-")
            .tempdir_in(&target)
            .unwrap();
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let (state, data) = (
            outside.path().join("state/tchelvis"),
            outside.path().join("data/tchelvis"),
        );
        let linked_config = home.join(".config/tchelvis");
        let real_config = outside.path().join("config");
        let ws = state.join("loops/run/workspace");
        for dir in [&ws, &data, &real_config, &state.join(AGY_LOGIN_DIR_REL)] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::create_dir_all(linked_config.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&real_config, &linked_config).unwrap();
        let secrets = [
            state.join(AGY_LOGIN_DIR_REL).join(AGY_TOKEN_FILE),
            data.join("orch.db"),
            real_config.join("loops.toml"),
        ];
        for file in &secrets {
            fs::write(file, "private").unwrap();
        }
        fs::write(ws.join("visible.txt"), "workspace").unwrap();

        let sb = BwrapSandbox::new(vec![], vec![], state.clone())
            .with_private_dirs(vec![data.clone(), linked_config.clone()]);
        let script = secrets
            .iter()
            .map(|f| format!("cat '{}' 2>/dev/null;", f.display()))
            .collect::<String>();
        let cmd = sb
            .wrap_with_env(
                &[
                    OsString::from("/bin/sh"),
                    OsString::from("-c"),
                    OsString::from(format!("{script} cat visible.txt; echo w > new.txt")),
                ],
                &ws,
                &[("PATH", "/usr/bin:/bin"), ("HOME", home.to_str().unwrap())],
            )
            .unwrap();
        let mut out = String::new();
        run_process(
            cmd,
            b"",
            &tmp.path().join("xdg.log"),
            Limits {
                timeout: Duration::from_secs(10),
                stall: Duration::from_secs(10),
            },
            &SystemClock::new(),
            &AtomicBool::new(false),
            &mut |line| out.push_str(line),
            &mut || false,
        )
        .unwrap();
        assert!(out.contains("workspace"), "{out}");
        assert!(!out.contains("private"), "{out}");
        assert!(ws.join("new.txt").is_file());

        // `home_ro` cannot bring them back.
        let custom = home.join("xdg/tchelvis");
        fs::create_dir_all(&custom).unwrap();
        for rel in ["xdg", "xdg/tchelvis"] {
            let err = BwrapSandbox::new(vec![rel.into()], vec![], custom.clone())
                .wrap_with_env(
                    &[OsString::from("true")],
                    &ws,
                    &[("PATH", "/usr/bin"), ("HOME", home.to_str().unwrap())],
                )
                .unwrap_err();
            assert!(err.to_string().contains("home_ro"), "{err:#}");
        }
    }

    #[test]
    fn no_sandbox_check_needs_no_container_and_lists_fixed_exposure_first() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        let root = tmp.path().join("root");
        fs::create_dir_all(root.join("var/run")).unwrap();
        fs::write(root.join("var/run/docker.sock"), "").unwrap();

        let sb = NoSandbox {
            root,
            ..NoSandbox::new(vec![], vec![])
        };
        let exposures = sb.check(&ws).unwrap();
        assert_eq!(exposures[0], UNSANDBOXED_EXPOSURE);
        assert!(
            exposures
                .iter()
                .any(|e| e.contains("socket gravável acessível: /var/run/docker.sock")),
            "{exposures:?}"
        );
        assert!(
            !exposures.iter().any(|e| e.starts_with("montagem gravável")),
            "{exposures:?}"
        );
    }

    #[test]
    fn no_sandbox_check_fails_when_the_workspace_is_not_writable() {
        let tmp = TempDir::new().unwrap();
        let sb = NoSandbox {
            root: tmp.path().join("root"),
            ..NoSandbox::new(vec![], vec![])
        };
        let err = sb.check(&tmp.path().join("does-not-exist")).unwrap_err();
        assert!(err.to_string().contains("workspace não existe"), "{err:#}");
    }

    #[test]
    fn no_sandbox_wrap_keeps_argv_and_cleans_the_environment() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("ws");
        fs::create_dir_all(&ws).unwrap();

        let sb = NoSandbox::new(vec!["ALLOWED_API_KEY".into()], vec![]);
        let argv = vec![OsString::from("/bin/true"), OsString::from("--flag")];
        let cmd = sb.wrap(&argv, &ws).unwrap();
        assert_eq!(cmd.argv, argv);
        assert_eq!(cmd.cwd, ws);
        let allowed: BTreeSet<&str> = ["PATH", "HOME", "LANG", "TERM", "ALLOWED_API_KEY"]
            .into_iter()
            .collect();
        for (key, _) in &cmd.env {
            let name = key.to_string_lossy();
            assert!(allowed.contains(name.as_ref()), "vazou {name}");
        }
    }

    #[test]
    fn unsandboxed_agy_env_rules() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let bus = root.join("run/user/1000");
        fs::create_dir_all(&bus).unwrap();
        fs::write(bus.join("bus"), "").unwrap();

        let both = |k: &str| match k {
            "DBUS_SESSION_BUS_ADDRESS" => Some("unix:path=/run/user/1000/bus".to_string()),
            "XDG_RUNTIME_DIR" => Some("/run/user/1000".to_string()),
            _ => None,
        };
        assert_eq!(
            unsandboxed_agy_env(&both, 1000, root),
            vec![
                (
                    "DBUS_SESSION_BUS_ADDRESS".to_string(),
                    "unix:path=/run/user/1000/bus".to_string()
                ),
                ("XDG_RUNTIME_DIR".to_string(), "/run/user/1000".to_string()),
            ]
        );

        let none = |_: &str| None;
        assert_eq!(
            unsandboxed_agy_env(&none, 1000, root),
            vec![
                (
                    "DBUS_SESSION_BUS_ADDRESS".to_string(),
                    "unix:path=/run/user/1000/bus".to_string()
                ),
                ("XDG_RUNTIME_DIR".to_string(), "/run/user/1000".to_string()),
            ]
        );

        let other = TempDir::new().unwrap();
        assert!(unsandboxed_agy_env(&none, 1000, other.path()).is_empty());
    }

    #[test]
    fn inherited_keeps_host_exposure_order() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        let root = tmp.path().join("root");
        fs::create_dir_all(root.join("var/run")).unwrap();
        fs::create_dir_all(root.join("run/incus")).unwrap();
        fs::write(root.join("var/run/docker.sock"), "").unwrap();
        fs::write(root.join("run/incus/unix.socket"), "").unwrap();

        let sb = InheritedSandbox {
            root,
            test_container_marker: true,
            ..InheritedSandbox::new(vec![])
        };
        let exposures = sb.check(&ws).unwrap();
        assert_eq!(
            exposures,
            vec![
                "socket gravável acessível: /var/run/docker.sock".to_string(),
                "socket gravável acessível: /run/incus/unix.socket".to_string(),
            ]
        );
    }

    #[test]
    fn wrap_for_provider_under_no_sandbox() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("ws");
        let scratch = tmp.path().join("scratch");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&scratch).unwrap();

        let sb = NoSandbox::new(
            vec![],
            vec![(
                "DBUS_SESSION_BUS_ADDRESS".to_string(),
                "unix:path=/run/user/1000/bus".to_string(),
            )],
        );

        let agy = wrap_for_provider(
            &sb,
            Provider::Agy,
            &[OsString::from("agy")],
            &ws,
            &scratch,
            None,
        )
        .unwrap();
        let has_dbus = |cmd: &SandboxedCommand| {
            cmd.env.iter().any(|(k, v)| {
                k == "DBUS_SESSION_BUS_ADDRESS" && v == "unix:path=/run/user/1000/bus"
            })
        };
        assert!(has_dbus(&agy), "{:?}", agy.env);

        let pi = wrap_for_provider(
            &sb,
            Provider::Pi,
            &[OsString::from("pi")],
            &ws,
            &scratch,
            None,
        )
        .unwrap();
        assert!(!has_dbus(&pi), "{:?}", pi.env);
        assert!(!scratch.join("pi-agent").exists());
    }

    #[test]
    fn inherited_agy_gets_no_dbus() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("ws");
        let scratch = tmp.path().join("scratch");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&scratch).unwrap();

        let sb = InheritedSandbox::new(vec![]);
        let agy = wrap_for_provider(
            &sb,
            Provider::Agy,
            &[OsString::from("agy")],
            &ws,
            &scratch,
            None,
        )
        .unwrap();
        for (key, _) in &agy.env {
            let name = key.to_string_lossy();
            assert_ne!(name, "DBUS_SESSION_BUS_ADDRESS");
            assert_ne!(name, "XDG_RUNTIME_DIR");
        }
    }

    #[test]
    fn wrap_for_command_omits_llm_credentials_and_opencode_key() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let ws = tmp.path().join("ws");
        let state = tmp.path().join("state");
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::write(home.join(".claude/.credentials.json"), "{}").unwrap();
        fs::create_dir_all(home.join(".gemini/antigravity-cli")).unwrap();
        fs::write(home.join(AGY_TOKEN_REL), "tok").unwrap();
        fs::create_dir_all(home.join(".pi/agent")).unwrap();
        fs::write(home.join(".pi/agent/auth.json"), "{}").unwrap();
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&state).unwrap();

        let sb = BwrapSandbox::new(vec![], vec!["OPENCODE_API_KEY".to_string()], state);
        let cmd = wrap_for_command(&sb, "cargo test --locked", &ws).unwrap();
        let argv_joined: String = cmd
            .argv
            .iter()
            .map(|a| a.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            !argv_joined.contains(".claude/.credentials.json"),
            "argv must not mount claude credentials: {argv_joined}"
        );
        assert!(
            !argv_joined.contains("antigravity-oauth-token"),
            "argv must not mount agy token: {argv_joined}"
        );
        assert!(
            !argv_joined.contains(".pi/agent/auth.json"),
            "argv must not mount pi auth: {argv_joined}"
        );
        assert!(
            argv_joined.ends_with("/bin/sh -c cargo test --locked"),
            "expected /bin/sh -c <command> tail: {argv_joined}"
        );
        assert!(
            !cmd.env.iter().any(|(k, _)| k == "OPENCODE_API_KEY"),
            "OPENCODE_API_KEY must be stripped"
        );

        let fake = StubSandbox {
            kind: "bwrap",
            env: vec![
                (OsString::from("PATH"), OsString::from("/usr/bin")),
                (
                    OsString::from("OPENCODE_API_KEY"),
                    OsString::from("sk-leak"),
                ),
            ],
        };
        let fake_cmd = wrap_for_command(&fake, "echo ok", &ws).unwrap();
        assert!(!fake_cmd.env.iter().any(|(k, _)| k == "OPENCODE_API_KEY"));
        assert_eq!(
            fake_cmd.argv,
            vec![
                OsString::from("/bin/sh"),
                OsString::from("-c"),
                OsString::from("echo ok"),
            ]
        );
    }

    #[test]
    fn bwrap_home_overlay_argv_variants_and_file_rejection() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().canonicalize().unwrap().join("home");
        let lower = home.join(".cargo");
        let ws = tmp.path().canonicalize().unwrap().join("ws");
        let state = tmp.path().canonicalize().unwrap().join("state");
        let overlay_root = state.join("loops/run-1/home-overlay");
        fs::create_dir_all(&lower).unwrap();
        fs::create_dir_all(&ws).unwrap();
        let env = [("HOME", home.to_str().unwrap()), ("PATH", "/usr/bin")];
        let argv = [OsString::from("/bin/true")];

        // 1. With overlay_root and existing lower dir: --overlay-src / --overlay before workspace --bind.
        let sb_persisted = BwrapSandbox::new(vec![], vec![], state.clone())
            .with_home_overlay(vec![".cargo".into()])
            .with_overlay_root(overlay_root.clone());
        let cmd = sb_persisted.wrap_with_env(&argv, &ws, &env).unwrap();
        let upper = overlay_root.join("00/upper");
        let work = overlay_root.join("00/work");
        assert!(upper.is_dir(), "upper dir should be created");
        assert!(work.is_dir(), "work dir should be created");
        let overlay_seq = [
            OsString::from("--overlay-src"),
            lower.clone().into_os_string(),
            OsString::from("--overlay"),
            upper.clone().into_os_string(),
            work.clone().into_os_string(),
            lower.clone().into_os_string(),
        ];
        let ov_pos = cmd
            .argv
            .windows(overlay_seq.len())
            .position(|w| w == overlay_seq)
            .unwrap_or_else(|| panic!("missing overlay args in {:?}", cmd.argv));
        let ws_bind = [
            OsString::from("--bind"),
            ws.clone().into_os_string(),
            ws.clone().into_os_string(),
        ];
        let ws_pos = cmd
            .argv
            .windows(ws_bind.len())
            .position(|w| w == ws_bind)
            .expect("workspace bind");
        assert!(
            ov_pos < ws_pos,
            "overlay must appear before workspace --bind"
        );

        // 2. Without overlay_root: --overlay-src / --tmp-overlay before workspace --bind.
        let sb_tmp = BwrapSandbox::new(vec![], vec![], state.clone())
            .with_home_overlay(vec![".cargo".into()]);
        let cmd_tmp = sb_tmp.wrap_with_env(&argv, &ws, &env).unwrap();
        let tmp_seq = [
            OsString::from("--overlay-src"),
            lower.clone().into_os_string(),
            OsString::from("--tmp-overlay"),
            lower.clone().into_os_string(),
        ];
        let tmp_pos = cmd_tmp
            .argv
            .windows(tmp_seq.len())
            .position(|w| w == tmp_seq)
            .unwrap_or_else(|| panic!("missing --tmp-overlay args in {:?}", cmd_tmp.argv));
        let ws_pos_tmp = cmd_tmp
            .argv
            .windows(ws_bind.len())
            .position(|w| w == ws_bind)
            .expect("workspace bind");
        assert!(tmp_pos < ws_pos_tmp);

        // 3. Missing lower dir: --bind upper dest with overlay_root, --tmpfs dest without.
        let missing_dest = home.join(".npm");
        let overlay_root_missing = state.join("loops/run-2/home-overlay");
        let sb_missing_persisted = BwrapSandbox::new(vec![], vec![], state.clone())
            .with_home_overlay(vec![".npm".into()])
            .with_overlay_root(overlay_root_missing.clone());
        let cmd_mp = sb_missing_persisted
            .wrap_with_env(&argv, &ws, &env)
            .unwrap();
        let missing_upper = overlay_root_missing.join("00/upper");
        assert!(missing_upper.is_dir());
        assert!(
            cmd_mp.argv.windows(3).any(|w| w
                == [
                    OsString::from("--bind"),
                    missing_upper.clone().into_os_string(),
                    missing_dest.clone().into_os_string()
                ]),
            "expected --bind upper dest for missing lower: {:?}",
            cmd_mp.argv
        );

        let sb_missing_tmp =
            BwrapSandbox::new(vec![], vec![], state.clone()).with_home_overlay(vec![".npm".into()]);
        let cmd_mt = sb_missing_tmp.wrap_with_env(&argv, &ws, &env).unwrap();
        assert!(
            cmd_mt.argv.windows(2).any(|w| w
                == [
                    OsString::from("--tmpfs"),
                    missing_dest.clone().into_os_string()
                ]),
            "expected --tmpfs dest for missing lower without root: {:?}",
            cmd_mt.argv
        );

        // 4. Lower that is a regular file is rejected.
        fs::write(home.join(".notadir"), "file").unwrap();
        let sb_file =
            BwrapSandbox::new(vec![], vec![], state).with_home_overlay(vec![".notadir".into()]);
        let err = sb_file.wrap_with_env(&argv, &ws, &env).unwrap_err();
        assert!(
            err.to_string().contains("precisa ser um diretório"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn bwrap_command_network_controls_unshare_net_and_wrap_for_command_uses_it() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().canonicalize().unwrap().join("home");
        let ws = tmp.path().canonicalize().unwrap().join("ws");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&ws).unwrap();
        let env = [("HOME", home.to_str().unwrap()), ("PATH", "/usr/bin")];
        let argv = [OsString::from("/bin/true")];

        // Default command_network = true: neither wrap nor wrap_command has --unshare-net.
        let sb_default = BwrapSandbox::new(vec![], vec![], tmp.path().join("state"));
        assert!(!sb_default
            .wrap_with_env(&argv, &ws, &env)
            .unwrap()
            .argv
            .iter()
            .any(|a| a == "--unshare-net"));
        assert!(!sb_default
            .wrap_command_with_env(&argv, &ws, &env)
            .unwrap()
            .argv
            .iter()
            .any(|a| a == "--unshare-net"));

        // command_network = false: wrap still shares net, wrap_command adds --unshare-net after --unshare-uts.
        let sb_offline =
            BwrapSandbox::new(vec![], vec![], tmp.path().join("state")).with_command_network(false);
        assert!(!sb_offline
            .wrap_with_env(&argv, &ws, &env)
            .unwrap()
            .argv
            .iter()
            .any(|a| a == "--unshare-net"));
        let cmd_offline = sb_offline.wrap_command_with_env(&argv, &ws, &env).unwrap();
        assert!(
            cmd_offline.argv.windows(2).any(|w| w
                == [
                    OsString::from("--unshare-uts"),
                    OsString::from("--unshare-net")
                ]),
            "expected --unshare-net right after --unshare-uts: {:?}",
            cmd_offline.argv
        );

        // wrap_for_command delegates to Sandbox::wrap_command.
        struct RecordingSandbox;
        impl Sandbox for RecordingSandbox {
            fn kind(&self) -> &'static str {
                "recording"
            }
            fn check(&self, _workspace: &Path) -> Result<Vec<String>> {
                Ok(vec![])
            }
            fn wrap(&self, _argv: &[OsString], _workspace: &Path) -> Result<SandboxedCommand> {
                panic!("wrap_for_command must call wrap_command, not wrap");
            }
            fn wrap_command(
                &self,
                argv: &[OsString],
                workspace: &Path,
            ) -> Result<SandboxedCommand> {
                let mut full = vec![OsString::from("VIA_WRAP_COMMAND")];
                full.extend_from_slice(argv);
                Ok(SandboxedCommand {
                    argv: full,
                    env: vec![],
                    cwd: workspace.to_path_buf(),
                })
            }
        }
        let rec = wrap_for_command(&RecordingSandbox, "cargo test", &ws).unwrap();
        assert_eq!(rec.argv[0], OsString::from("VIA_WRAP_COMMAND"));
    }

    #[test]
    fn bwrap_display_binds_only_the_x11_socket_dir() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("ws");
        let state = tmp.path().join("state");
        let x11 = tmp.path().join("X11-unix");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&x11).unwrap();
        let argv = [
            OsString::from("/bin/sh"),
            OsString::from("-c"),
            OsString::from("true"),
        ];
        let sb = BwrapSandbox::new(vec![], vec![], state);

        let with_display = sb
            .wrap_command_with_display(&argv, &ws, Some(&x11))
            .unwrap();
        assert!(
            with_display.argv.windows(3).any(|w| w
                == [
                    OsString::from("--ro-bind-try"),
                    x11.clone().into_os_string(),
                    OsString::from("/tmp/.X11-unix")
                ]),
            "expected a narrow X11 bind: {:?}",
            with_display.argv
        );
        let tmpfs_pos = with_display
            .argv
            .windows(2)
            .position(|w| w == [OsString::from("--tmpfs"), OsString::from("/tmp")])
            .expect("tmpfs /tmp");
        let bind_pos = with_display
            .argv
            .windows(2)
            .position(|w| w[0] == "--ro-bind-try" && w[1] == x11.as_os_str())
            .expect("x11 bind");
        assert!(tmpfs_pos < bind_pos, "X11 bind must follow the /tmp tmpfs");

        let without_display = sb.wrap_command(&argv, &ws).unwrap();
        assert!(
            !without_display
                .argv
                .iter()
                .any(|a| a == std::ffi::OsStr::new("/tmp/.X11-unix")),
            "no X11 bind without display: {:?}",
            without_display.argv
        );
    }

    #[test]
    fn bwrap_real_overlay_keeps_host_lower_unchanged() {
        if !bwrap_available() {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().canonicalize().unwrap().join("home");
        let lower = home.join(".cargo");
        let ws = tmp.path().canonicalize().unwrap().join("ws");
        let state = tmp.path().canonicalize().unwrap().join("state");
        let overlay_root = state.join("loops/run-ov/home-overlay");
        fs::create_dir_all(&lower).unwrap();
        fs::create_dir_all(&ws).unwrap();
        fs::write(lower.join("host.txt"), "from-host\n").unwrap();

        let sb = BwrapSandbox::new(vec![], vec![], state)
            .with_home_overlay(vec![".cargo".into()])
            .with_overlay_root(overlay_root.clone());
        let env = [("HOME", home.to_str().unwrap()), ("PATH", "/usr/bin:/bin")];
        let cmd = sb
            .wrap_with_env(
                &[
                    OsString::from("/bin/sh"),
                    OsString::from("-c"),
                    OsString::from(
                        "grep -qx 'from-host' \"$HOME/.cargo/host.txt\" && printf 'from-sandbox\\n' > \"$HOME/.cargo/written.txt\"",
                    ),
                ],
                &ws,
                &env,
            )
            .unwrap();
        let out = Command::new(&cmd.argv[0])
            .args(&cmd.argv[1..])
            .env_clear()
            .envs(cmd.env.iter().map(|(k, v)| (k, v)))
            .current_dir(&cmd.cwd)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "overlay command failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !lower.join("written.txt").exists(),
            "host lower must remain untouched"
        );
        assert_eq!(
            fs::read_to_string(lower.join("host.txt")).unwrap(),
            "from-host\n"
        );
        assert_eq!(
            fs::read_to_string(overlay_root.join("00/upper/written.txt")).unwrap(),
            "from-sandbox\n"
        );
    }

    #[test]
    fn bwrap_real_command_network_false_exposes_only_loopback() {
        if !bwrap_available() {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().canonicalize().unwrap().join("home");
        let ws = tmp.path().canonicalize().unwrap().join("ws");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&ws).unwrap();

        let sb =
            BwrapSandbox::new(vec![], vec![], tmp.path().join("state")).with_command_network(false);
        let env = [("HOME", home.to_str().unwrap()), ("PATH", "/usr/bin:/bin")];
        let cmd = sb
            .wrap_command_with_env(
                &[
                    OsString::from("/bin/sh"),
                    OsString::from("-c"),
                    OsString::from("cat /proc/self/net/dev"),
                ],
                &ws,
                &env,
            )
            .unwrap();
        let out = Command::new(&cmd.argv[0])
            .args(&cmd.argv[1..])
            .env_clear()
            .envs(cmd.env.iter().map(|(k, v)| (k, v)))
            .current_dir(&cmd.cwd)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "command failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let ifaces: Vec<&str> = stdout
            .lines()
            .skip(2)
            .filter_map(|line| line.split(':').next())
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .collect();
        assert_eq!(ifaces, vec!["lo"], "unexpected net interfaces: {stdout}");
    }

    #[test]
    fn bwrap_build_cache_argv_and_env_variants() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().canonicalize().unwrap().join("home");
        let ws = tmp.path().canonicalize().unwrap().join("ws");
        let state = tmp.path().canonicalize().unwrap().join("state");
        let lower = state.join("build-cache/proj/generations/g1/target");
        let overlay_root = state.join("loops/run-1/target-overlay");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&lower).unwrap();

        let mount_point = PathBuf::from(crate::loops::build_cache::BUILD_CACHE_MOUNT_POINT);
        let env = [
            ("HOME", home.to_str().unwrap()),
            ("PATH", "/usr/bin"),
            ("CARGO_TARGET_DIR", "/host/should-be-overridden"),
        ];
        let argv = [OsString::from("/bin/true")];

        // 1. Lower + overlay_root -> --overlay-src / --overlay before workspace --bind, exports env.
        let sb = BwrapSandbox::new(vec![], vec!["CARGO_TARGET_DIR".into()], state.clone())
            .with_build_cache(BuildCacheMount {
                env_var: "CARGO_TARGET_DIR".into(),
                mount_point: mount_point.clone(),
                lower_dir: Some(lower.clone()),
                overlay_root: Some(overlay_root.clone()),
            });
        for cmd in [
            sb.wrap_with_env(&argv, &ws, &env).unwrap(),
            sb.wrap_command_with_env(&argv, &ws, &env).unwrap(),
        ] {
            let seq = [
                OsString::from("--overlay-src"),
                lower.clone().into_os_string(),
                OsString::from("--overlay"),
                overlay_root.join("upper").into_os_string(),
                overlay_root.join("work").into_os_string(),
                mount_point.clone().into_os_string(),
            ];
            let pos = cmd
                .argv
                .windows(seq.len())
                .position(|w| w == seq)
                .unwrap_or_else(|| panic!("missing build_cache overlay args in {:?}", cmd.argv));
            let ws_pos = cmd
                .argv
                .windows(3)
                .position(|w| {
                    w == [
                        OsString::from("--bind"),
                        ws.clone().into_os_string(),
                        ws.clone().into_os_string(),
                    ]
                })
                .expect("workspace bind");
            assert!(pos < ws_pos);
            let target_env = cmd
                .env
                .iter()
                .find(|(k, _)| k == "CARGO_TARGET_DIR")
                .map(|(_, v)| v.clone());
            assert_eq!(target_env, Some(mount_point.clone().into_os_string()));
        }
        assert_eq!(sb.build_cache_upper(), Some(overlay_root.join("upper")));

        // 2. No lower + overlay_root -> --bind upper mount_point.
        let cold_root = state.join("loops/run-cold/target-overlay");
        let sb_cold =
            BwrapSandbox::new(vec![], vec![], state.clone()).with_build_cache(BuildCacheMount {
                env_var: "CUSTOM_TARGET_DIR".into(),
                mount_point: mount_point.clone(),
                lower_dir: None,
                overlay_root: Some(cold_root.clone()),
            });
        let cmd_cold = sb_cold.wrap_with_env(&argv, &ws, &env).unwrap();
        assert!(cmd_cold.argv.windows(3).any(|w| w
            == [
                OsString::from("--bind"),
                cold_root.join("upper").into_os_string(),
                mount_point.clone().into_os_string(),
            ]));
        assert_eq!(
            cmd_cold
                .env
                .iter()
                .find(|(k, _)| k == "CUSTOM_TARGET_DIR")
                .map(|(_, v)| v.clone()),
            Some(mount_point.clone().into_os_string())
        );

        // 3. Lower + no overlay_root -> --overlay-src / --tmp-overlay.
        let sb_tmp =
            BwrapSandbox::new(vec![], vec![], state.clone()).with_build_cache(BuildCacheMount {
                env_var: "CARGO_TARGET_DIR".into(),
                mount_point: mount_point.clone(),
                lower_dir: Some(lower.clone()),
                overlay_root: None,
            });
        let cmd_tmp = sb_tmp.wrap_with_env(&argv, &ws, &env).unwrap();
        assert!(cmd_tmp.argv.windows(4).any(|w| w
            == [
                OsString::from("--overlay-src"),
                lower.clone().into_os_string(),
                OsString::from("--tmp-overlay"),
                mount_point.clone().into_os_string(),
            ]));

        // 4. No lower + no overlay_root -> --tmpfs.
        let sb_empty = BwrapSandbox::new(vec![], vec![], state).with_build_cache(BuildCacheMount {
            env_var: "CARGO_TARGET_DIR".into(),
            mount_point: mount_point.clone(),
            lower_dir: None,
            overlay_root: None,
        });
        let cmd_empty = sb_empty.wrap_with_env(&argv, &ws, &env).unwrap();
        assert!(cmd_empty.argv.windows(2).any(|w| w
            == [
                OsString::from("--tmpfs"),
                mount_point.clone().into_os_string(),
            ]));
    }

    #[test]
    fn bwrap_real_build_cache_isolates_parallel_runs_and_protects_lower() {
        if !bwrap_available() {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().canonicalize().unwrap().join("home");
        let ws_a = tmp.path().canonicalize().unwrap().join("ws-a");
        let ws_b = tmp.path().canonicalize().unwrap().join("ws-b");
        let state = tmp.path().canonicalize().unwrap().join("state");
        let lower = state.join("build-cache/proj/generations/g1/target");
        let ov_a = state.join("loops/run-a/target-overlay");
        let ov_b = state.join("loops/run-b/target-overlay");
        for d in [&home, &ws_a, &ws_b, &lower] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(lower.join("cached.txt"), "warm-lower\n").unwrap();

        let mount = PathBuf::from(crate::loops::build_cache::BUILD_CACHE_MOUNT_POINT);
        let env = [("HOME", home.to_str().unwrap()), ("PATH", "/usr/bin:/bin")];

        let sb_a =
            BwrapSandbox::new(vec![], vec![], state.clone()).with_build_cache(BuildCacheMount {
                env_var: "CARGO_TARGET_DIR".into(),
                mount_point: mount.clone(),
                lower_dir: Some(lower.clone()),
                overlay_root: Some(ov_a.clone()),
            });
        let sb_b = BwrapSandbox::new(vec![], vec![], state).with_build_cache(BuildCacheMount {
            env_var: "CARGO_TARGET_DIR".into(),
            mount_point: mount,
            lower_dir: Some(lower.clone()),
            overlay_root: Some(ov_b.clone()),
        });

        // Both runs write to $CARGO_TARGET_DIR concurrently and acquire an exclusive non-blocking flock
        // on $CARGO_TARGET_DIR/.cargo-lock at the same time — proving zero lock contention and full isolation.
        let script_a = "grep -qx 'warm-lower' \"$CARGO_TARGET_DIR/cached.txt\" && \
            flock -n \"$CARGO_TARGET_DIR/.cargo-lock\" sh -c 'printf from-a > \"$CARGO_TARGET_DIR/only-a.txt\"; sleep 0.2; test ! -e \"$CARGO_TARGET_DIR/only-b.txt\"'";
        let script_b = "grep -qx 'warm-lower' \"$CARGO_TARGET_DIR/cached.txt\" && \
            flock -n \"$CARGO_TARGET_DIR/.cargo-lock\" sh -c 'printf from-b > \"$CARGO_TARGET_DIR/only-b.txt\"; sleep 0.2; test ! -e \"$CARGO_TARGET_DIR/only-a.txt\"'";

        let cmd_a = sb_a
            .wrap_command_with_env(
                &[
                    OsString::from("/bin/sh"),
                    OsString::from("-c"),
                    OsString::from(script_a),
                ],
                &ws_a,
                &env,
            )
            .unwrap();
        let cmd_b = sb_b
            .wrap_command_with_env(
                &[
                    OsString::from("/bin/sh"),
                    OsString::from("-c"),
                    OsString::from(script_b),
                ],
                &ws_b,
                &env,
            )
            .unwrap();

        let h_a = std::thread::spawn(move || {
            Command::new(&cmd_a.argv[0])
                .args(&cmd_a.argv[1..])
                .env_clear()
                .envs(cmd_a.env.iter().map(|(k, v)| (k, v)))
                .current_dir(&cmd_a.cwd)
                .output()
                .unwrap()
        });
        let h_b = std::thread::spawn(move || {
            Command::new(&cmd_b.argv[0])
                .args(&cmd_b.argv[1..])
                .env_clear()
                .envs(cmd_b.env.iter().map(|(k, v)| (k, v)))
                .current_dir(&cmd_b.cwd)
                .output()
                .unwrap()
        });

        let out_a = h_a.join().unwrap();
        let out_b = h_b.join().unwrap();
        assert!(
            out_a.status.success(),
            "run A failed: {}",
            String::from_utf8_lossy(&out_a.stderr)
        );
        assert!(
            out_b.status.success(),
            "run B failed: {}",
            String::from_utf8_lossy(&out_b.stderr)
        );
        assert!(!lower.join("only-a.txt").exists());
        assert!(!lower.join("only-b.txt").exists());
        assert_eq!(
            fs::read_to_string(ov_a.join("upper/only-a.txt")).unwrap(),
            "from-a"
        );
        assert_eq!(
            fs::read_to_string(ov_b.join("upper/only-b.txt")).unwrap(),
            "from-b"
        );
        assert!(!ov_a.join("upper/only-b.txt").exists());
        assert!(!ov_b.join("upper/only-a.txt").exists());
    }
}
