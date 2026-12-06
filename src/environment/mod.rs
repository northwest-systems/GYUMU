use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;
use std::process::Command;

use crate::core::error::Result;
use crate::core::model::ProcessIdentity;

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

    /// Proposal 9 / T26: Send signal only after verifying PID has not been reused.
    pub fn send_signal_if_same(identity: &ProcessIdentity, signal: &str) -> Result<bool> {
        if !Self::is_same_process(identity) {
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
        let lower = path.to_ascii_lowercase();
        lower.starts_with("/mnt/") && lower.len() >= 7 && lower.as_bytes()[6] == b'/'
    }
}

impl ExecutionEnvironment for LocalEnvironment {
    fn prepare(&self, request: &EnvironmentRequest) -> Result<EnvironmentHandle> {
        let dir = Path::new(&request.workdir);
        if !dir.exists() {
            fs::create_dir_all(dir)?;
        }
        let canonical = fs::canonicalize(dir)
            .unwrap_or_else(|_| dir.to_path_buf())
            .to_string_lossy()
            .to_string();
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
        if Self::is_same_process(identity) {
            Ok(StopEvidence::StillRunning)
        } else {
            Ok(StopEvidence::ConfirmedStopped)
        }
    }

    fn cleanup(&self, _handle: &EnvironmentHandle) -> Result<()> {
        Ok(())
    }
}
