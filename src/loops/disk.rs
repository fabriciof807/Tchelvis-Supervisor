use crate::loops::caches::CACHE_OVERLAYS_DIR_NAME;
use crate::loops::config::{RetentionConfig, RetentionOnFinish};
use crate::loops::state::RunStatus;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::ffi::CString;
use std::fmt;
use std::fs::{self, File};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

/// Formats a byte count in human-readable binary units (e.g. `1.25 GiB`, `42.0 MiB`).
pub fn format_bytes_human(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const TIB: f64 = 1024.0 * 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= TIB {
        format!("{:.2} TiB", b / TIB)
    } else if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Formats an age in seconds as compact human-readable duration (e.g. `45s`, `12m`, `3h`, `5d`).
pub fn format_age_human(age_secs: u64) -> String {
    if age_secs < 60 {
        format!("{age_secs}s")
    } else if age_secs < 3600 {
        format!("{}m", age_secs / 60)
    } else if age_secs < 86_400 {
        format!("{}h", age_secs / 3600)
    } else {
        format!("{}d", age_secs / 86_400)
    }
}

// ============================================================================
// Disk space guard (`min_free_disk` / `DISK_LOW`)
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskLowError {
    pub path: PathBuf,
    pub available_bytes: u64,
    pub required_bytes: u64,
}

impl fmt::Display for DiskLowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "espaço livre em disco insuficiente (DISK_LOW): {} disponíveis em {}, mínimo exigido: {}",
            format_bytes_human(self.available_bytes),
            self.path.display(),
            format_bytes_human(self.required_bytes),
        )
    }
}

impl std::error::Error for DiskLowError {}

pub trait DiskSpaceProbe: Send + Sync {
    fn free_bytes(&self, path: &Path) -> Result<u64>;
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SystemDiskSpaceProbe;

impl DiskSpaceProbe for SystemDiskSpaceProbe {
    fn free_bytes(&self, path: &Path) -> Result<u64> {
        free_disk_bytes(path)
    }
}

/// Queries available free disk bytes (for unprivileged users, `f_bavail * f_frsize`)
/// on the filesystem containing `path` (or its nearest existing ancestor).
pub fn free_disk_bytes(path: &Path) -> Result<u64> {
    let mut probe = path;
    while !probe.exists() {
        match probe.parent() {
            Some(p) if !p.as_os_str().is_empty() => probe = p,
            _ => {
                probe = Path::new("/");
                break;
            }
        }
    }
    let raw = probe
        .to_str()
        .with_context(|| format!("caminho não UTF-8: {}", probe.display()))?;
    let c_path = CString::new(raw)?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut st) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("falha ao consultar espaço em disco de {}", probe.display()));
    }
    let block_size = if st.f_frsize > 0 {
        st.f_frsize as u64
    } else {
        st.f_bsize as u64
    };
    Ok((st.f_bavail as u64).saturating_mul(block_size))
}

pub fn check_min_free_disk(
    probe: &dyn DiskSpaceProbe,
    path: &Path,
    min_free_bytes: u64,
) -> std::result::Result<u64, DiskLowError> {
    let available = match probe.free_bytes(path) {
        Ok(b) => b,
        Err(_) => return Ok(u64::MAX),
    };
    if available < min_free_bytes {
        Err(DiskLowError {
            path: path.to_path_buf(),
            available_bytes: available,
            required_bytes: min_free_bytes,
        })
    } else {
        Ok(available)
    }
}

// ============================================================================
// Real disk usage measurement (`compsize` / Linux `FS_IOC_FIEMAP` / `st_blocks`)
// ============================================================================

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskUsageStats {
    /// Apparent logical size (`st_size` sum across unique inodes).
    pub apparent_bytes: u64,
    /// Real disk usage accounting for compression (`compsize`) and deduplicated extents (`FIEMAP`).
    pub disk_bytes: u64,
    /// Estimated bytes freed if this directory is deleted (excludes reflink-shared extents).
    pub reclaimable_bytes: u64,
    /// Bytes backed by shared reflink extents (`FIEMAP_EXTENT_SHARED`).
    pub shared_bytes: u64,
}

#[cfg(target_os = "linux")]
mod fiemap {
    use std::fs::File;
    use std::os::fd::AsRawFd;

    pub const FS_IOC_FIEMAP: libc::c_ulong = 0xC020_660B;
    pub const FIEMAP_EXTENT_LAST: u32 = 0x0000_0001;
    pub const FIEMAP_EXTENT_UNKNOWN: u32 = 0x0000_0002;
    pub const FIEMAP_EXTENT_DELALLOC: u32 = 0x0000_0004;
    pub const FIEMAP_EXTENT_DATA_INLINE: u32 = 0x0000_0200;
    pub const FIEMAP_EXTENT_SHARED: u32 = 0x0000_2000;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct FiemapExtent {
        pub fe_logical: u64,
        pub fe_physical: u64,
        pub fe_length: u64,
        pub fe_reserved64: [u64; 2],
        pub fe_flags: u32,
        pub fe_reserved: [u32; 3],
    }

    #[repr(C)]
    struct FiemapBatch {
        fm_start: u64,
        fm_length: u64,
        fm_flags: u32,
        fm_mapped_extents: u32,
        fm_extent_count: u32,
        fm_reserved: u32,
        extents: [FiemapExtent; 64],
    }

    pub fn read_file_extents(file: &File) -> Option<Vec<FiemapExtent>> {
        let mut all = Vec::new();
        let mut start = 0u64;
        for _ in 0..1024 {
            let mut batch = FiemapBatch {
                fm_start: start,
                fm_length: u64::MAX,
                fm_flags: 0,
                fm_mapped_extents: 0,
                fm_extent_count: 64,
                fm_reserved: 0,
                extents: [FiemapExtent::default(); 64],
            };
            let rc = unsafe {
                libc::ioctl(
                    file.as_raw_fd(),
                    FS_IOC_FIEMAP as libc::Ioctl,
                    &mut batch as *mut FiemapBatch,
                )
            };
            if rc != 0 {
                return None;
            }
            let count = (batch.fm_mapped_extents as usize).min(64);
            if count == 0 {
                break;
            }
            let mut last = false;
            for ext in &batch.extents[..count] {
                all.push(*ext);
                if (ext.fe_flags & FIEMAP_EXTENT_LAST) != 0 {
                    last = true;
                }
                start = ext.fe_logical.saturating_add(ext.fe_length);
            }
            if last {
                break;
            }
        }
        Some(all)
    }
}

/// Attempts to query btrfs compressed disk usage via `compsize -b <path>`.
/// Returns `Some((disk_usage_bytes, uncompressed_bytes))` on success.
fn try_compsize_bytes(path: &Path) -> Option<(u64, u64)> {
    let out = Command::new("compsize").arg("-b").arg(path).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    parse_compsize_total_line(&stdout)
}

pub fn parse_compsize_total_line(stdout: &str) -> Option<(u64, u64)> {
    for line in stdout.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with("TOTAL") {
            continue;
        }
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        // Format: TOTAL   28%   17200000000   61000000000   70000000000
        if parts.len() >= 4 {
            let disk = parts[2].parse::<u64>().ok()?;
            let uncomp = parts[3].parse::<u64>().ok()?;
            return Some((disk, uncomp));
        }
    }
    None
}

/// Measures real disk usage for `path`, accounting for hardlinks, reflink-shared extents
/// (via Linux `FS_IOC_FIEMAP`), and btrfs compression (via `compsize` when available).
pub fn measure_path_disk_usage(path: &Path) -> DiskUsageStats {
    if !path.exists() {
        return DiskUsageStats::default();
    }
    let mut stats = DiskUsageStats::default();
    let mut seen_inodes: HashSet<(u64, u64)> = HashSet::new();
    let mut seen_extents: HashSet<(u64, u64, u64)> = HashSet::new();

    let mut stack = vec![path.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let Ok(meta) = fs::symlink_metadata(&cur) else {
            continue;
        };
        if meta.file_type().is_dir() {
            if let Ok(entries) = fs::read_dir(&cur) {
                for entry in entries.flatten() {
                    stack.push(entry.path());
                }
            }
            continue;
        }
        if !meta.file_type().is_file() {
            continue;
        }
        let dev = meta.dev();
        let ino = meta.ino();
        if !seen_inodes.insert((dev, ino)) {
            continue;
        }

        let len = meta.len();
        stats.apparent_bytes = stats.apparent_bytes.saturating_add(len);
        let blocks_bytes = meta.blocks().saturating_mul(512);

        #[cfg(target_os = "linux")]
        {
            if let Ok(f) = File::open(&cur) {
                if let Some(extents) = fiemap::read_file_extents(&f) {
                    if extents.is_empty() {
                        // Inline / empty file
                        let used = blocks_bytes.min(len);
                        stats.disk_bytes = stats.disk_bytes.saturating_add(used);
                        stats.reclaimable_bytes = stats.reclaimable_bytes.saturating_add(used);
                        continue;
                    }
                    let mut file_disk = 0u64;
                    let mut file_shared = 0u64;
                    let mut file_excl = 0u64;
                    let mut has_inline_or_unknown = false;
                    for ext in extents {
                        let flags = ext.fe_flags;
                        if (flags
                            & (fiemap::FIEMAP_EXTENT_DATA_INLINE
                                | fiemap::FIEMAP_EXTENT_UNKNOWN
                                | fiemap::FIEMAP_EXTENT_DELALLOC))
                            != 0
                            || ext.fe_physical == 0
                        {
                            has_inline_or_unknown = true;
                            continue;
                        }
                        if seen_extents.insert((dev, ext.fe_physical, ext.fe_length)) {
                            file_disk = file_disk.saturating_add(ext.fe_length);
                            if (flags & fiemap::FIEMAP_EXTENT_SHARED) != 0 {
                                file_shared = file_shared.saturating_add(ext.fe_length);
                            } else {
                                file_excl = file_excl.saturating_add(ext.fe_length);
                            }
                        }
                    }
                    if has_inline_or_unknown && file_disk == 0 {
                        let used = if blocks_bytes > 0 { blocks_bytes } else { len };
                        stats.disk_bytes = stats.disk_bytes.saturating_add(used);
                        stats.reclaimable_bytes = stats.reclaimable_bytes.saturating_add(used);
                    } else {
                        stats.disk_bytes = stats.disk_bytes.saturating_add(file_disk);
                        stats.shared_bytes = stats.shared_bytes.saturating_add(file_shared);
                        stats.reclaimable_bytes = stats.reclaimable_bytes.saturating_add(file_excl);
                    }
                    continue;
                }
            }
        }

        // Fallback when FIEMAP is unavailable (e.g., tmpfs or non-Linux).
        let used = if blocks_bytes > 0 { blocks_bytes } else { len };
        stats.disk_bytes = stats.disk_bytes.saturating_add(used);
        stats.reclaimable_bytes = stats.reclaimable_bytes.saturating_add(used);
    }

    // Refine with `compsize` on btrfs when available (gives exact zstd/lzo compressed bytes).
    if stats.disk_bytes > 0 {
        if let Some((comp_disk, comp_uncomp)) = try_compsize_bytes(path) {
            if comp_uncomp > 0 {
                let ratio = (comp_disk as f64) / (comp_uncomp as f64);
                stats.disk_bytes = comp_disk;
                stats.reclaimable_bytes = ((stats.reclaimable_bytes as f64) * ratio).round() as u64;
                stats.shared_bytes = ((stats.shared_bytes as f64) * ratio).round() as u64;
            }
        }
    }

    stats
}

// ============================================================================
// Retention & Garbage Collection (`on_finish`, `keep_escalated_for`, `gc`)
// ============================================================================

/// Force-removes a directory tree even if subdirectories/files are read-only (`0o555`/`0o444`).
pub fn remove_tree_forcing_perms(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || meta.file_type().is_file() {
                fs::remove_file(path)?;
                return Ok(());
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    }

    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if let Ok(m) = fs::symlink_metadata(&p) {
                    if m.file_type().is_dir() {
                        stack.push(p);
                    }
                }
            }
        }
    }
    fs::remove_dir_all(path)?;
    Ok(())
}

fn is_safe_workspace_rel_path(rel: &str) -> bool {
    let p = Path::new(rel);
    if p.is_absolute() || rel.is_empty() {
        return false;
    }
    p.components().all(|c| matches!(c, Component::Normal(_)))
}

/// Lists all cache/overlay directories belonging to a run under `run_state_dir`.
pub fn run_cache_dirs(run_state_dir: &Path, cache_paths: &[String]) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for overlay in ["home-overlay", "target-overlay", CACHE_OVERLAYS_DIR_NAME] {
        let p = run_state_dir.join(overlay);
        if p.exists() {
            dirs.push(p);
        }
    }
    let ws = run_state_dir.join("workspace");
    if ws.is_dir() {
        for rel in cache_paths {
            if !is_safe_workspace_rel_path(rel) {
                continue;
            }
            let p = ws.join(rel);
            if fs::symlink_metadata(&p).is_ok() {
                dirs.push(p);
            }
        }
    }
    dirs
}

/// Removes only caches and overlays for a run (preserving workspace source, logs, reports, diff, and branch).
/// Returns estimated reclaimable bytes freed.
pub fn remove_run_caches_only(run_state_dir: &Path, cache_paths: &[String]) -> Result<u64> {
    let mut freed = 0u64;
    for dir in run_cache_dirs(run_state_dir, cache_paths) {
        freed = freed.saturating_add(measure_path_disk_usage(&dir).reclaimable_bytes);
        remove_tree_forcing_perms(&dir)
            .with_context(|| format!("falha ao remover cache em {}", dir.display()))?;
    }
    let ov_meta = run_state_dir.join("cache-overlays.json");
    if ov_meta.exists() {
        let _ = fs::remove_file(&ov_meta);
    }
    Ok(freed)
}

/// Removes the entire `<state_dir>/loops/<run_id>` directory (workspace + caches + overlays),
/// keeping `.loops/runs/<run_id>` (logs, reports, state.json) and the git branch intact.
pub fn remove_run_state_all(run_state_dir: &Path) -> Result<u64> {
    if !run_state_dir.exists() {
        return Ok(0);
    }
    let freed = measure_path_disk_usage(run_state_dir).reclaimable_bytes;
    remove_tree_forcing_perms(run_state_dir).with_context(|| {
        format!(
            "falha ao remover estado da execução {}",
            run_state_dir.display()
        )
    })?;
    Ok(freed)
}

/// Removes a loop run's workspace and overlays while keeping its `orch.db` history. The run id is
/// validated before touching the filesystem so a campaign cleanup can never escape
/// `<state_dir>/loops/`.
pub fn clean_run_state_after_merge(state_dir: &Path, run_id: &str) -> Result<Option<u64>> {
    if run_id.is_empty()
        || run_id.len() > 64
        || !run_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        bail!("run_id inválido para limpeza pós-merge: '{run_id}'");
    }
    if !state_dir.is_dir() {
        return Ok(None);
    }
    let run_state_dir = state_dir.join("loops").join(run_id);
    if !run_state_dir.exists() {
        return Ok(None);
    }
    remove_run_state_all(&run_state_dir).map(Some)
}

/// Applies `[retention].on_finish` immediately when a run finishes.
/// Respects `keep_escalated_for_secs` for `RunStatus::Escalate`.
pub fn apply_on_finish_retention(
    run_state_dir: &Path,
    status: RunStatus,
    retention: &RetentionConfig,
    cache_paths: &[String],
) -> Result<Option<u64>> {
    if retention.on_finish == RetentionOnFinish::None {
        return Ok(None);
    }
    // A paused run must keep its workspace, partial branch, and caches so it can be resumed
    // after the infrastructure problem is fixed.
    if status == RunStatus::Paused {
        return Ok(None);
    }
    if status == RunStatus::Escalate && retention.keep_escalated_for_secs > 0 {
        return Ok(None);
    }
    match retention.on_finish {
        RetentionOnFinish::None => Ok(None),
        RetentionOnFinish::Caches => Ok(Some(remove_run_caches_only(run_state_dir, cache_paths)?)),
        RetentionOnFinish::All => Ok(Some(remove_run_state_all(run_state_dir)?)),
    }
}

#[derive(Debug, Clone)]
pub struct GcRunCandidate {
    pub run_id: String,
    pub status: String,
    pub is_active: bool,
    pub created_at_ms: i64,
    pub run_state_dir: PathBuf,
    pub cache_paths: Vec<String>,
    /// Project that owns the run (`<repo>`), used by `max_project_size`.
    pub project_root: Option<String>,
    /// Effective per-project quota, already including the `.loops/config.toml` override.
    pub max_project_size_bytes: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GcActionKind {
    RemoveCaches,
    RemoveAllState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcAction {
    pub run_id: String,
    pub action: GcActionKind,
    pub reason: String,
    pub estimated_freed_bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcReport {
    pub dry_run: bool,
    pub actions: Vec<GcAction>,
    pub total_freed_bytes: u64,
    pub remaining_total_bytes: u64,
}

/// Applies retention policy (`on_finish`, `keep_escalated_for`, `max_total_size`,
/// `max_project_size`) across all runs. Never touches active runs or paused runs.
/// When `dry_run` is true, computes actions without deleting anything.
pub fn run_gc(
    candidates: &[GcRunCandidate],
    retention: &RetentionConfig,
    now_ms: i64,
    dry_run: bool,
) -> Result<GcReport> {
    let mut actions: Vec<GcAction> = Vec::new();
    let mut total_freed = 0u64;

    // Track remaining size per run after pass 1.
    struct Tracked<'a> {
        cand: &'a GcRunCandidate,
        caches_removed: bool,
        all_removed: bool,
        current_disk_bytes: u64,
        cache_reclaim_bytes: u64,
        all_reclaim_bytes: u64,
        escalated_protected: bool,
        paused_protected: bool,
    }

    let mut tracked: Vec<Tracked<'_>> = candidates
        .iter()
        .map(|c| {
            let total_usage = measure_path_disk_usage(&c.run_state_dir);
            let cache_reclaim: u64 = run_cache_dirs(&c.run_state_dir, &c.cache_paths)
                .iter()
                .map(|p| measure_path_disk_usage(p).reclaimable_bytes)
                .sum();
            let age_secs = now_ms.saturating_sub(c.created_at_ms).max(0) as u64 / 1000;
            let escalated_protected =
                c.status == "ESCALATE" && age_secs < retention.keep_escalated_for_secs;
            Tracked {
                cand: c,
                caches_removed: run_cache_dirs(&c.run_state_dir, &c.cache_paths).is_empty(),
                all_removed: !c.run_state_dir.exists(),
                current_disk_bytes: total_usage.disk_bytes,
                cache_reclaim_bytes: cache_reclaim,
                all_reclaim_bytes: total_usage.reclaimable_bytes,
                escalated_protected,
                paused_protected: c.status == "PAUSED",
            }
        })
        .collect();

    // Pass 1: apply `on_finish` + `keep_escalated_for` TTL.
    if retention.on_finish != RetentionOnFinish::None {
        for item in &mut tracked {
            if item.cand.is_active || item.escalated_protected || item.paused_protected {
                continue;
            }
            let reason = if item.cand.status == "ESCALATE" {
                "ttl_escalated_expirado".to_string()
            } else {
                format!("on_finish={}", retention.on_finish.as_str())
            };
            match retention.on_finish {
                RetentionOnFinish::None => {}
                RetentionOnFinish::Caches => {
                    if !item.caches_removed {
                        let freed = if dry_run {
                            item.cache_reclaim_bytes
                        } else {
                            remove_run_caches_only(
                                &item.cand.run_state_dir,
                                &item.cand.cache_paths,
                            )?
                        };
                        item.caches_removed = true;
                        item.current_disk_bytes = item.current_disk_bytes.saturating_sub(freed);
                        item.all_reclaim_bytes = item.all_reclaim_bytes.saturating_sub(freed);
                        total_freed = total_freed.saturating_add(freed);
                        actions.push(GcAction {
                            run_id: item.cand.run_id.clone(),
                            action: GcActionKind::RemoveCaches,
                            reason,
                            estimated_freed_bytes: freed,
                        });
                    }
                }
                RetentionOnFinish::All => {
                    if !item.all_removed {
                        let freed = if dry_run {
                            item.all_reclaim_bytes
                        } else {
                            remove_run_state_all(&item.cand.run_state_dir)?
                        };
                        item.all_removed = true;
                        item.caches_removed = true;
                        item.current_disk_bytes = 0;
                        item.all_reclaim_bytes = 0;
                        total_freed = total_freed.saturating_add(freed);
                        actions.push(GcAction {
                            run_id: item.cand.run_id.clone(),
                            action: GcActionKind::RemoveAllState,
                            reason,
                            estimated_freed_bytes: freed,
                        });
                    }
                }
            }
        }
    }

    // Pass 2: enforce `max_total_size_bytes` (oldest runs first; non-protected before protected escalated).
    let mut current_total: u64 = tracked.iter().map(|t| t.current_disk_bytes).sum();
    if let Some(limit) = retention.max_total_size_bytes {
        if current_total > limit {
            let mut order: Vec<usize> = (0..tracked.len())
                .filter(|&i| !tracked[i].cand.is_active && !tracked[i].paused_protected)
                .collect();
            order.sort_by_key(|&i| {
                (
                    tracked[i].escalated_protected,
                    tracked[i].cand.created_at_ms,
                )
            });

            for idx in order {
                if current_total <= limit {
                    break;
                }
                let item = &mut tracked[idx];
                if !item.caches_removed {
                    let freed = if dry_run {
                        item.cache_reclaim_bytes
                    } else {
                        remove_run_caches_only(&item.cand.run_state_dir, &item.cand.cache_paths)?
                    };
                    item.caches_removed = true;
                    item.current_disk_bytes = item.current_disk_bytes.saturating_sub(freed);
                    item.all_reclaim_bytes = item.all_reclaim_bytes.saturating_sub(freed);
                    current_total = current_total.saturating_sub(freed);
                    total_freed = total_freed.saturating_add(freed);
                    actions.push(GcAction {
                        run_id: item.cand.run_id.clone(),
                        action: GcActionKind::RemoveCaches,
                        reason: format!("max_total_size ({})", format_bytes_human(limit)),
                        estimated_freed_bytes: freed,
                    });
                }
            }
        }
    }

    // Pass 3: enforce `max_project_size_bytes` per project. Caches go first; if a project is
    // still over its quota, the oldest finished run's workspace is removed as well.
    let has_project_limits = retention.max_project_size_bytes.is_some()
        || candidates
            .iter()
            .any(|c| c.max_project_size_bytes.is_some());
    if has_project_limits {
        let mut groups: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        for (idx, item) in tracked.iter().enumerate() {
            if let Some(root) = item.cand.project_root.as_deref() {
                groups.entry(root).or_default().push(idx);
            }
        }
        for (project_root, idxs) in groups {
            let Some(limit) = idxs
                .iter()
                .filter_map(|&i| tracked[i].cand.max_project_size_bytes)
                .next()
                .or(retention.max_project_size_bytes)
            else {
                continue;
            };
            let mut project_total: u64 = idxs.iter().map(|&i| tracked[i].current_disk_bytes).sum();
            if project_total <= limit {
                continue;
            }
            let mut order: Vec<usize> = idxs
                .into_iter()
                .filter(|&i| !tracked[i].cand.is_active && !tracked[i].paused_protected)
                .collect();
            order.sort_by_key(|&i| {
                (
                    tracked[i].escalated_protected,
                    tracked[i].cand.created_at_ms,
                )
            });

            // First pass: remove regenerable caches from every candidate run before touching
            // any workspace, so a project can be brought under quota without deleting state
            // when clearing all caches already suffices.
            for &idx in &order {
                if project_total <= limit {
                    break;
                }
                let item = &mut tracked[idx];
                if item.all_removed || item.caches_removed {
                    continue;
                }
                let freed = if dry_run {
                    item.cache_reclaim_bytes
                } else {
                    remove_run_caches_only(&item.cand.run_state_dir, &item.cand.cache_paths)?
                };
                item.caches_removed = true;
                item.current_disk_bytes = item.current_disk_bytes.saturating_sub(freed);
                item.all_reclaim_bytes = item.all_reclaim_bytes.saturating_sub(freed);
                project_total = project_total.saturating_sub(freed);
                total_freed = total_freed.saturating_add(freed);
                actions.push(GcAction {
                    run_id: item.cand.run_id.clone(),
                    action: GcActionKind::RemoveCaches,
                    reason: format!(
                        "max_project_size ({}, {})",
                        format_bytes_human(limit),
                        project_root
                    ),
                    estimated_freed_bytes: freed,
                });
            }

            // Second pass: only if the project is still over quota after all caches were
            // removed do we delete complete run workspaces (oldest first).
            for &idx in &order {
                if project_total <= limit {
                    break;
                }
                let item = &mut tracked[idx];
                if item.all_removed {
                    continue;
                }
                let freed = if dry_run {
                    item.all_reclaim_bytes
                } else {
                    remove_run_state_all(&item.cand.run_state_dir)?
                };
                item.all_removed = true;
                item.caches_removed = true;
                item.current_disk_bytes = 0;
                item.all_reclaim_bytes = 0;
                project_total = project_total.saturating_sub(freed);
                total_freed = total_freed.saturating_add(freed);
                actions.push(GcAction {
                    run_id: item.cand.run_id.clone(),
                    action: GcActionKind::RemoveAllState,
                    reason: format!(
                        "max_project_size ({}, {})",
                        format_bytes_human(limit),
                        project_root
                    ),
                    estimated_freed_bytes: freed,
                });
            }
        }
        current_total = tracked.iter().map(|t| t.current_disk_bytes).sum();
    }

    Ok(GcReport {
        dry_run,
        actions,
        total_freed_bytes: total_freed,
        remaining_total_bytes: current_total,
    })
}

// ============================================================================
// `tchelvis loop du` report structures & table rendering
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunDuEntry {
    pub run_id: String,
    pub workflow: String,
    pub status: String,
    pub age_secs: u64,
    pub disk_bytes: u64,
    pub reclaimable_bytes: u64,
    pub apparent_bytes: u64,
    pub shared_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoopDuReport {
    pub runs: Vec<RunDuEntry>,
    pub total_runs_disk_bytes: u64,
    pub total_runs_reclaimable_bytes: u64,
    pub total_runs_apparent_bytes: u64,
    pub base_caches_disk_bytes: u64,
    pub free_disk_bytes: Option<u64>,
}

pub fn render_du_table(report: &LoopDuReport) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    if report.runs.is_empty() {
        let _ = writeln!(out, "Nenhuma execução registrada.");
    } else {
        let _ = writeln!(
            out,
            "{:<24} {:<10} {:>10} {:>10} {:>10} {:>6}",
            "RUN_ID", "STATUS", "DISCO", "LIMPAR", "APARENTE", "IDADE"
        );
        for r in &report.runs {
            let _ = writeln!(
                out,
                "{:<24} {:<10} {:>10} {:>10} {:>10} {:>6}",
                r.run_id,
                r.status,
                format_bytes_human(r.disk_bytes),
                format_bytes_human(r.reclaimable_bytes),
                format_bytes_human(r.apparent_bytes),
                format_age_human(r.age_secs),
            );
        }
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "Total execuções: {} em disco (aparente: {}, liberável com clean: {})",
            format_bytes_human(report.total_runs_disk_bytes),
            format_bytes_human(report.total_runs_apparent_bytes),
            format_bytes_human(report.total_runs_reclaimable_bytes),
        );
    }
    if report.base_caches_disk_bytes > 0 {
        let _ = writeln!(
            out,
            "Caches base: {}",
            format_bytes_human(report.base_caches_disk_bytes)
        );
    }
    if let Some(free) = report.free_disk_bytes {
        let _ = writeln!(out, "Disco livre: {}", format_bytes_human(free));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    struct FixedDiskProbe(u64);
    impl DiskSpaceProbe for FixedDiskProbe {
        fn free_bytes(&self, _path: &Path) -> Result<u64> {
            Ok(self.0)
        }
    }

    #[test]
    fn min_free_disk_guard_blocks_when_below_threshold() {
        let probe = FixedDiskProbe(15 * 1024 * 1024 * 1024);
        let err =
            check_min_free_disk(&probe, Path::new("/tmp"), 20 * 1024 * 1024 * 1024).unwrap_err();
        assert!(err.to_string().contains("DISK_LOW"));
        assert!(err.to_string().contains("15.00 GiB"));
        assert!(err.to_string().contains("20.00 GiB"));

        let ok = check_min_free_disk(&probe, Path::new("/tmp"), 10 * 1024 * 1024 * 1024).unwrap();
        assert_eq!(ok, 15 * 1024 * 1024 * 1024);
    }

    #[test]
    fn on_finish_caches_removes_caches_and_overlays_but_keeps_workspace_sources() {
        let tmp = TempDir::new().unwrap();
        let state = tmp.path().join("run-1");
        fs::create_dir_all(state.join("workspace/src")).unwrap();
        fs::create_dir_all(state.join("workspace/target/debug")).unwrap();
        fs::create_dir_all(state.join("home-overlay/00/upper")).unwrap();
        fs::create_dir_all(state.join("target-overlay/upper")).unwrap();
        fs::write(state.join("workspace/src/main.rs"), b"fn main() {}").unwrap();
        fs::write(state.join("workspace/target/debug/bin"), vec![0u8; 8192]).unwrap();
        fs::write(state.join("home-overlay/00/upper/a.crate"), vec![1u8; 4096]).unwrap();
        fs::write(state.join("target-overlay/upper/x.rlib"), vec![2u8; 4096]).unwrap();

        let ret = RetentionConfig {
            on_finish: RetentionOnFinish::Caches,
            keep_escalated_for_secs: 48 * 3600,
            max_total_size_bytes: None,
            max_project_size_bytes: None,
            min_free_disk_bytes: None,
            clean_on_merge: false,
        };

        // Escalated run keeps caches while TTL > 0
        let esc_res =
            apply_on_finish_retention(&state, RunStatus::Escalate, &ret, &["target".into()])
                .unwrap();
        assert!(esc_res.is_none());
        assert!(state.join("workspace/target/debug/bin").is_file());

        // Pass run removes caches & overlays while preserving workspace/src
        let pass_res =
            apply_on_finish_retention(&state, RunStatus::Pass, &ret, &["target".into()]).unwrap();
        assert!(pass_res.is_some());
        assert!(!state.join("workspace/target").exists());
        assert!(!state.join("home-overlay").exists());
        assert!(!state.join("target-overlay").exists());
        assert!(state.join("workspace/src/main.rs").is_file());
    }

    #[test]
    fn paused_runs_keep_workspace_and_caches_through_retention_and_gc() {
        let tmp = TempDir::new().unwrap();
        let state = tmp.path().join("paused-run");
        fs::create_dir_all(state.join("workspace/src")).unwrap();
        fs::create_dir_all(state.join("workspace/target/debug")).unwrap();
        fs::write(state.join("workspace/src/main.rs"), b"fn main() {}").unwrap();
        fs::write(state.join("workspace/target/debug/bin"), vec![0u8; 8192]).unwrap();

        let ret = RetentionConfig {
            on_finish: RetentionOnFinish::All,
            keep_escalated_for_secs: 0,
            max_total_size_bytes: Some(0),
            max_project_size_bytes: None,
            min_free_disk_bytes: None,
            clean_on_merge: false,
        };

        // `on_finish` must not touch a paused run.
        let res =
            apply_on_finish_retention(&state, RunStatus::Paused, &ret, &["target".into()]).unwrap();
        assert!(res.is_none());
        assert!(state.join("workspace/src/main.rs").is_file());
        assert!(state.join("workspace/target/debug/bin").is_file());

        // Neither GC pass may reclaim a paused run, even over the total-size limit.
        let cands = vec![GcRunCandidate {
            run_id: "paused-run".into(),
            status: "PAUSED".into(),
            is_active: false,
            created_at_ms: 0,
            run_state_dir: state.clone(),
            cache_paths: vec!["target".into()],
            project_root: None,
            max_project_size_bytes: None,
        }];
        let report = run_gc(&cands, &ret, 1_000_000, false).unwrap();
        assert!(report.actions.is_empty());
        assert!(state.join("workspace/src/main.rs").is_file());
        assert!(state.join("workspace/target/debug/bin").is_file());
    }

    #[test]
    fn gc_enforces_escalated_ttl_max_total_size_and_dry_run() {
        let tmp = TempDir::new().unwrap();
        let now_ms = 1_000_000_000_000i64;
        let hour_ms = 3_600_000i64;

        let make_run = |id: &str, bytes: usize| {
            let dir = tmp.path().join(id);
            fs::create_dir_all(dir.join("workspace/target")).unwrap();
            fs::write(dir.join("workspace/target/blob.bin"), vec![7u8; bytes]).unwrap();
            dir
        };

        let d_old_pass = make_run("old-pass", 64 * 1024);
        let d_esc_fresh = make_run("esc-fresh", 64 * 1024);
        let d_esc_expired = make_run("esc-expired", 64 * 1024);
        let d_active = make_run("active-run", 64 * 1024);

        let cands = vec![
            GcRunCandidate {
                run_id: "old-pass".into(),
                status: "PASS".into(),
                is_active: false,
                created_at_ms: now_ms - 10 * hour_ms,
                run_state_dir: d_old_pass.clone(),
                cache_paths: vec!["target".into()],
                project_root: None,
                max_project_size_bytes: None,
            },
            GcRunCandidate {
                run_id: "esc-fresh".into(),
                status: "ESCALATE".into(),
                is_active: false,
                created_at_ms: now_ms - 2 * hour_ms,
                run_state_dir: d_esc_fresh.clone(),
                cache_paths: vec!["target".into()],
                project_root: None,
                max_project_size_bytes: None,
            },
            GcRunCandidate {
                run_id: "esc-expired".into(),
                status: "ESCALATE".into(),
                is_active: false,
                created_at_ms: now_ms - 72 * hour_ms,
                run_state_dir: d_esc_expired.clone(),
                cache_paths: vec!["target".into()],
                project_root: None,
                max_project_size_bytes: None,
            },
            GcRunCandidate {
                run_id: "active-run".into(),
                status: "RUNNING".into(),
                is_active: true,
                created_at_ms: now_ms - hour_ms,
                run_state_dir: d_active.clone(),
                cache_paths: vec!["target".into()],
                project_root: None,
                max_project_size_bytes: None,
            },
        ];

        let ret = RetentionConfig {
            on_finish: RetentionOnFinish::Caches,
            keep_escalated_for_secs: 48 * 3600,
            max_total_size_bytes: None,
            max_project_size_bytes: None,
            min_free_disk_bytes: None,
            clean_on_merge: false,
        };

        // Dry run removes nothing
        let dry = run_gc(&cands, &ret, now_ms, true).unwrap();
        assert_eq!(dry.actions.len(), 2); // old-pass and esc-expired
        assert!(d_old_pass.join("workspace/target/blob.bin").is_file());
        assert!(d_esc_expired.join("workspace/target/blob.bin").is_file());

        // Real run removes old-pass and esc-expired, keeps esc-fresh and active-run
        let real = run_gc(&cands, &ret, now_ms, false).unwrap();
        assert_eq!(real.actions.len(), 2);
        assert!(!d_old_pass.join("workspace/target").exists());
        assert!(!d_esc_expired.join("workspace/target").exists());
        assert!(d_esc_fresh.join("workspace/target/blob.bin").is_file());
        assert!(d_active.join("workspace/target/blob.bin").is_file());
    }

    #[test]
    fn gc_enforces_project_quota_from_candidate_override() {
        let tmp = TempDir::new().unwrap();
        let now_ms = 1_000_000_000_000i64;
        let make_run = |id: &str| {
            let dir = tmp.path().join(id);
            fs::create_dir_all(dir.join("workspace/target")).unwrap();
            fs::write(dir.join("workspace/target/blob.bin"), vec![7u8; 64 * 1024]).unwrap();
            dir
        };

        let a_old = make_run("a-old");
        let a_new = make_run("a-new");
        let b_old = make_run("b-old");
        let cand = |run_id: &str, dir: &Path, created: i64, project: &str, limit: Option<u64>| {
            GcRunCandidate {
                run_id: run_id.into(),
                status: "PASS".into(),
                is_active: false,
                created_at_ms: created,
                run_state_dir: dir.to_path_buf(),
                cache_paths: vec!["target".into()],
                project_root: Some(project.into()),
                max_project_size_bytes: limit,
            }
        };
        let cands = vec![
            cand("a-old", &a_old, 1_000, "/repo-a", Some(80 * 1024)),
            cand("a-new", &a_new, 2_000, "/repo-a", Some(80 * 1024)),
            cand("b-old", &b_old, 500, "/repo-b", Some(1024 * 1024)),
        ];

        // The global limit is absent; only the project override drives the action.
        let ret = RetentionConfig::default();
        let report = run_gc(&cands, &ret, now_ms, false).unwrap();
        assert_eq!(report.actions.len(), 1, "{report:?}");
        let action = &report.actions[0];
        assert_eq!(action.run_id, "a-old");
        assert_eq!(action.action, GcActionKind::RemoveCaches);
        assert!(action.reason.contains("max_project_size"), "{action:?}");
        assert!(!a_old.join("workspace/target").exists());
        assert!(a_new.join("workspace/target/blob.bin").is_file());
        assert!(b_old.join("workspace/target/blob.bin").is_file());
    }

    #[test]
    fn gc_project_quota_removes_caches_from_every_run_before_any_workspace() {
        let tmp = TempDir::new().unwrap();
        let make_run = |id: &str, created: i64| {
            let dir = tmp.path().join(id);
            fs::create_dir_all(dir.join("workspace/src")).unwrap();
            fs::create_dir_all(dir.join("workspace/target")).unwrap();
            fs::write(dir.join("workspace/src/main.rs"), b"fn main() {}").unwrap();
            fs::write(dir.join("workspace/target/blob.bin"), vec![7u8; 256 * 1024]).unwrap();
            GcRunCandidate {
                run_id: id.into(),
                status: "PASS".into(),
                is_active: false,
                created_at_ms: created,
                run_state_dir: dir,
                cache_paths: vec!["target".into()],
                project_root: Some("/repo".into()),
                max_project_size_bytes: Some(16 * 1024),
            }
        };
        let a = make_run("a-old", 1_000);
        let b = make_run("b-new", 2_000);
        let a_dir = a.run_state_dir.clone();
        let b_dir = b.run_state_dir.clone();
        let cands = vec![a, b];

        let report = run_gc(&cands, &RetentionConfig::default(), 1_000, false).unwrap();

        // Clearing every run's caches already brings the project under quota, so no
        // workspace may be deleted.
        assert!(
            report
                .actions
                .iter()
                .all(|a| a.action == GcActionKind::RemoveCaches),
            "{report:?}"
        );
        assert_eq!(report.actions.len(), 2, "{report:?}");
        assert!(!a_dir.join("workspace/target").exists());
        assert!(!b_dir.join("workspace/target").exists());
        assert!(a_dir.join("workspace/src/main.rs").is_file());
        assert!(b_dir.join("workspace/src/main.rs").is_file());
    }

    #[test]
    fn gc_project_quota_removes_workspace_when_caches_are_not_enough() {
        let tmp = TempDir::new().unwrap();
        let run = tmp.path().join("run");
        fs::create_dir_all(run.join("workspace/src")).unwrap();
        fs::create_dir_all(run.join("workspace/target")).unwrap();
        fs::write(run.join("workspace/src/main.rs"), b"fn main() {}").unwrap();
        fs::write(run.join("workspace/target/blob.bin"), vec![7u8; 64 * 1024]).unwrap();

        let cands = vec![GcRunCandidate {
            run_id: "run".into(),
            status: "PASS".into(),
            is_active: false,
            created_at_ms: 1,
            run_state_dir: run.clone(),
            cache_paths: vec!["target".into()],
            project_root: Some("/repo".into()),
            max_project_size_bytes: Some(1),
        }];
        let ret = RetentionConfig::default();
        let report = run_gc(&cands, &ret, 1_000, false).unwrap();
        assert!(
            report
                .actions
                .iter()
                .any(|a| a.action == GcActionKind::RemoveAllState),
            "{report:?}"
        );
        assert!(!run.exists());
    }

    #[test]
    fn parse_compsize_total_line_extracts_disk_and_uncompressed() {
        let sample = "\
Type       Perc     Disk Usage   Uncompressed Referenced
TOTAL       28%    17179869184    61203283968 75161927680
none       100%       10485760       10485760    10485760
zstd        28%    17169383424    61192798208 75151441920
";
        assert_eq!(
            parse_compsize_total_line(sample),
            Some((17_179_869_184, 61_203_283_968))
        );
    }
}
