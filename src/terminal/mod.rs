pub mod osc7501;
pub mod tmux;

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::core::error::Result;
use crate::core::ids::IndividualId;
use crate::core::model::ProcessIdentity;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TerminalCapabilities {
    pub backend: String,
    pub available: bool,
    pub version: Option<String>,
    pub supports_read_only_ignore_size: bool,
    pub supports_remain_on_exit: bool,
    pub supports_detach: bool,
    pub supports_osc7501_passthrough: bool,
    pub supports_osc7577_passthrough: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TerminalHandle {
    pub socket_name: String,
    pub session_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaneHandle {
    pub socket_name: String,
    pub session_name: String,
    pub window_name: String,
    pub pane_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessHandle {
    pub pane: PaneHandle,
    pub process_identity: ProcessIdentity,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LaunchSpec {
    pub program: String,
    pub args: Vec<String>,
    pub workdir: String,
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShellSpec {
    pub shell: Option<String>,
    pub initial_command: Option<String>,
    pub workdir: String,
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachMode {
    ReadWrite,
    ReadOnly,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaneObservation {
    pub pane_id: String,
    pub window_name: String,
    pub pid: Option<u32>,
    pub dead: bool,
    pub dead_status: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TerminalObservation {
    pub server_alive: bool,
    pub session_exists: bool,
    pub attached_clients: u32,
    pub ai_pane: Option<PaneObservation>,
    pub shell_pane: Option<PaneObservation>,
}

pub trait TerminalBackend {
    fn doctor(&self) -> Result<TerminalCapabilities>;

    fn ensure_session(&self, individual: &IndividualId) -> Result<TerminalHandle>;

    fn start_ai(&self, terminal: &TerminalHandle, spec: &LaunchSpec) -> Result<ProcessHandle>;

    fn ensure_shell(&self, terminal: &TerminalHandle, spec: &ShellSpec) -> Result<PaneHandle>;

    fn start_standalone_shell(
        &self,
        terminal: &TerminalHandle,
        spec: &ShellSpec,
    ) -> Result<ProcessHandle>;

    fn observe(&self, terminal: &TerminalHandle) -> Result<TerminalObservation>;

    fn attach(&self, target: &PaneHandle, mode: AttachMode) -> Result<()>;

    fn switch(&self, target: &PaneHandle, mode: AttachMode) -> Result<()>;

    fn detach(&self, terminal: &TerminalHandle) -> Result<()>;

    fn capture(&self, target: &PaneHandle, lines: usize) -> Result<String>;

    fn send_input(&self, target: &PaneHandle, text: &str, press_enter: bool) -> Result<()>;

    fn close_pane(&self, target: &PaneHandle) -> Result<()>;

    fn close(&self, terminal: &TerminalHandle) -> Result<()>;
}
