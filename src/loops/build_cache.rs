use crate::loops::process::{run_process, Limits, Outcome, SystemClock};
use crate::loops::sandbox::{wrap_for_command, Sandbox};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{self, File, FileTimes, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Fixed mount point inside the bwrap sandbox for the build cache overlay.
/// Keeping this path constant across `warm` and all loop runs guarantees that
/// Cargo `OUT_DIR` paths, `root-output`, and dep-info files never invalidate
/// registry dependencies between runs.
pub const BUILD_CACHE_MOUNT_POINT: &str = "/tmp/tchelvis-target";
pub const BUILD_CACHE_DIR_NAME: &str = "build-cache";
const CACHEDIR_TAG_CONTENT: &str = "Signature: 8a477f597d28d172789f06886806bc55\n\
# This file is a cache directory tag created by tchelvis.\n";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildCacheMeta {
    pub rustc_version: Option<String>,
    pub created_at_ms: i64,
    pub source: String,
    pub registry_units: usize,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetReason {
    Fresh,
    RustcChanged,
    SizeLimitExceeded,
}

impl ResetReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fresh => "fresh",
            Self::RustcChanged => "rustc_changed",
            Self::SizeLimitExceeded => "size_limit_exceeded",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromoteReport {
    pub promoted: bool,
    pub reset_reason: Option<ResetReason>,
    pub generation_id: Option<String>,
    pub copied_units: usize,
    pub total_units: usize,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheStatus {
    pub project_id: String,
    pub cache_dir: PathBuf,
    pub active_generation: Option<String>,
    pub meta: Option<BuildCacheMeta>,
    pub generation_count: usize,
    pub total_disk_bytes: u64,
}

/// Active read lease on a concrete cache generation.
/// While held, `in-use.lock` is locked with `LOCK_SH`, preventing concurrent
/// promotions from garbage-collecting this generation until the run exits.
pub struct BuildCacheLease {
    pub lower_target: Option<PathBuf>,
    pub generation_id: Option<String>,
    pub meta: Option<BuildCacheMeta>,
    _in_use_lock: Option<FileFlock>,
}

impl BuildCacheLease {
    pub fn empty() -> Self {
        Self {
            lower_target: None,
            generation_id: None,
            meta: None,
            _in_use_lock: None,
        }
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

/// Derives a stable, filesystem-safe `<slug>-<12hex>` project ID from a git directory.
/// Resolves `--git-common-dir` so linked worktrees of the same repository share one build cache.
pub fn project_id_for_git_dir(git_dir: &Path) -> Result<String> {
    let common_dir = resolve_common_git_dir(git_dir);
    let canonical = fs::canonicalize(&common_dir).unwrap_or(common_dir);
    let slug_raw = canonical
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("repo");
    let slug: String = slug_raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let slug = slug.trim_matches('-');
    let slug = if slug.is_empty() { "repo" } else { slug };
    let slug_prefix: String = slug.chars().take(32).collect();

    let mut hasher = Sha256::new();
    hasher.update(canonical.as_os_str().as_encoded_bytes());
    let digest = hasher.finalize();
    let hex12 = format!(
        "{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5]
    );
    Ok(format!("{slug_prefix}-{hex12}"))
}

fn resolve_common_git_dir(git_dir: &Path) -> PathBuf {
    let out = Command::new("git")
        .env("GIT_DIR", git_dir)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output();
    if let Ok(out) = out {
        if out.status.success() {
            let trimmed = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
    }
    git_dir.to_path_buf()
}

pub fn build_cache_root(state_dir: &Path) -> PathBuf {
    state_dir.join(BUILD_CACHE_DIR_NAME)
}

pub fn project_cache_dir(state_dir: &Path, project_id: &str) -> PathBuf {
    build_cache_root(state_dir).join(project_id)
}

/// Candidate `<cargo_home>/registry/src` prefixes (both raw and canonicalized so symlinked HOME works).
pub fn cargo_registry_src_dirs(
    home_dir: &Path,
    cargo_home_override: Option<&Path>,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut push_unique = |p: PathBuf| {
        if !dirs.contains(&p) {
            dirs.push(p);
        }
    };
    if let Some(ch) = cargo_home_override {
        let reg = ch.join("registry/src");
        if let Ok(canon) = fs::canonicalize(&reg) {
            push_unique(canon);
        }
        push_unique(reg);
    }
    let default_reg = home_dir.join(".cargo/registry/src");
    if let Ok(canon) = fs::canonicalize(&default_reg) {
        push_unique(canon);
    }
    push_unique(default_reg);
    dirs
}

/// Runs `rustc --version` inside the sandbox (using `wrap_for_command`) so the detected toolchain
/// matches what stages actually execute (including any `rust-toolchain.toml` and `home_ro`).
pub fn detect_rustc_version(sandbox: &dyn Sandbox, workspace: &Path) -> Option<String> {
    let cmd = wrap_for_command(sandbox, "rustc --version", workspace).ok()?;
    let log_dir = std::env::temp_dir();
    let log_path = log_dir.join(format!(
        ".tchelvis-rustc-ver-{}-{}.log",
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
            timeout: Duration::from_secs(10),
            stall: Duration::from_secs(10),
        },
        &clock,
        &cancel,
        &mut |l| lines.push(l.to_string()),
        &mut || false,
    );
    let _ = fs::remove_file(&log_path);
    match res {
        Ok(Outcome::Exited(0)) => lines
            .into_iter()
            .map(|l| l.trim().to_string())
            .find(|l| l.starts_with("rustc ")),
        _ => None,
    }
}

fn read_generation_meta(gen_dir: &Path) -> Option<BuildCacheMeta> {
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
    if resolved.join("target").is_dir() {
        Some((gen_id, resolved))
    } else {
        None
    }
}

/// Acquires a shared read lease on the project's current active build cache generation.
/// If no cache exists yet, or if `expected_rustc_version` is `Some` and differs from the cached
/// generation's `rustc_version`, returns an empty lease (`lower_target: None`).
pub fn acquire_cache_lease(
    state_dir: &Path,
    project_id: &str,
    expected_rustc_version: Option<&str>,
) -> Result<BuildCacheLease> {
    let proj_dir = project_cache_dir(state_dir, project_id);
    if !proj_dir.is_dir() {
        return Ok(BuildCacheLease::empty());
    }
    let _promote_shared = FileFlock::lock_shared(&proj_dir.join("promote.lock"))?;
    let Some((gen_id, gen_dir)) = resolve_current_generation(&proj_dir) else {
        return Ok(BuildCacheLease::empty());
    };
    let meta = read_generation_meta(&gen_dir);
    if let (Some(expected), Some(cached_ver)) = (
        expected_rustc_version,
        meta.as_ref().and_then(|m| m.rustc_version.as_deref()),
    ) {
        if expected != cached_ver {
            return Ok(BuildCacheLease::empty());
        }
    }
    let in_use_lock = FileFlock::lock_shared(&gen_dir.join("in-use.lock"))?;
    let target_dir = gen_dir.join("target");
    if !target_dir.is_dir() {
        return Ok(BuildCacheLease::empty());
    }
    Ok(BuildCacheLease {
        lower_target: Some(target_dir),
        generation_id: Some(gen_id),
        meta,
        _in_use_lock: Some(in_use_lock),
    })
}

/// Promotes verified registry dependency artifacts from `upper_target` into the project's build
/// cache, merging with the previous active generation (via hardlinks for unchanged files) unless
/// `rustc_version` changed or `max_size_bytes` was exceeded. Swaps `current` atomically and
/// garbage-collects unreferenced old generations.
#[allow(clippy::too_many_arguments)]
pub fn promote_from_overlay(
    state_dir: &Path,
    project_id: &str,
    upper_target: &Path,
    registry_src_dirs: &[PathBuf],
    target_mount_prefixes: &[PathBuf],
    rustc_version: Option<&str>,
    max_size_bytes: u64,
    source_label: &str,
) -> Result<PromoteReport> {
    let proj_dir = project_cache_dir(state_dir, project_id);
    fs::create_dir_all(proj_dir.join("generations"))
        .with_context(|| format!("falha ao criar diretório de cache {}", proj_dir.display()))?;
    let _lock = FileFlock::lock_exclusive(&proj_dir.join("promote.lock"))?;

    let prev = resolve_current_generation(&proj_dir);
    let prev_meta = prev.as_ref().and_then(|(_, dir)| read_generation_meta(dir));
    let prev_target = prev.as_ref().map(|(_, dir)| dir.join("target"));

    let mut reset_reason: Option<ResetReason> = None;
    let mut inherit_prev = false;

    if let Some(ref pt) = prev_target {
        let rustc_mismatch = match (
            rustc_version,
            prev_meta.as_ref().and_then(|m| m.rustc_version.as_deref()),
        ) {
            (Some(cur), Some(old)) => cur != old,
            _ => false,
        };
        let prev_size = prev_meta
            .as_ref()
            .map(|m| m.total_bytes)
            .unwrap_or_else(|| dir_size_bytes(pt));

        if rustc_mismatch {
            reset_reason = Some(ResetReason::RustcChanged);
        } else if prev_size > max_size_bytes {
            reset_reason = Some(ResetReason::SizeLimitExceeded);
        } else {
            inherit_prev = true;
        }
    } else {
        reset_reason = Some(ResetReason::Fresh);
    }

    // Collect known registry fingerprint hashes from the inherited lower layer so `run-build-script`
    // units in `upper` whose compiled `build-script-build` lives in `lower` are also recognized.
    let mut lower_fp_hashes = HashSet::new();
    if inherit_prev {
        if let Some(ref pt) = prev_target {
            collect_all_fingerprint_hashes(pt, &mut lower_fp_hashes);
        }
    }

    let mut mount_prefixes: Vec<PathBuf> = target_mount_prefixes.to_vec();
    mount_prefixes.push(upper_target.to_path_buf());
    if let Ok(canon) = fs::canonicalize(upper_target) {
        if !mount_prefixes.contains(&canon) {
            mount_prefixes.push(canon);
        }
    }

    let plan = scan_registry_artifacts(
        upper_target,
        registry_src_dirs,
        &mount_prefixes,
        &lower_fp_hashes,
    )?;

    if inherit_prev && plan.unit_count == 0 {
        let existing_bytes = prev_meta.as_ref().map(|m| m.total_bytes).unwrap_or(0);
        let existing_units = prev_meta.as_ref().map(|m| m.registry_units).unwrap_or(0);
        return Ok(PromoteReport {
            promoted: false,
            reset_reason: None,
            generation_id: prev.map(|(id, _)| id),
            copied_units: 0,
            total_units: existing_units,
            total_bytes: existing_bytes,
        });
    }

    // If rustc changed or size exceeded, and upper has 0 registry artifacts, still clear current
    // by creating a fresh empty generation (or removing current) so stale cache is invalidated!
    if !inherit_prev && plan.unit_count == 0 {
        if reset_reason == Some(ResetReason::RustcChanged)
            || reset_reason == Some(ResetReason::SizeLimitExceeded)
        {
            let _ = fs::remove_file(proj_dir.join("current"));
            gc_unused_generations(&proj_dir, None);
        }
        return Ok(PromoteReport {
            promoted: false,
            reset_reason,
            generation_id: None,
            copied_units: 0,
            total_units: 0,
            total_bytes: 0,
        });
    }

    let generations_dir = proj_dir.join("generations");
    let gen_id = generate_gen_id();
    let staging_dir = generations_dir.join(format!(".tmp-{gen_id}"));
    let staging_target = staging_dir.join("target");
    fs::create_dir_all(&staging_target)?;

    let build_staging = |inherit: bool, target_dst: &Path| -> Result<()> {
        if inherit {
            if let Some(ref pt) = prev_target {
                copy_tree_hardlink(pt, target_dst)?;
            }
        }
        apply_promotion_plan(upper_target, target_dst, &plan)?;
        let tag_path = target_dst.join("CACHEDIR.TAG");
        if !tag_path.exists() {
            let _ = fs::write(&tag_path, CACHEDIR_TAG_CONTENT);
        }
        Ok(())
    };

    if let Err(err) = build_staging(inherit_prev, &staging_target) {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(err);
    }

    let mut total_bytes = dir_size_bytes(&staging_target);
    if inherit_prev && total_bytes > max_size_bytes {
        // Recreate from upper only so cache respects max_size_gb.
        reset_reason = Some(ResetReason::SizeLimitExceeded);
        let _ = fs::remove_dir_all(&staging_target);
        fs::create_dir_all(&staging_target)?;
        // Re-scan upper without lower_fp_hashes since we are dropping lower.
        let fresh_plan = scan_registry_artifacts(
            upper_target,
            registry_src_dirs,
            &mount_prefixes,
            &HashSet::new(),
        )?;
        if let Err(err) = apply_promotion_plan(upper_target, &staging_target, &fresh_plan) {
            let _ = fs::remove_dir_all(&staging_dir);
            return Err(err);
        }
        let _ = fs::write(staging_target.join("CACHEDIR.TAG"), CACHEDIR_TAG_CONTENT);
        total_bytes = dir_size_bytes(&staging_target);
    }

    let total_units = count_units_in_target(&staging_target);
    let meta = BuildCacheMeta {
        rustc_version: rustc_version.map(str::to_string),
        created_at_ms: unix_now_ms(),
        source: source_label.to_string(),
        registry_units: total_units,
        total_bytes,
    };
    let meta_bytes = serde_json::to_vec_pretty(&meta)?;
    fs::write(staging_dir.join("meta.json"), &meta_bytes)?;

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

    Ok(PromoteReport {
        promoted: true,
        reset_reason,
        generation_id: Some(gen_id),
        copied_units: plan.unit_count,
        total_units,
        total_bytes,
    })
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
            match FileFlock::try_lock_exclusive_existing(&lock_path) {
                Ok(Some(_guard)) => {
                    let _ = fs::remove_dir_all(&gen_path);
                }
                Ok(None) | Err(_) => {
                    // Still referenced by an active run; leave it intact.
                }
            }
        } else {
            let _ = fs::remove_dir_all(&gen_path);
        }
    }
}

pub fn inspect_cache_status(state_dir: &Path, project_id: &str) -> Result<CacheStatus> {
    let cache_dir = project_cache_dir(state_dir, project_id);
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
        dir_size_unique_inodes(&cache_dir)
    } else {
        0
    };
    Ok(CacheStatus {
        project_id: project_id.to_string(),
        cache_dir,
        active_generation,
        meta,
        generation_count,
        total_disk_bytes,
    })
}

/// Removes the build cache for a single project. Refuses if any generation is actively locked
/// by a running loop. Returns `Ok(true)` if a cache existed and was removed, `Ok(false)` if none existed.
pub fn clean_project_cache(state_dir: &Path, project_id: &str) -> Result<bool> {
    let proj_dir = project_cache_dir(state_dir, project_id);
    if !proj_dir.exists() {
        return Ok(false);
    }
    let _lock = FileFlock::lock_exclusive(&proj_dir.join("promote.lock"))?;
    let generations_dir = proj_dir.join("generations");
    if let Ok(entries) = fs::read_dir(&generations_dir) {
        for entry in entries.flatten() {
            let lock_path = entry.path().join("in-use.lock");
            if lock_path.exists() && FileFlock::try_lock_exclusive_existing(&lock_path)?.is_none() {
                bail!(
                    "cache de build do projeto '{project_id}' está em uso por uma execução ativa"
                );
            }
        }
    }
    let _ = fs::remove_file(proj_dir.join("current"));
    if generations_dir.is_dir() {
        fs::remove_dir_all(&generations_dir).with_context(|| {
            format!(
                "falha ao remover gerações de cache em {}",
                generations_dir.display()
            )
        })?;
    }
    drop(_lock);
    let _ = fs::remove_dir_all(&proj_dir);
    Ok(true)
}

/// Removes build caches for all projects that are not actively in use.
/// Returns `(removed_ids, skipped_active_ids)`.
pub fn clean_all_caches(state_dir: &Path) -> Result<(Vec<String>, Vec<String>)> {
    let root = build_cache_root(state_dir);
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
        match clean_project_cache(state_dir, &id) {
            Ok(true) => removed.push(id),
            Ok(false) => {}
            Err(_) => skipped.push(id),
        }
    }
    removed.sort();
    skipped.sort();
    Ok((removed, skipped))
}

// ============================================================================
// Cargo target/ registry dependency classification & selective copy
// ============================================================================

#[derive(Debug, Default)]
struct PromotionPlan {
    /// Directories to copy recursively (relative to target root).
    /// Covers new layout (`<profile>/build/<pkg>/<hash>`) and classic layout
    /// (`<profile>/.fingerprint/<pkg>-<hash>`, `<profile>/build/<pkg>-<hash>`).
    dirs: BTreeSet<PathBuf>,
    /// Individual files to copy (relative to target root).
    /// Covers classic layout (`<profile>/deps/<artifact>-<hash>...`).
    files: BTreeSet<PathBuf>,
    /// Number of verified registry compilation/build-script units.
    unit_count: usize,
}

fn is_hex16(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn parse_fp_hash_u64(raw: &str) -> Option<u64> {
    let hex = raw.trim();
    if !is_hex16(hex) {
        return None;
    }
    let mut bytes = [0u8; 8];
    for (i, slot) in bytes.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(u64::from_ne_bytes(bytes))
}

fn read_fp_hashes_in_dir(fp_dir: &Path) -> Vec<u64> {
    let Ok(entries) = fs::read_dir(fp_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.ends_with(".json")
            || name_str.starts_with("dep-")
            || name_str.starts_with("output-")
            || name_str.starts_with("invoked.")
        {
            continue;
        }
        if let Ok(raw) = read_small_regular_file_nofollow(&entry.path(), 64) {
            if let Some(h) = parse_fp_hash_u64(&raw) {
                out.push(h);
            }
        }
    }
    out
}

fn read_run_build_script_dep_hashes(fp_dir: &Path) -> Option<Vec<u64>> {
    let Ok(entries) = fs::read_dir(fp_dir) else {
        return None;
    };
    let mut found_any = false;
    let mut dep_hashes = Vec::new();
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with("run-build-script-") || !name_str.ends_with(".json") {
            continue;
        }
        found_any = true;
        let Ok(raw) = read_small_regular_file_nofollow(&entry.path(), 256 * 1024) else {
            return None;
        };
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
            return None;
        };
        let deps = val.get("deps").and_then(|d| d.as_array())?;
        for dep in deps {
            let arr = dep.as_array()?;
            let h = arr.get(3).and_then(|v| v.as_u64())?;
            dep_hashes.push(h);
        }
    }
    if found_any {
        Some(dep_hashes)
    } else {
        None
    }
}

fn read_small_regular_file_nofollow(path: &Path, max_bytes: usize) -> io::Result<String> {
    use std::io::Read;
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_file() || meta.len() as usize > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not small regular file",
        ));
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let mut buf = String::new();
    file.take(max_bytes as u64 + 1).read_to_string(&mut buf)?;
    if buf.len() > max_bytes {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "file too large"));
    }
    Ok(buf)
}

/// Parses a rustc/Cargo Make-style `.d` dep-info file and extracts all source paths on the RHS.
fn parse_dep_info_sources(content: &str) -> Vec<String> {
    let mut sources = Vec::new();
    // Join backslash-newline continuations first.
    let mut logical_lines = Vec::new();
    let mut cur = String::new();
    for line in content.lines() {
        if let Some(stripped) = line.strip_suffix('\\') {
            cur.push_str(stripped);
            cur.push(' ');
        } else {
            cur.push_str(line);
            logical_lines.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        logical_lines.push(cur);
    }

    for line in logical_lines {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        // Find the separator `: ` or trailing `:` (not escaped by `\`).
        let bytes = trimmed.as_bytes();
        let mut colon_idx = None;
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if bytes[i] == b':' && (i + 1 == bytes.len() || bytes[i + 1].is_ascii_whitespace()) {
                colon_idx = Some(i);
                break;
            }
            i += 1;
        }
        let Some(idx) = colon_idx else {
            continue;
        };
        let rhs = trimmed[idx + 1..].trim();
        if rhs.is_empty() {
            continue;
        }
        // Split RHS respecting `\ ` and `\\`.
        let mut token = String::new();
        let mut chars = rhs.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\\' {
                if let Some(&next) = chars.peek() {
                    if next == ' ' || next == '\\' {
                        token.push(next);
                        chars.next();
                        continue;
                    }
                }
                token.push(c);
            } else if c.is_ascii_whitespace() {
                if !token.is_empty() {
                    sources.push(std::mem::take(&mut token));
                }
            } else {
                token.push(c);
            }
        }
        if !token.is_empty() {
            sources.push(token);
        }
    }
    sources
}

/// Returns true iff the dep-info sources belong exclusively to a Cargo registry crate
/// (at least one source under `<cargo_home>/registry/src/`, and all other sources either also
/// under `registry/src/` or generated inside the Cargo target dir).
fn dep_info_is_registry_only(
    sources: &[String],
    registry_src_dirs: &[PathBuf],
    target_mount_prefixes: &[PathBuf],
) -> bool {
    if sources.is_empty() || registry_src_dirs.is_empty() {
        return false;
    }
    let mut saw_registry = false;
    for src in sources {
        let p = Path::new(src);
        if registry_src_dirs.iter().any(|reg| p.starts_with(reg)) {
            saw_registry = true;
            continue;
        }
        if target_mount_prefixes.iter().any(|tp| p.starts_with(tp)) {
            continue;
        }
        // Any other source (e.g. relative `src/lib.rs`, workspace path, path dep, git dep)
        // disqualifies this unit from being a pure registry dependency.
        return false;
    }
    saw_registry
}

fn is_ignored_target_subdir(name: &str) -> bool {
    name.starts_with('.')
        || matches!(
            name,
            "doc" | "package" | "tmp" | "incremental" | "rls" | "rust-analyzer" | "flycheck"
        )
        || name.starts_with("flycheck")
}

/// Discovers Cargo profile directories relative to `target_root`, supporting both native
/// (`debug`, `release`, custom profiles) and cross-target (`wasm32-unknown-unknown/debug`, ...).
fn discover_profile_dirs(target_root: &Path) -> Vec<PathBuf> {
    let mut profiles = Vec::new();
    let Ok(entries) = fs::read_dir(target_root) else {
        return profiles;
    };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|ft| ft.is_dir()) {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if is_ignored_target_subdir(name_str) {
            continue;
        }
        let p = entry.path();
        if is_profile_dir(&p) {
            profiles.push(PathBuf::from(name_str));
        } else if let Ok(sub_entries) = fs::read_dir(&p) {
            for sub in sub_entries.flatten() {
                if !sub.file_type().is_ok_and(|ft| ft.is_dir()) {
                    continue;
                }
                let sub_name = sub.file_name();
                let Some(sub_str) = sub_name.to_str() else {
                    continue;
                };
                if is_ignored_target_subdir(sub_str) {
                    continue;
                }
                if is_profile_dir(&sub.path()) {
                    profiles.push(PathBuf::from(name_str).join(sub_str));
                }
            }
        }
    }
    profiles.sort();
    profiles
}

fn is_profile_dir(dir: &Path) -> bool {
    dir.join("build").is_dir() || dir.join(".fingerprint").is_dir()
}

fn collect_all_fingerprint_hashes(target_root: &Path, out: &mut HashSet<u64>) {
    for rel_profile in discover_profile_dirs(target_root) {
        let profile_dir = target_root.join(&rel_profile);
        // Classic layout: <profile>/.fingerprint/<pkg>-<hash>/
        let classic_fp = profile_dir.join(".fingerprint");
        if classic_fp.is_dir() {
            if let Ok(entries) = fs::read_dir(&classic_fp) {
                for entry in entries.flatten() {
                    if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                        for h in read_fp_hashes_in_dir(&entry.path()) {
                            out.insert(h);
                        }
                    }
                }
            }
        }
        // New Cargo 1.100+ layout: <profile>/build/<pkg>/<hash>/fingerprint/
        let build_dir = profile_dir.join("build");
        if build_dir.is_dir() {
            if let Ok(pkgs) = fs::read_dir(&build_dir) {
                for pkg in pkgs.flatten() {
                    if !pkg.file_type().is_ok_and(|ft| ft.is_dir()) {
                        continue;
                    }
                    if let Ok(units) = fs::read_dir(pkg.path()) {
                        for unit in units.flatten() {
                            if !unit.file_type().is_ok_and(|ft| ft.is_dir()) {
                                continue;
                            }
                            let fp_dir = unit.path().join("fingerprint");
                            if fp_dir.is_dir() {
                                for h in read_fp_hashes_in_dir(&fp_dir) {
                                    out.insert(h);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn count_units_in_target(target_root: &Path) -> usize {
    let mut count = 0usize;
    for rel_profile in discover_profile_dirs(target_root) {
        let profile_dir = target_root.join(&rel_profile);
        let classic_fp = profile_dir.join(".fingerprint");
        if classic_fp.is_dir() {
            if let Ok(entries) = fs::read_dir(&classic_fp) {
                count += entries
                    .flatten()
                    .filter(|e| e.file_type().is_ok_and(|ft| ft.is_dir()))
                    .count();
            }
        }
        let build_dir = profile_dir.join("build");
        if build_dir.is_dir() {
            if let Ok(pkgs) = fs::read_dir(&build_dir) {
                for pkg in pkgs.flatten() {
                    if !pkg.file_type().is_ok_and(|ft| ft.is_dir()) {
                        continue;
                    }
                    if let Ok(units) = fs::read_dir(pkg.path()) {
                        for unit in units.flatten() {
                            let up = unit.path();
                            if unit.file_type().is_ok_and(|ft| ft.is_dir())
                                && (up.join("fingerprint").is_dir() || up.join("out").is_dir())
                            {
                                count += 1;
                            }
                        }
                    }
                }
            }
        }
    }
    count
}

fn scan_registry_artifacts(
    upper_target: &Path,
    registry_src_dirs: &[PathBuf],
    target_mount_prefixes: &[PathBuf],
    lower_fp_hashes: &HashSet<u64>,
) -> Result<PromotionPlan> {
    let mut plan = PromotionPlan::default();
    if !upper_target.is_dir() {
        return Ok(plan);
    }

    for rel_profile in discover_profile_dirs(upper_target) {
        let profile_dir = upper_target.join(&rel_profile);
        scan_new_layout_profile(
            &profile_dir,
            &rel_profile,
            registry_src_dirs,
            target_mount_prefixes,
            lower_fp_hashes,
            &mut plan,
        )?;
        scan_classic_layout_profile(
            &profile_dir,
            &rel_profile,
            registry_src_dirs,
            target_mount_prefixes,
            lower_fp_hashes,
            &mut plan,
        )?;
    }
    Ok(plan)
}

/// Scans Cargo 1.100+ unified layout: `<profile>/build/<pkg>/<hash>/{out,fingerprint,run}`.
fn scan_new_layout_profile(
    profile_dir: &Path,
    rel_profile: &Path,
    registry_src_dirs: &[PathBuf],
    target_mount_prefixes: &[PathBuf],
    lower_fp_hashes: &HashSet<u64>,
    plan: &mut PromotionPlan,
) -> Result<()> {
    let build_dir = profile_dir.join("build");
    if !build_dir.is_dir() {
        return Ok(());
    }

    let mut verified_hashes: HashSet<u64> = lower_fp_hashes.clone();
    let mut pending_run_scripts: Vec<(PathBuf, Vec<u64>)> = Vec::new();

    for pkg_entry in fs::read_dir(&build_dir)? {
        let pkg_entry = pkg_entry?;
        if !pkg_entry.file_type()?.is_dir() {
            continue;
        }
        let pkg_name = pkg_entry.file_name();
        let Some(pkg_str) = pkg_name.to_str() else {
            continue;
        };
        let Ok(unit_entries) = fs::read_dir(pkg_entry.path()) else {
            continue;
        };
        for unit_entry in unit_entries.flatten() {
            if !unit_entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                continue;
            }
            let unit_name = unit_entry.file_name();
            let Some(unit_str) = unit_name.to_str() else {
                continue;
            };
            let unit_path = unit_entry.path();
            let fp_dir = unit_path.join("fingerprint");
            let out_dir = unit_path.join("out");
            // Distinguish new 2-level layout `<pkg>/<hash>/{fingerprint,out}` from classic 1-level `build/<pkg>-<hash>/`.
            if !fp_dir.is_dir() && !out_dir.is_dir() {
                continue;
            }

            let rel_unit = rel_profile.join("build").join(pkg_str).join(unit_str);
            let d_files = collect_dep_info_files(&out_dir);
            if !d_files.is_empty() {
                let all_reg = d_files.iter().all(|df| {
                    read_small_regular_file_nofollow(df, 4 * 1024 * 1024)
                        .ok()
                        .map(|raw| {
                            let sources = parse_dep_info_sources(&raw);
                            dep_info_is_registry_only(
                                &sources,
                                registry_src_dirs,
                                target_mount_prefixes,
                            )
                        })
                        .unwrap_or(false)
                });
                if all_reg {
                    for h in read_fp_hashes_in_dir(&fp_dir) {
                        verified_hashes.insert(h);
                    }
                    if plan.dirs.insert(rel_unit) {
                        plan.unit_count += 1;
                    }
                }
            } else if let Some(dep_hashes) = read_run_build_script_dep_hashes(&fp_dir) {
                if !dep_hashes.is_empty() {
                    pending_run_scripts.push((rel_unit, dep_hashes));
                }
            }
        }
    }

    for (rel_unit, dep_hashes) in pending_run_scripts {
        if dep_hashes.iter().all(|h| verified_hashes.contains(h)) && plan.dirs.insert(rel_unit) {
            plan.unit_count += 1;
        }
    }
    Ok(())
}

/// Scans classic Cargo layout: `<profile>/.fingerprint/<pkg>-<hash>/`, `<profile>/deps/*-<hash>*`,
/// and `<profile>/build/<pkg>-<hash>/`.
fn scan_classic_layout_profile(
    profile_dir: &Path,
    rel_profile: &Path,
    registry_src_dirs: &[PathBuf],
    target_mount_prefixes: &[PathBuf],
    lower_fp_hashes: &HashSet<u64>,
    plan: &mut PromotionPlan,
) -> Result<()> {
    let fp_root = profile_dir.join(".fingerprint");
    if !fp_root.is_dir() {
        return Ok(());
    }
    let deps_dir = profile_dir.join("deps");
    let build_dir = profile_dir.join("build");

    // Pre-index deps/ entries by trailing 16-hex hash so lookup is O(1).
    let mut deps_by_hash: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if deps_dir.is_dir() {
        if let Ok(entries) = fs::read_dir(&deps_dir) {
            for entry in entries.flatten() {
                if !entry.file_type().is_ok_and(|ft| ft.is_file()) {
                    continue;
                }
                let name = entry.file_name();
                let Some(name_str) = name.to_str() else {
                    continue;
                };
                if name_str.ends_with(".tmp") {
                    continue;
                }
                if let Some(hash) = extract_classic_artifact_hash(name_str) {
                    deps_by_hash
                        .entry(hash.to_string())
                        .or_default()
                        .push(name_str.to_string());
                }
            }
        }
    }

    let mut verified_hashes: HashSet<u64> = lower_fp_hashes.clone();
    let mut pending_run_scripts: Vec<(String, String, Vec<u64>)> = Vec::new();

    for entry in fs::read_dir(&fp_root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let dir_name = entry.file_name();
        let Some(dir_str) = dir_name.to_str() else {
            continue;
        };
        let Some((_, unit_hash)) = dir_str.rsplit_once('-') else {
            continue;
        };
        if !is_hex16(unit_hash) {
            continue;
        }

        // Collect .d files from deps/*-<hash>.d and build/<pkg>-<hash>/*.d.
        let mut d_files = Vec::new();
        if let Some(dep_names) = deps_by_hash.get(unit_hash) {
            for dep_name in dep_names {
                if dep_name.ends_with(".d") {
                    d_files.push(deps_dir.join(dep_name));
                }
            }
        }
        let classic_build_unit = build_dir.join(dir_str);
        if classic_build_unit.is_dir() {
            d_files.extend(collect_dep_info_files(&classic_build_unit));
        }

        if !d_files.is_empty() {
            let all_reg = d_files.iter().all(|df| {
                read_small_regular_file_nofollow(df, 4 * 1024 * 1024)
                    .ok()
                    .map(|raw| {
                        let sources = parse_dep_info_sources(&raw);
                        dep_info_is_registry_only(
                            &sources,
                            registry_src_dirs,
                            target_mount_prefixes,
                        )
                    })
                    .unwrap_or(false)
            });
            if all_reg {
                for h in read_fp_hashes_in_dir(&entry.path()) {
                    verified_hashes.insert(h);
                }
                record_classic_unit(
                    rel_profile,
                    dir_str,
                    unit_hash,
                    &deps_by_hash,
                    &build_dir,
                    plan,
                );
            }
        } else if let Some(dep_hashes) = read_run_build_script_dep_hashes(&entry.path()) {
            if !dep_hashes.is_empty() {
                pending_run_scripts.push((dir_str.to_string(), unit_hash.to_string(), dep_hashes));
            }
        }
    }

    for (dir_str, unit_hash, dep_hashes) in pending_run_scripts {
        if dep_hashes.iter().all(|h| verified_hashes.contains(h)) {
            record_classic_unit(
                rel_profile,
                &dir_str,
                &unit_hash,
                &deps_by_hash,
                &build_dir,
                plan,
            );
        }
    }
    Ok(())
}

fn record_classic_unit(
    rel_profile: &Path,
    dir_str: &str,
    unit_hash: &str,
    deps_by_hash: &BTreeMap<String, Vec<String>>,
    build_dir: &Path,
    plan: &mut PromotionPlan,
) {
    let fp_rel = rel_profile.join(".fingerprint").join(dir_str);
    if plan.dirs.insert(fp_rel) {
        plan.unit_count += 1;
    }
    if build_dir.join(dir_str).is_dir() {
        plan.dirs.insert(rel_profile.join("build").join(dir_str));
    }
    if let Some(dep_names) = deps_by_hash.get(unit_hash) {
        for dep_name in dep_names {
            plan.files.insert(rel_profile.join("deps").join(dep_name));
        }
    }
}

fn extract_classic_artifact_hash(filename: &str) -> Option<&str> {
    // Strip extension(s) after the hash: e.g. `libserde-29ae0ca470ae5431.rlib`,
    // `serde-29ae0ca470ae5431.d`, `foo-29ae0ca470ae5431.abc.rcgu.o`, or `bin-29ae0ca470ae5431`.
    let base = filename.split('.').next()?;
    let (_, candidate) = base.rsplit_once('-')?;
    is_hex16(candidate).then_some(candidate)
}

fn collect_dep_info_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|ft| ft.is_file()) {
            continue;
        }
        let name = entry.file_name();
        if name.to_str().is_some_and(|n| n.ends_with(".d")) {
            out.push(entry.path());
        }
    }
    out
}

fn apply_promotion_plan(src_root: &Path, dst_root: &Path, plan: &PromotionPlan) -> Result<()> {
    for rel_dir in &plan.dirs {
        let src = src_root.join(rel_dir);
        let dst = dst_root.join(rel_dir);
        copy_tree_preserving_meta(&src, &dst)?;
    }
    for rel_file in &plan.files {
        let src = src_root.join(rel_file);
        let dst = dst_root.join(rel_file);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        copy_regular_file_preserving_meta(&src, &dst)?;
    }
    Ok(())
}

/// Copies a directory tree from an immutable previous generation using hardlinks (with fallback
/// to regular copy preserving mtime/mode). Never follows symlinks.
fn copy_tree_hardlink(src: &Path, dst: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(src)?;
    if !meta.file_type().is_dir() {
        return Ok(());
    }
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let src_child = entry.path();
        let dst_child = dst.join(entry.file_name());
        let child_meta = fs::symlink_metadata(&src_child)?;
        let ft = child_meta.file_type();
        if ft.is_dir() {
            copy_tree_hardlink(&src_child, &dst_child)?;
        } else if ft.is_file() && fs::hard_link(&src_child, &dst_child).is_err() {
            copy_regular_file_preserving_meta(&src_child, &dst_child)?;
        }
    }
    Ok(())
}

/// Copies a directory tree from an untrusted overlay `upper` directory, preserving file `mtime`
/// and permissions. Never follows symlinks and skips special files (including overlayfs whiteouts).
/// Always unlinks an existing destination file first so hardlinked previous generations are never mutated.
fn copy_tree_preserving_meta(src: &Path, dst: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(src)?;
    if !meta.file_type().is_dir() {
        return Ok(());
    }
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let src_child = entry.path();
        let dst_child = dst.join(entry.file_name());
        let child_meta = fs::symlink_metadata(&src_child)?;
        let ft = child_meta.file_type();
        if ft.is_dir() {
            copy_tree_preserving_meta(&src_child, &dst_child)?;
        } else if ft.is_file() {
            copy_regular_file_preserving_meta(&src_child, &dst_child)?;
        }
    }
    Ok(())
}

fn copy_regular_file_preserving_meta(src: &Path, dst: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(src)?;
    if !meta.file_type().is_file() {
        return Ok(());
    }
    // Unlink any existing file (especially a hardlink from a previous generation!) before writing.
    match fs::remove_file(dst) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("falha ao remover {}", dst.display())),
    }
    let mut reader = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(src)
        .with_context(|| format!("falha ao abrir {}", src.display()))?;
    let mode = (meta.permissions().mode() & 0o777) | 0o600;
    let mut writer = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(mode)
        .open(dst)
        .with_context(|| format!("falha ao criar {}", dst.display()))?;
    io::copy(&mut reader, &mut writer)
        .with_context(|| format!("falha ao copiar {} para {}", src.display(), dst.display()))?;
    writer.flush()?;
    let _ = writer.set_permissions(fs::Permissions::from_mode(mode));
    if let Ok(mtime) = meta.modified() {
        let times = FileTimes::new().set_modified(mtime);
        let _ = writer.set_times(times);
    }
    Ok(())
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

fn dir_size_unique_inodes(root: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let mut seen: HashSet<(u64, u64)> = HashSet::new();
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
            } else if meta.file_type().is_file() && seen.insert((meta.dev(), meta.ino())) {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write_with_mtime(path: &Path, content: &[u8], secs_since_epoch: u64) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut f = File::create(path).unwrap();
        f.write_all(content).unwrap();
        f.flush().unwrap();
        let ts = UNIX_EPOCH + Duration::from_secs(secs_since_epoch);
        f.set_times(FileTimes::new().set_modified(ts)).unwrap();
    }

    fn fp_u64_from_hex16(hex: &str) -> u64 {
        parse_fp_hash_u64(hex).unwrap()
    }

    #[test]
    fn dep_info_parser_handles_escaped_spaces_and_classifies_registry_vs_workspace() {
        let reg = vec![PathBuf::from("/home/u/.cargo/registry/src")];
        let tgt = vec![PathBuf::from("/tmp/tchelvis-target")];

        let reg_d = "/tmp/tchelvis-target/debug/build/serde/29ae0ca470ae5431/out/libserde.rlib: \
            /home/u/.cargo/registry/src/index.crates.io-abc/serde-1.0.0/src/lib.rs \
            /tmp/tchelvis-target/debug/build/serde/aee60cba1c8c576d/out/private.rs\n\n\
            /home/u/.cargo/registry/src/index.crates.io-abc/serde-1.0.0/src/lib.rs:\n";
        let sources = parse_dep_info_sources(reg_d);
        assert_eq!(sources.len(), 2);
        assert!(dep_info_is_registry_only(&sources, &reg, &tgt));

        let ws_d = "/tmp/tchelvis-target/debug/build/my_app/1111222233334444/out/my_app.d: src/main.rs src/lib.rs\n";
        let ws_sources = parse_dep_info_sources(ws_d);
        assert!(!dep_info_is_registry_only(&ws_sources, &reg, &tgt));

        // Mixed workspace + registry source must be rejected (e.g. include! from registry inside workspace crate).
        let mixed_d =
            "/tmp/tchelvis-target/out.d: /home/u/.cargo/registry/src/x/a.rs src/main.rs\n";
        let mixed_sources = parse_dep_info_sources(mixed_d);
        assert!(!dep_info_is_registry_only(&mixed_sources, &reg, &tgt));

        // Escaped space in registry path works.
        let spaced_reg = vec![PathBuf::from("/home/my user/.cargo/registry/src")];
        let spaced_d = "/tmp/out.d: /home/my\\ user/.cargo/registry/src/idx/foo-1.0/src/lib.rs\n";
        let spaced_sources = parse_dep_info_sources(spaced_d);
        assert_eq!(
            spaced_sources,
            vec!["/home/my user/.cargo/registry/src/idx/foo-1.0/src/lib.rs"]
        );
        assert!(dep_info_is_registry_only(
            &spaced_sources,
            &spaced_reg,
            &tgt
        ));
    }

    #[test]
    fn promotion_filters_new_layout_registry_only_preserves_mtime_and_ignores_symlinks() {
        let tmp = TempDir::new().unwrap();
        let state = tmp.path().join("state");
        let reg_src = tmp.path().join("home/.cargo/registry/src");
        let upper = tmp.path().join("upper");
        let mount = PathBuf::from(BUILD_CACHE_MOUNT_POINT);

        // 1. Registry crate `serde` with build-script + run-build-script + lib (Cargo 1.100+ layout).
        let bs_hex = "440006f67b5da26a";
        let bs_u64 = fp_u64_from_hex16(bs_hex);
        let bs_unit = upper.join("debug/build/serde/03c849cd7eb7d84b");
        write_with_mtime(
            &bs_unit.join("out/build_script_build.d"),
            format!(
                "{}/debug/build/serde/03c849cd7eb7d84b/out/build_script_build: {}/idx/serde-1.0/build.rs\n",
                mount.display(),
                reg_src.display()
            )
            .as_bytes(),
            1_700_000_111,
        );
        write_with_mtime(
            &bs_unit.join("out/build_script_build"),
            b"elf",
            1_700_000_111,
        );
        write_with_mtime(
            &bs_unit.join("fingerprint/build-script-build-script-build"),
            bs_hex.as_bytes(),
            1_700_000_111,
        );

        let run_unit = upper.join("debug/build/serde/aee60cba1c8c576d");
        write_with_mtime(&run_unit.join("out/private.rs"), b"// gen", 1_700_000_222);
        write_with_mtime(
            &run_unit.join("fingerprint/run-build-script-build-script-build.json"),
            format!(r#"{{"deps":[[1,"build_script_build",false,{bs_u64}]]}}"#).as_bytes(),
            1_700_000_222,
        );

        let lib_unit = upper.join("debug/build/serde/29ae0ca470ae5431");
        write_with_mtime(
            &lib_unit.join("out/serde-29ae0ca470ae5431.d"),
            format!(
                "{}/debug/build/serde/29ae0ca470ae5431/out/libserde.rlib: {}/idx/serde-1.0/src/lib.rs {}/debug/build/serde/aee60cba1c8c576d/out/private.rs\n",
                mount.display(),
                reg_src.display(),
                mount.display()
            )
            .as_bytes(),
            1_700_000_333,
        );
        write_with_mtime(
            &lib_unit.join("out/libserde-29ae0ca470ae5431.rlib"),
            b"rlib-bytes",
            1_700_000_333,
        );
        // Plant a symlink inside a registry unit to confirm promotion never follows it.
        let secret = tmp.path().join("host-secret.txt");
        fs::write(&secret, "TOP-SECRET").unwrap();
        std::os::unix::fs::symlink(&secret, lib_unit.join("out/evil-link")).unwrap();

        // 2. Workspace crate `my_game` with build-script + run-build-script + lib + incremental + lock.
        let ws_bs_hex = "1122334455667788";
        let ws_bs_u64 = fp_u64_from_hex16(ws_bs_hex);
        let ws_bs_unit = upper.join("debug/build/my_game/aaaa1111bbbb2222");
        write_with_mtime(
            &ws_bs_unit.join("out/build_script_build.d"),
            b"/tmp/tchelvis-target/debug/build/my_game/aaaa1111bbbb2222/out/build_script_build: build.rs\n",
            1_700_000_444,
        );
        write_with_mtime(
            &ws_bs_unit.join("fingerprint/build-script-build-script-build"),
            ws_bs_hex.as_bytes(),
            1_700_000_444,
        );

        let ws_run_unit = upper.join("debug/build/my_game/cccc3333dddd4444");
        write_with_mtime(&ws_run_unit.join("out/gen.rs"), b"// ws", 1_700_000_444);
        write_with_mtime(
            &ws_run_unit.join("fingerprint/run-build-script-build-script-build.json"),
            format!(r#"{{"deps":[[2,"build_script_build",false,{ws_bs_u64}]]}}"#).as_bytes(),
            1_700_000_444,
        );

        let ws_lib_unit = upper.join("debug/build/my_game/eeee5555ffff6666");
        write_with_mtime(
            &ws_lib_unit.join("out/my_game.d"),
            b"/tmp/tchelvis-target/debug/build/my_game/eeee5555ffff6666/out/my_game: src/main.rs\n",
            1_700_000_444,
        );
        write_with_mtime(&upper.join("debug/.cargo-lock"), b"", 1_700_000_444);
        write_with_mtime(&upper.join("debug/incremental/ws/x"), b"inc", 1_700_000_444);

        let report = promote_from_overlay(
            &state,
            "proj-1",
            &upper,
            &[reg_src],
            &[mount],
            Some("rustc 1.100.1 (aaa)"),
            10 * 1024 * 1024,
            "on_pass",
        )
        .unwrap();

        assert!(report.promoted);
        assert_eq!(report.reset_reason, Some(ResetReason::Fresh));
        assert_eq!(report.copied_units, 3);

        let lease = acquire_cache_lease(&state, "proj-1", Some("rustc 1.100.1 (aaa)")).unwrap();
        let lower = lease.lower_target.as_ref().expect("active lower target");

        // Registry units promoted with preserved mtime:
        let promoted_rlib =
            lower.join("debug/build/serde/29ae0ca470ae5431/out/libserde-29ae0ca470ae5431.rlib");
        assert!(promoted_rlib.is_file());
        let mtime = fs::metadata(&promoted_rlib)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert_eq!(mtime, 1_700_000_333);
        assert!(lower
            .join("debug/build/serde/aee60cba1c8c576d/out/private.rs")
            .is_file());
        assert!(lower
            .join("debug/build/serde/03c849cd7eb7d84b/out/build_script_build")
            .is_file());

        // Symlink inside registry unit was NOT copied!
        assert!(fs::symlink_metadata(
            lower.join("debug/build/serde/29ae0ca470ae5431/out/evil-link")
        )
        .is_err());

        // Workspace crate, lock files, and incremental were NEVER copied!
        assert!(!lower.join("debug/build/my_game").exists());
        assert!(!lower.join("debug/.cargo-lock").exists());
        assert!(!lower.join("debug/incremental").exists());
    }

    #[test]
    fn promotion_filters_classic_layout_including_cross_target_wasm() {
        let tmp = TempDir::new().unwrap();
        let state = tmp.path().join("state");
        let reg_src = tmp.path().join("home/.cargo/registry/src");
        let upper = tmp.path().join("upper");
        let mount = PathBuf::from(BUILD_CACHE_MOUNT_POINT);

        let wasm_profile = upper.join("wasm32-unknown-unknown/debug");
        let reg_hash = "abcdef0123456789";
        let ws_hash = "9876543210fedcba";

        // Registry crate in classic layout under wasm32-unknown-unknown/debug:
        write_with_mtime(
            &wasm_profile.join(format!(".fingerprint/bevy_ecs-{reg_hash}/lib-bevy_ecs")),
            b"0123456789abcdef",
            1_700_001_000,
        );
        write_with_mtime(
            &wasm_profile.join(format!("deps/bevy_ecs-{reg_hash}.d")),
            format!(
                "{}/wasm32-unknown-unknown/debug/deps/libbevy_ecs-{reg_hash}.rlib: {}/idx/bevy_ecs-0.20/src/lib.rs\n",
                mount.display(),
                reg_src.display()
            )
            .as_bytes(),
            1_700_001_000,
        );
        write_with_mtime(
            &wasm_profile.join(format!("deps/libbevy_ecs-{reg_hash}.rlib")),
            b"wasm-rlib",
            1_700_001_000,
        );

        // Workspace crate in classic layout:
        write_with_mtime(
            &wasm_profile.join(format!(
                ".fingerprint/mortal_ascent-{ws_hash}/lib-mortal_ascent"
            )),
            b"fedcba9876543210",
            1_700_001_000,
        );
        write_with_mtime(
            &wasm_profile.join(format!("deps/mortal_ascent-{ws_hash}.d")),
            b"/tmp/tchelvis-target/wasm32-unknown-unknown/debug/deps/libmortal_ascent.rlib: crates/game/src/lib.rs\n",
            1_700_001_000,
        );
        write_with_mtime(
            &wasm_profile.join(format!("deps/libmortal_ascent-{ws_hash}.rlib")),
            b"ws-wasm-rlib",
            1_700_001_000,
        );

        let report = promote_from_overlay(
            &state,
            "proj-wasm",
            &upper,
            &[reg_src],
            &[mount],
            Some("rustc 1.95.0 (bbb)"),
            10 * 1024 * 1024,
            "warm",
        )
        .unwrap();

        assert!(report.promoted);
        assert_eq!(report.copied_units, 1);

        let lease = acquire_cache_lease(&state, "proj-wasm", Some("rustc 1.95.0 (bbb)")).unwrap();
        let lower = lease.lower_target.as_ref().unwrap();
        assert!(lower
            .join(format!(
                "wasm32-unknown-unknown/debug/deps/libbevy_ecs-{reg_hash}.rlib"
            ))
            .is_file());
        assert!(lower
            .join(format!(
                "wasm32-unknown-unknown/debug/.fingerprint/bevy_ecs-{reg_hash}/lib-bevy_ecs"
            ))
            .is_file());
        assert!(!lower
            .join(format!(
                "wasm32-unknown-unknown/debug/deps/libmortal_ascent-{ws_hash}.rlib"
            ))
            .exists());
        assert!(!lower
            .join(format!(
                "wasm32-unknown-unknown/debug/.fingerprint/mortal_ascent-{ws_hash}"
            ))
            .exists());
    }

    #[test]
    fn rustc_version_change_and_size_limit_invalidate_cache_while_active_lease_survives() {
        let tmp = TempDir::new().unwrap();
        let state = tmp.path().join("state");
        let reg_src = tmp.path().join("home/.cargo/registry/src");
        let mount = PathBuf::from(BUILD_CACHE_MOUNT_POINT);

        let make_unit = |upper: &Path, pkg: &str, hash: &str, payload: &[u8]| {
            let u = upper.join(format!("debug/build/{pkg}/{hash}"));
            write_with_mtime(
                &u.join(format!("out/{pkg}-{hash}.d")),
                format!(
                    "{}/debug/build/{pkg}/{hash}/out/lib{pkg}.rlib: {}/idx/{pkg}-1.0/src/lib.rs\n",
                    mount.display(),
                    reg_src.display()
                )
                .as_bytes(),
                1_700_002_000,
            );
            write_with_mtime(
                &u.join(format!("out/lib{pkg}-{hash}.rlib")),
                payload,
                1_700_002_000,
            );
        };

        // Gen 1 with rustc 1.99:
        let upper1 = tmp.path().join("upper1");
        make_unit(&upper1, "crate_a", "1111111111111111", &[b'A'; 4096]);
        let r1 = promote_from_overlay(
            &state,
            "proj-inv",
            &upper1,
            std::slice::from_ref(&reg_src),
            std::slice::from_ref(&mount),
            Some("rustc 1.99.0 (old)"),
            100_000,
            "warm",
        )
        .unwrap();
        assert!(r1.promoted);

        // Hold an active lease on Gen 1 (simulates an in-progress run).
        let active_lease =
            acquire_cache_lease(&state, "proj-inv", Some("rustc 1.99.0 (old)")).unwrap();
        let gen1_lower = active_lease.lower_target.clone().unwrap();
        assert!(gen1_lower
            .join("debug/build/crate_a/1111111111111111/out/libcrate_a-1111111111111111.rlib")
            .is_file());

        // Attempting to acquire a lease with NEW rustc returns empty (does not mount stale lower).
        let stale_check =
            acquire_cache_lease(&state, "proj-inv", Some("rustc 1.100.0 (new)")).unwrap();
        assert!(stale_check.lower_target.is_none());

        // Gen 2 with rustc 1.100 invalidates old cache and swaps current atomically.
        let upper2 = tmp.path().join("upper2");
        make_unit(&upper2, "crate_b", "2222222222222222", &[b'B'; 4096]);
        let r2 = promote_from_overlay(
            &state,
            "proj-inv",
            &upper2,
            std::slice::from_ref(&reg_src),
            std::slice::from_ref(&mount),
            Some("rustc 1.100.0 (new)"),
            100_000,
            "on_pass",
        )
        .unwrap();
        assert!(r2.promoted);
        assert_eq!(r2.reset_reason, Some(ResetReason::RustcChanged));

        // Gen 1 MUST STILL EXIST because active_lease holds LOCK_SH!
        assert!(gen1_lower
            .join("debug/build/crate_a/1111111111111111/out/libcrate_a-1111111111111111.rlib")
            .is_file());

        // New runs see Gen 2 (only crate_b, NOT old crate_a from rustc 1.99).
        let lease2 = acquire_cache_lease(&state, "proj-inv", Some("rustc 1.100.0 (new)")).unwrap();
        let gen2_lower = lease2.lower_target.as_ref().unwrap();
        assert!(gen2_lower
            .join("debug/build/crate_b/2222222222222222/out/libcrate_b-2222222222222222.rlib")
            .is_file());
        assert!(!gen2_lower.join("debug/build/crate_a").exists());

        // clean_project_cache refuses while active_lease is held.
        assert!(clean_project_cache(&state, "proj-inv").is_err());

        // Release leases and promote Gen 3 with tight size limit -> resets and GCs old gens.
        drop(active_lease);
        drop(lease2);
        let upper3 = tmp.path().join("upper3");
        make_unit(&upper3, "crate_c", "3333333333333333", &[b'C'; 4096]);
        let r3 = promote_from_overlay(
            &state,
            "proj-inv",
            &upper3,
            &[reg_src],
            &[mount],
            Some("rustc 1.100.0 (new)"),
            5000, // gen2 (4KB) + crate_c (4KB) > 5000 -> recreates with crate_c only
            "on_pass",
        )
        .unwrap();
        assert!(r3.promoted);
        assert_eq!(r3.reset_reason, Some(ResetReason::SizeLimitExceeded));
        assert!(!gen1_lower.exists(), "released gen 1 should be GC'd");

        let status = inspect_cache_status(&state, "proj-inv").unwrap();
        assert_eq!(status.generation_count, 1);
        assert_eq!(
            status.meta.as_ref().unwrap().rustc_version.as_deref(),
            Some("rustc 1.100.0 (new)")
        );

        // Explicit clean removes the cache completely.
        assert!(clean_project_cache(&state, "proj-inv").unwrap());
        assert!(!project_cache_dir(&state, "proj-inv").exists());
    }
}
