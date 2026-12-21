use crate::orch::store::OrchStore;
use crate::tickets::{TicketRecord, TicketStatus, TicketSyncAction, TicketSyncReport};
use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedTicketFrontmatter {
    pub id: Option<String>,
    pub title: Option<String>,
    pub status: Option<TicketStatus>,
    pub blocked_by: Vec<String>,
    pub files: Vec<String>,
    pub workflow: Option<String>,
    pub gate_cmds: Vec<String>,
    pub domain: Vec<String>,
    pub run_id: Option<String>,
    pub priority: Option<String>,
    pub expected_build_secs: Option<u64>,
    /// `kind: integration` marks the final ticket of a campaign DAG.
    pub kind: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedTicketMarkdown {
    pub frontmatter: ParsedTicketFrontmatter,
    pub body: String,
    pub content_hash: String,
}

pub fn sha256_hex(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn strip_unquoted_comment(s: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (idx, ch) in s.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double && ch == '\\' {
            escaped = true;
            continue;
        }
        if !in_single && ch == '"' {
            in_double = !in_double;
        } else if !in_double && ch == '\'' {
            in_single = !in_single;
        } else if !in_single && !in_double && ch == '#' {
            // Only treat '#' as comment if at start or preceded by whitespace
            if idx == 0 || s[..idx].ends_with(char::is_whitespace) {
                return s[..idx].trim_end();
            }
        }
    }
    s.trim_end()
}

fn unquote_yaml_scalar(raw: &str) -> Option<String> {
    let trimmed = strip_unquoted_comment(raw).trim();
    if trimmed.is_empty() || trimmed == "~" || trimmed == "null" {
        return None;
    }
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        let inner = &trimmed[1..trimmed.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('r') => out.push('\r'),
                    Some('\\') => out.push('\\'),
                    Some('"') => out.push('"'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(c);
            }
        }
        return Some(out);
    }
    if trimmed.len() >= 2 && trimmed.starts_with('\'') && trimmed.ends_with('\'') {
        let inner = &trimmed[1..trimmed.len() - 1];
        return Some(inner.replace("''", "'"));
    }
    Some(trimmed.to_string())
}

fn parse_inline_yaml_list(raw: &str) -> Result<Vec<String>> {
    let stripped = strip_unquoted_comment(raw).trim();
    let Some(rest) = stripped.strip_prefix('[') else {
        bail!("expected '[' at start of inline list: {raw}");
    };
    let Some(inner) = rest.strip_suffix(']') else {
        bail!("unclosed inline YAML list: {raw}");
    };
    let inner = inner.trim();
    if inner.is_empty() {
        return Ok(Vec::new());
    }

    let mut items = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    for ch in inner.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
            continue;
        }
        if in_double && ch == '\\' {
            cur.push(ch);
            escaped = true;
            continue;
        }
        if !in_single && ch == '"' {
            in_double = !in_double;
            cur.push(ch);
        } else if !in_double && ch == '\'' {
            in_single = !in_single;
            cur.push(ch);
        } else if !in_single && !in_double && ch == ',' {
            if let Some(val) = unquote_yaml_scalar(&cur) {
                items.push(val);
            }
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    if in_single || in_double {
        bail!("unterminated quote in inline YAML list: {raw}");
    }
    if let Some(val) = unquote_yaml_scalar(&cur) {
        items.push(val);
    }
    Ok(items)
}

pub fn parse_duration_secs(raw: &str) -> Result<u64> {
    let secs = crate::loops::config::parse_duration_secs(raw)?;
    if secs == 0 || secs > crate::loops::workflow::MAX_TIMEOUT_SECS {
        anyhow::bail!(
            "'expected_build' deve estar entre 1 e {} segundos (recebido {secs})",
            crate::loops::workflow::MAX_TIMEOUT_SECS
        );
    }
    Ok(secs)
}

fn split_frontmatter(raw: &str) -> Result<(&str, &str)> {
    let normalized = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let mut offset = 0usize;
    let mut lines = normalized.split_inclusive('\n');
    let Some(first) = lines.next() else {
        bail!("empty markdown file; missing YAML frontmatter");
    };
    if first.trim() != "---" {
        bail!("missing opening '---' YAML frontmatter delimiter");
    }
    offset += first.len();

    let fm_start = offset;
    for line in lines {
        if line.trim() == "---" {
            let fm_end = offset;
            let body_start = offset + line.len();
            return Ok((&normalized[fm_start..fm_end], &normalized[body_start..]));
        }
        offset += line.len();
    }
    bail!("missing closing '---' YAML frontmatter delimiter");
}

/// True when the markdown frontmatter declares `kind: context`, i.e. the file is
/// shared feature context rather than a ticket to be indexed.
pub fn declares_shared_context(raw: &str) -> bool {
    let Ok((fm_text, _)) = split_frontmatter(raw) else {
        return false;
    };
    for raw_line in fm_text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((key, value)) = trimmed.split_once(':') else {
            continue;
        };
        if key.trim() == "kind"
            && unquote_yaml_scalar(value).is_some_and(|kind| kind.eq_ignore_ascii_case("context"))
        {
            return true;
        }
    }
    false
}

pub fn parse_ticket_markdown(raw: &str) -> Result<ParsedTicketMarkdown> {
    let (fm_text, body_text) = split_frontmatter(raw)?;
    let mut fm = ParsedTicketFrontmatter::default();
    let mut current_list_key: Option<String> = None;

    for raw_line in fm_text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(item_raw) = trimmed.strip_prefix('-') {
            if item_raw.is_empty() || item_raw.starts_with(char::is_whitespace) {
                if let Some(key) = current_list_key.as_deref() {
                    if let Some(val) = unquote_yaml_scalar(item_raw.trim()) {
                        match key {
                            "blocked_by" | "depends_on" => fm.blocked_by.push(val),
                            "files" | "owns" => fm.files.push(val),
                            "gate_cmds" => fm.gate_cmds.push(val),
                            "domain" => fm.domain.push(val),
                            _ => {}
                        }
                    }
                }
                continue;
            }
        }

        current_list_key = None;
        let Some((key_raw, val_raw)) = trimmed.split_once(':') else {
            continue;
        };
        let key = key_raw.trim();
        let val_trimmed = strip_unquoted_comment(val_raw).trim();

        if val_trimmed.is_empty()
            && matches!(
                key,
                "blocked_by" | "depends_on" | "files" | "owns" | "gate_cmds" | "domain"
            )
        {
            current_list_key = Some(key.to_string());
            continue;
        }

        match key {
            "id" => fm.id = unquote_yaml_scalar(val_raw),
            "title" => fm.title = unquote_yaml_scalar(val_raw),
            "status" => {
                if let Some(s) = unquote_yaml_scalar(val_raw) {
                    fm.status = Some(TicketStatus::from_str(&s)?);
                }
            }
            "workflow" | "loop" | "loop_profile" => fm.workflow = unquote_yaml_scalar(val_raw),
            "run_id" => fm.run_id = unquote_yaml_scalar(val_raw),
            "priority" => fm.priority = unquote_yaml_scalar(val_raw),
            "kind" => fm.kind = unquote_yaml_scalar(val_raw),
            "expected_build" => {
                if let Some(s) = unquote_yaml_scalar(val_raw) {
                    fm.expected_build_secs = Some(parse_duration_secs(&s)?);
                }
            }
            "blocked_by" | "depends_on" => {
                if val_trimmed.starts_with('[') {
                    fm.blocked_by.extend(parse_inline_yaml_list(val_raw)?);
                } else if let Some(single) = unquote_yaml_scalar(val_raw) {
                    fm.blocked_by.push(single);
                }
            }
            "files" | "owns" => {
                if val_trimmed.starts_with('[') {
                    fm.files.extend(parse_inline_yaml_list(val_raw)?);
                } else if let Some(single) = unquote_yaml_scalar(val_raw) {
                    fm.files.push(single);
                }
            }
            "gate_cmds" => {
                if val_trimmed.starts_with('[') {
                    fm.gate_cmds = parse_inline_yaml_list(val_raw)?;
                } else if let Some(single) = unquote_yaml_scalar(val_raw) {
                    fm.gate_cmds.push(single);
                }
            }
            "domain" => {
                if val_trimmed.starts_with('[') {
                    fm.domain.extend(parse_inline_yaml_list(val_raw)?);
                } else if let Some(single) = unquote_yaml_scalar(val_raw) {
                    fm.domain.push(single);
                }
            }
            _ => {}
        }
    }

    Ok(ParsedTicketMarkdown {
        frontmatter: fm,
        body: body_text.trim_start_matches(['\r', '\n']).to_string(),
        content_hash: sha256_hex(raw),
    })
}

pub fn resolve_ticket_id_and_deps(
    feature: Option<&str>,
    raw_id: Option<&str>,
    file_stem: &str,
    raw_deps: &[String],
) -> (String, Vec<String>) {
    let base_id = raw_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(file_stem);

    match feature.map(str::trim).filter(|f| !f.is_empty()) {
        Some(f) => {
            let id = if base_id.contains('/') {
                base_id.to_string()
            } else {
                format!("{f}/{base_id}")
            };
            let mut seen = BTreeSet::new();
            let mut deps = Vec::new();
            for dep in raw_deps {
                let dep_trim = dep.trim();
                if dep_trim.is_empty() {
                    continue;
                }
                let resolved = if dep_trim.contains('/') {
                    dep_trim.to_string()
                } else {
                    format!("{f}/{dep_trim}")
                };
                if seen.insert(resolved.clone()) {
                    deps.push(resolved);
                }
            }
            (id, deps)
        }
        None => {
            let mut seen = BTreeSet::new();
            let mut deps = Vec::new();
            for dep in raw_deps {
                let dep_trim = dep.trim();
                if !dep_trim.is_empty() && seen.insert(dep_trim.to_string()) {
                    deps.push(dep_trim.to_string());
                }
            }
            (base_id.to_string(), deps)
        }
    }
}

fn collect_feature_markdown_files(base_dir: &Path, out: &mut Vec<(Option<String>, PathBuf)>) {
    let Ok(entries) = fs::read_dir(base_dir) else {
        return;
    };
    let mut subdirs: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                subdirs.push((name.to_string(), path));
            }
        }
    }
    subdirs.sort_by(|a, b| a.0.cmp(&b.0));

    for (feature, dir) in subdirs {
        let Ok(files) = fs::read_dir(&dir) else {
            continue;
        };
        let mut md_files: Vec<PathBuf> = files
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension().and_then(|e| e.to_str()) == Some("md")
                    // `_common.md` and other underscore-prefixed files are shared context,
                    // not tickets: never parse or index them.
                    && p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| !n.starts_with('_'))
            })
            .collect();
        md_files.sort();
        for f in md_files {
            out.push((Some(feature.clone()), f));
        }
    }
}

fn collect_legacy_ticket_files(tickets_dir: &Path, out: &mut Vec<(Option<String>, PathBuf)>) {
    let Ok(entries) = fs::read_dir(tickets_dir) else {
        return;
    };
    let mut md_files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension().and_then(|e| e.to_str()) == Some("md")
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("T-"))
        })
        .collect();
    md_files.sort();
    for f in md_files {
        out.push((None, f));
    }
}

pub fn sync_repo_tickets(
    store: &OrchStore,
    repo_root: &Path,
    now_ms: i64,
) -> Result<TicketSyncReport> {
    let canon_root = fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let repo_root_str = canon_root.to_string_lossy().to_string();

    let mut discovered: Vec<(Option<String>, PathBuf)> = Vec::new();
    collect_feature_markdown_files(&canon_root.join(".loops/tickets"), &mut discovered);
    collect_feature_markdown_files(&canon_root.join(".tickets"), &mut discovered);
    collect_legacy_ticket_files(&canon_root.join("tickets"), &mut discovered);

    let mut report = TicketSyncReport::default();
    let mut seen_ids = BTreeSet::new();

    for (feature_opt, file_path) in discovered {
        let raw = match fs::read_to_string(&file_path) {
            Ok(s) => s,
            Err(err) => {
                report
                    .warnings
                    .push(format!("failed reading {}: {}", file_path.display(), err));
                continue;
            }
        };
        // Files explicitly marked as shared context (`kind: context`) are not tickets,
        // even when other frontmatter keys would fail ticket parsing.
        if declares_shared_context(&raw) {
            continue;
        }
        let parsed = match parse_ticket_markdown(&raw) {
            Ok(p) => p,
            Err(err) => {
                report
                    .warnings
                    .push(format!("failed parsing {}: {}", file_path.display(), err));
                continue;
            }
        };
        let file_stem = file_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("ticket");
        let (id, blocked_by) = resolve_ticket_id_and_deps(
            feature_opt.as_deref(),
            parsed.frontmatter.id.as_deref(),
            file_stem,
            &parsed.frontmatter.blocked_by,
        );
        if !seen_ids.insert(id.clone()) {
            report.warnings.push(format!(
                "duplicate ticket id '{}' at {}; skipping",
                id,
                file_path.display()
            ));
            continue;
        }

        let canon_file = fs::canonicalize(&file_path).unwrap_or_else(|_| file_path.clone());
        let record = TicketRecord {
            id: id.clone(),
            repo_root: repo_root_str.clone(),
            feature: feature_opt.unwrap_or_default(),
            title: parsed
                .frontmatter
                .title
                .unwrap_or_else(|| file_stem.to_string()),
            status: parsed.frontmatter.status.unwrap_or(TicketStatus::Ready),
            blocked_by,
            files: parsed.frontmatter.files,
            workflow: parsed.frontmatter.workflow,
            gate_cmds: parsed.frontmatter.gate_cmds,
            domain: parsed.frontmatter.domain,
            priority: parsed
                .frontmatter
                .priority
                .filter(|p| !p.trim().is_empty())
                .unwrap_or_else(|| "normal".to_string()),
            source_path: Some(canon_file.to_string_lossy().to_string()),
            content_hash: Some(parsed.content_hash),
            briefing_md: parsed.body,
            active_loop_run_id: parsed.frontmatter.run_id,
            last_cycle: None,
            last_stage: None,
            last_verdict: None,
            summary_md: None,
            worktree_path: None,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        };

        match store.upsert_ticket_from_sync(&record)? {
            TicketSyncAction::Created => report.created += 1,
            TicketSyncAction::Updated => report.updated += 1,
            TicketSyncAction::Unchanged => report.unchanged += 1,
        }
    }

    Ok(report)
}

/// Field-level changes applied to a ticket file in place. Only the keys that
/// are `Some` are touched; unknown frontmatter keys, comments and (unless
/// `body` is set) the body are preserved verbatim.
#[derive(Debug, Clone, Default)]
pub struct TicketFilePatch {
    pub title: Option<String>,
    pub status: Option<TicketStatus>,
    pub run_id: Option<String>,
    /// Dependencies exactly as they should be written (feature-local ids).
    pub blocked_by: Option<Vec<String>>,
    pub files: Option<Vec<String>>,
    pub workflow: Option<Option<String>>,
    pub gate_cmds: Option<Vec<String>>,
    pub domain: Option<Vec<String>>,
    pub priority: Option<String>,
    pub body: Option<String>,
}

/// Dependency id as written in a ticket file: local when inside `feature`.
pub fn local_dependency_id(feature: &str, dep: &str) -> String {
    if !feature.is_empty() {
        if let Some(rest) = dep.strip_prefix(&format!("{feature}/")) {
            return rest.to_string();
        }
    }
    dep.to_string()
}

fn frontmatter_close_index(lines: &[String]) -> Option<usize> {
    lines
        .iter()
        .enumerate()
        .skip(1)
        .find_map(|(idx, l)| (l.trim() == "---").then_some(idx))
}

pub fn update_ticket_frontmatter_file(
    path: &Path,
    new_status: Option<TicketStatus>,
    new_run_id: Option<&str>,
) -> Result<()> {
    if new_status.is_none() && new_run_id.is_none() {
        return Ok(());
    }
    patch_ticket_file(
        path,
        &TicketFilePatch {
            status: new_status,
            run_id: new_run_id.map(str::to_string),
            ..Default::default()
        },
    )
}

/// Writes a ticket status into its markdown frontmatter without touching other keys or the body.
/// Campaigns use this after a successful auto-merge so the repository remains the source of truth.
pub fn mark_ticket_status_file(path: &Path, status: TicketStatus) -> Result<()> {
    update_ticket_frontmatter_file(path, Some(status), None)
}

pub fn patch_ticket_file(path: &Path, patch: &TicketFilePatch) -> Result<()> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("failed reading ticket file {}", path.display()))?;
    let line_ending = if raw.contains("\r\n") { "\r\n" } else { "\n" };
    let mut lines: Vec<String> = raw.lines().map(ToString::to_string).collect();
    if lines.first().map(|l| l.trim()) != Some("---") {
        bail!("missing opening '---' in {}", path.display());
    }
    if frontmatter_close_index(&lines).is_none() {
        bail!("missing closing '---' in {}", path.display());
    }

    let list = |items: &Vec<String>| format_yaml_inline_list(items);
    let edits: Vec<(&[&str], String)> = [
        patch
            .title
            .as_ref()
            .map(|v| (&["title"][..], format_yaml_scalar(v))),
        patch
            .status
            .map(|s| (&["status"][..], s.as_str().to_string())),
        patch
            .blocked_by
            .as_ref()
            .map(|v| (&["blocked_by", "depends_on"][..], list(v))),
        patch
            .files
            .as_ref()
            .map(|v| (&["files", "owns"][..], list(v))),
        patch.workflow.as_ref().map(|v| {
            (
                &["loop", "workflow", "loop_profile"][..],
                v.as_deref().map(format_yaml_scalar).unwrap_or_default(),
            )
        }),
        patch
            .gate_cmds
            .as_ref()
            .map(|v| (&["gate_cmds"][..], list(v))),
        patch.domain.as_ref().map(|v| (&["domain"][..], list(v))),
        patch
            .priority
            .as_ref()
            .map(|v| (&["priority"][..], format_yaml_scalar(v))),
        patch
            .run_id
            .as_ref()
            .map(|v| (&["run_id"][..], format_yaml_scalar(v))),
    ]
    .into_iter()
    .flatten()
    .collect();

    for (keys, value) in edits {
        let close = frontmatter_close_index(&lines).unwrap_or(lines.len());
        let found = (1..close).find(|&i| {
            let l = &lines[i];
            !l.starts_with(char::is_whitespace)
                && l.split_once(':')
                    .is_some_and(|(k, _)| keys.contains(&k.trim()))
        });
        let render = |key: &str, comment: &str| {
            if value.is_empty() {
                format!("{key}:{comment}")
            } else {
                format!("{key}: {value}{comment}")
            }
        };
        match found {
            Some(i) => {
                let key = lines[i]
                    .split_once(':')
                    .map(|(k, _)| k.trim().to_string())
                    .unwrap_or_default();
                lines[i] = render(&key, &split_inline_comment(&lines[i]));
                // Drop block-style continuation lines of the replaced value.
                let mut end = i + 1;
                while end < close
                    && (lines[end].starts_with(char::is_whitespace)
                        || lines[end].trim_start().starts_with('-'))
                {
                    end += 1;
                }
                lines.drain(i + 1..end);
            }
            None => lines.insert(close, render(keys[0], "")),
        }
    }

    if let Some(body) = &patch.body {
        let close = frontmatter_close_index(&lines).unwrap_or(lines.len() - 1);
        let blank = lines[close + 1..]
            .iter()
            .take_while(|l| l.trim().is_empty())
            .count();
        lines.truncate(close + 1 + blank);
        lines.extend(body.trim_end().lines().map(ToString::to_string));
    }

    let mut out = lines.join(line_ending);
    if raw.ends_with('\n') || patch.body.is_some() {
        out.push_str(line_ending);
    }

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let tmp_path = parent.join(format!(
        ".{}.tmp.{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("ticket"),
        std::process::id()
    ));
    fs::write(&tmp_path, out.as_bytes())
        .with_context(|| format!("failed writing temp ticket file {}", tmp_path.display()))?;
    fs::rename(&tmp_path, path)
        .with_context(|| format!("failed replacing ticket file {}", path.display()))?;
    Ok(())
}

fn split_inline_comment(line: &str) -> String {
    let val_part = line.split_once(':').map(|(_, v)| v).unwrap_or("");
    let stripped = strip_unquoted_comment(val_part);
    if stripped.len() < val_part.len() {
        let comment = val_part[stripped.len()..].trim_end();
        if !comment.is_empty() {
            return format!("  {}", comment.trim_start());
        }
    }
    String::new()
}

fn format_yaml_scalar(s: &str) -> String {
    if s.is_empty()
        || s.contains(':')
        || s.contains('#')
        || s.contains('"')
        || s.contains('\'')
        || s.starts_with(' ')
        || s.ends_with(' ')
        || s.chars().all(|c| c.is_ascii_digit())
    {
        let escaped = s.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{escaped}\"")
    } else {
        s.to_string()
    }
}

fn format_yaml_inline_list(items: &[String]) -> String {
    let formatted: Vec<String> = items.iter().map(|s| format_yaml_scalar(s)).collect();
    format!("[{}]", formatted.join(", "))
}

pub fn render_loop_ticket_markdown(ticket: &TicketRecord) -> String {
    let local_id = ticket
        .id
        .rsplit_once('/')
        .map(|(_, local)| local)
        .unwrap_or(ticket.id.as_str());
    let local_deps: Vec<String> = ticket
        .blocked_by
        .iter()
        .map(|dep| {
            if !ticket.feature.is_empty() {
                let prefix = format!("{}/", ticket.feature);
                if let Some(rest) = dep.strip_prefix(&prefix) {
                    return rest.to_string();
                }
            }
            dep.clone()
        })
        .collect();

    let mut out = String::new();
    out.push_str("---\n");
    out.push_str(&format!("id: {}\n", format_yaml_scalar(local_id)));
    out.push_str(&format!("title: {}\n", format_yaml_scalar(&ticket.title)));
    out.push_str(&format!("status: {}\n", ticket.status.as_str()));
    out.push_str(&format!(
        "blocked_by: {}\n",
        format_yaml_inline_list(&local_deps)
    ));
    out.push_str(&format!(
        "files: {}\n",
        format_yaml_inline_list(&ticket.files)
    ));
    match &ticket.workflow {
        Some(wf) if !wf.is_empty() => out.push_str(&format!("loop: {}\n", format_yaml_scalar(wf))),
        _ => out.push_str("loop:\n"),
    }
    out.push_str(&format!(
        "gate_cmds: {}\n",
        format_yaml_inline_list(&ticket.gate_cmds)
    ));
    if !ticket.domain.is_empty() {
        out.push_str(&format!(
            "domain: {}\n",
            format_yaml_inline_list(&ticket.domain)
        ));
    }
    match &ticket.active_loop_run_id {
        Some(run_id) if !run_id.is_empty() => {
            out.push_str(&format!("run_id: {}\n", format_yaml_scalar(run_id)))
        }
        _ => out.push_str("run_id:\n"),
    }
    out.push_str("---\n");
    if ticket.briefing_md.trim().is_empty() {
        out.push_str("## Goal\n");
        out.push_str(&ticket.title);
        out.push_str("\n\n## Acceptance criteria\n- [ ] Verified\n");
    } else {
        out.push_str(ticket.briefing_md.trim_end());
        out.push('\n');
    }
    out
}

fn slugify(s: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() {
        "ticket".to_string()
    } else {
        trimmed.chars().take(48).collect()
    }
}

pub fn materialize_ticket_file(repo_root: &Path, ticket: &TicketRecord) -> Result<PathBuf> {
    let feature = if ticket.feature.trim().is_empty() {
        "general"
    } else {
        ticket.feature.trim()
    };
    let local_id = ticket
        .id
        .rsplit_once('/')
        .map(|(_, local)| local)
        .unwrap_or(ticket.id.as_str());
    let dir = repo_root.join(".loops/tickets").join(feature);
    fs::create_dir_all(&dir)
        .with_context(|| format!("failed creating ticket directory {}", dir.display()))?;
    let filename = format!("{}-{}.md", slugify(local_id), slugify(&ticket.title));
    let path = dir.join(filename);
    let rendered = render_loop_ticket_markdown(ticket);
    fs::write(&path, rendered.as_bytes())
        .with_context(|| format!("failed writing ticket markdown {}", path.display()))?;
    Ok(fs::canonicalize(&path).unwrap_or(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_canonical_loop_ticket_with_gate_cmds_and_comments() {
        let raw = r#"---
id: "01"
title: Add header component
status: ready          # ready | running | merged | failed
blocked_by: []
files: [src/ui/header.rs, tests/header_test.rs]
workflow: implement-gate-review
gate_cmds: ["cargo test --test header_test -- --nocapture", "cargo clippy --tests"]
run_id:
---
## Goal
Build the header component.
"#;
        let parsed = parse_ticket_markdown(raw).unwrap();
        assert_eq!(parsed.frontmatter.id.as_deref(), Some("01"));
        assert_eq!(
            parsed.frontmatter.title.as_deref(),
            Some("Add header component")
        );
        assert_eq!(parsed.frontmatter.status, Some(TicketStatus::Ready));
        assert!(parsed.frontmatter.blocked_by.is_empty());
        assert_eq!(
            parsed.frontmatter.files,
            vec!["src/ui/header.rs", "tests/header_test.rs"]
        );
        assert_eq!(
            parsed.frontmatter.workflow.as_deref(),
            Some("implement-gate-review")
        );
        assert_eq!(
            parsed.frontmatter.gate_cmds,
            vec![
                "cargo test --test header_test -- --nocapture",
                "cargo clippy --tests"
            ]
        );
        assert_eq!(parsed.frontmatter.run_id, None);
        assert!(parsed.body.starts_with("## Goal"));
    }

    #[test]
    fn parses_legacy_local_ticket_with_depends_on_and_block_lists() {
        let raw = r#"---
id: T-042
title: Legacy task
status: blocked
depends_on:
  - T-040
  - T-041
files:
  - src/main.rs
---
Body here.
"#;
        let parsed = parse_ticket_markdown(raw).unwrap();
        assert_eq!(parsed.frontmatter.id.as_deref(), Some("T-042"));
        assert_eq!(parsed.frontmatter.status, Some(TicketStatus::NeedsDecision));
        assert_eq!(parsed.frontmatter.blocked_by, vec!["T-040", "T-041"]);
        assert_eq!(parsed.frontmatter.files, vec!["src/main.rs"]);
        assert_eq!(parsed.body, "Body here.\n");
    }

    #[test]
    fn resolves_composite_ids_and_relative_vs_explicit_deps() {
        let (id, deps) = resolve_ticket_id_and_deps(
            Some("ui"),
            Some("02"),
            "02-body",
            &["01".to_string(), "auth/01".to_string()],
        );
        assert_eq!(id, "ui/02");
        assert_eq!(deps, vec!["ui/01", "auth/01"]);

        let (legacy_id, legacy_deps) =
            resolve_ticket_id_and_deps(None, Some("T-010"), "T-010", &["T-009".to_string()]);
        assert_eq!(legacy_id, "T-010");
        assert_eq!(legacy_deps, vec!["T-009"]);
    }

    #[test]
    fn update_frontmatter_preserves_comments_and_body() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("01-test.md");
        fs::write(
            &path,
            "---\nid: \"01\"\nstatus: ready  # lifecycle\nrun_id:\n---\n## Goal\nKeep me.\n",
        )
        .unwrap();

        update_ticket_frontmatter_file(&path, Some(TicketStatus::NeedsDecision), Some("r123"))
            .unwrap();
        let updated = fs::read_to_string(&path).unwrap();
        assert!(updated.contains("status: needs_decision  # lifecycle"));
        assert!(updated.contains("run_id: r123"));
        assert!(updated.contains("## Goal\nKeep me.\n"));
    }

    #[test]
    fn materialize_and_reparse_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let ticket = TicketRecord {
            id: "api/01".to_string(),
            repo_root: tmp.path().to_string_lossy().to_string(),
            feature: "api".to_string(),
            title: "Add health endpoint".to_string(),
            status: TicketStatus::Ready,
            blocked_by: vec!["api/00".to_string(), "db/01".to_string()],
            files: vec!["src/api.rs".to_string()],
            workflow: Some("implement-gate-review".to_string()),
            gate_cmds: vec!["cargo test --test api".to_string()],
            domain: vec!["rust-api".to_string()],
            priority: "normal".to_string(),
            source_path: None,
            content_hash: None,
            briefing_md: "## Goal\nReturn 200 OK.".to_string(),
            active_loop_run_id: None,
            last_cycle: None,
            last_stage: None,
            last_verdict: None,
            summary_md: None,
            worktree_path: None,
            created_at_ms: 100,
            updated_at_ms: 100,
        };
        let path = materialize_ticket_file(tmp.path(), &ticket).unwrap();
        assert!(path.exists());
        let parsed = parse_ticket_markdown(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(parsed.frontmatter.id.as_deref(), Some("01"));
        assert_eq!(parsed.frontmatter.blocked_by, vec!["00", "db/01"]);
        assert_eq!(parsed.frontmatter.gate_cmds, vec!["cargo test --test api"]);
    }

    #[test]
    fn sync_skips_shared_context_files_without_warnings() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        fs::create_dir_all(repo.join(".loops/tickets/ui")).unwrap();

        // `_common.md` is plain shared context and has no frontmatter at all.
        fs::write(
            repo.join(".loops/tickets/ui/_common.md"),
            "# Contexto compartilhado\nUse Rust 2021.\n",
        )
        .unwrap();
        // A sibling explicitly marked as context is skipped by frontmatter, not by name.
        fs::write(
            repo.join(".loops/tickets/ui/notes.md"),
            "---\nkind: context\nstatus: not-a-status\n---\nNotas da feature.\n",
        )
        .unwrap();
        fs::write(
            repo.join(".loops/tickets/ui/01-real.md"),
            "---\nid: \"01\"\ntitle: Real\nstatus: ready\n---\nDo it.\n",
        )
        .unwrap();

        let store = OrchStore::open_in_memory().unwrap();
        let report = sync_repo_tickets(&store, repo, 1_000).unwrap();
        assert!(
            report.warnings.is_empty(),
            "warnings: {:?}",
            report.warnings
        );
        assert_eq!(report.created, 1);
        assert!(store.get_ticket("ui/01").unwrap().is_some());
        assert!(store.get_ticket("ui/_common").unwrap().is_none());
        assert!(store.get_ticket("ui/notes").unwrap().is_none());
    }

    #[test]
    fn sync_repo_tickets_indexes_canonical_and_legacy_and_preserves_live_state() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        fs::create_dir_all(repo.join(".loops/tickets/ui")).unwrap();
        fs::create_dir_all(repo.join("tickets")).unwrap();

        fs::write(
            repo.join(".loops/tickets/ui/01-header.md"),
            "---\nid: \"01\"\ntitle: Header\nstatus: ready\nblocked_by: []\ngate_cmds: [\"cargo test header\"]\n---\n## Goal\nHeader\n",
        )
        .unwrap();
        fs::write(
            repo.join(".loops/tickets/ui/02-body.md"),
            "---\nid: \"02\"\ntitle: Body\nstatus: ready\nblocked_by: [\"01\"]\n---\n## Goal\nBody\n",
        )
        .unwrap();
        fs::write(
            repo.join("tickets/T-010.md"),
            "---\nid: T-010\ntitle: Legacy\nstatus: open\ndepends_on: [ui/02]\n---\nLegacy body\n",
        )
        .unwrap();

        let store = OrchStore::open_in_memory().unwrap();
        let r1 = sync_repo_tickets(&store, repo, 1_000).unwrap();
        assert_eq!(r1.created, 3);
        assert_eq!(r1.updated, 0);
        assert!(r1.warnings.is_empty());

        let t2 = store.get_ticket("ui/02").unwrap().unwrap();
        assert_eq!(t2.blocked_by, vec!["ui/01"]);

        let legacy = store.get_ticket("T-010").unwrap().unwrap();
        assert_eq!(legacy.status, TicketStatus::Ready);
        assert_eq!(legacy.blocked_by, vec!["ui/02"]);

        // Link live loop execution on ui/01 and verify re-sync preserves it
        store
            .link_ticket_loop("ui/01", "run_abc", Some("/tmp/wt"), 1_500)
            .unwrap();
        let r2 = sync_repo_tickets(&store, repo, 2_000).unwrap();
        assert_eq!(r2.created, 0);
        assert_eq!(r2.unchanged, 3);

        let t1_after = store.get_ticket("ui/01").unwrap().unwrap();
        assert_eq!(t1_after.status, TicketStatus::Running);
        assert_eq!(t1_after.active_loop_run_id.as_deref(), Some("run_abc"));
        assert_eq!(t1_after.worktree_path.as_deref(), Some("/tmp/wt"));
    }

    #[test]
    fn parses_owns_loop_profile_and_domain_aliases() {
        let raw = r#"---
id: "03"
title: Shader pass
status: ready
depends_on: ["01"]
owns: [shaders/glow.gdshader, scenes/fx.tscn]
loop_profile: worker-reviewer-critic
domain: [godot-shaders, gamedev-vfx]
---
## Goal
Add glow shader.
"#;
        let parsed = parse_ticket_markdown(raw).unwrap();
        assert_eq!(parsed.frontmatter.blocked_by, vec!["01"]);
        assert_eq!(
            parsed.frontmatter.files,
            vec!["shaders/glow.gdshader", "scenes/fx.tscn"]
        );
        assert_eq!(
            parsed.frontmatter.workflow.as_deref(),
            Some("worker-reviewer-critic")
        );
        assert_eq!(
            parsed.frontmatter.domain,
            vec!["godot-shaders", "gamedev-vfx"]
        );
    }

    #[test]
    fn parses_expected_build_in_human_durations_and_seconds() {
        let raw = r#"---
id: "07"
title: Long build
status: ready
expected_build: "15m"
---
## Goal
Build it.
"#;
        let parsed = parse_ticket_markdown(raw).unwrap();
        assert_eq!(parsed.frontmatter.expected_build_secs, Some(900));

        let raw = raw.replace("\"15m\"", "900");
        let parsed = parse_ticket_markdown(&raw).unwrap();
        assert_eq!(parsed.frontmatter.expected_build_secs, Some(900));

        let raw = raw.replace("900", "~");
        let parsed = parse_ticket_markdown(&raw).unwrap();
        assert_eq!(parsed.frontmatter.expected_build_secs, None);
    }

    #[test]
    fn rejects_invalid_expected_build() {
        for bad in ["\"0\"", "\"0s\"", "\"-5m\"", "\"invalid\""] {
            let raw = format!(
                "---\nid: \"07\"\ntitle: t\nstatus: ready\nexpected_build: {bad}\n---\nbody\n"
            );
            assert!(parse_ticket_markdown(&raw).is_err(), "should reject {bad}");
        }
    }

    #[test]
    fn render_loop_ticket_markdown_emits_loop_key() {
        let mut t = TicketRecord {
            id: "feat/01".to_string(),
            repo_root: "/tmp/repo".to_string(),
            feature: "feat".to_string(),
            title: "Use loop key".to_string(),
            status: TicketStatus::Ready,
            blocked_by: vec![],
            files: vec!["src/lib.rs".to_string()],
            workflow: Some("worker-reviewer".to_string()),
            gate_cmds: vec![],
            domain: vec![],
            priority: "normal".to_string(),
            source_path: None,
            content_hash: None,
            briefing_md: "## Goal\nTest\n".to_string(),
            active_loop_run_id: None,
            last_cycle: None,
            last_stage: None,
            last_verdict: None,
            summary_md: None,
            worktree_path: None,
            created_at_ms: 0,
            updated_at_ms: 0,
        };
        let rendered = render_loop_ticket_markdown(&t);
        assert!(rendered.contains("\nloop: worker-reviewer\n"), "{rendered}");
        assert!(!rendered.contains("\nworkflow:"), "{rendered}");

        t.workflow = None;
        let rendered_empty = render_loop_ticket_markdown(&t);
        assert!(rendered_empty.contains("\nloop:\n"), "{rendered_empty}");
        assert!(!rendered_empty.contains("\nworkflow:"), "{rendered_empty}");
    }

    #[test]
    fn patch_ticket_file_preserves_legacy_workflow_and_inserts_loop_when_missing() {
        let tmp = tempfile::TempDir::new().unwrap();

        // Legacy file with `workflow:` preserves the key name in-place.
        let legacy = tmp.path().join("legacy.md");
        std::fs::write(
            &legacy,
            "---\nid: \"01\"\ntitle: Legacy\nstatus: ready\nworkflow: worker\n---\nBody\n",
        )
        .unwrap();
        let patch = TicketFilePatch {
            workflow: Some(Some("worker-reviewer".to_string())),
            ..Default::default()
        };
        patch_ticket_file(&legacy, &patch).unwrap();
        let updated_legacy = std::fs::read_to_string(&legacy).unwrap();
        assert!(
            updated_legacy.contains("\nworkflow: worker-reviewer\n"),
            "{updated_legacy}"
        );
        assert!(
            !updated_legacy.contains("\nloop:"),
            "legacy file must keep workflow: key: {updated_legacy}"
        );

        // File without either key gets `loop:` inserted.
        let bare = tmp.path().join("bare.md");
        std::fs::write(
            &bare,
            "---\nid: \"02\"\ntitle: Bare\nstatus: ready\n---\nBody\n",
        )
        .unwrap();
        patch_ticket_file(&bare, &patch).unwrap();
        let updated_bare = std::fs::read_to_string(&bare).unwrap();
        assert!(
            updated_bare.contains("\nloop: worker-reviewer\n"),
            "{updated_bare}"
        );
        assert!(!updated_bare.contains("\nworkflow:"), "{updated_bare}");
    }
}
