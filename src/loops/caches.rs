use crate::loops::process::{run_process, Limits, Outcome, SystemClock};
use crate::loops::sandbox::{wrap_for_command, Sandbox};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File, FileTimes, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const PROJECT_CACHES_DIR_NAME: &str = "caches";
pub const CACHE_OVERLAYS_DIR_NAME: &str = "cache-overlays";

/// Linux `FICLONE` ioctl request number (`_IOW(0x94, 9, int)`).
#[cfg(target_os = "linux")]
const FICLONE: libc::c_ulong = 0x4004_9409;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloneMethod {
    Reflink,
    Overlay,
    Copy,
}

impl CloneMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reflink => "reflink",
            Self::Overlay => "overlay",
            Self::Copy => "copy",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CloneStats {
    pub files_cloned: usize,
    pub reflink_files: usize,
    pub copy_files: usize,
    pub symlinks_cloned: usize,
    pub bytes_cloned: u64,
}

impl CloneStats {
    pub fn primary_method(&self) -> CloneMethod {
        if self.reflink_files > 0 {
            CloneMethod::Reflink
        } else {
            CloneMethod::Copy
        }
    }

    pub fn merge(&mut self, other: &Self) {
        self.files_cloned += other.files_cloned;
        self.reflink_files += other.reflink_files;
        self.copy_files += other.copy_files;
        self.symlinks_cloned += other.symlinks_cloned;
        self.bytes_cloned = self.bytes_cloned.saturating_add(other.bytes_cloned);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectCacheMeta {
    pub cache_key: Option<String>,
    pub paths: Vec<String>,
    pub created_at_ms: i64,
    pub source: String,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectCachePromoteReport {
    pub promoted: bool,
    pub generation_id: Option<String>,
    pub promoted_paths: Vec<String>,
    pub total_bytes: u64,
    pub cache_key: Option<String>,
    pub clone_method: CloneMethod,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectCacheStatus {
    pub project_id: String,
    pub cache_dir: PathBuf,
    pub active_generation: Option<String>,
    pub meta: Option<ProjectCacheMeta>,
    pub generation_count: usize,
    pub total_disk_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceCacheOverlay {
    pub rel_path: String,
    pub lower_dir: PathBuf,
    pub overlay_root: PathBuf,
}

/// Active lease on a project's base cache generation.
/// When overlay fallback is used, holds `in-use.lock` (`LOCK_SH`) until dropped so GC
/// does not remove the lower generation while a run is mounted on top of it.
pub struct ProjectCacheLease {
    pub generation_id: Option<String>,
    pub cache_key: Option<String>,
    pub seeded_paths: Vec<String>,
    pub clone_method: Option<CloneMethod>,
    pub overlays: Vec<WorkspaceCacheOverlay>,
    pub invalidated: bool,
    _in_use_lock: Option<FileFlock>,
}

impl ProjectCacheLease {
    pub fn empty(invalidated: bool) -> Self {
        Self {
            generation_id: None,
            cache_key: None,
            seeded_paths: Vec::new(),
            clone_method: None,
            overlays: Vec::new(),
            invalidated,
            _in_use_lock: None,
        }
    }

    pub fn is_warm(&self) -> bool {
        !self.seeded_paths.is_empty() || !self.overlays.is_empty()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResumeCloneReport {
    pub inherited_paths: Vec<String>,
    pub inherited_target_overlay: bool,
    pub inherited_home_overlays: usize,
    pub stats: CloneStats,
}

impl ResumeCloneReport {
    pub fn any_inherited(&self) -> bool {
        !self.inherited_paths.is_empty() || self.inherited_target_overlay
    }
}

struct FileFlock(File);

impl FileFlock {
    fn lock_exclusive(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("falha ao abrir trava {}", path.display()))?;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if rc != 0 {
            return Err(io::Error::last_os_error())
                .with_context(|| format!("falha ao adquirir trava exclusiva {}", path.display()));
        }
        Ok(Self(file))
    }

    fn lock_shared(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("falha ao abrir trava {}", path.display()))?;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH) };
        if rc != 0 {
            return Err(io::Error::last_os_error()).with_context(|| {
                format!("falha ao adquirir trava compartilhada {}", path.display())
            });
        }
        Ok(Self(file))
    }

    fn try_lock_exclusive_existing(path: &Path) -> Result<Option<Self>> {
        let file = match OpenOptions::new().read(true).write(true).open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(e).with_context(|| format!("falha ao abrir trava {}", path.display()));
            }
        };
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            Ok(Some(Self(file)))
        } else {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::WouldBlock {
                Ok(None)
            } else {
                Err(err).with_context(|| format!("falha ao testar trava {}", path.display()))
            }
        }
    }
}

impl Drop for FileFlock {
    fn drop(&mut self) {
        let _ = unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

fn unix_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn generate_gen_id() -> String {
    let ts = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    format!("{ts}-{:08x}-{}", nanos, std::process::id())
}

pub fn project_caches_root(state_dir: &Path) -> PathBuf {
    state_dir.join(PROJECT_CACHES_DIR_NAME)
}

pub fn project_caches_dir(state_dir: &Path, project_id: &str) -> PathBuf {
    project_caches_root(state_dir).join(project_id)
}

/// Attempts to CoW-reflink a regular file using Linux `FICLONE` (btrfs/XFS),
/// falling back to a regular copy while preserving permissions and mtime.
pub fn clone_file_cow(src: &Path, dst: &Path) -> io::Result<(CloneMethod, u64)> {
    let meta = fs::symlink_metadata(src)?;
    let mode = meta.permissions().mode() & 0o7777;
    let mtime = meta.modified().ok();
    let size = meta.len();

    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }

    let mut src_file = File::open(src)?;
    // Remove pre-existing file/symlink so we never write through an existing symlink or hardlink.
    if fs::symlink_metadata(dst).is_ok() {
        let _ = fs::remove_file(dst);
    }
    let mut dst_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(dst)?;

    let mut method = CloneMethod::Copy;

    #[cfg(target_os = "linux")]
    {
        let rc = unsafe { libc::ioctl(dst_file.as_raw_fd(), FICLONE as libc::Ioctl, src_file.as_raw_fd()) };
        if rc == 0 {
            method = CloneMethod::Reflink;
        } else {
            io::copy(&mut src_file, &mut dst_file)?;
        }
    }

    #[cfg(not(target_os = "linux"))]
    {
        io::copy(&mut src_file, &mut dst_file)?;
    }

    let _ = fs::set_permissions(dst, fs::Permissions::from_mode(mode));
    if let Some(mt) = mtime {
        let _ = dst_file.set_times(FileTimes::new().set_modified(mt));
    }
    Ok((method, size))
}

/// Probes whether `FICLONE` reflink is supported between `src_dir` and `dst_dir`.
/// Both directories must be writable by the current user.
pub fn probe_reflink_supported(src_dir: &Path, dst_dir: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        if fs::create_dir_all(src_dir).is_err() || fs::create_dir_all(dst_dir).is_err() {
            return false;
        }
        let pid = std::process::id();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let src_probe = src_dir.join(format!(".tchelvis-reflink-src-{pid}-{nanos}"));
        let dst_probe = dst_dir.join(format!(".tchelvis-reflink-dst-{pid}-{nanos}"));

        let res = (|| -> io::Result<bool> {
            // Write a full 4 KiB block so filesystems that inline tiny files still test real extent sharing.
            let payload = vec![0xA5u8; 4096];
            fs::write(&src_probe, &payload)?;
            let src_f = File::open(&src_probe)?;
            let dst_f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&dst_probe)?;
            let rc = unsafe {
                libc::ioctl(
                    dst_f.as_raw_fd(),
                    FICLONE as libc::Ioctl,
                    src_f.as_raw_fd(),
                )
            };
            Ok(rc == 0)
        })();

        let _ = fs::remove_file(&src_probe);
        let _ = fs::remove_file(&dst_probe);
        res.unwrap_or(false)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (src_dir, dst_dir);
        false
    }
}

fn is_overlay_whiteout(meta: &fs::Metadata) -> bool {
    meta.file_type().is_char_device() && meta.rdev() == 0
}

/// Recursively clones a directory tree from `src` to `dst` using CoW reflinks where supported,
/// preserving symlinks, permissions, and mtimes. Never follows symlinks and skips special files.
pub fn clone_tree_cow(src: &Path, dst: &Path) -> Result<CloneStats> {
    let mut stats = CloneStats::default();
    clone_tree_cow_inner(src, dst, &mut stats)?;
    Ok(stats)
}

fn clone_tree_cow_inner(src: &Path, dst: &Path, stats: &mut CloneStats) -> Result<()> {
    let src_meta = fs::symlink_metadata(src)
        .with_context(|| format!("falha ao inspecionar {}", src.display()))?;
    if !src_meta.file_type().is_dir() {
        bail!("origem de cache não é diretório: {}", src.display());
    }
    fs::create_dir_all(dst)
        .with_context(|| format!("falha ao criar diretório {}", dst.display()))?;

    for entry in fs::read_dir(src)
        .with_context(|| format!("falha ao ler diretório {}", src.display()))?
    {
        let entry = entry?;
        let sp = entry.path();
        let dp = dst.join(entry.file_name());
        let meta = match fs::symlink_metadata(&sp) {
            Ok(m) => m,
            Err(_) => continue,
        };
        let ft = meta.file_type();
        if ft.is_dir() {
            clone_tree_cow_inner(&sp, &dp, stats)?;
            let mode = meta.permissions().mode() & 0o7777;
            // Ensure directory remains writable/traversable for subsequent stages and cleanup.
            let _ = fs::set_permissions(&dp, fs::Permissions::from_mode(mode | 0o700));
        } else if ft.is_symlink() {
            let target = fs::read_link(&sp)?;
            if fs::symlink_metadata(&dp).is_ok() {
                let _ = fs::remove_file(&dp);
            }
            std::os::unix::fs::symlink(&target, &dp)?;
            stats.symlinks_cloned += 1;
        } else if ft.is_file() {
            let (method, sz) = clone_file_cow(&sp, &dp).with_context(|| {
                format!("falha ao clonar arquivo {} -> {}", sp.display(), dp.display())
            })?;
            stats.files_cloned += 1;
            stats.bytes_cloned = stats.bytes_cloned.saturating_add(sz);
            match method {
                CloneMethod::Reflink => stats.reflink_files += 1,
                CloneMethod::Copy | CloneMethod::Overlay => stats.copy_files += 1,
            }
        }
        // Special files (whiteouts, sockets, FIFOs) are skipped safely.
    }

    Ok(())
}

/// Merges an optional read-only `lower` directory and a writable `upper` overlay directory
/// into `dst`, honoring overlayfs whiteouts (char device 0:0) and using CoW reflinks.
pub fn merge_overlay_tree(
    lower: Option<&Path>,
    upper: &Path,
    dst: &Path,
) -> Result<CloneStats> {
    let mut stats = CloneStats::default();
    if let Some(low) = lower {
        if low.is_dir() {
            clone_lower_respecting_whiteouts(low, upper, dst, &mut stats)?;
        }
    }
    if upper.is_dir() {
        clone_tree_cow_inner(upper, dst, &mut stats)?;
    }
    Ok(stats)
}

fn clone_lower_respecting_whiteouts(
    lower: &Path,
    upper: &Path,
    dst: &Path,
    stats: &mut CloneStats,
) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(lower)? {
        let entry = entry?;
        let name = entry.file_name();
        let lp = entry.path();
        let up = upper.join(&name);
        let dp = dst.join(&name);

        if let Ok(umeta) = fs::symlink_metadata(&up) {
            if is_overlay_whiteout(&umeta) {
                continue;
            }
            if !umeta.file_type().is_dir() {
                // Upper replaces lower entry; will be copied during upper pass.
                continue;
            }
        }

        let Ok(lmeta) = fs::symlink_metadata(&lp) else {
            continue;
        };
        let ft = lmeta.file_type();
        if ft.is_dir() {
            clone_lower_respecting_whiteouts(&lp, &up, &dp, stats)?;
            let mode = lmeta.permissions().mode() & 0o7777;
            let _ = fs::set_permissions(&dp, fs::Permissions::from_mode(mode | 0o700));
        } else if ft.is_symlink() {
            let target = fs::read_link(&lp)?;
            if fs::symlink_metadata(&dp).is_ok() {
                let _ = fs::remove_file(&dp);
            }
            std::os::unix::fs::symlink(&target, &dp)?;
            stats.symlinks_cloned += 1;
        } else if ft.is_file() {
            let (method, sz) = clone_file_cow(&lp, &dp)?;
            stats.files_cloned += 1;
            stats.bytes_cloned = stats.bytes_cloned.saturating_add(sz);
            match method {
                CloneMethod::Reflink => stats.reflink_files += 1,
                CloneMethod::Copy | CloneMethod::Overlay => stats.copy_files += 1,
            }
        }
    }
    Ok(())
}

/// Runs `cache_key_cmd` inside the sandbox (against `workspace`) and returns a normalized key string.
pub fn compute_cache_key(
    sandbox: &dyn Sandbox,
    workspace: &Path,
    cache_key_cmd: &str,
) -> Result<String> {
    let cmd = wrap_for_command(sandbox, cache_key_cmd, workspace)?;
    let log_path = std::env::temp_dir().join(format!(
        ".tchelvis-cache-key-{}-{}.log",
        std::process::id(),
        unix_now_ms()
    ));
    let clock = SystemClock::new();
    let cancel = AtomicBool::new(false);
    let mut lines = Vec::new();
    let res = run_process(
        cmd,
        b"",
        &log_path,
        Limits {
            timeout: Duration::from_secs(30),
            stall: Duration::from_secs(30),
        },
        &clock,
        &cancel,
        &mut |l| lines.push(l.to_string()),
        &mut || false,
    );
    let _ = fs::remove_file(&log_path);
    match res? {
        Outcome::Exited(0) => {
            let joined = lines.join("\n").trim().to_string();
            if joined.len() <= 256 && !joined.contains('\n') {
                Ok(joined)
            } else {
                let mut hasher = Sha256::new();
                hasher.update(joined.as_bytes());
                let d = hasher.finalize();
                Ok(format!("sha256:{d:x}"))
            }
        }
        other => bail!("cache_key_cmd '{cache_key_cmd}' falhou ({other:?})"),
    }
}

fn read_generation_meta(gen_dir: &Path) -> Option<ProjectCacheMeta> {
    let raw = fs::read_to_string(gen_dir.join("meta.json")).ok()?;
    serde_json::from_str(&raw).ok()
}

fn resolve_current_generation(project_dir: &Path) -> Option<(String, PathBuf)> {
    let link = project_dir.join("current");
    let target = fs::read_link(&link).ok()?;
    let resolved = if target.is_absolute() {
        target
    } else {
        project_dir.join(target)
    };
    let gen_id = resolved.file_name()?.to_str()?.to_string();
    if resolved.join("data").is_dir() {
        Some((gen_id, resolved))
    } else {
        None
    }
}

fn atomic_swap_current_symlink(project_dir: &Path, gen_id: &str) -> Result<()> {
    let tmp_link = project_dir.join(format!(".current.tmp.{}", std::process::id()));
    let _ = fs::remove_file(&tmp_link);
    let rel_target = Path::new("generations").join(gen_id);
    std::os::unix::fs::symlink(&rel_target, &tmp_link).with_context(|| {
        format!(
            "falha ao criar link simbólico temporário {}",
            tmp_link.display()
        )
    })?;
    let current_link = project_dir.join("current");
    fs::rename(&tmp_link, &current_link).with_context(|| {
        let _ = fs::remove_file(&tmp_link);
        format!(
            "falha ao atualizar ponteiro de cache {}",
            current_link.display()
        )
    })?;
    Ok(())
}

fn gc_unused_generations(project_dir: &Path, active_gen_id: Option<&str>) {
    let generations_dir = project_dir.join("generations");
    let Ok(entries) = fs::read_dir(&generations_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if active_gen_id == Some(name_str) {
            continue;
        }
        let gen_path = entry.path();
        if !entry.file_type().is_ok_and(|ft| ft.is_dir()) {
            continue;
        }
        let lock_path = gen_path.join("in-use.lock");
        if lock_path.exists() {
            if let Ok(Some(_guard)) = FileFlock::try_lock_exclusive_existing(&lock_path) {
                let _ = fs::remove_dir_all(&gen_path);
            }
        } else {
            let _ = fs::remove_dir_all(&gen_path);
        }
    }
}

fn dir_size_bytes(root: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.file_type().is_dir() {
                stack.push(p);
            } else if meta.file_type().is_file() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

/// Discards the active base cache generation when its `cache_key` no longer matches.
fn discard_stale_project_cache(proj_dir: &Path, expected_key: &str) {
    let Ok(_lock) = FileFlock::lock_exclusive(&proj_dir.join("promote.lock")) else {
        return;
    };
    if let Some((_, gen_dir)) = resolve_current_generation(proj_dir) {
        let meta = read_generation_meta(&gen_dir);
        if meta.as_ref().and_then(|m| m.cache_key.as_deref()) != Some(expected_key) {
            let _ = fs::remove_file(proj_dir.join("current"));
            gc_unused_generations(proj_dir, None);
        }
    }
}

/// Seeds declared workspace cache directories from the project's base cache.
///
/// Clone strategy priority:
/// 1. `FICLONE` reflink directly into `workspace/<path>` (btrfs/XFS, instant, ~0 extra disk).
/// 2. If reflink is unavailable and `allow_overlay_fallback` is true (bwrap), prepares read-only
///    lower overlay descriptors mounted over `workspace/<path>` and keeps `in-use.lock` held.
/// 3. Otherwise, regular recursive copy into `workspace/<path>`.
pub fn seed_workspace_caches(
    state_dir: &Path,
    project_id: &str,
    workspace: &Path,
    run_state_dir: &Path,
    paths: &[String],
    expected_key: Option<&str>,
    allow_overlay_fallback: bool,
) -> Result<ProjectCacheLease> {
    if paths.is_empty() {
        return Ok(ProjectCacheLease::empty(false));
    }
    let proj_dir = project_caches_dir(state_dir, project_id);
    if !proj_dir.is_dir() {
        return Ok(ProjectCacheLease::empty(false));
    }

    let promote_shared = FileFlock::lock_shared(&proj_dir.join("promote.lock"))?;
    let Some((gen_id, gen_dir)) = resolve_current_generation(&proj_dir) else {
        return Ok(ProjectCacheLease::empty(false));
    };
    let meta = read_generation_meta(&gen_dir);
    if let Some(expected) = expected_key {
        let cached_key = meta.as_ref().and_then(|m| m.cache_key.as_deref());
        if cached_key != Some(expected) {
            drop(promote_shared);
            discard_stale_project_cache(&proj_dir, expected);
            return Ok(ProjectCacheLease::empty(true));
        }
    }

    let in_use_lock = FileFlock::lock_shared(&gen_dir.join("in-use.lock"))?;
    drop(promote_shared);

    let data_dir = gen_dir.join("data");
    let use_reflink = probe_reflink_supported(&proj_dir, workspace);

    let mut seeded_paths = Vec::new();
    let mut overlays = Vec::new();
    let mut clone_stats = CloneStats::default();

    for (idx, rel) in paths.iter().enumerate() {
        let src = data_dir.join(rel);
        if !src.is_dir() {
            continue;
        }
        let dst = workspace.join(rel);
        if !use_reflink && allow_overlay_fallback {
            fs::create_dir_all(&dst).with_context(|| {
                format!(
                    "falha ao criar ponto de montagem de cache {}",
                    dst.display()
                )
            })?;
            overlays.push(WorkspaceCacheOverlay {
                rel_path: rel.clone(),
                lower_dir: src,
                overlay_root: run_state_dir
                    .join(CACHE_OVERLAYS_DIR_NAME)
                    .join(format!("{idx:02}")),
            });
            seeded_paths.push(rel.clone());
        } else {
            let st = clone_tree_cow(&src, &dst).with_context(|| {
                format!(
                    "falha ao clonar cache '{}' para {}",
                    rel,
                    dst.display()
                )
            })?;
            clone_stats.merge(&st);
            seeded_paths.push(rel.clone());
        }
    }

    let clone_method = if !overlays.is_empty() {
        Some(CloneMethod::Overlay)
    } else if !seeded_paths.is_empty() {
        Some(if use_reflink {
            CloneMethod::Reflink
        } else {
            clone_stats.primary_method()
        })
    } else {
        None
    };

    // Keep the generation lock only if overlays still reference `lower_dir`.
    let held_lock = if overlays.is_empty() {
        None
    } else {
        Some(in_use_lock)
    };

    Ok(ProjectCacheLease {
        generation_id: Some(gen_id),
        cache_key: meta.and_then(|m| m.cache_key),
        seeded_paths,
        clone_method,
        overlays,
        invalidated: false,
        _in_use_lock: held_lock,
    })
}

/// Promotes declared cache directories from a completed run (workspace or merged overlays)
/// into the project's base cache atomically (stage side-by-side + rename + swap `current`).
pub fn promote_workspace_caches(
    state_dir: &Path,
    project_id: &str,
    workspace: &Path,
    paths: &[String],
    overlays: &[WorkspaceCacheOverlay],
    cache_key: Option<&str>,
    source_label: &str,
) -> Result<ProjectCachePromoteReport> {
    if paths.is_empty() {
        return Ok(ProjectCachePromoteReport {
            promoted: false,
            generation_id: None,
            promoted_paths: Vec::new(),
            total_bytes: 0,
            cache_key: cache_key.map(str::to_string),
            clone_method: CloneMethod::Copy,
        });
    }

    let proj_dir = project_caches_dir(state_dir, project_id);
    let generations_dir = proj_dir.join("generations");
    fs::create_dir_all(&generations_dir)
        .with_context(|| format!("falha ao criar diretório de cache {}", proj_dir.display()))?;
    let _lock = FileFlock::lock_exclusive(&proj_dir.join("promote.lock"))?;

    let gen_id = generate_gen_id();
    let staging_dir = generations_dir.join(format!(".tmp-{gen_id}"));
    let staging_data = staging_dir.join("data");
    fs::create_dir_all(&staging_data)?;

    let mut promoted_paths = Vec::new();
    let mut total_stats = CloneStats::default();

    let stage_result: Result<()> = (|| {
        for rel in paths {
            let dst = staging_data.join(rel);
            if let Some(ov) = overlays.iter().find(|o| o.rel_path == *rel) {
                let upper = ov.overlay_root.join("upper");
                if upper.is_dir() || ov.lower_dir.is_dir() {
                    let st = merge_overlay_tree(Some(&ov.lower_dir), &upper, &dst)?;
                    total_stats.merge(&st);
                    promoted_paths.push(rel.clone());
                }
            } else {
                let src = workspace.join(rel);
                if src.is_dir() {
                    let st = clone_tree_cow(&src, &dst)?;
                    total_stats.merge(&st);
                    promoted_paths.push(rel.clone());
                }
            }
        }
        Ok(())
    })();

    if let Err(err) = stage_result {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(err);
    }

    if promoted_paths.is_empty() {
        let _ = fs::remove_dir_all(&staging_dir);
        return Ok(ProjectCachePromoteReport {
            promoted: false,
            generation_id: None,
            promoted_paths: Vec::new(),
            total_bytes: 0,
            cache_key: cache_key.map(str::to_string),
            clone_method: CloneMethod::Copy,
        });
    }

    let total_bytes = dir_size_bytes(&staging_data);
    let meta = ProjectCacheMeta {
        cache_key: cache_key.map(str::to_string),
        paths: promoted_paths.clone(),
        created_at_ms: unix_now_ms(),
        source: source_label.to_string(),
        total_bytes,
    };
    fs::write(
        staging_dir.join("meta.json"),
        serde_json::to_vec_pretty(&meta)?,
    )?;

    let final_gen_dir = generations_dir.join(&gen_id);
    fs::rename(&staging_dir, &final_gen_dir).with_context(|| {
        let _ = fs::remove_dir_all(&staging_dir);
        format!(
            "falha ao finalizar geração de cache {}",
            final_gen_dir.display()
        )
    })?;

    atomic_swap_current_symlink(&proj_dir, &gen_id)?;
    gc_unused_generations(&proj_dir, Some(&gen_id));

    Ok(ProjectCachePromoteReport {
        promoted: true,
        generation_id: Some(gen_id),
        promoted_paths,
        total_bytes,
        cache_key: cache_key.map(str::to_string),
        clone_method: total_stats.primary_method(),
    })
}

/// Persists overlay descriptors in `run_state_dir/cache-overlays.json` so `resume` or manual
/// promotion can reconstruct the merged cache even if overlayfs fallback was used.
pub fn save_run_cache_overlays(
    run_state_dir: &Path,
    overlays: &[WorkspaceCacheOverlay],
) -> Result<()> {
    if overlays.is_empty() {
        return Ok(());
    }
    fs::create_dir_all(run_state_dir)?;
    let path = run_state_dir.join("cache-overlays.json");
    fs::write(path, serde_json::to_vec_pretty(overlays)?)?;
    Ok(())
}

pub fn load_run_cache_overlays(run_state_dir: &Path) -> Vec<WorkspaceCacheOverlay> {
    let path = run_state_dir.join("cache-overlays.json");
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

/// Clones caches from a parent run into a resumed run's workspace and state directory.
/// Supports:
/// - Project-declared `[caches].paths` (both direct CoW clones in `parent_workspace/<path>`
///   and overlay-fallback runs recorded in `cache-overlays.json`).
/// - Legacy `[sandbox.build_cache]` `target-overlay/upper`.
/// - `home-overlay/<slot>/upper` (never copying `work/`).
pub fn clone_caches_from_parent_run(
    parent_workspace: &Path,
    parent_state_dir: &Path,
    new_workspace: &Path,
    new_state_dir: &Path,
    cache_paths: &[String],
) -> Result<ResumeCloneReport> {
    let mut report = ResumeCloneReport::default();
    let parent_overlays = load_run_cache_overlays(parent_state_dir);

    for rel in cache_paths {
        let dst = new_workspace.join(rel);
        if let Some(ov) = parent_overlays.iter().find(|o| o.rel_path == *rel) {
            let upper = ov.overlay_root.join("upper");
            let lower = ov.lower_dir.is_dir().then_some(ov.lower_dir.as_path());
            if lower.is_some() || upper.is_dir() {
                let st = merge_overlay_tree(lower, &upper, &dst)?;
                report.stats.merge(&st);
                report.inherited_paths.push(rel.clone());
                continue;
            }
        }
        let src = parent_workspace.join(rel);
        if src.is_dir() {
            let st = clone_tree_cow(&src, &dst).with_context(|| {
                format!(
                    "falha ao herdar cache '{}' de {}",
                    rel,
                    src.display()
                )
            })?;
            report.stats.merge(&st);
            report.inherited_paths.push(rel.clone());
        }
    }

    // Legacy Rust build_cache target-overlay/upper
    let parent_target_upper = parent_state_dir.join("target-overlay").join("upper");
    if parent_target_upper.is_dir() {
        let new_target_upper = new_state_dir.join("target-overlay").join("upper");
        let st = clone_tree_cow(&parent_target_upper, &new_target_upper)?;
        report.stats.merge(&st);
        report.inherited_target_overlay = true;
    }

    // home-overlay/<slot>/upper (skip work/)
    let parent_home_ov = parent_state_dir.join("home-overlay");
    if parent_home_ov.is_dir() {
        if let Ok(entries) = fs::read_dir(&parent_home_ov) {
            for entry in entries.flatten() {
                if !entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                    continue;
                }
                let src_upper = entry.path().join("upper");
                if !src_upper.is_dir() {
                    continue;
                }
                let dst_upper = new_state_dir
                    .join("home-overlay")
                    .join(entry.file_name())
                    .join("upper");
                if let Ok(st) = clone_tree_cow(&src_upper, &dst_upper) {
                    report.stats.merge(&st);
                    report.inherited_home_overlays += 1;
                }
            }
        }
    }

    Ok(report)
}

pub fn inspect_project_cache_status(
    state_dir: &Path,
    project_id: &str,
) -> Result<ProjectCacheStatus> {
    let cache_dir = project_caches_dir(state_dir, project_id);
    let active = resolve_current_generation(&cache_dir);
    let active_generation = active.as_ref().map(|(id, _)| id.clone());
    let meta = active
        .as_ref()
        .and_then(|(_, dir)| read_generation_meta(dir));
    let mut generation_count = 0usize;
    let generations_dir = cache_dir.join("generations");
    if let Ok(entries) = fs::read_dir(&generations_dir) {
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|ft| ft.is_dir())
                && !entry
                    .file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with('.'))
            {
                generation_count += 1;
            }
        }
    }
    let total_disk_bytes = if cache_dir.is_dir() {
        dir_size_bytes(&cache_dir)
    } else {
        0
    };
    Ok(ProjectCacheStatus {
        project_id: project_id.to_string(),
        cache_dir,
        active_generation,
        meta,
        generation_count,
        total_disk_bytes,
    })
}

pub fn clean_project_caches(state_dir: &Path, project_id: &str) -> Result<bool> {
    let proj_dir = project_caches_dir(state_dir, project_id);
    if !proj_dir.exists() {
        return Ok(false);
    }
    let _lock = FileFlock::lock_exclusive(&proj_dir.join("promote.lock"))?;
    let generations_dir = proj_dir.join("generations");
    if let Ok(entries) = fs::read_dir(&generations_dir) {
        for entry in entries.flatten() {
            let lock_path = entry.path().join("in-use.lock");
            if lock_path.exists() && FileFlock::try_lock_exclusive_existing(&lock_path)?.is_none() {
                bail!("cache do projeto '{project_id}' está em uso por uma execução ativa");
            }
        }
    }
    let _ = fs::remove_file(proj_dir.join("current"));
    if generations_dir.is_dir() {
        fs::remove_dir_all(&generations_dir)?;
    }
    drop(_lock);
    let _ = fs::remove_dir_all(&proj_dir);
    Ok(true)
}

pub fn clean_all_project_caches(state_dir: &Path) -> Result<(Vec<String>, Vec<String>)> {
    let root = project_caches_root(state_dir);
    if !root.is_dir() {
        return Ok((Vec::new(), Vec::new()));
    }
    let mut removed = Vec::new();
    let mut skipped = Vec::new();
    for entry in fs::read_dir(&root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let Some(id) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        match clean_project_caches(state_dir, &id) {
            Ok(true) => removed.push(id),
            Ok(false) => {}
            Err(_) => skipped.push(id),
        }
    }
    removed.sort();
    skipped.sort();
    Ok((removed, skipped))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn promote_seed_isolation_and_key_invalidation() {
        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("state");
        let ws1 = tmp.path().join("run-1/workspace");
        let ws2 = tmp.path().join("run-2/workspace");
        let ws3 = tmp.path().join("run-3/workspace");
        fs::create_dir_all(ws1.join("target/deps")).unwrap();
        fs::create_dir_all(ws1.join("node_modules/.bin")).unwrap();
        fs::write(ws1.join("target/deps/libfoo.rlib"), b"compiled-foo-v1").unwrap();
        fs::write(ws1.join("node_modules/pkg.js"), b"module.exports = 1;").unwrap();
        std::os::unix::fs::symlink("../pkg.js", ws1.join("node_modules/.bin/pkg")).unwrap();

        let paths = vec!["target".to_string(), "node_modules".to_string()];

        // Promote from run-1 with key "key-v1"
        let rep = promote_workspace_caches(
            &state_dir,
            "proj-a",
            &ws1,
            &paths,
            &[],
            Some("key-v1"),
            "warm",
        )
        .unwrap();
        assert!(rep.promoted);
        assert_eq!(rep.promoted_paths, paths);

        // Seed run-2 with matching key "key-v1"
        fs::create_dir_all(&ws2).unwrap();
        let lease2 = seed_workspace_caches(
            &state_dir,
            "proj-a",
            &ws2,
            &tmp.path().join("run-2"),
            &paths,
            Some("key-v1"),
            false,
        )
        .unwrap();
        assert!(lease2.is_warm());
        assert!(!lease2.invalidated);
        assert_eq!(
            fs::read(ws2.join("target/deps/libfoo.rlib")).unwrap(),
            b"compiled-foo-v1"
        );
        assert_eq!(
            fs::read_link(ws2.join("node_modules/.bin/pkg")).unwrap(),
            PathBuf::from("../pkg.js")
        );

        // Isolation: writing inside run-2's cache does NOT affect run-3 or base cache
        fs::write(ws2.join("target/deps/libfoo.rlib"), b"mutated-in-run-2").unwrap();
        fs::write(ws2.join("target/run2_only.txt"), b"secret").unwrap();

        fs::create_dir_all(&ws3).unwrap();
        let lease3 = seed_workspace_caches(
            &state_dir,
            "proj-a",
            &ws3,
            &tmp.path().join("run-3"),
            &paths,
            Some("key-v1"),
            false,
        )
        .unwrap();
        assert!(lease3.is_warm());
        assert_eq!(
            fs::read(ws3.join("target/deps/libfoo.rlib")).unwrap(),
            b"compiled-foo-v1"
        );
        assert!(!ws3.join("target/run2_only.txt").exists());

        // Key invalidation: changing key to "key-v2" discards stale base cache!
        let ws4 = tmp.path().join("run-4/workspace");
        fs::create_dir_all(&ws4).unwrap();
        let lease4 = seed_workspace_caches(
            &state_dir,
            "proj-a",
            &ws4,
            &tmp.path().join("run-4"),
            &paths,
            Some("key-v2"),
            false,
        )
        .unwrap();
        assert!(lease4.invalidated);
        assert!(!lease4.is_warm());
        assert!(!ws4.join("target").exists());

        // Base cache status is now empty because stale generation was discarded.
        let st = inspect_project_cache_status(&state_dir, "proj-a").unwrap();
        assert!(st.active_generation.is_none());
    }

    #[test]
    fn resume_clones_caches_and_overlays_from_parent_run() {
        let tmp = TempDir::new().unwrap();
        let p_state = tmp.path().join("parent-state");
        let p_ws = p_state.join("workspace");
        let n_state = tmp.path().join("new-state");
        let n_ws = n_state.join("workspace");

        fs::create_dir_all(p_ws.join("build/objs")).unwrap();
        fs::write(p_ws.join("build/objs/a.o"), b"obj-a").unwrap();
        fs::create_dir_all(p_state.join("target-overlay/upper/debug")).unwrap();
        fs::write(p_state.join("target-overlay/upper/debug/x.rlib"), b"rlib").unwrap();
        fs::create_dir_all(p_state.join("home-overlay/00/upper/registry")).unwrap();
        fs::write(
            p_state.join("home-overlay/00/upper/registry/a.crate"),
            b"crate",
        )
        .unwrap();
        fs::create_dir_all(p_state.join("home-overlay/00/work")).unwrap();
        fs::create_dir_all(&n_ws).unwrap();

        let rep = clone_caches_from_parent_run(
            &p_ws,
            &p_state,
            &n_ws,
            &n_state,
            &["build".to_string()],
        )
        .unwrap();
        assert!(rep.any_inherited());
        assert_eq!(rep.inherited_paths, vec!["build"]);
        assert!(rep.inherited_target_overlay);
        assert_eq!(rep.inherited_home_overlays, 1);
        assert_eq!(fs::read(n_ws.join("build/objs/a.o")).unwrap(), b"obj-a");
        assert_eq!(
            fs::read(n_state.join("target-overlay/upper/debug/x.rlib")).unwrap(),
            b"rlib"
        );
        assert_eq!(
            fs::read(n_state.join("home-overlay/00/upper/registry/a.crate")).unwrap(),
            b"crate"
        );
        assert!(!n_state.join("home-overlay/00/work").exists());
    }
}
