use serde::{Deserialize, Serialize};

use crate::context_manager::{BlockerReport, Checkpoint, Outcome, SetWorkRequest};
use crate::core::ids::{IndividualId, OperationId, ProfileId, WorkScopeId};
use crate::core::model::{ProviderKind, WorkState};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StartLlmRequest {
    pub operation_id: Option<OperationId>,
    pub provider: Option<ProviderKind>,
    pub profile: Option<ProfileId>,
    pub work_scope: Option<WorkScopeId>,
    pub label: Option<String>,
    pub workdir: Option<String>,
    pub detach: bool,
    pub auto_launched: bool,
    pub allow_shared_workdir: bool,
    pub initial_work: Option<SetWorkRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_prompt: Option<String>,
    #[serde(default)]
    pub context_ref: Option<String>,
    pub context_refs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StartLlmResult {
    pub individual_id: IndividualId,
    pub generation: u32,
    pub provider: ProviderKind,
    pub profile_id: ProfileId,
    pub work_scope: WorkScopeId,
    pub work_reference: Option<String>,
    pub tmux_socket: String,
    pub tmux_session: String,
    pub ai_pane_id: String,
    pub shell_pane_id: String,
    pub context_file: String,
    pub replayed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StartShellRequest {
    pub operation_id: Option<OperationId>,
    pub work_scope: Option<WorkScopeId>,
    pub label: Option<String>,
    pub workdir: Option<String>,
    pub shell: Option<String>,
    pub command: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StartShellResult {
    pub individual_id: IndividualId,
    pub work_scope: WorkScopeId,
    pub label: Option<String>,
    pub tmux_socket: String,
    pub tmux_session: String,
    pub shell_pane_id: String,
    pub pid: u32,
    pub replayed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SplitWorkSpec {
    pub objective: String,
    pub criteria: Vec<String>,
    #[serde(default)]
    pub constraints: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SplitRequest {
    pub operation_id: Option<OperationId>,
    pub reason: String,
    #[serde(default)]
    pub profile: Option<ProfileId>,
    #[serde(default)]
    pub provider: Option<ProviderKind>,
    #[serde(default)]
    pub work_scope: Option<WorkScopeId>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub workdir: Option<String>,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub allow_shared_workdir: bool,
    pub work: SplitWorkSpec,
    #[serde(default)]
    pub context_refs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RebirthRequest {
    pub operation_id: Option<OperationId>,
    pub reason: String,
    #[serde(default)]
    pub provider: Option<ProviderKind>,
    #[serde(default)]
    pub checkpoint: Option<Checkpoint>,
    #[serde(default)]
    pub context_refs: Vec<String>,
    #[serde(default)]
    pub clear_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RebirthTransitionPayload {
    pub individual_id: IndividualId,
    pub from_generation: u32,
    pub request: RebirthRequest,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RebirthResult {
    pub operation_id: OperationId,
    pub individual_id: IndividualId,
    pub previous_generation: u32,
    pub new_generation: u32,
    pub status: String, // "scheduled" | "committed"
    pub context_file: Option<String>,
    pub replayed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FinishRequest {
    pub operation_id: Option<OperationId>,
    pub status: Option<WorkState>,
    pub summary: String,
    pub evidence: Vec<String>,
    #[serde(default)]
    pub artifact_refs: Vec<String>,
    #[serde(default)]
    pub stop_ai: bool,
}

impl FinishRequest {
    pub fn to_outcome(&self) -> Outcome {
        Outcome {
            status: self.status.unwrap_or(WorkState::Completed),
            summary: self.summary.clone(),
            evidence: self.evidence.clone(),
            artifact_refs: self.artifact_refs.clone(),
            evidence_artifacts: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockRequest {
    pub operation_id: Option<OperationId>,
    pub reason: String,
    pub unblock_condition: Option<String>,
    #[serde(default)]
    pub block: Option<String>,
}

impl BlockRequest {
    pub fn to_blocker(&self) -> BlockerReport {
        BlockerReport {
            reason: self.reason.clone(),
            unblock_condition: self.unblock_condition.clone(),
            block: self.block.clone(),
        }
    }
}
