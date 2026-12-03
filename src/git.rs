use crate::model::{sanitize_terminal_text, RemoteRepo, WorkspaceInfo};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Resolves `.git` directory or linked worktree `gitdir:` + `commondir` metadata directly from disk.
pub fn resolve_git_workspace(cwd_str: &str) -> WorkspaceInfo {
    let clean_cwd = sanitize_terminal_text(cwd_str);
    let mut info = WorkspaceInfo {
        cwd: clean_cwd.clone(),
        ..Default::default()
    };

    let start = Path::new(&clean_cwd);
    if !start.exists() {
        return info;
    }

    let mut cur = Some(start);
    let mut found_worktree: Option<(PathBuf, PathBuf, PathBuf)> = None;

    while let Some(dir) = cur {
        let dot_git = dir.join(".git");
        if dot_git.is_dir() {
            found_worktree = Some((dir.to_path_buf(), dot_git.clone(), dot_git));
            break;
        } else if dot_git.is_file() {
            if let Ok(content) = fs::read_to_string(&dot_git) {
                if let Some(rest) = content.trim().strip_prefix("gitdir:") {
                    let raw_gitdir = Path::new(rest.trim());
                    let gitdir = if raw_gitdir.is_absolute() {
                        raw_gitdir.to_path_buf()
                    } else {
                        dir.join(raw_gitdir)
                    };
                    let gitdir = fs::canonicalize(&gitdir).unwrap_or(gitdir);
                    let commondir = resolve_commondir(&gitdir);
                    found_worktree = Some((dir.to_path_buf(), gitdir, commondir));
                    break;
                }
            }
        }
        cur = dir.parent();
    }

    let Some((worktree_root, gitdir, commondir)) = found_worktree else {
        return info;
    };

    let repo_root = commondir
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| worktree_root.clone());

    info.worktree_path = Some(worktree_root.to_string_lossy().to_string());
    info.repo_root = Some(repo_root.to_string_lossy().to_string());

    // Read <gitdir>/HEAD
    let head_path = gitdir.join("HEAD");
    if let Ok(head_raw) = fs::read_to_string(&head_path) {
        let head_trimmed = head_raw.trim();
        if let Some(ref_rel) = head_trimmed.strip_prefix("ref:") {
            let ref_name = ref_rel.trim();
            if let Some(branch) = ref_name.strip_prefix("refs/heads/") {
                info.git_branch = Some(sanitize_terminal_text(branch));
            } else {
                info.git_branch = Some(sanitize_terminal_text(ref_name));
            }
            info.git_head_sha = resolve_ref_sha(&gitdir, &commondir, ref_name);
        } else if head_trimmed.len() >= 7 && head_trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
            info.git_head_sha = Some(head_trimmed.to_string());
        }
    }

    // Read <commondir>/config for remote URLs
    let config_path = commondir.join("config");
    if let Ok(cfg_raw) = fs::read_to_string(&config_path) {
        info.remote_repo = parse_git_config_remote(&cfg_raw);
    }

    info
}

/// Resolves the actual `<gitdir>/HEAD` path for a working directory.
pub fn resolve_git_head_file(cwd_str: &str) -> Option<PathBuf> {
    let mut cur = Some(Path::new(cwd_str));
    while let Some(dir) = cur {
        let dot_git = dir.join(".git");
        if dot_git.is_dir() {
            return Some(dot_git.join("HEAD"));
        } else if dot_git.is_file() {
            if let Ok(content) = fs::read_to_string(&dot_git) {
                if let Some(rest) = content.trim().strip_prefix("gitdir:") {
                    let raw = Path::new(rest.trim());
                    let gitdir = if raw.is_absolute() {
                        raw.to_path_buf()
                    } else {
                        dir.join(raw)
                    };
                    return Some(gitdir.join("HEAD"));
                }
            }
        }
        cur = dir.parent();
    }
    None
}

fn resolve_commondir(gitdir: &Path) -> PathBuf {
    let commondir_file = gitdir.join("commondir");
    if let Ok(raw) = fs::read_to_string(&commondir_file) {
        let rel = raw.trim();
        if !rel.is_empty() {
            let candidate = if Path::new(rel).is_absolute() {
                PathBuf::from(rel)
            } else {
                gitdir.join(rel)
            };
            return fs::canonicalize(&candidate).unwrap_or(candidate);
        }
    }
    gitdir.to_path_buf()
}

fn resolve_ref_sha(gitdir: &Path, commondir: &Path, ref_name: &str) -> Option<String> {
    for base in [gitdir, commondir] {
        let direct = base.join(ref_name);
        if let Ok(sha) = fs::read_to_string(&direct) {
            let s = sha.trim();
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
    }
    let packed = commondir.join("packed-refs");
    if let Ok(content) = fs::read_to_string(&packed) {
        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with('^') {
                continue;
            }
            let mut parts = line.split_whitespace();
            if let (Some(sha), Some(rname)) = (parts.next(), parts.next()) {
                if rname == ref_name {
                    return Some(sha.to_string());
                }
            }
        }
    }
    None
}

pub fn parse_git_config_remote(config_text: &str) -> Option<RemoteRepo> {
    let mut remotes: BTreeMap<String, String> = BTreeMap::new();
    let mut current_remote: Option<String> = None;

    for raw_line in config_text.lines() {
        let line = raw_line.trim();
        if line.starts_with('[') && line.ends_with(']') {
            current_remote = None;
            let inner = &line[1..line.len() - 1];
            if let Some(rest) = inner.strip_prefix("remote ") {
                let name = rest.trim().trim_matches('"');
                if !name.is_empty() {
                    current_remote = Some(name.to_string());
                }
            }
        } else if let Some(rem_name) = &current_remote {
            if let Some((k, v)) = line.split_once('=') {
                if k.trim().eq_ignore_ascii_case("url") {
                    remotes.insert(rem_name.clone(), v.trim().to_string());
                }
            }
        }
    }

    let chosen_url = remotes
        .get("origin")
        .or_else(|| remotes.get("upstream"))
        .or_else(|| remotes.values().next())?;

    normalize_remote_url(chosen_url)
}

pub fn normalize_remote_url(raw_url: &str) -> Option<RemoteRepo> {
    let trimmed = raw_url.trim().trim_end_matches('/');
    let without_git = trimmed.strip_suffix(".git").unwrap_or(trimmed);

    // Handle SCP-like SSH: git@github.com:owner/repo
    if let Some(after_at) = without_git.strip_prefix("git@") {
        if let Some((host, path)) = after_at.split_once(':') {
            return split_host_owner_repo(host, path);
        }
    }

    // Handle scheme URLs: https://github.com/owner/repo or ssh://git@gitlab.com/group/sub/repo
    if let Some((_, after_scheme)) = without_git.split_once("://") {
        let host_and_path = after_scheme
            .split_once('@')
            .map(|(_, hp)| hp)
            .unwrap_or(after_scheme);
        if let Some((host_port, path)) = host_and_path.split_once('/') {
            let host = host_port.split(':').next().unwrap_or(host_port);
            return split_host_owner_repo(host, path);
        }
    }

    None
}

fn split_host_owner_repo(host: &str, path: &str) -> Option<RemoteRepo> {
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() < 2 {
        return None;
    }
    let repo = parts.last()?.to_string();
    let owner = parts[..parts.len() - 1].join("/");
    Some(RemoteRepo {
        host: host.to_ascii_lowercase(),
        owner,
        repo,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_remote_urls_ssh_and_https() {
        let ssh = normalize_remote_url("git@github.com:Earendil-Works/cockpit.git").unwrap();
        assert_eq!(ssh.host, "github.com");
        assert_eq!(ssh.owner, "Earendil-Works");
        assert_eq!(ssh.repo, "cockpit");

        let https = normalize_remote_url("https://gitlab.com/org/sub/service.git/").unwrap();
        assert_eq!(https.host, "gitlab.com");
        assert_eq!(https.owner, "org/sub");
        assert_eq!(https.repo, "service");
    }

    #[test]
    fn test_resolve_git_workspace_supports_linked_worktree_commondir() {
        let tmp = tempfile::tempdir().unwrap();
        let main_repo = tmp.path().join("main-repo");
        let main_git = main_repo.join(".git");
        let wt_gitdir = main_git.join("worktrees/wt-1");
        let wt_dir = tmp.path().join("wt-1");

        fs::create_dir_all(&wt_gitdir).unwrap();
        fs::create_dir_all(&wt_dir).unwrap();

        fs::write(
            main_git.join("config"),
            "[remote \"origin\"]\n\turl = git@github.com:acme/platform.git\n",
        )
        .unwrap();
        fs::write(
            main_git.join("packed-refs"),
            "# pack-refs with: peeled fully-peeled sorted\n0123456789abcdef0123456789abcdef01234567 refs/heads/feat/CORE-101-login\n",
        )
        .unwrap();

        fs::write(
            wt_dir.join(".git"),
            format!("gitdir: {}\n", wt_gitdir.display()),
        )
        .unwrap();
        fs::write(wt_gitdir.join("commondir"), "../..\n").unwrap();
        fs::write(
            wt_gitdir.join("HEAD"),
            "ref: refs/heads/feat/CORE-101-login\n",
        )
        .unwrap();

        let ws = resolve_git_workspace(wt_dir.to_str().unwrap());
        assert_eq!(ws.git_branch.as_deref(), Some("feat/CORE-101-login"));
        assert_eq!(
            ws.git_head_sha.as_deref(),
            Some("0123456789abcdef0123456789abcdef01234567")
        );
        let rem = ws.remote_repo.unwrap();
        assert_eq!(rem.host, "github.com");
        assert_eq!(rem.owner, "acme");
        assert_eq!(rem.repo, "platform");
    }
}
