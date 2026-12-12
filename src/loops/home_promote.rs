use anyhow::{bail, Context, Result};
use base64::Engine as _;
use sha2::{Digest, Sha256, Sha512};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HomePromoteReport {
    pub promoted_files: usize,
    pub promoted_bytes: u64,
    pub skipped_existing: usize,
    pub rejected_invalid_checksum: usize,
    pub rejected_unverified: usize,
}

fn clean_rel_path(raw: &str) -> PathBuf {
    Path::new(raw)
        .components()
        .filter(|c| matches!(c, Component::Normal(_)))
        .collect()
}

fn is_forbidden_promote_path(rel: &Path) -> bool {
    const FORBIDDEN: &[&str] = &[
        ".cargo/bin",
        ".cargo/config",
        ".cargo/config.toml",
        ".cargo/credentials",
        ".cargo/credentials.toml",
        ".cargo/registry/src",
        ".npmrc",
        ".pypirc",
        ".gitconfig",
        ".ssh",
        ".gnupg",
    ];
    FORBIDDEN.iter().any(|f| {
        let fp = Path::new(f);
        rel.starts_with(fp) || fp.starts_with(rel)
    })
}

fn sha256_file_hex(path: &Path) -> io::Result<(String, u64)> {
    let mut f = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    Ok((format!("{:x}", hasher.finalize()), total))
}

fn sha512_file_hex(path: &Path) -> io::Result<(String, u64)> {
    let mut f = File::open(path)?;
    let mut hasher = Sha512::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    Ok((format!("{:x}", hasher.finalize()), total))
}

fn is_hex_of_len(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Ensures no path component from `root` down to `target` is a symlink.
fn ensure_no_symlink_under(root: &Path, rel: &Path) -> Result<()> {
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        let Component::Normal(seg) = comp else {
            bail!("componente de caminho inválido em {}", rel.display());
        };
        cur.push(seg);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    bail!("link simbólico recusado em {}", cur.display());
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// Atomically installs `src` to `dst` without ever overwriting an existing host file,
/// forcing regular-file mode `0o644` (never executable/setuid).
/// Returns `Ok(true)` if newly promoted, `Ok(false)` if `dst` already existed.
fn install_file_if_absent(src: &Path, dst: &Path) -> Result<bool> {
    if fs::symlink_metadata(dst).is_ok() {
        return Ok(false);
    }
    let parent = dst.parent().context("destino sem diretório pai")?;
    fs::create_dir_all(parent)?;

    let file_name = dst
        .file_name()
        .and_then(|n| n.to_str())
        .context("nome de arquivo inválido")?;
    let tmp = parent.join(format!(
        ".tchelvis-promote-{}-{}.tmp",
        std::process::id(),
        file_name
    ));
    let _ = fs::remove_file(&tmp);

    let mut src_f = File::open(src)?;
    let mut tmp_f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(&tmp)?;
    let copy_res = io::copy(&mut src_f, &mut tmp_f)
        .and_then(|_| tmp_f.sync_all())
        .and_then(|_| fs::set_permissions(&tmp, fs::Permissions::from_mode(0o644)));
    drop(tmp_f);
    if let Err(err) = copy_res {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }

    // `hard_link` atomically fails with AlreadyExists if dst appeared concurrently.
    let link_res = fs::hard_link(&tmp, dst);
    let _ = fs::remove_file(&tmp);
    match link_res {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e.into()),
    }
}

// ============================================================================
// Cargo `.cargo/registry/cache` checksum resolution & verification
// ============================================================================

/// Parses `(crate_name, version) -> sha256_hex` from a Cargo sparse index cache dir or git index dir.
fn collect_cargo_index_checksums(index_root: &Path, out: &mut BTreeMap<(String, String), String>) {
    if !index_root.is_dir() {
        return;
    }
    let mut stack = vec![index_root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.file_type().is_dir() {
                if entry.file_name() == ".git" {
                    continue;
                }
                stack.push(p);
            } else if meta.file_type().is_file() && meta.len() <= 16 * 1024 * 1024 {
                if let Ok(bytes) = fs::read(&p) {
                    parse_cargo_index_blob(&bytes, out);
                }
            }
        }
    }
}

/// Extracts `{"name":...,"vers":...,"cksum":...}` records from either:
/// - Cargo sparse index binary `.cache` files (NUL-separated version/JSON entries), or
/// - Plain newline-delimited JSON index files.
fn parse_cargo_index_blob(bytes: &[u8], out: &mut BTreeMap<(String, String), String>) {
    for chunk in bytes.split(|&b| b == 0 || b == b'\n' || b == b'\r') {
        if !chunk.starts_with(b"{") || !chunk.ends_with(b"}") {
            continue;
        }
        let Ok(val) = serde_json::from_slice::<serde_json::Value>(chunk) else {
            continue;
        };
        let Some(name) = val.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(vers) = val.get("vers").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(cksum) = val.get("cksum").and_then(|v| v.as_str()) else {
            continue;
        };
        if is_hex_of_len(cksum, 64) {
            out.insert((name.to_string(), vers.to_string()), cksum.to_string());
        }
    }
}

/// Parses `(crate_name, version) -> sha256_hex` from `Cargo.lock`.
fn collect_cargo_lock_checksums(workspace: &Path) -> BTreeMap<(String, String), String> {
    let mut out = BTreeMap::new();
    let lock_path = workspace.join("Cargo.lock");
    let Ok(meta) = fs::symlink_metadata(&lock_path) else {
        return out;
    };
    if !meta.file_type().is_file() || meta.len() > 32 * 1024 * 1024 {
        return out;
    }
    let Ok(raw) = fs::read_to_string(&lock_path) else {
        return out;
    };
    let Ok(val) = toml::from_str::<toml::Value>(&raw) else {
        return out;
    };
    let Some(pkgs) = val.get("package").and_then(|v| v.as_array()) else {
        return out;
    };
    for pkg in pkgs {
        let Some(name) = pkg.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(vers) = pkg.get("version").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(cksum) = pkg.get("checksum").and_then(|v| v.as_str()) else {
            continue;
        };
        if is_hex_of_len(cksum, 64) {
            out.insert((name.to_string(), vers.to_string()), cksum.to_string());
        }
    }
    out
}

/// Splits `<crate>-<version>.crate` into `(crate_name, version)` by matching known keys
/// or splitting at the last `-` before a digit.
fn parse_crate_filename(
    file_name: &str,
    known_keys: &[&BTreeMap<(String, String), String>],
) -> Option<(String, String)> {
    let stem = file_name.strip_suffix(".crate")?;
    // Try every `-<digit>` split position and check against known maps first.
    let bytes = stem.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'-' && bytes.get(idx + 1).is_some_and(|c| c.is_ascii_digit()) {
            let key = (stem[..idx].to_string(), stem[idx + 1..].to_string());
            if known_keys.iter().any(|m| m.contains_key(&key)) {
                return Some(key);
            }
        }
    }
    // Fallback: last `-<digit>` split.
    for idx in (0..bytes.len()).rev() {
        if bytes[idx] == b'-' && bytes.get(idx + 1).is_some_and(|c| c.is_ascii_digit()) {
            return Some((stem[..idx].to_string(), stem[idx + 1..].to_string()));
        }
    }
    None
}

fn promote_cargo_registry_cache(
    src_cache_dir: &Path,
    dst_cache_dir: &Path,
    home_dir: &Path,
    overlay_cargo_upper: &Path,
    workspace: &Path,
    report: &mut HomePromoteReport,
) -> Result<()> {
    let mut host_index = BTreeMap::new();
    collect_cargo_index_checksums(&home_dir.join(".cargo/registry/index"), &mut host_index);
    let mut overlay_index = BTreeMap::new();
    collect_cargo_index_checksums(
        &overlay_cargo_upper.join("registry/index"),
        &mut overlay_index,
    );
    let lock_checksums = collect_cargo_lock_checksums(workspace);

    let mut stack = vec![PathBuf::new()];
    while let Some(rel_dir) = stack.pop() {
        let cur_src = src_cache_dir.join(&rel_dir);
        let Ok(entries) = fs::read_dir(&cur_src) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let rel_path = rel_dir.join(&name);
            let full_src = entry.path();
            let Ok(meta) = fs::symlink_metadata(&full_src) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                report.rejected_unverified += 1;
                continue;
            }
            if meta.file_type().is_dir() {
                stack.push(rel_path);
                continue;
            }
            if !meta.file_type().is_file() {
                continue;
            }
            let Some(name_str) = name.to_str() else {
                report.rejected_unverified += 1;
                continue;
            };
            if !name_str.ends_with(".crate") {
                continue;
            }

            let Some(crate_key) =
                parse_crate_filename(name_str, &[&host_index, &overlay_index, &lock_checksums])
            else {
                report.rejected_unverified += 1;
                continue;
            };

            let host_ck = host_index.get(&crate_key);
            let ov_ck = overlay_index.get(&crate_key);
            let lock_ck = lock_checksums.get(&crate_key);

            // Cross-check consistency: if host index and another source disagree, reject!
            if let (Some(h), Some(l)) = (host_ck, lock_ck) {
                if h != l {
                    report.rejected_invalid_checksum += 1;
                    continue;
                }
            }
            if let (Some(h), Some(o)) = (host_ck, ov_ck) {
                if h != o {
                    report.rejected_invalid_checksum += 1;
                    continue;
                }
            }
            if let (Some(o), Some(l)) = (ov_ck, lock_ck) {
                if o != l {
                    report.rejected_invalid_checksum += 1;
                    continue;
                }
            }

            let Some(expected) = host_ck.or(ov_ck).or(lock_ck) else {
                report.rejected_unverified += 1;
                continue;
            };

            let Ok((actual, size)) = sha256_file_hex(&full_src) else {
                report.rejected_invalid_checksum += 1;
                continue;
            };
            if &actual != expected {
                report.rejected_invalid_checksum += 1;
                continue;
            }

            if ensure_no_symlink_under(dst_cache_dir, &rel_path).is_err() {
                report.rejected_unverified += 1;
                continue;
            }
            let dst = dst_cache_dir.join(&rel_path);
            match install_file_if_absent(&full_src, &dst) {
                Ok(true) => {
                    report.promoted_files += 1;
                    report.promoted_bytes = report.promoted_bytes.saturating_add(size);
                }
                Ok(false) => {
                    report.skipped_existing += 1;
                }
                Err(_) => {
                    report.rejected_unverified += 1;
                }
            }
        }
    }
    Ok(())
}

// ============================================================================
// npm `_cacache` verification (`content-v2/{sha512,sha256}/aa/bb/rest` + `index-v5`)
// ============================================================================

fn verify_content_addressed_file(rel: &Path, full_src: &Path) -> Option<Result<u64, ()>> {
    let comps: Vec<&str> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect();

    // Match `content-v2/<algo>/<p1>/<p2>/<rest>` or `<algo>/<p1>/<p2>/<rest>` or `<algo>/<hex>`
    let (algo, expected_hex) = if comps.len() == 5 && comps[0] == "content-v2" {
        (comps[1], format!("{}{}{}", comps[2], comps[3], comps[4]))
    } else if comps.len() == 4 && matches!(comps[0], "sha256" | "sha512") {
        (comps[0], format!("{}{}{}", comps[1], comps[2], comps[3]))
    } else if comps.len() == 2 && matches!(comps[0], "sha256" | "sha512") {
        (comps[0], comps[1].to_string())
    } else {
        return None;
    };

    match algo {
        "sha512" => {
            if !is_hex_of_len(&expected_hex, 128) {
                return Some(Err(()));
            }
            match sha512_file_hex(full_src) {
                Ok((actual, size)) if actual == expected_hex => Some(Ok(size)),
                _ => Some(Err(())),
            }
        }
        "sha256" => {
            if !is_hex_of_len(&expected_hex, 64) {
                return Some(Err(()));
            }
            match sha256_file_hex(full_src) {
                Ok((actual, size)) if actual == expected_hex => Some(Ok(size)),
                _ => Some(Err(())),
            }
        }
        _ => None,
    }
}

fn sri_integrity_to_content_rel(integrity: &str) -> Option<PathBuf> {
    let (algo, b64) = integrity.split_once('-')?;
    if !matches!(algo, "sha512" | "sha256") {
        return None;
    }
    let decoded = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    let expected_len = if algo == "sha512" { 64 } else { 32 };
    if decoded.len() != expected_len {
        return None;
    }
    let hex: String = decoded.iter().map(|b| format!("{b:02x}")).collect();
    Some(
        PathBuf::from("content-v2")
            .join(algo)
            .join(&hex[0..2])
            .join(&hex[2..4])
            .join(&hex[4..]),
    )
}

fn promote_npm_cacache(
    src_dir: &Path,
    dst_dir: &Path,
    report: &mut HomePromoteReport,
) -> Result<()> {
    let mut verified_content: BTreeSet<PathBuf> = BTreeSet::new();
    let mut index_candidates: Vec<(PathBuf, PathBuf)> = Vec::new();

    // Pass 1: verify & promote content-v2 blobs first.
    let mut stack = vec![PathBuf::new()];
    while let Some(rel_dir) = stack.pop() {
        let cur_src = src_dir.join(&rel_dir);
        let Ok(entries) = fs::read_dir(&cur_src) else {
            continue;
        };
        for entry in entries.flatten() {
            let rel_path = rel_dir.join(entry.file_name());
            let full_src = entry.path();
            let Ok(meta) = fs::symlink_metadata(&full_src) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                report.rejected_unverified += 1;
                continue;
            }
            if meta.file_type().is_dir() {
                stack.push(rel_path);
                continue;
            }
            if !meta.file_type().is_file() {
                continue;
            }

            if rel_path.starts_with("index-v5") {
                index_candidates.push((rel_path, full_src));
                continue;
            }

            match verify_content_addressed_file(&rel_path, &full_src) {
                Some(Ok(size)) => {
                    if ensure_no_symlink_under(dst_dir, &rel_path).is_err() {
                        report.rejected_unverified += 1;
                        continue;
                    }
                    let dst = dst_dir.join(&rel_path);
                    match install_file_if_absent(&full_src, &dst) {
                        Ok(true) => {
                            report.promoted_files += 1;
                            report.promoted_bytes = report.promoted_bytes.saturating_add(size);
                            verified_content.insert(rel_path);
                        }
                        Ok(false) => {
                            report.skipped_existing += 1;
                            verified_content.insert(rel_path);
                        }
                        Err(_) => {
                            report.rejected_unverified += 1;
                        }
                    }
                }
                Some(Err(())) => {
                    report.rejected_invalid_checksum += 1;
                }
                None => {
                    report.rejected_unverified += 1;
                }
            }
        }
    }

    // Pass 2: promote index-v5 files only if every entry references a verified content-v2 blob.
    for (rel_path, full_src) in index_candidates {
        let Ok(raw) = fs::read_to_string(&full_src) else {
            report.rejected_unverified += 1;
            continue;
        };
        let mut valid_lines = 0usize;
        let mut all_valid = true;
        for line in raw.lines().filter(|l| !l.trim().is_empty()) {
            let Some((_, json_part)) = line.split_once('\t') else {
                all_valid = false;
                break;
            };
            let Ok(val) = serde_json::from_str::<serde_json::Value>(json_part) else {
                all_valid = false;
                break;
            };
            let Some(integrity) = val.get("integrity").and_then(|v| v.as_str()) else {
                all_valid = false;
                break;
            };
            let Some(content_rel) = sri_integrity_to_content_rel(integrity) else {
                all_valid = false;
                break;
            };
            if !verified_content.contains(&content_rel) && !dst_dir.join(&content_rel).is_file() {
                all_valid = false;
                break;
            }
            valid_lines += 1;
        }
        if !all_valid || valid_lines == 0 {
            report.rejected_invalid_checksum += 1;
            continue;
        }
        if ensure_no_symlink_under(dst_dir, &rel_path).is_err() {
            report.rejected_unverified += 1;
            continue;
        }
        let dst = dst_dir.join(&rel_path);
        let size = fs::symlink_metadata(&full_src)
            .map(|m| m.len())
            .unwrap_or(0);
        match install_file_if_absent(&full_src, &dst) {
            Ok(true) => {
                report.promoted_files += 1;
                report.promoted_bytes = report.promoted_bytes.saturating_add(size);
            }
            Ok(false) => {
                report.skipped_existing += 1;
            }
            Err(_) => {
                report.rejected_unverified += 1;
            }
        }
    }

    Ok(())
}

// ============================================================================
// Python lockfile hash extraction & generic content-addressed store promotion
// ============================================================================

fn collect_python_lock_sha256(workspace: &Path) -> BTreeSet<String> {
    let mut hashes = BTreeSet::new();
    let re = regex::Regex::new(r"sha256[:=]([0-9a-f]{64})").ok();
    let Some(re) = re else {
        return hashes;
    };
    for name in [
        "requirements.txt",
        "requirements-dev.txt",
        "poetry.lock",
        "uv.lock",
        "Pipfile.lock",
    ] {
        let p = workspace.join(name);
        if let Ok(meta) = fs::symlink_metadata(&p) {
            if meta.file_type().is_file() && meta.len() <= 32 * 1024 * 1024 {
                if let Ok(text) = fs::read_to_string(&p) {
                    for cap in re.captures_iter(&text) {
                        if let Some(m) = cap.get(1) {
                            hashes.insert(m.as_str().to_string());
                        }
                    }
                }
            }
        }
    }
    hashes
}

fn promote_generic_content_addressed(
    src_dir: &Path,
    dst_dir: &Path,
    workspace: &Path,
    is_pip_http: bool,
    report: &mut HomePromoteReport,
) -> Result<()> {
    let py_hashes = if is_pip_http {
        collect_python_lock_sha256(workspace)
    } else {
        BTreeSet::new()
    };

    let mut stack = vec![PathBuf::new()];
    while let Some(rel_dir) = stack.pop() {
        let cur_src = src_dir.join(&rel_dir);
        let Ok(entries) = fs::read_dir(&cur_src) else {
            continue;
        };
        for entry in entries.flatten() {
            let rel_path = rel_dir.join(entry.file_name());
            let full_src = entry.path();
            let Ok(meta) = fs::symlink_metadata(&full_src) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                report.rejected_unverified += 1;
                continue;
            }
            if meta.file_type().is_dir() {
                stack.push(rel_path);
                continue;
            }
            if !meta.file_type().is_file() {
                continue;
            }

            // 1. Check self-verifying content-addressed path (`sha256/...` or `sha512/...`)
            if let Some(res) = verify_content_addressed_file(&rel_path, &full_src) {
                match res {
                    Ok(size) => {
                        if ensure_no_symlink_under(dst_dir, &rel_path).is_ok() {
                            match install_file_if_absent(&full_src, &dst_dir.join(&rel_path)) {
                                Ok(true) => {
                                    report.promoted_files += 1;
                                    report.promoted_bytes =
                                        report.promoted_bytes.saturating_add(size);
                                }
                                Ok(false) => report.skipped_existing += 1,
                                Err(_) => report.rejected_unverified += 1,
                            }
                        }
                    }
                    Err(()) => report.rejected_invalid_checksum += 1,
                }
                continue;
            }

            // 2. For pip http cache, verify sha256 against workspace Python lockfiles
            if is_pip_http && !py_hashes.is_empty() {
                if let Ok((actual, size)) = sha256_file_hex(&full_src) {
                    if py_hashes.contains(&actual) {
                        if ensure_no_symlink_under(dst_dir, &rel_path).is_ok() {
                            match install_file_if_absent(&full_src, &dst_dir.join(&rel_path)) {
                                Ok(true) => {
                                    report.promoted_files += 1;
                                    report.promoted_bytes =
                                        report.promoted_bytes.saturating_add(size);
                                }
                                Ok(false) => report.skipped_existing += 1,
                                Err(_) => report.rejected_unverified += 1,
                            }
                        }
                        continue;
                    }
                }
                report.rejected_invalid_checksum += 1;
                continue;
            }

            report.rejected_unverified += 1;
        }
    }
    Ok(())
}

/// Promotes verified, content-addressed downloads from a run's `home-overlay` upper layers
/// back to the host `$HOME`. Must ONLY be invoked after a `PASS` run (or `warm`).
pub fn promote_home_downloads(
    home_dir: &Path,
    workspace: &Path,
    home_overlay: &[String],
    home_promote: &[String],
    overlay_root: &Path,
) -> Result<HomePromoteReport> {
    let mut report = HomePromoteReport::default();
    if home_promote.is_empty() || !overlay_root.is_dir() {
        return Ok(report);
    }

    let overlay_cleans: Vec<(usize, PathBuf)> = home_overlay
        .iter()
        .enumerate()
        .map(|(i, s)| (i, clean_rel_path(s)))
        .collect();

    for promote_raw in home_promote {
        let promote_clean = clean_rel_path(promote_raw);
        if is_forbidden_promote_path(&promote_clean) || promote_clean.components().count() < 2 {
            report.rejected_unverified += 1;
            continue;
        }

        let Some((slot_idx, ov_clean)) = overlay_cleans
            .iter()
            .find(|(_, ov)| promote_clean.starts_with(ov))
        else {
            continue;
        };

        let slot_upper = overlay_root.join(format!("{slot_idx:02}")).join("upper");
        let subpath = promote_clean
            .strip_prefix(ov_clean)
            .unwrap_or_else(|_| Path::new(""));
        let src_dir = if subpath.as_os_str().is_empty() {
            slot_upper.clone()
        } else {
            slot_upper.join(subpath)
        };
        if !src_dir.is_dir() {
            continue;
        }

        if ensure_no_symlink_under(home_dir, &promote_clean).is_err() {
            report.rejected_unverified += 1;
            continue;
        }
        let dst_dir = home_dir.join(&promote_clean);

        let clean_str = promote_clean.to_string_lossy();
        if clean_str == ".cargo/registry/cache"
            || clean_str.starts_with(".cargo/registry/cache/")
            || clean_str.ends_with("/registry/cache")
        {
            promote_cargo_registry_cache(
                &src_dir,
                &dst_dir,
                home_dir,
                &slot_upper,
                workspace,
                &mut report,
            )?;
        } else if clean_str.contains("_cacache") {
            promote_npm_cacache(&src_dir, &dst_dir, &mut report)?;
        } else {
            let is_pip = clean_str.starts_with(".cache/pip/http");
            promote_generic_content_addressed(&src_dir, &dst_dir, workspace, is_pip, &mut report)?;
        }
    }

    Ok(report)
}

/// Optionally removes regenerable extracted directories (such as `.cargo/registry/src`)
/// from a run's `home-overlay` layer so finished runs don't waste hundreds of MB on extracted sources.
pub fn prune_regenerable_home_overlay_dirs(overlay_root: &Path, home_overlay: &[String]) -> u64 {
    if !overlay_root.is_dir() {
        return 0;
    }
    let mut freed = 0u64;
    for (i, raw) in home_overlay.iter().enumerate() {
        let clean = clean_rel_path(raw);
        let slot_upper = overlay_root.join(format!("{i:02}")).join("upper");
        let reg_src = if clean == Path::new(".cargo") {
            slot_upper.join("registry/src")
        } else if clean == Path::new(".cargo/registry") {
            slot_upper.join("src")
        } else {
            continue;
        };
        if reg_src.is_dir() {
            freed = freed.saturating_add(dir_bytes(&reg_src));
            let _ = fs::remove_dir_all(&reg_src);
        }
    }
    freed
}

fn dir_bytes(root: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            if let Ok(m) = fs::symlink_metadata(&p) {
                if m.file_type().is_dir() {
                    stack.push(p);
                } else if m.file_type().is_file() {
                    total = total.saturating_add(m.len());
                }
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn promotes_valid_crate_and_rejects_corrupted_or_unverified_crate() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let ws = tmp.path().join("workspace");
        let ov_root = tmp.path().join("home-overlay");

        let good_bytes = b"fake-tar-gz-crate-payload-good";
        let bad_bytes = b"tampered-crate-payload";
        let good_sha = format!("{:x}", Sha256::digest(good_bytes));
        let expected_bad_sha = format!("{:x}", Sha256::digest(b"real-uncorrupted-bytes"));

        // Host sparse index cache with known checksums
        let idx_dir = home.join(".cargo/registry/index/index.crates.io-abc/.cache/fo/o");
        fs::create_dir_all(&idx_dir).unwrap();
        let sparse_blob = format!(
            "\x03\x00\x00\x00\x00etag\x001.0.0\x00{{\"name\":\"foo\",\"vers\":\"1.0.0\",\"cksum\":\"{good_sha}\"}}\x002.0.0\x00{{\"name\":\"bad\",\"vers\":\"2.0.0\",\"cksum\":\"{expected_bad_sha}\"}}\x00"
        );
        fs::write(idx_dir.join("foo"), sparse_blob.as_bytes()).unwrap();

        // Overlay upper has 3 crates: valid, corrupted checksum, and completely unknown
        let upper_cache = ov_root.join("00/upper/registry/cache/index.crates.io-abc");
        fs::create_dir_all(&upper_cache).unwrap();
        fs::write(upper_cache.join("foo-1.0.0.crate"), good_bytes).unwrap();
        fs::write(upper_cache.join("bad-2.0.0.crate"), bad_bytes).unwrap();
        fs::write(upper_cache.join("unknown-0.1.0.crate"), b"mystery").unwrap();

        // Also put a regenerable registry/src dir in overlay
        let upper_src = ov_root.join("00/upper/registry/src/index.crates.io-abc/foo-1.0.0");
        fs::create_dir_all(&upper_src).unwrap();
        fs::write(upper_src.join("lib.rs"), b"pub fn hi() {}").unwrap();

        fs::create_dir_all(&ws).unwrap();

        let report = promote_home_downloads(
            &home,
            &ws,
            &[".cargo".into()],
            &[".cargo/registry/cache".into()],
            &ov_root,
        )
        .unwrap();

        assert_eq!(report.promoted_files, 1);
        assert_eq!(report.rejected_invalid_checksum, 1);
        assert_eq!(report.rejected_unverified, 1);

        let dst_cache = home.join(".cargo/registry/cache/index.crates.io-abc");
        assert_eq!(
            fs::read(dst_cache.join("foo-1.0.0.crate")).unwrap(),
            good_bytes
        );
        assert!(!dst_cache.join("bad-2.0.0.crate").exists());
        assert!(!dst_cache.join("unknown-0.1.0.crate").exists());
        assert!(!home.join(".cargo/registry/src").exists());

        // Second promote skips already-existing file and never overwrites it
        fs::write(upper_cache.join("foo-1.0.0.crate"), good_bytes).unwrap();
        let rep2 = promote_home_downloads(
            &home,
            &ws,
            &[".cargo".into()],
            &[".cargo/registry/cache".into()],
            &ov_root,
        )
        .unwrap();
        assert_eq!(rep2.promoted_files, 0);
        assert_eq!(rep2.skipped_existing, 1);

        // Prune regenerable registry/src
        let freed = prune_regenerable_home_overlay_dirs(&ov_root, &[".cargo".into()]);
        assert!(freed > 0);
        assert!(!ov_root.join("00/upper/registry/src").exists());
    }

    #[test]
    fn promotes_valid_npm_cacache_and_rejects_tampered_blob() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let ws = tmp.path().join("workspace");
        let ov_root = tmp.path().join("home-overlay");
        fs::create_dir_all(&ws).unwrap();

        let payload = b"npm-tarball-content";
        let digest = format!("{:x}", Sha512::digest(payload));
        let rel_good = PathBuf::from("content-v2/sha512")
            .join(&digest[0..2])
            .join(&digest[2..4])
            .join(&digest[4..]);

        let upper_cacache = ov_root.join("00/upper/_cacache");
        let good_src = upper_cacache.join(&rel_good);
        fs::create_dir_all(good_src.parent().unwrap()).unwrap();
        fs::write(&good_src, payload).unwrap();

        // Tampered blob at a different sha512 path
        let fake_digest = "a".repeat(128);
        let rel_bad = PathBuf::from("content-v2/sha512/aa/aa").join(&fake_digest[4..]);
        let bad_src = upper_cacache.join(&rel_bad);
        fs::create_dir_all(bad_src.parent().unwrap()).unwrap();
        fs::write(&bad_src, b"corrupted").unwrap();

        let rep = promote_home_downloads(
            &home,
            &ws,
            &[".npm".into()],
            &[".npm/_cacache".into()],
            &ov_root,
        )
        .unwrap();

        assert_eq!(rep.promoted_files, 1);
        assert_eq!(rep.rejected_invalid_checksum, 1);
        assert_eq!(
            fs::read(home.join(".npm/_cacache").join(&rel_good)).unwrap(),
            payload
        );
        assert!(!home.join(".npm/_cacache").join(&rel_bad).exists());
    }
}
