pub mod local;
mod ttjcore;

use serde::{Deserialize, Serialize};

use crate::core::error::{GyumuError, Result};
use crate::core::ids::{IndividualId, OperationId, WorkScopeId};
use crate::core::model::{SessionMessage, WorkRef, WorkState};
use crate::profile::Profile;
use crate::store::LocalWorkRecord;
use crate::store::RuntimeStore;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextManagerCapabilities {
    pub backend: String,
    pub supports_set_work: bool,
    pub supports_checkpoint: bool,
    pub supports_successor: bool,
    pub supports_scope_collect: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Checkpoint {
    pub summary: String,
    #[serde(default)]
    pub next_step: Option<String>,
    #[serde(default)]
    pub artifact_refs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkContext {
    pub reference: WorkRef,
    pub scope_id: String,
    pub objective: String,
    pub criteria: Vec<String>,
    pub constraints: Vec<String>,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub exclusions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    pub artifact_refs: Vec<String>,
    pub knowledge_refs: Vec<String>,
    pub work_state: WorkState,
    pub checkpoint: Option<Checkpoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetWorkRequest {
    pub work_scope: WorkScopeId,
    pub individual_id: Option<IndividualId>,
    pub objective: String,
    pub criteria: Vec<String>,
    #[serde(default)]
    pub constraints: Vec<String>,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub exclusions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    #[serde(default)]
    pub artifact_refs: Vec<String>,
    #[serde(default)]
    pub knowledge_refs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SuccessorRequest {
    pub work_scope: WorkScopeId,
    pub individual_id: Option<IndividualId>,
    pub objective: String,
    pub criteria: Vec<String>,
    #[serde(default)]
    pub constraints: Vec<String>,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub exclusions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    #[serde(default)]
    pub artifact_refs: Vec<String>,
    #[serde(default)]
    pub knowledge_refs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Outcome {
    pub status: WorkState, // Completed or Canceled
    pub summary: String,
    pub evidence: Vec<String>,
    #[serde(default)]
    pub artifact_refs: Vec<String>,
    #[serde(default)]
    pub evidence_artifacts: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockerReport {
    pub reason: String,
    pub unblock_condition: Option<String>,
    #[serde(default)]
    pub block: Option<String>,
}

/// Ticket-level convergence view across independent sessions sharing a work_scope.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScopeCollection {
    pub work_scope: WorkScopeId,
    pub works: Vec<LocalWorkRecord>,
    #[serde(default)]
    pub contexts: Vec<WorkContext>,
    pub sessions: Vec<ScopeSessionSummary>,
    pub messages: Vec<SessionMessage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScopeSessionSummary {
    pub individual_id: String,
    pub kind: String,
    pub provider: String,
    pub generation: u32,
    pub runtime_state: String,
    pub label: Option<String>,
    pub work_reference: Option<String>,
}

pub trait ContextManager {
    fn initialize_if_needed(&self) -> Result<Vec<String>> {
        self.ensure_ready()
    }

    fn ensure_ready(&self) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    fn doctor(&self) -> ContextManagerDoctor;

    fn sync(&self) -> Result<ContextManagerSyncReport> {
        Ok(ContextManagerSyncReport::default())
    }

    fn bind(&self, reference: &str) -> Result<WorkContext>;

    fn bundle(
        &self,
        profile: &Profile,
        memory_provider: &dyn MemoryProvider,
        context: Option<WorkContext>,
    ) -> Result<SlotBundle> {
        let query = context.as_ref().map(|item| item.objective.clone());
        let memory = memory_provider.select_for_context(
            profile,
            query.as_slice(),
            profile.config.slots.active_memory_records,
        )?;
        Ok(SlotBundle {
            soul: soul(profile),
            memory,
            context,
        })
    }

    fn capabilities(&self) -> ContextManagerCapabilities;

    fn set_work(
        &self,
        existing: Option<&WorkRef>,
        req: &SetWorkRequest,
        operation: &OperationId,
    ) -> Result<WorkRef>;

    fn load_context(&self, work: &WorkRef) -> Result<WorkContext>;

    fn checkpoint(
        &self,
        work: &WorkRef,
        checkpoint: &Checkpoint,
        operation: &OperationId,
    ) -> Result<()>;

    fn prepare_successor(
        &self,
        request: &SuccessorRequest,
        operation: &OperationId,
    ) -> Result<WorkRef>;

    fn report_outcome(
        &self,
        work: &WorkRef,
        outcome: &Outcome,
        operation: &OperationId,
    ) -> Result<()>;

    fn report_blocked(
        &self,
        work: &WorkRef,
        blocker: &BlockerReport,
        operation: &OperationId,
    ) -> Result<()>;

    fn collect_scope(&self, scope: &WorkScopeId) -> Result<ScopeCollection>;

    /// Register a verification report artifact in the backend (returns backend artifact ID when supported).
    fn record_verification_artifact(
        &self,
        _work: &WorkRef,
        _title: &str,
        _uri: &str,
        _summary: &str,
        _operation: &OperationId,
    ) -> Result<Option<String>> {
        Ok(None)
    }

    /// Report a Finding (`issue` or `proposal`) in the backend (returns backend finding ID when supported).
    fn report_finding(
        &self,
        _work: &WorkRef,
        _kind: &str,
        _summary: &str,
        _detail: Option<&str>,
        _paths: &[String],
        _operation: &OperationId,
    ) -> Result<Option<String>> {
        Ok(None)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlotKind {
    Soul,
    Memory,
    Context,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SlotItem {
    #[serde(rename = "id")]
    pub reference: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SlotBundle {
    pub soul: SlotItem,
    pub memory: MemorySelection,
    pub context: Option<WorkContext>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SlotStatus {
    pub kind: SlotKind,
    pub state: String,
    pub references: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextManagerDoctor {
    pub backend: String,
    pub available: bool,
    pub version: Option<String>,
    pub compatible: bool,
    pub supports_successor: bool,
    pub pending: usize,
    pub warnings: Vec<String>,
    pub error: Option<String>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ContextManagerSyncReport {
    pub synced: Vec<String>,
    pub still_pending: Vec<String>,
    pub errors: Vec<String>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ContextManagerSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub home: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(flatten, skip_serializing)]
    pub(crate) legacy: ttjcore::LegacySettings,
}

impl ContextManagerSettings {
    #[allow(dead_code)]
    pub(crate) fn remove_legacy_field(table: &mut toml::Table, key: &str) {
        ttjcore::remove_legacy_field(table, key);
    }

    pub fn with_default_backend(mut self) -> Self {
        self.backend = Some(self.backend().to_owned());
        self
    }

    pub fn backend(&self) -> &str {
        self.backend.as_deref().unwrap_or(ttjcore::BACKEND)
    }

    pub fn merge(mut self, fallback: Self) -> Self {
        ttjcore::normalize_settings(&mut self);
        let mut fallback = fallback;
        ttjcore::normalize_settings(&mut fallback);
        self.backend = self.backend.or(fallback.backend);
        self.home = self.home.or(fallback.home);
        self.profile = self.profile.or(fallback.profile);
        self.project = self.project.or(fallback.project);
        self
    }
}

pub fn manager<'a>(
    settings: &ContextManagerSettings,
    store: &'a RuntimeStore,
    reference: Option<&WorkRef>,
) -> Result<Box<dyn ContextManager + 'a>> {
    let backend = reference.map_or_else(|| settings.backend(), |item| item.backend.as_str());
    if backend == "local" {
        return Ok(Box::new(local::LocalContextManager::new(store)));
    }
    if ttjcore::supports_backend(backend) {
        return Ok(Box::new(ttjcore::TtjCoreContextManager::new(
            settings, store,
        )));
    }
    Err(GyumuError::InvalidArgument(format!(
        "unknown context backend '{backend}'"
    )))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemorySelection {
    pub source: String,
    pub records: Vec<SlotItem>,
}

/// Phase 5 integration boundary: selects verified memory records within slot budget.
pub trait MemoryProvider {
    fn select_for_context(
        &self,
        profile: &Profile,
        query_terms: &[String],
        max_records: usize,
    ) -> Result<MemorySelection>;
}

/// Default provider before Phase 5: supplies Profile's verified MEMORY.md summary.
#[derive(Debug, Default, Clone, Copy)]
pub struct ProfileMemorySummaryProvider;

impl MemoryProvider for ProfileMemorySummaryProvider {
    fn select_for_context(
        &self,
        profile: &Profile,
        _query_terms: &[String],
        max_records: usize,
    ) -> Result<MemorySelection> {
        let trimmed = profile.memory_summary.trim();
        let records = if trimmed.is_empty() || max_records == 0 {
            Vec::new()
        } else {
            vec![SlotItem {
                reference: format!("profile:{}:MEMORY.md", profile.id),
                content: trimmed.to_string(),
            }]
        };
        Ok(MemorySelection {
            source: "profile_memory_md".to_string(),
            records,
        })
    }
}

pub fn validate_backend(backend: &str) -> Result<()> {
    if backend == "local" || ttjcore::supports_backend(backend) {
        return Ok(());
    }
    Err(GyumuError::InvalidArgument(format!(
        "unknown context backend '{backend}'"
    )))
}

pub fn soul(profile: &Profile) -> SlotItem {
    SlotItem {
        reference: format!("profile:{}:SOUL.md", profile.id),
        content: profile.soul.clone(),
    }
}
