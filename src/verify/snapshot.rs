use crate::core::error::{GyumuError, Result};
use crate::verify::{
    ArtifactEntry, BaselineArtifact, BaselineState, DiffEntry, SnapshotRecord, UnverifiedEntry,
    VerifyWorkRecord, sha256_bytes,
};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn run_git(cwd: &Path, args: &[&str]) -> Result<std::process::Output> {
    Command::new("git")
        .arg("-C")
        .arg(cwd)
        .arg("-c")
        .arg("core.quotepath=false")
        .args(args)
        .output()
        .map_err(|e| GyumuError::External {
            tool: "git".into(),
            message: format!("failed to execute git: {e}"),
        })
}

fn is_git_worktree(workdir: &Path) -> Result<bool> {
    let out = match Command::new("git")
        .arg("-C")
        .arg(workdir)
        .arg("-c")
        .arg("core.quotepath=false")
        .args(["rev-parse", "--is-inside-work-tree"])
        .output()
    {
        Ok(out) => out,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(GyumuError::External {
                tool: "git".into(),
                message: format!("failed to execute git: {e}"),
            });
        }
    };
    Ok(out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "true")
}

pub fn normalize_path_str(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let stripped = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!("//{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw.into_owned()
    };
    stripped.replace('\\', "/")
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

fn canonicalize_allowing_missing(path: &Path) -> PathBuf {
    let lexical = normalize_lexical(path);
    let mut existing = lexical.clone();
    let mut remainder = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name().map(|s| s.to_os_string()) else {
            break;
        };
        remainder.push(name);
        if !existing.pop() {
            break;
        }
    }
    let mut base = if existing.exists() {
        fs::canonicalize(&existing).unwrap_or(existing)
    } else {
        existing
    };
    for part in remainder.into_iter().rev() {
        base.push(part);
    }
    normalize_lexical(&base)
}

fn resolve_artifact_path(workdir: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        workdir.join(p)
    };
    fs::canonicalize(&joined).unwrap_or(joined)
}

fn is_text_bytes(bytes: &[u8]) -> bool {
    !bytes.contains(&0) && std::str::from_utf8(bytes).is_ok()
}

fn resolve_scope_paths(
    canonical_workdir: &Path,
    canonical_git_root: &Path,
    raw_paths: &[String],
) -> Result<Vec<String>> {
    let root_norm = normalize_path_str(canonical_git_root);
    let root_trimmed = root_norm.trim_end_matches('/');
    let root_prefix = format!("{root_trimmed}/");
    let mut resolved_set = BTreeSet::new();

    for raw in raw_paths {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(GyumuError::InvalidArgument(
                "scope --path must not be empty".into(),
            ));
        }
        let candidate = Path::new(trimmed);
        let joined = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            canonical_workdir.join(candidate)
        };
        let resolved = canonicalize_allowing_missing(&joined);
        let path_norm = normalize_path_str(&resolved);
        let path_trimmed = path_norm.trim_end_matches('/');

        let rel = if path_trimmed == root_trimmed {
            ".".to_string()
        } else if let Some(rest) = path_trimmed.strip_prefix(&root_prefix) {
            rest.to_string()
        } else {
            return Err(GyumuError::InvalidArgument(format!(
                "scope path '{raw}' is outside git repository '{root_trimmed}'"
            )));
        };
        resolved_set.insert(rel);
    }

    Ok(resolved_set.into_iter().collect())
}

pub fn resolve_additional_scope_paths(
    workdir: &Path,
    git_root: Option<&str>,
    raw_paths: &[String],
) -> Result<Vec<String>> {
    if raw_paths.is_empty() {
        return Ok(Vec::new());
    }
    let Some(root_str) = git_root else {
        return Err(GyumuError::InvalidArgument(
            "--path requires a Git repository; for non-Git deliverables use --artifact".into(),
        ));
    };
    let canonical_workdir = fs::canonicalize(workdir)?;
    let canonical_git_root = fs::canonicalize(root_str).unwrap_or_else(|_| PathBuf::from(root_str));
    resolve_scope_paths(&canonical_workdir, &canonical_git_root, raw_paths)
}

pub fn capture_baseline(
    workdir: &Path,
    artifact_paths: &[String],
    raw_scope_paths: &[String],
) -> Result<(BaselineState, Vec<String>, Vec<String>)> {
    let canonical_workdir = fs::canonicalize(workdir)?;

    let (git_root, base_commit, scope_paths) = if is_git_worktree(&canonical_workdir)? {
        let root_out = run_git(&canonical_workdir, &["rev-parse", "--show-toplevel"])?;
        if !root_out.status.success() {
            return Err(GyumuError::External {
                tool: "git".into(),
                message: String::from_utf8_lossy(&root_out.stderr).trim().to_owned(),
            });
        }
        let root_str = String::from_utf8_lossy(&root_out.stdout).trim().to_string();
        let canonical_git_root =
            fs::canonicalize(&root_str).unwrap_or_else(|_| PathBuf::from(&root_str));
        let scope_paths =
            resolve_scope_paths(&canonical_workdir, &canonical_git_root, raw_scope_paths)?;

        let mut status_args: Vec<&str> = vec!["status", "--porcelain", "-z"];
        if !scope_paths.is_empty() {
            status_args.push("-uall");
            status_args.push("--");
            for sp in &scope_paths {
                status_args.push(sp.as_str());
            }
        }
        let status = run_git(&canonical_git_root, &status_args)?;
        if !status.status.success() {
            return Err(GyumuError::External {
                tool: "git".into(),
                message: String::from_utf8_lossy(&status.stderr).trim().to_owned(),
            });
        }
        if !status.stdout.is_empty() {
            return Err(GyumuError::Conflict(if scope_paths.is_empty() {
                "Git worktree has uncommitted or untracked changes; clean/commit them or specify --path to scope verification".into()
            } else {
                format!(
                    "Scoped paths ({}) have uncommitted or untracked changes; clean or commit them before verify begin",
                    scope_paths.join(", ")
                )
            }));
        }

        let head_out = run_git(&canonical_git_root, &["rev-parse", "HEAD"])?;
        if !head_out.status.success() {
            return Err(GyumuError::External {
                tool: "git".into(),
                message: format!(
                    "failed to resolve HEAD commit: {}",
                    String::from_utf8_lossy(&head_out.stderr).trim()
                ),
            });
        }
        let commit = String::from_utf8_lossy(&head_out.stdout).trim().to_string();
        (Some(root_str), Some(commit), scope_paths)
    } else {
        if !raw_scope_paths.is_empty() {
            return Err(GyumuError::InvalidArgument(
                "--path requires a Git repository; for non-Git deliverables use --artifact".into(),
            ));
        }
        (None, None, Vec::new())
    };

    let mut target_artifacts = Vec::new();
    let mut baseline_artifacts = Vec::new();
    let mut seen = BTreeSet::new();
    for raw in artifact_paths {
        let resolved = resolve_artifact_path(&canonical_workdir, raw);
        let key = normalize_path_str(&resolved);
        if !seen.insert(key.clone()) {
            continue;
        }
        target_artifacts.push(key.clone());
        if resolved.exists() {
            let bytes = fs::read(&resolved)?;
            let hash = sha256_bytes(&bytes);
            let content =
                is_text_bytes(&bytes).then(|| String::from_utf8_lossy(&bytes).into_owned());
            baseline_artifacts.push(BaselineArtifact {
                path: key,
                existed: true,
                content,
                sha256: Some(hash),
            });
        } else {
            baseline_artifacts.push(BaselineArtifact {
                path: key,
                existed: false,
                content: None,
                sha256: None,
            });
        }
    }

    Ok((
        BaselineState {
            workdir: normalize_path_str(&canonical_workdir),
            git_root,
            base_commit,
            baseline_artifacts,
        },
        target_artifacts,
        scope_paths,
    ))
}

struct RawGitChange {
    old_mode: String,
    new_mode: String,
    status: char,
    path: String,
}

fn parse_git_diff_raw_z(raw: &[u8]) -> Result<Vec<RawGitChange>> {
    let mut entries = Vec::new();
    let parts: Vec<&[u8]> = raw.split(|&b| b == 0).collect();
    let mut i = 0;
    while i < parts.len() {
        let header = parts[i];
        if header.is_empty() {
            i += 1;
            continue;
        }
        let header_str = String::from_utf8_lossy(header);
        let tokens: Vec<&str> = header_str
            .trim_start_matches(':')
            .split_whitespace()
            .collect();
        if tokens.len() < 5 {
            return Err(GyumuError::External {
                tool: "git".into(),
                message: format!("unexpected git diff --raw entry: {header_str}"),
            });
        }
        let old_mode = tokens[0].to_string();
        let new_mode = tokens[1].to_string();
        let status = tokens[4].chars().next().unwrap_or('M');
        i += 1;
        if i >= parts.len() {
            break;
        }
        let path = if status == 'R' || status == 'C' {
            i += 1;
            if i >= parts.len() {
                break;
            }
            String::from_utf8_lossy(parts[i]).into_owned()
        } else {
            String::from_utf8_lossy(parts[i]).into_owned()
        };
        i += 1;
        entries.push(RawGitChange {
            old_mode,
            new_mode,
            status,
            path,
        });
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(entries)
}

fn is_git_binary_diff(git_root: &Path, base_commit: &str, path: &str) -> Result<bool> {
    let out = run_git(
        git_root,
        &[
            "diff",
            "--numstat",
            "-z",
            "--no-renames",
            base_commit,
            "--",
            path,
        ],
    )?;
    if !out.status.success() {
        return Err(GyumuError::External {
            tool: "git".into(),
            message: format!(
                "git diff --numstat failed for '{path}': {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        });
    }
    Ok(out.stdout.starts_with(b"-\t-\t"))
}

fn format_added_lines(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines() {
        out.push('+');
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn format_removed_lines(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines() {
        out.push('-');
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn build_text_diff(path: &str, old_text: &str, new_text: &str) -> String {
    if old_text == new_text {
        return format!("--- a/{path}\n+++ b/{path}\n(no changes)\n");
    }
    let mut out = format!("--- a/{path}\n+++ b/{path}\n");
    let old_lines: Vec<&str> = old_text.lines().collect();
    let new_lines: Vec<&str> = new_text.lines().collect();
    let mut prefix = 0;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < (old_lines.len() - prefix)
        && suffix < (new_lines.len() - prefix)
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }
    for line in &old_lines[..prefix] {
        out.push(' ');
        out.push_str(line);
        out.push('\n');
    }
    for line in &old_lines[prefix..old_lines.len() - suffix] {
        out.push('-');
        out.push_str(line);
        out.push('\n');
    }
    for line in &new_lines[prefix..new_lines.len() - suffix] {
        out.push('+');
        out.push_str(line);
        out.push('\n');
    }
    for line in &old_lines[old_lines.len() - suffix..] {
        out.push(' ');
        out.push_str(line);
        out.push('\n');
    }
    out
}

#[derive(Serialize)]
struct CanonicalSnapshot<'a> {
    verify_id: &'a str,
    target_files: &'a [String],
    diffs: &'a [DiffEntry],
    artifacts: &'a [ArtifactEntry],
    unverified: &'a [UnverifiedEntry],
}

pub fn collect_snapshot(
    work: &VerifyWorkRecord,
    extra_artifacts: &[String],
    allow_missing_artifact: bool,
) -> Result<SnapshotRecord> {
    let workdir = Path::new(&work.baseline.workdir);
    let mut target_files: BTreeSet<String> = BTreeSet::new();
    let mut diffs: Vec<DiffEntry> = Vec::new();
    let mut artifacts: Vec<ArtifactEntry> = Vec::new();
    let mut unverified: Vec<UnverifiedEntry> = Vec::new();

    if let (Some(git_root_str), Some(base_commit)) =
        (&work.baseline.git_root, &work.baseline.base_commit)
    {
        let git_root = Path::new(git_root_str);
        let mut raw_args: Vec<&str> = vec!["diff", "--raw", "-z", "--no-renames", base_commit];
        if !work.scope_paths.is_empty() {
            raw_args.push("--");
            for sp in &work.scope_paths {
                raw_args.push(sp.as_str());
            }
        }
        let raw_out = run_git(git_root, &raw_args)?;
        if !raw_out.status.success() {
            return Err(GyumuError::External {
                tool: "git".into(),
                message: String::from_utf8_lossy(&raw_out.stderr).trim().to_owned(),
            });
        }
        for change in parse_git_diff_raw_z(&raw_out.stdout)? {
            target_files.insert(change.path.clone());
            if change.old_mode == "160000" || change.new_mode == "160000" {
                let raw_diff = run_git(
                    git_root,
                    &["diff", "--no-renames", base_commit, "--", &change.path],
                )?;
                unverified.push(UnverifiedEntry {
                    source: "git".into(),
                    path: change.path,
                    reason: "Submodule change cannot be semantically verified".into(),
                    content_sha256: Some(sha256_bytes(&raw_diff.stdout)),
                });
                continue;
            }
            if change.old_mode == "120000" || change.new_mode == "120000" {
                let raw_diff = run_git(
                    git_root,
                    &["diff", "--no-renames", base_commit, "--", &change.path],
                )?;
                unverified.push(UnverifiedEntry {
                    source: "git".into(),
                    path: change.path,
                    reason: "Symlink change cannot be semantically verified".into(),
                    content_sha256: Some(sha256_bytes(&raw_diff.stdout)),
                });
                continue;
            }
            let binary_by_git = is_git_binary_diff(git_root, base_commit, &change.path)?;
            let file_bytes_result = if change.status == 'D' {
                let spec = format!("{base_commit}:{}", change.path);
                let show = run_git(git_root, &["show", &spec])?;
                if show.status.success() {
                    Ok(show.stdout)
                } else {
                    Err(String::from_utf8_lossy(&show.stderr).trim().to_owned())
                }
            } else {
                fs::read(git_root.join(&change.path)).map_err(|e| e.to_string())
            };
            let file_bytes = match file_bytes_result {
                Ok(b) => b,
                Err(reason) => {
                    unverified.push(UnverifiedEntry {
                        source: "git".into(),
                        path: change.path,
                        reason,
                        content_sha256: None,
                    });
                    continue;
                }
            };
            if binary_by_git || !is_text_bytes(&file_bytes) {
                unverified.push(UnverifiedEntry {
                    source: "git".into(),
                    path: change.path,
                    reason: "Binary or non-UTF-8 file cannot be semantically verified".into(),
                    content_sha256: Some(sha256_bytes(&file_bytes)),
                });
                continue;
            }
            let diff_out = run_git(
                git_root,
                &["diff", "--no-renames", base_commit, "--", &change.path],
            )?;
            let status_label = match change.status {
                'A' => "added",
                'D' => "deleted",
                'M' => "modified",
                'T' => "typechange",
                _ => "changed",
            };
            diffs.push(DiffEntry {
                id: String::new(),
                source: "git".into(),
                path: change.path,
                status: status_label.into(),
                diff: String::from_utf8_lossy(&diff_out.stdout).into_owned(),
                content_sha256: sha256_bytes(&file_bytes),
            });
        }

        let mut untracked_args: Vec<&str> =
            vec!["ls-files", "--others", "--exclude-standard", "-z"];
        if !work.scope_paths.is_empty() {
            untracked_args.push("--");
            for sp in &work.scope_paths {
                untracked_args.push(sp.as_str());
            }
        }
        let untracked_out = run_git(git_root, &untracked_args)?;
        if !untracked_out.status.success() {
            return Err(GyumuError::External {
                tool: "git".into(),
                message: String::from_utf8_lossy(&untracked_out.stderr)
                    .trim()
                    .to_owned(),
            });
        }
        let mut untracked_paths: Vec<String> = untracked_out
            .stdout
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        untracked_paths.sort();
        for path in untracked_paths {
            target_files.insert(path.clone());
            match fs::read(git_root.join(&path)) {
                Ok(bytes) => {
                    if !is_text_bytes(&bytes) {
                        unverified.push(UnverifiedEntry {
                            source: "git".into(),
                            path,
                            reason:
                                "Binary or non-UTF-8 untracked file cannot be semantically verified"
                                    .into(),
                            content_sha256: Some(sha256_bytes(&bytes)),
                        });
                    } else {
                        let text = String::from_utf8_lossy(&bytes).into_owned();
                        diffs.push(DiffEntry {
                            id: String::new(),
                            source: "git".into(),
                            path: path.clone(),
                            status: "untracked".into(),
                            diff: format!(
                                "--- /dev/null\n+++ b/{path}\n{}",
                                format_added_lines(&text)
                            ),
                            content_sha256: sha256_bytes(&bytes),
                        });
                    }
                }
                Err(e) => {
                    unverified.push(UnverifiedEntry {
                        source: "git".into(),
                        path,
                        reason: format!("Failed to read untracked file: {e}"),
                        content_sha256: None,
                    });
                }
            }
        }
    }

    let baseline_map: BTreeMap<String, &BaselineArtifact> = work
        .baseline
        .baseline_artifacts
        .iter()
        .map(|a| (a.path.clone(), a))
        .collect();
    let mut artifact_set: BTreeSet<String> = work.target_artifacts.iter().cloned().collect();
    for raw in extra_artifacts {
        artifact_set.insert(normalize_path_str(&resolve_artifact_path(workdir, raw)));
    }
    let mut pending_artifacts = Vec::new();
    for artifact_path in artifact_set {
        target_files.insert(artifact_path.clone());
        let fs_path = Path::new(&artifact_path);
        let baseline = baseline_map.get(&artifact_path).copied();
        if !fs_path.exists() {
            if let Some(base) = baseline
                && base.existed
            {
                let removed = base.content.as_deref().unwrap_or("");
                diffs.push(DiffEntry {
                    id: String::new(),
                    source: "artifact".into(),
                    path: artifact_path.clone(),
                    status: "deleted".into(),
                    diff: format!(
                        "--- a/{artifact_path}\n+++ /dev/null\n{}",
                        format_removed_lines(removed)
                    ),
                    content_sha256: sha256_bytes(b""),
                });
                continue;
            }
            if allow_missing_artifact {
                unverified.push(UnverifiedEntry {
                    source: "artifact".into(),
                    path: artifact_path,
                    reason: "Artifact file was removed after snapshot collection".into(),
                    content_sha256: None,
                });
                continue;
            }
            return Err(GyumuError::NotFound(format!(
                "artifact file '{artifact_path}'"
            )));
        }
        let bytes = fs::read(fs_path)?;
        if !is_text_bytes(&bytes) {
            unverified.push(UnverifiedEntry {
                source: "artifact".into(),
                path: artifact_path,
                reason: "Binary or non-UTF-8 artifact cannot be semantically verified".into(),
                content_sha256: Some(sha256_bytes(&bytes)),
            });
            continue;
        }
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let file_hash = sha256_bytes(&bytes);
        let (status, diff) = match baseline {
            Some(base) if base.existed => {
                let old_text = base.content.as_deref().unwrap_or("");
                let st = if old_text == text {
                    "unchanged"
                } else {
                    "modified"
                };
                (st, build_text_diff(&artifact_path, old_text, &text))
            }
            _ => (
                "artifact",
                format!(
                    "--- /dev/null\n+++ {artifact_path}\n{}",
                    format_added_lines(&text)
                ),
            ),
        };
        let diff_idx = diffs.len();
        diffs.push(DiffEntry {
            id: String::new(),
            source: "artifact".into(),
            path: artifact_path.clone(),
            status: status.into(),
            diff,
            content_sha256: file_hash.clone(),
        });
        pending_artifacts.push((diff_idx, artifact_path, text, file_hash));
    }

    for (idx, diff) in diffs.iter_mut().enumerate() {
        diff.id = format!("D-{:03}", idx + 1);
    }
    for (diff_idx, path, content, sha256) in pending_artifacts {
        artifacts.push(ArtifactEntry {
            diff_id: diffs[diff_idx].id.clone(),
            path,
            content,
            sha256,
        });
    }
    unverified.sort_by(|a, b| (&a.source, &a.path).cmp(&(&b.source, &b.path)));
    let target_files_vec: Vec<String> = target_files.into_iter().collect();
    let payload = CanonicalSnapshot {
        verify_id: &work.verify_id,
        target_files: &target_files_vec,
        diffs: &diffs,
        artifacts: &artifacts,
        unverified: &unverified,
    };
    let snapshot_hash = format!("sha256:{}", sha256_bytes(&serde_json::to_vec(&payload)?));

    Ok(SnapshotRecord {
        verify_id: work.verify_id.clone(),
        snapshot_hash,
        target_files: target_files_vec,
        diffs,
        artifacts,
        unverified,
    })
}

pub fn collect_live_snapshot(
    work: &VerifyWorkRecord,
    saved_snapshot: &SnapshotRecord,
) -> Result<SnapshotRecord> {
    let mut extra_artifacts: BTreeSet<String> = BTreeSet::new();
    for a in &saved_snapshot.artifacts {
        extra_artifacts.insert(a.path.clone());
    }
    for d in &saved_snapshot.diffs {
        if d.source == "artifact" {
            extra_artifacts.insert(d.path.clone());
        }
    }
    for u in &saved_snapshot.unverified {
        if u.source == "artifact" {
            extra_artifacts.insert(u.path.clone());
        }
    }
    let list: Vec<String> = extra_artifacts.into_iter().collect();
    collect_snapshot(work, &list, true)
}
