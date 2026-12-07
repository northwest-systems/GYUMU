pub mod agy;
pub mod claude;
pub mod codex;
pub mod mock;

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::process::Command;

use crate::context::ContextPack;
use crate::core::error::{GyumuError, Result};
use crate::core::model::ProviderKind;
use crate::environment::LocalEnvironment;
use crate::terminal::LaunchSpec;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SupportStatus {
    Supported,
    Unsupported,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderCapabilities {
    pub provider: ProviderKind,
    pub binary_path: Option<String>,
    pub version: Option<String>,
    pub available: bool,
    /// Proposal 8: True when WSL resolves a Windows `/mnt/<drive>/...` binary.
    pub cross_os_warning: Option<String>,
    pub interactive_launch: SupportStatus,
    pub initial_prompt: SupportStatus,
    pub session_scoped_settings: SupportStatus,
    pub pre_assigned_session_id: SupportStatus,
    pub official_resume: SupportStatus,
    pub official_context_usage: SupportStatus,
    pub tool_control: SupportStatus,
    pub unattended_auto_launch: SupportStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderSession {
    pub provider: ProviderKind,
    pub provider_session_id: Option<String>,
    pub workdir: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderObservation {
    pub provider_session_id: Option<String>,
    pub context_usage_ratio: Option<f64>,
    #[serde(default)]
    pub subagent_running: bool,
    #[serde(default)]
    pub inline_shell_running: bool,
}

#[derive(Debug, Clone)]
pub struct PreparedLaunch {
    pub spec: LaunchSpec,
    pub assigned_session_id: Option<String>,
}

pub trait ProviderAdapter {
    fn kind(&self) -> ProviderKind;

    fn doctor(&self) -> Result<ProviderCapabilities>;

    fn prepare(
        &self,
        context: &ContextPack,
        workdir: &str,
        base_env: BTreeMap<String, String>,
    ) -> Result<PreparedLaunch>;

    fn observe(&self, session: &ProviderSession) -> Result<ProviderObservation>;

    fn prepare_resume(
        &self,
        session: &ProviderSession,
        base_env: BTreeMap<String, String>,
    ) -> Result<LaunchSpec>;

    fn request_stop(&self, _session: &ProviderSession) -> Result<()> {
        Ok(())
    }
}

fn model_args(model: Option<&str>) -> Vec<String> {
    model
        .filter(|model| !model.trim().is_empty())
        .map_or_else(Vec::new, |model| vec!["--model".into(), model.into()])
}

pub fn preview_cli_command(provider: &str, model: Option<&str>) -> String {
    let kind = ProviderKind::parse(provider).ok();
    let program = kind.as_ref().map_or(provider, |k| k.as_str());
    let Some(model) = model.filter(|model| !model.trim().is_empty()) else {
        return program.into();
    };
    if kind == Some(ProviderKind::Mock) {
        return format!(
            "GYUMU_MODEL={} mock",
            crate::terminal::tmux::shell_quote(model)
        );
    }
    format!(
        "{program} --model {}",
        crate::terminal::tmux::shell_quote(model)
    )
}

pub fn build_adapter(kind: ProviderKind) -> Result<Box<dyn ProviderAdapter>> {
    match kind {
        ProviderKind::Codex => Ok(Box::new(codex::CodexAdapter)),
        ProviderKind::Claude => Ok(Box::new(claude::ClaudeAdapter)),
        ProviderKind::Agy => Ok(Box::new(agy::AgyAdapter)),
        ProviderKind::Mock => Ok(Box::new(mock::MockAdapter)),
        ProviderKind::Shell => Err(GyumuError::InvalidArgument(
            "shell sessions do not use an LLM ProviderAdapter".to_string(),
        )),
    }
}

pub(crate) fn which_binary(name: &str) -> Option<String> {
    #[cfg(windows)]
    {
        let path = std::env::var_os("PATH")?;
        std::env::split_paths(&path)
            .filter(|dir| dir.is_absolute())
            .flat_map(|dir| {
                ["exe", "com", "cmd", "bat"]
                    .into_iter()
                    .map(move |ext| dir.join(format!("{name}.{ext}")))
            })
            .find(|file| file.is_file())
            .map(|file| file.to_string_lossy().into_owned())
    }
    #[cfg(not(windows))]
    {
        let out = Command::new("which").arg(name).output().ok()?;
        if !out.status.success() {
            return None;
        }
        let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if path.is_empty() { None } else { Some(path) }
    }
}

pub(crate) fn probe_version(program: &str) -> Option<String> {
    let out = Command::new(program).arg("--version").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        let e = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if e.is_empty() {
            None
        } else {
            Some(e.lines().next().unwrap_or("").to_string())
        }
    } else {
        Some(s.lines().next().unwrap_or("").to_string())
    }
}

pub(crate) fn check_wsl_cross_os(binary_path: &Option<String>) -> Option<String> {
    let p = binary_path.as_deref()?;
    let resolved = std::fs::canonicalize(p).ok();
    let path = resolved
        .as_deref()
        .and_then(std::path::Path::to_str)
        .unwrap_or(p);
    if (LocalEnvironment::is_wsl_windows_mount_path(p)
        || LocalEnvironment::is_wsl_windows_mount_path(path))
        && LocalEnvironment::is_windows_executable(std::path::Path::new(path))
    {
        Some(format!(
            "WSL resolved Windows-mounted binary '{p}'; install a Linux-native binary in WSL for reliable tmux PTY signals and resize"
        ))
    } else {
        None
    }
}
