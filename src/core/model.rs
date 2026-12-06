use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fmt;

use crate::core::error::{GyumuError, Result};
use crate::core::ids::{IndividualId, MessageId, OperationId, ProfileId, WorkScopeId};

/// First-class session kind: LLM individual or standalone Shell session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionKind {
    Llm,
    Shell,
}

impl SessionKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Llm => "llm",
            Self::Shell => "shell",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "llm" => Ok(Self::Llm),
            "shell" => Ok(Self::Shell),
            _ => Err(GyumuError::InvalidArgument(format!(
                "unknown session kind: {s}"
            ))),
        }
    }
}

impl fmt::Display for SessionKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    Codex,
    Claude,
    Agy,
    Mock,
    Shell,
}

impl ProviderKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Agy => "agy",
            Self::Mock => "mock",
            Self::Shell => "shell",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s.to_ascii_lowercase().as_str() {
            "codex" => Ok(Self::Codex),
            "claude" | "claude-code" => Ok(Self::Claude),
            "agy" | "antigravity" => Ok(Self::Agy),
            "mock" => Ok(Self::Mock),
            "shell" => Ok(Self::Shell),
            _ => Err(GyumuError::InvalidArgument(format!(
                "unknown provider: {s}"
            ))),
        }
    }
}

impl fmt::Display for ProviderKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Notice: No parent_id, child_ids, or split_depth (Design Principle 8 / Section 7.6).
/// work_scope loosely groups independent sessions for budget tracking and convergence only.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Individual {
    pub id: IndividualId,
    pub kind: SessionKind,
    pub profile_id: ProfileId,
    pub current_generation: u32,
    pub work_scope: WorkScopeId,
    pub label: Option<String>,
    pub workdir: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Generation {
    pub individual_id: IndividualId,
    pub number: u32,
    pub provider: ProviderKind,
    pub provider_session_id: Option<String>,
    pub work_ref: Option<WorkRef>,
    pub runtime_state: RuntimeState,
    pub context_manifest_hash: String,
    pub process_identity: Option<ProcessIdentity>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkRef {
    pub backend: String,
    pub reference: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeState {
    Prepared,
    Starting,
    Running,
    Waiting,
    Stopping,
    Exited,
    Faulted,
    Unknown,
}

impl RuntimeState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Prepared => "prepared",
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::Stopping => "stopping",
            Self::Exited => "exited",
            Self::Faulted => "faulted",
            Self::Unknown => "unknown",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "prepared" => Ok(Self::Prepared),
            "starting" => Ok(Self::Starting),
            "running" => Ok(Self::Running),
            "waiting" => Ok(Self::Waiting),
            "stopping" => Ok(Self::Stopping),
            "exited" => Ok(Self::Exited),
            "faulted" => Ok(Self::Faulted),
            "unknown" => Ok(Self::Unknown),
            _ => Err(GyumuError::InvalidArgument(format!(
                "unknown runtime state: {s}"
            ))),
        }
    }

    pub fn is_active(&self) -> bool {
        matches!(
            self,
            Self::Prepared | Self::Starting | Self::Running | Self::Waiting | Self::Stopping
        )
    }
}

impl fmt::Display for RuntimeState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

pub fn effective_runtime_state(
    main_state: RuntimeState,
    subagent_running: bool,
    inline_shell_running: bool,
) -> RuntimeState {
    if matches!(
        main_state,
        RuntimeState::Prepared | RuntimeState::Starting | RuntimeState::Waiting
    ) && (subagent_running || inline_shell_running)
    {
        RuntimeState::Running
    } else {
        main_state
    }
}

#[cfg(test)]
mod tests {
    use super::{RuntimeState, effective_runtime_state};

    #[test]
    fn effective_state_covers_every_main_and_auxiliary_state() {
        use RuntimeState::*;
        for (main, with_activity) in [
            (Prepared, Running),
            (Starting, Running),
            (Running, Running),
            (Waiting, Running),
            (Stopping, Stopping),
            (Exited, Exited),
            (Faulted, Faulted),
            (Unknown, Unknown),
        ] {
            assert_eq!(effective_runtime_state(main, false, false), main);
            for (subagent, shell) in [(true, false), (false, true), (true, true)] {
                assert_eq!(
                    effective_runtime_state(main, subagent, shell),
                    with_activity
                );
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkState {
    NotStarted,
    InProgress,
    Waiting,
    Blocked,
    Completed,
    Canceled,
}

impl WorkState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NotStarted => "not_started",
            Self::InProgress => "in_progress",
            Self::Waiting => "waiting",
            Self::Blocked => "blocked",
            Self::Completed => "completed",
            Self::Canceled => "canceled",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "not_started" => Ok(Self::NotStarted),
            "in_progress" => Ok(Self::InProgress),
            "waiting" => Ok(Self::Waiting),
            "blocked" => Ok(Self::Blocked),
            "completed" => Ok(Self::Completed),
            "canceled" => Ok(Self::Canceled),
            _ => Err(GyumuError::InvalidArgument(format!(
                "unknown work state: {s}"
            ))),
        }
    }
}

impl fmt::Display for WorkState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Proposal 9 / T26: Prevent PID reuse mis-targeting by recording OS process start time and tmux pane id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessIdentity {
    pub pid: u32,
    pub start_time_ticks: Option<u64>,
    pub tmux_pane_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TerminalSession {
    pub individual_id: IndividualId,
    pub backend: String,
    pub socket_name: String,
    pub session_handle: String,
    pub ai_handle: Option<String>,
    pub shell_handle: Option<String>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationStatus {
    Requested,
    Validated,
    IntentPersisted,
    EffectRequested,
    EffectObserved,
    Committed,
    ReconciliationRequired,
    Rejected,
}

impl OperationStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Requested => "requested",
            Self::Validated => "validated",
            Self::IntentPersisted => "intent_persisted",
            Self::EffectRequested => "effect_requested",
            Self::EffectObserved => "effect_observed",
            Self::Committed => "committed",
            Self::ReconciliationRequired => "reconciliation_required",
            Self::Rejected => "rejected",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "requested" => Ok(Self::Requested),
            "validated" => Ok(Self::Validated),
            "intent_persisted" => Ok(Self::IntentPersisted),
            "effect_requested" => Ok(Self::EffectRequested),
            "effect_observed" => Ok(Self::EffectObserved),
            "committed" => Ok(Self::Committed),
            "reconciliation_required" => Ok(Self::ReconciliationRequired),
            "rejected" => Ok(Self::Rejected),
            _ => Err(GyumuError::InvalidArgument(format!(
                "unknown operation status: {s}"
            ))),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OperationRecord {
    pub operation_id: OperationId,
    pub kind: String,
    pub payload_hash: String,
    pub payload_json: String,
    pub status: OperationStatus,
    pub result_json: Option<String>,
    pub error_message: Option<String>,
    pub actor_individual_id: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Proposal 6: Per-generation lease token (never passed to user Shell terminals).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeaseRecord {
    pub lease_token: String,
    pub individual_id: IndividualId,
    pub generation: u32,
    pub ai_pid: Option<u32>,
    pub active: bool,
    pub created_at: DateTime<Utc>,
    pub revoked_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeEvent {
    pub id: i64,
    pub individual_id: Option<String>,
    pub generation: Option<u32>,
    pub event_type: String,
    pub detail_json: String,
    pub created_at: DateTime<Utc>,
}

/// Inter-session communication message (bot-to-bot / session-to-session conversation & status sharing).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMessage {
    pub id: MessageId,
    pub work_scope: WorkScopeId,
    pub from_session: String,
    pub to_session: Option<String>, // None = broadcast to work_scope
    pub kind: String,               // "chat" | "status" | "request" | "result" | "handoff"
    pub body: String,
    pub read_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}
