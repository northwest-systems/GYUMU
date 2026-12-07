use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::core::error::Result;
use crate::core::model::ProcessIdentity;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalInstructionFile {
    pub path: PathBuf,
    pub filename: String,
    pub provider_hint: String,
    pub scope: String,
    pub size_bytes: u64,
}

pub fn detect_external_instructions(workdir: &Path) -> Vec<ExternalInstructionFile> {
    external_instructions(workdir, dirs::home_dir().as_deref())
}

fn external_instructions(workdir: &Path, home: Option<&Path>) -> Vec<ExternalInstructionFile> {
    use std::collections::HashSet;

    let mut files = Vec::new();
    let mut seen = HashSet::new();
    let mut add = |dir: &Path, relative: &str, provider: &str, scope: &str| {
        let path = dir.join(relative);
        if let Ok(resolved) = path.canonicalize()
            && let Ok(metadata) = resolved.metadata()
            && metadata.is_file()
            && seen.insert(resolved)
        {
            files.push(ExternalInstructionFile {
                filename: relative.rsplit('/').next().unwrap_or(relative).into(),
                path,
                provider_hint: provider.into(),
                scope: scope.into(),
                size_bytes: metadata.len(),
            });
        }
    };
    if let Ok(workdir) = workdir.canonicalize() {
        for (depth, dir) in workdir.ancestors().take(64).enumerate() {
            let scope = if depth == 0 { "workspace" } else { "ancestor" };
            for (name, provider) in [
                ("AGENTS.md", "codex"),
                ("AGENTS.override.md", "codex"),
                ("CLAUDE.md", "claude"),
                ("GEMINI.md", "agy"),
            ] {
                add(dir, name, provider, scope);
            }
        }
    }
    if let Some(home) = home {
        for (path, provider) in [
            (".codex/AGENTS.md", "codex"),
            (".codex/AGENTS.override.md", "codex"),
            (".claude/CLAUDE.md", "claude"),
            (".gemini/GEMINI.md", "agy"),
            (".gemini/antigravity-cli/GEMINI.md", "agy"),
        ] {
            add(home, path, provider, "global");
        }
    }
    files
}

#[cfg(test)]
#[test]
fn detects_workspace_ancestor_and_global_instructions() {
    let fixture = tempfile::tempdir().unwrap();
    let workspace = fixture.path().join("project/team");
    let home = fixture.path().join("home");
    for path in [&workspace, &home.join(".gemini/antigravity-cli")] {
        fs::create_dir_all(path).unwrap();
    }
    fs::write(workspace.join("AGENTS.md"), "team").unwrap();
    fs::write(workspace.parent().unwrap().join("CLAUDE.md"), "parent").unwrap();
    fs::write(home.join(".gemini/antigravity-cli/GEMINI.md"), "global").unwrap();
    let files = external_instructions(&workspace, Some(&home));
    for (name, scope, provider, size) in [
        ("AGENTS.md", "workspace", "codex", 4),
        ("CLAUDE.md", "ancestor", "claude", 6),
        ("GEMINI.md", "global", "agy", 6),
    ] {
        assert!(files.iter().any(|file| file.filename == name
            && file.scope == scope
            && file.provider_hint == provider
            && file.size_bytes == size));
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvironmentRequest {
    pub workdir: String,
    pub read_only: bool,
    pub use_worktree: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvironmentHandle {
    pub workdir: String,
    pub worktree_created: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvironmentCapabilities {
    pub kind: String,
    pub kernel_isolation: bool,
    pub process_identity_verification: bool,
    pub git_worktree_available: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopEvidence {
    ConfirmedStopped,
    StillRunning,
    Unknown,
}

pub trait ExecutionEnvironment {
    fn prepare(&self, request: &EnvironmentRequest) -> Result<EnvironmentHandle>;
    fn capabilities(&self) -> Result<EnvironmentCapabilities>;
    fn verify_stopped(&self, identity: &ProcessIdentity) -> Result<StopEvidence>;
    fn cleanup(&self, handle: &EnvironmentHandle) -> Result<()>;
}

#[derive(Debug, Default, Clone)]
pub struct LocalEnvironment;

impl LocalEnvironment {
    /// Proposal 9 / T26: Read Linux `/proc/<pid>/stat` field 22 (starttime in clock ticks).
    /// Handles process names containing spaces or parentheses by locating the last ')'.
    pub fn read_process_start_time(pid: u32) -> Option<u64> {
        let stat_path = format!("/proc/{pid}/stat");
        let content = fs::read_to_string(stat_path).ok()?;
        let rparen = content.rfind(')')?;
        let after = content.get(rparen + 2..)?;
        let fields: Vec<&str> = after.split_whitespace().collect();
        // Field 3 is fields[0] (state), so field 22 (starttime) is fields[19].
        fields.get(19)?.parse::<u64>().ok()
    }

    pub fn read_parent_pid(pid: u32) -> Option<u32> {
        let stat_path = format!("/proc/{pid}/stat");
        let content = fs::read_to_string(stat_path).ok()?;
        let rparen = content.rfind(')')?;
        let after = content.get(rparen + 2..)?;
        let fields: Vec<&str> = after.split_whitespace().collect();
        // Field 4 (ppid) is fields[1].
        fields.get(1)?.parse::<u32>().ok()
    }

    pub fn capture_identity(pid: u32, tmux_pane_id: Option<String>) -> ProcessIdentity {
        ProcessIdentity {
            pid,
            start_time_ticks: Self::read_process_start_time(pid),
            tmux_pane_id,
        }
    }

    /// Returns true only when `pid` is alive AND (when recorded) its start_time_ticks matches.
    pub fn is_same_process(identity: &ProcessIdentity) -> bool {
        if !Path::new("/proc").is_dir() {
            return false;
        }
        match (
            Self::read_process_start_time(identity.pid),
            identity.start_time_ticks,
        ) {
            (Some(current_start), Some(expected_start)) => current_start == expected_start,
            (Some(_), None) => true,
            (None, _) => false,
        }
    }

    /// Proposal 6: Walk `/proc/<pid>/stat` parent chain to confirm caller descends from `ancestor_pid`.
    pub fn is_descendant_of(mut pid: u32, ancestor_pid: u32) -> bool {
        if pid == ancestor_pid {
            return true;
        }
        if !Path::new("/proc").is_dir() {
            return false;
        }
        for _ in 0..64 {
            match Self::read_parent_pid(pid) {
                Some(ppid) if ppid == ancestor_pid => return true,
                Some(ppid) if ppid <= 1 || ppid == pid => return false,
                Some(ppid) => pid = ppid,
                None => return false,
            }
        }
        false
    }

    pub(crate) fn has_shell_descendant(identity: &ProcessIdentity) -> bool {
        if identity.start_time_ticks.is_none() || !Self::is_same_process(identity) {
            return false;
        }
        let Ok(processes) = fs::read_dir("/proc") else {
            return false;
        };
        processes.flatten().any(|entry| {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
                .filter(|pid| *pid != identity.pid)
            else {
                return false;
            };
            fs::read_link(entry.path().join("exe"))
                .ok()
                .and_then(|path| path.file_name().map(|name| name.to_owned()))
                .is_some_and(|name| {
                    matches!(
                        name.to_str(),
                        Some("sh" | "dash" | "bash" | "zsh" | "fish" | "ksh" | "mksh" | "ash")
                    ) && Self::is_descendant_of(pid, identity.pid)
                })
        })
    }

    /// Proposal 9 / T26: Send signal only after verifying PID has not been reused.
    pub fn send_signal_if_same(identity: &ProcessIdentity, signal: &str) -> Result<bool> {
        if identity.start_time_ticks.is_none() || !Self::is_same_process(identity) {
            return Ok(false);
        }
        let status = Command::new("kill")
            .arg(format!("-{signal}"))
            .arg(identity.pid.to_string())
            .status();
        match status {
            Ok(s) => Ok(s.success()),
            Err(_) => Ok(false),
        }
    }

    /// Proposal 9 / T26: Send SIGTERM only after verifying PID has not been reused.
    pub fn send_sigterm_if_same(identity: &ProcessIdentity) -> Result<bool> {
        Self::send_signal_if_same(identity, "TERM")
    }

    pub fn is_wsl_windows_mount_path(path: &str) -> bool {
        let mut components = path.strip_prefix("/mnt/").unwrap_or_default().split('/');
        let drive = components.next().unwrap_or_default().as_bytes();
        drive.len() == 1
            && drive[0].is_ascii_alphabetic()
            && components.next().is_some()
            && fs::read_to_string("/proc/sys/kernel/osrelease").is_ok_and(|release| {
                let release = release.trim().to_ascii_lowercase();
                release.contains("-microsoft") || release.contains("-wsl")
            })
    }

    pub(crate) fn is_windows_executable(path: &Path) -> bool {
        let has_exe_suffix = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"));
        let Ok(mut file) = fs::File::open(path) else {
            return has_exe_suffix;
        };
        let mut header = [0; 64];
        let Ok(bytes) = file.read(&mut header) else {
            return has_exe_suffix;
        };
        if bytes >= 4 && header.starts_with(b"\x7fELF") {
            return false;
        }
        if header.starts_with(b"#!") {
            return false;
        }
        if bytes == header.len() && header.starts_with(b"MZ") {
            let offset = u32::from_le_bytes([header[60], header[61], header[62], header[63]]);
            let mut signature = [0; 4];
            if file.seek(SeekFrom::Start(u64::from(offset))).is_ok()
                && file.read_exact(&mut signature).is_ok()
                && signature == *b"PE\0\0"
            {
                return true;
            }
        }
        has_exe_suffix
    }
}

impl ExecutionEnvironment for LocalEnvironment {
    fn prepare(&self, request: &EnvironmentRequest) -> Result<EnvironmentHandle> {
        let dir = Path::new(&request.workdir);
        if !dir.exists() {
            fs::create_dir_all(dir)?;
        }
        let canonical = fs::canonicalize(dir)?;
        if !canonical.is_dir() {
            return Err(crate::core::error::GyumuError::InvalidArgument(format!(
                "workdir '{}' is not a directory",
                canonical.display()
            )));
        }
        let canonical = canonical.to_string_lossy().into_owned();
        Ok(EnvironmentHandle {
            workdir: canonical,
            worktree_created: false,
        })
    }

    fn capabilities(&self) -> Result<EnvironmentCapabilities> {
        let git_ok = Command::new("git")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        Ok(EnvironmentCapabilities {
            kind: "local".to_string(),
            kernel_isolation: false,
            process_identity_verification: Path::new("/proc").is_dir(),
            git_worktree_available: git_ok,
        })
    }

    fn verify_stopped(&self, identity: &ProcessIdentity) -> Result<StopEvidence> {
        if !Path::new("/proc").is_dir() {
            return Ok(StopEvidence::Unknown);
        }
        let stat = match fs::read_to_string(format!("/proc/{}/stat", identity.pid)) {
            Ok(stat) => stat,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(StopEvidence::ConfirmedStopped);
            }
            Err(_) => return Ok(StopEvidence::Unknown),
        };
        let Some(fields) = stat.rsplit_once(')').map(|(_, fields)| fields.trim_start()) else {
            return Ok(StopEvidence::Unknown);
        };
        if fields.starts_with("Z ") || fields.starts_with("X ") {
            return Ok(StopEvidence::ConfirmedStopped);
        }
        let actual = fields
            .split_whitespace()
            .nth(19)
            .and_then(|value| value.parse::<u64>().ok());
        match (identity.start_time_ticks, actual) {
            (Some(expected), Some(actual)) if expected == actual => Ok(StopEvidence::StillRunning),
            (Some(_), Some(_)) => Ok(StopEvidence::ConfirmedStopped),
            _ => Ok(StopEvidence::Unknown),
        }
    }

    fn cleanup(&self, _handle: &EnvironmentHandle) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_pe_elf_and_shell_scripts() {
        let temp = tempfile::tempdir().unwrap();
        let elf = temp.path().join("linux.exe");
        fs::write(&elf, b"\x7fELF").unwrap();
        assert!(!LocalEnvironment::is_windows_executable(&elf));
        let script = temp.path().join("runner.exe");
        fs::write(&script, b"#!/bin/sh\n").unwrap();
        assert!(!LocalEnvironment::is_windows_executable(&script));
        let pe = temp.path().join("windows");
        let mut header = [0_u8; 68];
        header[..2].copy_from_slice(b"MZ");
        header[60] = 64;
        header[64..].copy_from_slice(b"PE\0\0");
        fs::write(&pe, header).unwrap();
        assert!(LocalEnvironment::is_windows_executable(&pe));
        assert!(!LocalEnvironment::is_wsl_windows_mount_path("/mnt/1/path"));
    }
}
