use crate::loops::models::{load_project_models_from_repo, ProjectModels};
use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::ffi::CString;
use std::fs::{self, File};
use std::io::Read;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::Command;

const MAX_DIVERGENCE_FILE_BYTES: usize = 512 * 1024;

/// Primary (active worktree) and optional fallback (main repository via `--git-common-dir`)
/// roots for layered `.loops/` resolution.
///
/// - Catalogs (`loops/`, `workflows/`, `roles/`, `gates/`) load `fallback` first, then `primary`
///   overwrites matching entries.
/// - Singletons (`models.toml`, `config.toml`) read `primary` first and fall back to `fallback`.
/// - Execution state (`runs/`, `workflow-runs/`, `loop-usage/`) and all writes stay strictly on
///   `primary`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopsRoots {
    pub primary: PathBuf,
    pub fallback: Option<PathBuf>,
}

impl LoopsRoots {
    pub fn for_repo(repo_root: &Path) -> Self {
        Self {
            primary: repo_root.to_path_buf(),
            fallback: resolve_common_repo_root(repo_root),
        }
    }

    pub fn from_parts(primary: PathBuf, fallback: Option<PathBuf>) -> Self {
        Self { primary, fallback }
    }

    /// Roots in lookup order (highest precedence first: `primary`, then `fallback`).
    pub fn lookup_roots(&self) -> Vec<&Path> {
        let mut out = Vec::with_capacity(2);
        out.push(self.primary.as_path());
        if let Some(fb) = &self.fallback {
            out.push(fb.as_path());
        }
        out
    }

    /// Roots in catalog merge order (lowest precedence first: `fallback`, then `primary`).
    pub fn catalog_roots(&self) -> Vec<&Path> {
        let mut out = Vec::with_capacity(2);
        if let Some(fb) = &self.fallback {
            out.push(fb.as_path());
        }
        out.push(self.primary.as_path());
        out
    }
}

/// Discovers the main repository root for a linked git worktree via `--git-common-dir`.
///
/// Returns `None` when:
/// - `repo_root` is not a linked worktree (or git is unavailable),
/// - the resolved common root equals `repo_root`, or
/// - `<common_root>/.loops` does not exist, is not a directory, or is a symlink.
pub fn resolve_common_repo_root(repo_root: &Path) -> Option<PathBuf> {
    let mut cmd = Command::new("git");
    for (k, _) in std::env::vars_os() {
        if let Some(s) = k.to_str() {
            if s.starts_with("GIT_") {
                cmd.env_remove(&k);
            }
        }
    }
    let out = cmd
        .arg("-C")
        .arg(repo_root)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let common_raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if common_raw.is_empty() {
        return None;
    }
    let common_dir = PathBuf::from(common_raw);
    let main_repo = common_dir.parent()?;
    let main_canon = fs::canonicalize(main_repo).ok()?;
    let repo_canon = fs::canonicalize(repo_root).ok()?;
    if main_canon == repo_canon {
        return None;
    }
    match open_dir_nofollow_from_root(&main_canon, &[".loops"]) {
        Ok(Some(_)) => Some(main_canon),
        Ok(None) | Err(_) => None,
    }
}

pub fn open_dir_nofollow_from_root(root: &Path, segments: &[&str]) -> Result<Option<OwnedFd>> {
    let root_c = CString::new(root.to_str().context("caminho inválido")?)?;
    let root_fd = unsafe {
        libc::open(
            root_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if root_fd < 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(err).with_context(|| format!("falha ao abrir {}", root.display()));
    }
    let mut cur = unsafe { OwnedFd::from_raw_fd(root_fd) };
    for seg in segments {
        let c_seg = CString::new(*seg)?;
        let fd = unsafe {
            libc::openat(
                cur.as_raw_fd(),
                c_seg.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::NotFound {
                return Ok(None);
            }
            if err.raw_os_error() == Some(libc::ELOOP) {
                bail!("'{seg}' é um link simbólico e foi recusado");
            }
            if err.raw_os_error() == Some(libc::ENOTDIR) {
                bail!("'{seg}' não é um diretório");
            }
            return Err(err).with_context(|| format!("falha ao abrir '{seg}'"));
        }
        cur = unsafe { OwnedFd::from_raw_fd(fd) };
    }
    Ok(Some(cur))
}

pub fn read_regular_bytes_at(
    dir: BorrowedFd<'_>,
    name: &str,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>> {
    let c_name = CString::new(name)?;
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            c_name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::NotFound {
            return Ok(None);
        }
        if err.raw_os_error() == Some(libc::ELOOP) {
            bail!("'{name}' é um link simbólico e foi recusado");
        }
        return Err(err).with_context(|| format!("falha ao abrir '{name}'"));
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(owned.as_raw_fd(), &mut st) } < 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("falha ao inspecionar '{name}'"));
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        bail!("'{name}' não é um arquivo regular");
    }
    if st.st_size < 0 || st.st_size as usize > max_bytes {
        bail!("'{name}' excede o tamanho máximo permitido ({max_bytes} bytes)");
    }
    let file = File::from(owned);
    let mut buf = Vec::with_capacity(st.st_size as usize);
    file.take((max_bytes + 1) as u64)
        .read_to_end(&mut buf)
        .with_context(|| format!("falha ao ler '{name}'"))?;
    if buf.len() > max_bytes {
        bail!("'{name}' excede o tamanho máximo permitido ({max_bytes} bytes)");
    }
    Ok(Some(buf))
}

pub fn read_regular_file_at(
    dir: BorrowedFd<'_>,
    name: &str,
    max_bytes: usize,
) -> Result<Option<String>> {
    let Some(buf) = read_regular_bytes_at(dir, name, max_bytes)? else {
        return Ok(None);
    };
    let text = String::from_utf8(buf)
        .with_context(|| format!("'{name}' não está codificado em UTF-8 válido"))?;
    Ok(Some(text))
}

/// Returns `true` if `root/<segments>/<name>` exists as a regular file without following symlinks.
pub fn regular_file_exists_nofollow(root: &Path, segments: &[&str], name: &str) -> bool {
    let Ok(Some(dir)) = open_dir_nofollow_from_root(root, segments) else {
        return false;
    };
    let Ok(c_name) = CString::new(name) else {
        return false;
    };
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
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
}

/// Reads regular files matching `ext` from `<root>/.loops/<sub>` without following symlinks.
pub fn read_loops_dir_ext(
    root: &Path,
    sub: &str,
    ext: &str,
    max_bytes: usize,
) -> Vec<(String, PathBuf, String)> {
    let mut out = Vec::new();
    let Ok(Some(dir_fd)) = open_dir_nofollow_from_root(root, &[".loops", sub]) else {
        return out;
    };
    let dir_path = root.join(".loops").join(sub);
    let Ok(entries) = fs::read_dir(&dir_path) else {
        return out;
    };
    for entry in entries.flatten() {
        let fname = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some(ext) {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if let Ok(Some(content)) = read_regular_file_at(dir_fd.as_fd(), &fname, max_bytes) {
            out.push((stem.to_string(), path, content));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Loads `.loops/models.toml` from `primary`, falling back to `<main_repo>/.loops/models.toml`
/// when inside a linked worktree.
pub fn load_project_models_with_fallback(repo_root: &Path) -> Result<Option<ProjectModels>> {
    let roots = LoopsRoots::for_repo(repo_root);
    if let Some(pm) = load_project_models_from_repo(&roots.primary)? {
        return Ok(Some(pm));
    }
    if let Some(fb) = &roots.fallback {
        return load_project_models_from_repo(fb);
    }
    Ok(None)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeDivergence {
    pub rel_path: String,
    pub primary_sha256: String,
    pub fallback_sha256: String,
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn read_loops_rel_bytes(root: &Path, sub: Option<&str>, filename: &str) -> Option<Vec<u8>> {
    let dir_fd = match sub {
        Some(s) => open_dir_nofollow_from_root(root, &[".loops", s]).ok()??,
        None => open_dir_nofollow_from_root(root, &[".loops"]).ok()??,
    };
    read_regular_bytes_at(dir_fd.as_fd(), filename, MAX_DIVERGENCE_FILE_BYTES).ok()?
}

/// Detects files under `.loops/` that exist in both `primary` (worktree) and `fallback`
/// (main repository) with different contents (SHA-256).
pub fn detect_worktree_divergences(
    roots: &LoopsRoots,
    loop_name: &str,
    role_names: &[&str],
) -> Vec<WorktreeDivergence> {
    let Some(fallback) = &roots.fallback else {
        return Vec::new();
    };
    let mut candidates: Vec<(Option<&str>, String, String)> = Vec::new();
    candidates.push((
        Some("loops"),
        format!("{loop_name}.toml"),
        format!(".loops/loops/{loop_name}.toml"),
    ));
    let mut seen_roles = BTreeSet::new();
    for role in role_names {
        if seen_roles.insert(*role) {
            candidates.push((
                Some("roles"),
                format!("{role}.md"),
                format!(".loops/roles/{role}.md"),
            ));
        }
    }
    candidates.push((
        None,
        "models.toml".to_string(),
        ".loops/models.toml".to_string(),
    ));
    candidates.push((
        None,
        "config.toml".to_string(),
        ".loops/config.toml".to_string(),
    ));

    let mut divergences = Vec::new();
    for (sub, filename, rel_path) in candidates {
        let Some(p_bytes) = read_loops_rel_bytes(&roots.primary, sub, &filename) else {
            continue;
        };
        let Some(f_bytes) = read_loops_rel_bytes(fallback, sub, &filename) else {
            continue;
        };
        let p_hash = sha256_hex(&p_bytes);
        let f_hash = sha256_hex(&f_bytes);
        if p_hash != f_hash {
            divergences.push(WorktreeDivergence {
                rel_path,
                primary_sha256: p_hash,
                fallback_sha256: f_hash,
            });
        }
    }
    divergences
}

pub fn format_worktree_divergence_warnings(divergences: &[WorktreeDivergence]) -> Vec<String> {
    divergences
        .iter()
        .map(|d| {
            format!(
                "aviso: '{}' difere entre esta worktree e o repositório principal; a versão da worktree prevaleceu",
                d.rel_path
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tempfile::TempDir;

    fn run_git(dir: &Path, args: &[&str]) {
        let mut cmd = Command::new("git");
        for (k, _) in std::env::vars_os() {
            if let Some(s) = k.to_str() {
                if s.starts_with("GIT_") {
                    cmd.env_remove(&k);
                }
            }
        }
        let status = cmd
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .status()
            .expect("git command should run");
        assert!(
            status.success(),
            "git {:?} failed in {}",
            args,
            dir.display()
        );
    }

    fn init_repo_with_worktree() -> (TempDir, PathBuf, PathBuf) {
        let tmp = TempDir::new().unwrap();
        let main = tmp.path().join("main-repo");
        let wt = tmp.path().join("linked-wt");
        fs::create_dir_all(&main).unwrap();
        run_git(&main, &["init", "-b", "main"]);
        fs::write(main.join("README.md"), "hello\n").unwrap();
        run_git(&main, &["add", "README.md"]);
        run_git(&main, &["commit", "-m", "init"]);
        run_git(
            &main,
            &["worktree", "add", "-b", "wt-branch", wt.to_str().unwrap()],
        );
        (tmp, main, wt)
    }

    #[test]
    fn resolve_common_repo_root_finds_main_repo_with_real_loops_dir() {
        let (_tmp, main, wt) = init_repo_with_worktree();
        // Without .loops in main, fallback is None.
        assert_eq!(resolve_common_repo_root(&wt), None);
        // With real .loops dir in main, fallback resolves to canonical main.
        fs::create_dir_all(main.join(".loops/loops")).unwrap();
        let resolved = resolve_common_repo_root(&wt);
        assert_eq!(resolved, Some(fs::canonicalize(&main).unwrap()));
        // On main itself, fallback is always None.
        assert_eq!(resolve_common_repo_root(&main), None);
    }

    #[test]
    fn resolve_common_repo_root_ignores_symlinked_loops_dir() {
        let (tmp, main, wt) = init_repo_with_worktree();
        let outside = tmp.path().join("outside-loops");
        fs::create_dir_all(&outside).unwrap();
        symlink(&outside, main.join(".loops")).unwrap();
        assert_eq!(resolve_common_repo_root(&wt), None);
    }

    #[test]
    fn detect_worktree_divergences_flags_only_changed_overlapping_files() {
        let (_tmp, main, wt) = init_repo_with_worktree();
        fs::create_dir_all(main.join(".loops/loops")).unwrap();
        fs::create_dir_all(main.join(".loops/roles")).unwrap();
        fs::create_dir_all(wt.join(".loops/loops")).unwrap();
        fs::create_dir_all(wt.join(".loops/roles")).unwrap();

        // Identical loop -> no divergence
        fs::write(main.join(".loops/loops/custom.toml"), "same = true\n").unwrap();
        fs::write(wt.join(".loops/loops/custom.toml"), "same = true\n").unwrap();

        // Different role -> divergence
        fs::write(main.join(".loops/roles/worker.md"), "# main worker\n").unwrap();
        fs::write(wt.join(".loops/roles/worker.md"), "# wt worker\n").unwrap();

        // Only in main -> no divergence
        fs::write(main.join(".loops/models.toml"), "[defaults]\n").unwrap();

        // Different config -> divergence
        fs::write(
            main.join(".loops/config.toml"),
            "dirty_tree_policy = \"strict\"\n",
        )
        .unwrap();
        fs::write(
            wt.join(".loops/config.toml"),
            "dirty_tree_policy = \"from_head\"\n",
        )
        .unwrap();

        let roots = LoopsRoots::for_repo(&wt);
        let divs = detect_worktree_divergences(&roots, "custom", &["worker", "worker"]);
        let paths: Vec<&str> = divs.iter().map(|d| d.rel_path.as_str()).collect();
        assert_eq!(paths, vec![".loops/roles/worker.md", ".loops/config.toml"]);

        let warnings = format_worktree_divergence_warnings(&divs);
        assert_eq!(warnings.len(), 2);
        assert!(warnings[0].contains(".loops/roles/worker.md"));
        assert!(warnings[0].contains("worktree prevaleceu"));
    }
}
