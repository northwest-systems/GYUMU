mod verify;
pub use verify::*;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::context::{ContextBuildRequest, ContextBuilder};
use crate::context_manager::{
    self, Checkpoint, ContextManager, ContextManagerDoctor, ContextManagerSyncReport,
    ScopeCollection, SetWorkRequest, SlotItem, SlotKind, SlotStatus, SuccessorRequest, WorkContext,
};
use crate::core::config::EffectiveConfig;
use crate::core::error::{GyumuError, Result};
use crate::core::ids::{IndividualId, MessageId, OperationId, ProfileId, WorkScopeId};
use crate::core::model::{
    Generation, Individual, LeaseRecord, OperationStatus, ProviderKind, RuntimeState, SessionKind,
    SessionMessage, TerminalSession, WorkRef, WorkState, effective_runtime_state,
};
use crate::environment::{
    EnvironmentCapabilities, EnvironmentRequest, ExecutionEnvironment, LocalEnvironment,
    StopEvidence,
};
use crate::lifecycle::{
    BlockRequest, FinishRequest, RebirthRequest, RebirthResult, RebirthTransitionPayload,
    SplitRequest, StartLlmRequest, StartLlmResult, StartShellRequest, StartShellResult,
};
use crate::memory::MemoryStore;
use crate::profile::{Profile, ProfileStore, is_link};
use crate::provider::{ProviderCapabilities, ProviderSession, build_adapter};
use crate::store::{LocalWorkRecord, OperationBegin, RuntimeStore};
use crate::terminal::tmux::TmuxBackend;
use crate::terminal::{
    AttachMode, PaneHandle, ShellSpec, TerminalBackend, TerminalCapabilities, TerminalHandle,
    TerminalObservation,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorReport {
    pub project_name: String,
    pub project_id: String,
    pub context_backend: String,
    pub terminal: TerminalCapabilities,
    pub environment: EnvironmentCapabilities,
    pub providers: Vec<ProviderCapabilities>,
    #[serde(default)]
    pub external_instructions: Vec<crate::environment::ExternalInstructionFile>,
    pub healthy: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionStatusRow {
    pub id: IndividualId,
    pub kind: SessionKind,
    pub generation: u32,
    pub provider: ProviderKind,
    pub profile: ProfileId,
    pub work_scope: WorkScopeId,
    pub label: Option<String>,
    pub runtime_state: RuntimeState,
    pub subagent_running: bool,
    pub inline_shell_running: bool,
    pub effective_state: RuntimeState,
    pub work_backend: String,
    pub work_state: Option<WorkState>,
    pub attached: bool,
    pub shell_alive: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InspectReport {
    pub individual: Individual,
    pub generation: Generation,
    pub terminal_session: Option<TerminalSession>,
    pub terminal_observation: Option<TerminalObservation>,
    pub subagent_running: bool,
    pub inline_shell_running: bool,
    pub effective_state: RuntimeState,
    pub work: Option<LocalWorkRecord>,
    pub unread_messages: usize,
    pub transition_in_progress: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallerIdentity {
    pub individual_id: IndividualId,
    pub generation: u32,
    #[serde(skip_serializing, default)]
    pub lease_token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShellWaitResult {
    pub individual_id: IndividualId,
    pub finished: bool,
    pub exit_status: Option<i32>,
    pub runtime_state: RuntimeState,
    pub output_tail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoverReport {
    pub individual_id: IndividualId,
    pub previous_state: RuntimeState,
    pub observed_state: RuntimeState,
    pub terminal_alive: bool,
    pub cleared_stale_transition: bool,
    pub notes: Vec<String>,
}

pub struct GyumuRuntime {
    pub config: EffectiveConfig,
    pub store: RuntimeStore,
    pub memory: MemoryStore,
    pub profiles: ProfileStore,
    pub terminal: TmuxBackend,
    pub env: LocalEnvironment,
}

impl GyumuRuntime {
    pub fn open(project_root: &Path, explicit_data_root: Option<&Path>) -> Result<Self> {
        Self::from_config(EffectiveConfig::load(project_root, explicit_data_root)?)
    }

    pub fn init(project_root: &Path, explicit_data_root: Option<&Path>) -> Result<Self> {
        Self::init_with_backend(project_root, explicit_data_root, None)
    }

    pub fn init_with_backend(
        project_root: &Path,
        explicit_data_root: Option<&Path>,
        backend: Option<&str>,
    ) -> Result<Self> {
        let runtime = Self::from_config(EffectiveConfig::init_project(
            project_root,
            explicit_data_root,
            backend,
        )?)?;
        for warning in runtime.context_manager(None)?.ensure_ready()? {
            eprintln!("Warning: {warning}");
        }
        Ok(runtime)
    }

    fn from_config(config: EffectiveConfig) -> Result<Self> {
        context_manager::validate_backend(config.context_manager.backend())?;
        config.paths.ensure_dirs()?;
        let store = RuntimeStore::open(&config.paths.runtime_db_path)?;
        let profiles = ProfileStore::new(&config.paths.profiles_dir);
        profiles.ensure_default()?;
        let memory = MemoryStore::open(&config.paths.memory_db_path, &config.paths.profiles_dir)?;
        let terminal = TmuxBackend::new(config.paths.tmux_socket.clone());
        Ok(Self {
            config,
            store,
            memory,
            profiles,
            terminal,
            env: LocalEnvironment,
        })
    }

    fn context_manager(&self, reference: Option<&WorkRef>) -> Result<Box<dyn ContextManager + '_>> {
        context_manager::manager(&self.config.context_manager, &self.store, reference)
    }

    pub fn slots_doctor(&self) -> Result<ContextManagerDoctor> {
        Ok(self.context_manager(None)?.doctor())
    }

    pub fn slots_sync(&self) -> Result<ContextManagerSyncReport> {
        self.context_manager(None)?.sync()
    }

    pub fn bind_context(&self, id: &IndividualId, reference: &str) -> Result<WorkContext> {
        let generation = self.context_generation(id)?;
        let context = self.context_manager(None)?.bind(reference)?;
        self.store
            .update_generation_work_ref(id, generation.number, &context.reference)?;
        self.store.record_event(
            Some(id),
            Some(generation.number),
            "context.bound",
            &json!(context.reference),
        )?;
        Ok(context)
    }

    pub fn inspect_context(&self, id: &IndividualId) -> Result<Option<WorkContext>> {
        let generation = self.context_generation(id)?;
        generation
            .work_ref
            .as_ref()
            .map(|reference| {
                self.context_manager(Some(reference))?
                    .load_context(reference)
            })
            .transpose()
    }

    pub fn show_soul(&self, profile: &ProfileId) -> Result<SlotItem> {
        let profile = self.profiles.load(profile)?;
        Ok(context_manager::soul(&profile))
    }

    pub fn list_slots(&self, id: &IndividualId) -> Result<Vec<SlotStatus>> {
        let individual = self
            .store
            .get_individual(id)?
            .ok_or_else(|| GyumuError::NotFound(format!("individual '{id}'")))?;
        let generation = self.context_generation(id)?;
        let profile = self.profiles.load(&individual.profile_id)?;
        let context = self.inspect_context(id);
        let manager = self.context_manager(generation.work_ref.as_ref())?;
        let bundle = manager.bundle(
            &profile,
            &self.memory,
            context.as_ref().ok().cloned().flatten(),
        )?;
        let memory_references = bundle
            .memory
            .records
            .into_iter()
            .map(|item| item.reference)
            .collect::<Vec<_>>();
        let (context_state, error) = match context {
            Ok(Some(item)) => (item.work_state.as_str().to_owned(), None),
            Ok(None) => ("empty".to_owned(), None),
            Err(error) => ("unavailable".to_owned(), Some(error.to_string())),
        };
        Ok(vec![
            SlotStatus {
                kind: SlotKind::Soul,
                state: "available".to_owned(),
                references: vec![bundle.soul.reference],
                error: None,
            },
            SlotStatus {
                kind: SlotKind::Memory,
                state: if memory_references.is_empty() {
                    "empty"
                } else {
                    "available"
                }
                .to_owned(),
                references: memory_references,
                error: None,
            },
            SlotStatus {
                kind: SlotKind::Context,
                state: context_state,
                references: generation
                    .work_ref
                    .into_iter()
                    .map(|item| item.reference)
                    .collect(),
                error,
            },
        ])
    }

    fn context_generation(&self, id: &IndividualId) -> Result<Generation> {
        self.store
            .get_current_generation(id)?
            .ok_or_else(|| GyumuError::NotFound(format!("generation for '{id}'")))
    }

    pub fn doctor(&self) -> Result<DoctorReport> {
        let terminal = self.terminal.doctor()?;
        let environment = self.env.capabilities()?;
        let mut providers = Vec::new();
        for kind in [
            ProviderKind::Codex,
            ProviderKind::Claude,
            ProviderKind::Agy,
            ProviderKind::Mock,
        ] {
            let adapter = build_adapter(kind)?;
            providers.push(adapter.doctor()?);
        }
        let healthy = terminal.available;
        Ok(DoctorReport {
            project_name: self.config.project_name.clone(),
            project_id: self.config.paths.project_id.clone(),
            context_backend: self.config.context_manager.backend().to_owned(),
            terminal,
            environment,
            providers,
            external_instructions: crate::environment::detect_external_instructions(
                &self.config.paths.project_root,
            ),
            healthy,
        })
    }

    // ---- Caller Lease Verification (Proposal 6) ----

    pub fn resolve_caller_from_env(&self, check_pid_tree: bool) -> Result<CallerIdentity> {
        let token = std::env::var("GYUMU_LEASE_TOKEN").map_err(|_| {
            GyumuError::Unauthorized(
                "missing GYUMU_LEASE_TOKEN (user Shell terminals do not inherit AI self-operation authority)".to_string(),
            )
        })?;
        let env_ind = std::env::var("GYUMU_INDIVIDUAL_ID")
            .ok()
            .and_then(|id| IndividualId::parse(id).ok())
            .ok_or_else(|| {
                GyumuError::Unauthorized("missing or invalid GYUMU_INDIVIDUAL_ID".into())
            })?;
        let env_gen = std::env::var("GYUMU_GENERATION")
            .ok()
            .and_then(|value| value.parse::<u32>().ok())
            .ok_or_else(|| {
                GyumuError::Unauthorized("missing or invalid GYUMU_GENERATION".into())
            })?;
        self.verify_lease_token(&token, Some(&env_ind), Some(env_gen), check_pid_tree)
    }

    pub fn verify_lease_token(
        &self,
        lease_token: &str,
        expected_individual: Option<&IndividualId>,
        expected_generation: Option<u32>,
        check_pid_tree: bool,
    ) -> Result<CallerIdentity> {
        let lease: LeaseRecord =
            self.store
                .verify_lease(lease_token, expected_individual, expected_generation)?;
        if check_pid_tree {
            if let Some(ai_pid) = lease.ai_pid {
                let my_pid = std::process::id();
                if Path::new("/proc").is_dir()
                    && !LocalEnvironment::is_descendant_of(my_pid, ai_pid)
                {
                    return Err(GyumuError::Unauthorized(format!(
                        "caller pid {my_pid} is not a descendant of active AI pane pid {ai_pid}"
                    )));
                }
            }
        }
        Ok(CallerIdentity {
            individual_id: lease.individual_id,
            generation: lease.generation,
            lease_token: lease.lease_token,
        })
    }

    // ---- Launch LLM Individual (Phase 1 / 2 / 3) ----

    pub fn start_llm(
        &self,
        req: StartLlmRequest,
        actor_individual_id: Option<&str>,
    ) -> Result<StartLlmResult> {
        let op_id = req
            .operation_id
            .clone()
            .unwrap_or_else(|| OperationId::generate("start"));
        let payload_json = serde_json::to_string(&req)?;
        match self
            .store
            .begin_operation(&op_id, "start_llm", &payload_json, actor_individual_id)?
        {
            OperationBegin::Replay(rec) => {
                if let Some(res_json) = rec.result_json {
                    let mut parsed: StartLlmResult = serde_json::from_str(&res_json)?;
                    parsed.replayed = true;
                    return Ok(parsed);
                }
                return Err(GyumuError::Conflict(format!(
                    "operation '{op_id}' is in state {:?} without result",
                    rec.status
                )));
            }
            OperationBegin::Proceed(_) => {}
        }

        let outcome = self.execute_start_llm(&op_id, &req);
        match outcome {
            Ok(res) => Ok(res),
            Err(e) => {
                let _ = self.store.update_operation_status(
                    &op_id,
                    OperationStatus::Rejected,
                    None,
                    Some(&e.to_string()),
                );
                Err(e)
            }
        }
    }

    fn execute_start_llm(
        &self,
        op_id: &OperationId,
        req: &StartLlmRequest,
    ) -> Result<StartLlmResult> {
        // Refresh states first so stale dead sessions do not block capacity erroneously.
        let _ = self.sync_all_observations();

        let profile_id = req
            .profile
            .clone()
            .unwrap_or_else(ProfileId::default_profile);
        let profile = self.profiles.load(&profile_id)?;
        let provider = match req.provider {
            Some(p) => p,
            None => profile
                .default_provider()
                .unwrap_or(self.config.default_provider),
        };
        let workdir_req = req
            .workdir
            .clone()
            .unwrap_or_else(|| self.config.paths.project_root.to_string_lossy().to_string());
        let env_handle = self.env.prepare(&EnvironmentRequest {
            workdir: workdir_req,
            read_only: false,
            use_worktree: false,
        })?;

        for warning in self.context_manager(None)?.initialize_if_needed()? {
            eprintln!("Warning: {warning}");
        }
        let manager = self.context_manager(None)?;
        let bound_context = req
            .context_ref
            .as_deref()
            .map(|reference| manager.bind(reference))
            .transpose()?;
        let work_scope = match (&req.work_scope, &bound_context) {
            (Some(scope), _) => scope.clone(),
            (None, Some(context)) => WorkScopeId::parse(&context.scope_id)?,
            (None, None) => WorkScopeId::generate(),
        };
        let reservation = self.store.immediate_transaction()?;
        if !req.allow_shared_workdir {
            let conflicts = self
                .store
                .find_active_llm_using_workdir(&env_handle.workdir, None)?;
            if !conflicts.is_empty() {
                return Err(GyumuError::Conflict(format!(
                    "workdir '{}' already has active writable LLM session(s): {:?}",
                    env_handle.workdir,
                    conflicts.iter().map(|c| c.as_str()).collect::<Vec<_>>()
                )));
            }
        }

        self.check_launch_limits(&profile, &work_scope, req.auto_launched)?;
        self.store
            .update_operation_status(op_id, OperationStatus::Validated, None, None)?;

        let individual_id = self.store.next_individual_id(SessionKind::Llm)?;
        let work_context = if let (None, Some(init_work)) = (&bound_context, &req.initial_work) {
            let mut work = init_work.clone();
            work.work_scope = work_scope.clone();
            work.individual_id = Some(individual_id.clone());
            let reference = if req.auto_launched {
                manager.prepare_successor(
                    &SuccessorRequest {
                        work_scope: work.work_scope,
                        individual_id: work.individual_id,
                        objective: work.objective,
                        criteria: work.criteria,
                        constraints: work.constraints,
                        paths: work.paths,
                        exclusions: work.exclusions,
                        instructions: work.instructions,
                        artifact_refs: work.artifact_refs,
                        knowledge_refs: work.knowledge_refs,
                    },
                    op_id,
                )?
            } else {
                manager.set_work(None, &work, op_id)?
            };
            Some(manager.load_context(&reference)?)
        } else {
            bound_context
        };
        let work_ref = work_context.as_ref().map(|item| item.reference.clone());
        let slots = manager.bundle(&profile, &self.memory, work_context)?;

        let gen_dir = self.checked_generation_dir(&individual_id, 1)?;
        let context_pack = ContextBuilder::build(ContextBuildRequest {
            individual_id: &individual_id,
            generation: 1,
            work_scope: &work_scope,
            profile: &profile,
            slots: &slots,
            extra_context_refs: &req.context_refs,
            initial_prompt: req.initial_prompt.as_deref(),
            workdir: &env_handle.workdir,
            generation_dir: &gen_dir,
        })?;

        let now = Utc::now();
        let ind = Individual {
            id: individual_id.clone(),
            kind: SessionKind::Llm,
            profile_id: profile_id.clone(),
            current_generation: 1,
            work_scope: work_scope.clone(),
            label: req.label.clone(),
            workdir: env_handle.workdir.clone(),
            created_at: now,
            updated_at: now,
        };
        self.store.insert_individual(&ind)?;

        let lease = self.store.issue_lease(&individual_id, 1, None)?;
        let base_env = self.build_ai_env(
            &individual_id,
            1,
            &profile_id,
            &work_scope,
            &lease.lease_token,
        );
        let adapter = build_adapter(provider)?;
        let prepared = adapter.prepare(&context_pack, &env_handle.workdir, base_env)?;

        let gen_rec = Generation {
            individual_id: individual_id.clone(),
            number: 1,
            provider,
            provider_session_id: prepared.assigned_session_id.clone(),
            work_ref: work_ref.clone(),
            runtime_state: RuntimeState::Prepared,
            context_manifest_hash: context_pack.manifest.sha256.clone(),
            process_identity: None,
            created_at: now,
            updated_at: now,
        };
        self.store.insert_generation(&gen_rec)?;
        self.store
            .update_operation_status(op_id, OperationStatus::IntentPersisted, None, None)?;

        self.store
            .record_launch(&work_scope, &individual_id, 1, req.auto_launched)?;
        self.store
            .update_operation_status(op_id, OperationStatus::EffectRequested, None, None)?;
        let term_handle = self.terminal.ensure_session(&individual_id)?;
        reservation.commit()?;

        let launched = (|| {
            let ai_proc = self.terminal.start_ai(&term_handle, &prepared.spec)?;
            let shell_pane = self.terminal.ensure_shell(
                &term_handle,
                &ShellSpec {
                    shell: None,
                    initial_command: None,
                    workdir: env_handle.workdir.clone(),
                    env: self.build_shell_env(&individual_id, &work_scope),
                },
            )?;

            let tx = self.store.immediate_transaction()?;
            self.store
                .update_lease_pid(&lease.lease_token, ai_proc.process_identity.pid)?;
            self.store.update_generation_state(
                &individual_id,
                1,
                RuntimeState::Running,
                Some(&ai_proc.process_identity),
            )?;
            self.store.upsert_terminal_session(&TerminalSession {
                individual_id: individual_id.clone(),
                backend: "tmux".to_string(),
                socket_name: term_handle.socket_name.clone(),
                session_handle: term_handle.session_name.clone(),
                ai_handle: Some(ai_proc.pane.pane_id.clone()),
                shell_handle: Some(shell_pane.pane_id.clone()),
                updated_at: Utc::now(),
            })?;
            self.store.record_event(
                Some(&individual_id),
                Some(1),
                "individual.started",
                &json!({
                    "provider": provider.as_str(),
                    "profile": profile_id.as_str(),
                    "work_scope": work_scope.as_str(),
                    "auto_launched": req.auto_launched
                }),
            )?;
            self.store.update_operation_status(
                op_id,
                OperationStatus::EffectObserved,
                None,
                None,
            )?;

            let result = StartLlmResult {
                individual_id: individual_id.clone(),
                generation: 1,
                provider,
                profile_id,
                work_scope,
                work_reference: work_ref.map(|w| w.reference),
                tmux_socket: term_handle.socket_name.clone(),
                tmux_session: term_handle.session_name.clone(),
                ai_pane_id: ai_proc.pane.pane_id,
                shell_pane_id: shell_pane.pane_id,
                context_file: context_pack.context_file.to_string_lossy().to_string(),
                replayed: false,
            };
            self.store.update_operation_status(
                op_id,
                OperationStatus::Committed,
                Some(&serde_json::to_string(&result)?),
                None,
            )?;
            tx.commit()?;
            Ok(result)
        })();
        if launched.is_err() {
            let close = self.terminal.close(&term_handle);
            self.rollback_launch(&individual_id, 1)?;
            close?;
        }
        launched
    }

    fn rollback_launch(&self, individual_id: &IndividualId, generation: u32) -> Result<()> {
        let tx = self.store.immediate_transaction()?;
        self.store
            .revoke_leases_for_generation(individual_id, generation)?;
        self.store.update_generation_state(
            individual_id,
            generation,
            RuntimeState::Faulted,
            None,
        )?;
        self.store.discard_launch(individual_id, generation)?;
        tx.commit()?;
        Ok(())
    }

    // ---- Standalone Shell Sessions (Timeout-free long-running execution & monitoring) ----

    pub fn start_shell(
        &self,
        req: StartShellRequest,
        actor_individual_id: Option<&str>,
    ) -> Result<StartShellResult> {
        let actor = actor_individual_id
            .map(|actor| {
                let id = IndividualId::parse(actor)?;
                let individual = self
                    .store
                    .get_individual(&id)?
                    .filter(|individual| individual.kind == SessionKind::Llm)
                    .ok_or_else(|| {
                        GyumuError::Unauthorized(format!("invalid LLM shell actor '{id}'"))
                    })?;
                let profile = self.profiles.load(&individual.profile_id)?;
                if !profile.config.policy.allow_shell_launch {
                    return Err(GyumuError::Unauthorized(format!(
                        "profile '{}' does not allow launching shell sessions",
                        individual.profile_id
                    )));
                }
                Ok(individual)
            })
            .transpose()?;
        let op_id = req
            .operation_id
            .clone()
            .unwrap_or_else(|| OperationId::generate("shell"));
        let payload_json = serde_json::to_string(&req)?;
        match self.store.begin_operation(
            &op_id,
            "start_shell",
            &payload_json,
            actor_individual_id,
        )? {
            OperationBegin::Replay(rec) => {
                if let Some(res_json) = rec.result_json {
                    let mut parsed: StartShellResult = serde_json::from_str(&res_json)?;
                    parsed.replayed = true;
                    return Ok(parsed);
                }
                return Err(GyumuError::Conflict(format!(
                    "operation '{op_id}' is in state {:?} without result",
                    rec.status
                )));
            }
            OperationBegin::Proceed(_) => {}
        }

        let launched = self.execute_start_shell(&op_id, req, actor.as_ref());
        if let Err(error) = &launched {
            self.store.update_operation_status(
                &op_id,
                OperationStatus::Rejected,
                None,
                Some(&error.to_string()),
            )?;
        }
        launched
    }

    fn execute_start_shell(
        &self,
        op_id: &OperationId,
        req: StartShellRequest,
        actor: Option<&Individual>,
    ) -> Result<StartShellResult> {
        let work_scope = req
            .work_scope
            .clone()
            .or_else(|| {
                actor
                    .as_ref()
                    .map(|individual| individual.work_scope.clone())
            })
            .unwrap_or_else(WorkScopeId::generate);
        let workdir_req = req
            .workdir
            .clone()
            .unwrap_or_else(|| self.config.paths.project_root.to_string_lossy().to_string());
        let env_handle = self.env.prepare(&EnvironmentRequest {
            workdir: workdir_req,
            read_only: false,
            use_worktree: false,
        })?;
        let reservation = self.store.immediate_transaction()?;
        let individual_id = self.store.next_individual_id(SessionKind::Shell)?;
        let now = Utc::now();

        let ind = Individual {
            id: individual_id.clone(),
            kind: SessionKind::Shell,
            profile_id: ProfileId::default_profile(),
            current_generation: 1,
            work_scope: work_scope.clone(),
            label: req.label.clone(),
            workdir: env_handle.workdir.clone(),
            created_at: now,
            updated_at: now,
        };
        self.store.insert_individual(&ind)?;
        self.store.insert_generation(&Generation {
            individual_id: individual_id.clone(),
            number: 1,
            provider: ProviderKind::Shell,
            provider_session_id: None,
            work_ref: None,
            runtime_state: RuntimeState::Prepared,
            context_manifest_hash: String::new(),
            process_identity: None,
            created_at: now,
            updated_at: now,
        })?;
        self.store
            .update_operation_status(op_id, OperationStatus::IntentPersisted, None, None)?;

        let term_handle = self.terminal.ensure_session(&individual_id)?;
        reservation.commit()?;
        let launched: Result<StartShellResult> = (|| {
            let shell_proc = self.terminal.start_standalone_shell(
                &term_handle,
                &ShellSpec {
                    shell: req.shell.clone(),
                    initial_command: req.command.clone(),
                    workdir: env_handle.workdir,
                    env: self.build_shell_env(&individual_id, &work_scope),
                },
            )?;

            let tx = self.store.immediate_transaction()?;
            self.store.update_generation_state(
                &individual_id,
                1,
                RuntimeState::Running,
                Some(&shell_proc.process_identity),
            )?;
            self.store.upsert_terminal_session(&TerminalSession {
                individual_id: individual_id.clone(),
                backend: "tmux".to_string(),
                socket_name: term_handle.socket_name.clone(),
                session_handle: term_handle.session_name.clone(),
                ai_handle: None,
                shell_handle: Some(shell_proc.pane.pane_id.clone()),
                updated_at: Utc::now(),
            })?;
            self.store.record_event(
                Some(&individual_id),
                Some(1),
                "shell.started",
                &json!({
                    "work_scope": work_scope.as_str(),
                    "label": req.label,
                    "command": req.command
                }),
            )?;

            let result = StartShellResult {
                individual_id: individual_id.clone(),
                work_scope,
                label: req.label,
                tmux_socket: term_handle.socket_name.clone(),
                tmux_session: term_handle.session_name.clone(),
                shell_pane_id: shell_proc.pane.pane_id,
                pid: shell_proc.process_identity.pid,
                replayed: false,
            };
            let res_json = serde_json::to_string(&result)?;
            self.store.update_operation_status(
                op_id,
                OperationStatus::Committed,
                Some(&res_json),
                None,
            )?;
            tx.commit()?;
            Ok(result)
        })();
        if launched.is_err() {
            let close = self.terminal.close(&term_handle);
            self.rollback_launch(&individual_id, 1)?;
            close?;
        }
        launched
    }

    /// Wait up to `timeout_secs` for a shell session command to finish without killing it on timeout.
    pub fn wait_shell(
        &self,
        id: &IndividualId,
        timeout_secs: u64,
        tail_lines: usize,
    ) -> Result<ShellWaitResult> {
        let deadline = Instant::now() + Duration::from_secs(timeout_secs);
        loop {
            let obs = self.observe_individual(id)?;
            let pane = obs.and_then(|o| o.shell_pane);
            if let Some(p) = &pane {
                if p.dead {
                    let state = match p.dead_status {
                        Some(0) => RuntimeState::Exited,
                        _ => RuntimeState::Faulted,
                    };
                    self.store.update_generation_state(id, 1, state, None)?;
                    let tail = self.peek(id, true, tail_lines).unwrap_or_default();
                    return Ok(ShellWaitResult {
                        individual_id: id.clone(),
                        finished: true,
                        exit_status: p.dead_status,
                        runtime_state: state,
                        output_tail: tail,
                    });
                }
            } else {
                let tail = self.peek(id, true, tail_lines).unwrap_or_default();
                return Ok(ShellWaitResult {
                    individual_id: id.clone(),
                    finished: true,
                    exit_status: None,
                    runtime_state: RuntimeState::Unknown,
                    output_tail: tail,
                });
            }
            if Instant::now() >= deadline {
                let tail = self.peek(id, true, tail_lines).unwrap_or_default();
                return Ok(ShellWaitResult {
                    individual_id: id.clone(),
                    finished: false,
                    exit_status: None,
                    runtime_state: RuntimeState::Running,
                    output_tail: tail,
                });
            }
            thread::sleep(Duration::from_millis(150));
        }
    }

    // ---- Split (Phase 4: Independent session, NO parent/child links) ----

    pub fn split(
        &self,
        caller_id: Option<&IndividualId>,
        req: SplitRequest,
    ) -> Result<StartLlmResult> {
        let caller_ind = caller_id
            .map(|id| self.store.get_individual(id))
            .transpose()?
            .flatten();
        let profile_id = req
            .profile
            .clone()
            .or_else(|| caller_ind.as_ref().map(|i| i.profile_id.clone()))
            .unwrap_or_else(ProfileId::default_profile);
        let profile = self.profiles.load(&profile_id)?;
        if !profile.config.policy.allow_split
            || !profile.config.policy.allow_auto_split
            || caller_ind
                .as_ref()
                .map(|caller| self.profiles.load(&caller.profile_id))
                .transpose()?
                .is_some_and(|caller| {
                    !caller.config.policy.allow_split || !caller.config.policy.allow_auto_split
                })
        {
            return Err(GyumuError::Unauthorized(format!(
                "profile '{profile_id}' policy disallows split"
            )));
        }

        let work_scope = req
            .work_scope
            .clone()
            .or_else(|| caller_ind.as_ref().map(|i| i.work_scope.clone()))
            .unwrap_or_else(WorkScopeId::generate);

        let provider = match req.provider {
            Some(p) => Some(p),
            None => {
                if let Some(cid) = caller_id {
                    self.store.get_current_generation(cid)?.map(|g| g.provider)
                } else {
                    None
                }
            }
        };

        let start_req = StartLlmRequest {
            operation_id: req.operation_id.clone(),
            provider,
            profile: Some(profile_id),
            work_scope: Some(work_scope.clone()),
            label: req.label.clone().or_else(|| Some(req.reason.clone())),
            workdir: req.workdir.clone(),
            detach: true,
            auto_launched: true,
            allow_shared_workdir: req.allow_shared_workdir,
            initial_prompt: None,
            initial_work: Some(SetWorkRequest {
                work_scope,
                individual_id: None,
                objective: req.work.objective,
                criteria: req.work.criteria,
                constraints: req.work.constraints,
                paths: Vec::new(),
                exclusions: Vec::new(),
                instructions: None,
                artifact_refs: req.context_refs.clone(),
                knowledge_refs: Vec::new(),
            }),
            context_ref: None,
            context_refs: req.context_refs,
        };

        // Record split origin ONLY in audit events, NEVER as parent/child relationship (Section 7.6).
        let res = self.start_llm(start_req, caller_id.map(|i| i.as_str()))?;
        if !res.replayed {
            self.store.record_event(
                Some(&res.individual_id),
                Some(1),
                "individual.split_created",
                &json!({
                    "origin_logged_only": caller_id.map(|i| i.as_str()),
                    "reason": req.reason,
                    "read_only": req.read_only
                }),
            )?;
        }
        Ok(res)
    }

    // ---- Rebirth / Fine-grained Clear (Phase 3 + Proposal 2 two-stage handoff) ----

    pub fn request_rebirth(
        &self,
        individual_id: &IndividualId,
        req: RebirthRequest,
        async_handoff: bool,
    ) -> Result<RebirthResult> {
        let ind = self
            .store
            .get_individual(individual_id)?
            .ok_or_else(|| GyumuError::NotFound(format!("individual '{individual_id}'")))?;
        if ind.kind != SessionKind::Llm {
            return Err(GyumuError::InvalidArgument(
                "rebirth applies only to LLM sessions".to_string(),
            ));
        }

        let op_id = req
            .operation_id
            .clone()
            .unwrap_or_else(|| OperationId::generate("rebirth"));
        let transition_payload = RebirthTransitionPayload {
            individual_id: individual_id.clone(),
            from_generation: ind.current_generation,
            request: req.clone(),
        };
        let payload_json = serde_json::to_string(&transition_payload)?;

        match self.store.begin_operation(
            &op_id,
            "rebirth",
            &payload_json,
            Some(individual_id.as_str()),
        )? {
            OperationBegin::Replay(rec) => {
                if let Some(res_json) = rec.result_json {
                    let mut result: RebirthResult = serde_json::from_str(&res_json)?;
                    result.replayed = true;
                    return Ok(result);
                }
                if matches!(
                    rec.status,
                    OperationStatus::ReconciliationRequired | OperationStatus::Rejected
                ) {
                    return Err(GyumuError::Conflict(format!(
                        "rebirth '{op_id}' is {}",
                        rec.status.as_str()
                    )));
                }
                let original: RebirthTransitionPayload = serde_json::from_str(&rec.payload_json)?;
                return Ok(RebirthResult {
                    operation_id: op_id,
                    individual_id: individual_id.clone(),
                    previous_generation: original.from_generation,
                    new_generation: original.from_generation + 1,
                    status: rec.status.as_str().to_string(),
                    context_file: None,
                    replayed: true,
                });
            }
            OperationBegin::Proceed(_) => {}
        }

        let schedule = (|| {
            let profile = self.profiles.load(&ind.profile_id)?;
            if !profile.config.policy.allow_rebirth {
                return Err(GyumuError::Unauthorized(format!(
                    "profile '{}' policy disallows rebirth",
                    ind.profile_id
                )));
            }
            let tx = self.store.immediate_transaction()?;
            if self
                .store
                .get_individual(individual_id)?
                .is_none_or(|current| current.current_generation != ind.current_generation)
            {
                return Err(GyumuError::Conflict(format!(
                    "generation of '{individual_id}' changed"
                )));
            }
            self.check_rebirth_limits(&profile, &ind.work_scope)?;
            self.store.acquire_transition_lock(individual_id, &op_id)?;
            tx.commit()?;

            if let Some(checkpoint) = &req.checkpoint
                && let Some(reference) = self.context_generation(individual_id)?.work_ref
            {
                let handoff = OperationId::parse(format!("{op_id}-handoff"))?;
                self.context_manager(Some(&reference))?
                    .checkpoint(&reference, checkpoint, &handoff)?;
            }
            let tx = self.store.immediate_transaction()?;
            if !self
                .store
                .transition_owner(individual_id)?
                .is_some_and(|(owner, _)| owner == op_id)
            {
                return Err(GyumuError::Conflict(format!(
                    "rebirth '{op_id}' lost its transition lock"
                )));
            }
            self.store.update_operation_status(
                &op_id,
                OperationStatus::IntentPersisted,
                None,
                None,
            )?;
            self.store.record_event(
                Some(individual_id), Some(ind.current_generation), "rebirth.intent_persisted",
                &json!({ "operation_id": op_id.as_str(), "reason": req.reason, "clear_only": req.clear_only }),
            )?;
            tx.commit()?;
            if async_handoff {
                self.spawn_detached_transition_helper(&op_id)?;
            }
            Ok(())
        })();
        if let Err(error) = schedule {
            self.store.release_transition_lock(individual_id, &op_id)?;
            self.store.update_operation_status(
                &op_id,
                OperationStatus::Rejected,
                None,
                Some(&error.to_string()),
            )?;
            return Err(error);
        }

        if async_handoff {
            Ok(RebirthResult {
                operation_id: op_id,
                individual_id: individual_id.clone(),
                previous_generation: ind.current_generation,
                new_generation: ind.current_generation + 1,
                status: "scheduled".into(),
                context_file: None,
                replayed: false,
            })
        } else {
            self.execute_rebirth_transition(&op_id, Duration::from_secs(5))
        }
    }

    fn spawn_detached_transition_helper(&self, op_id: &OperationId) -> Result<()> {
        let exe = std::env::current_exe()?;
        let project = self.config.paths.project_root.to_string_lossy().to_string();
        let data_dir = self
            .config
            .paths
            .user_data_root
            .to_string_lossy()
            .to_string();
        // Use `setsid` on Linux/WSL so helper survives parent AI process termination.
        let spawn_res = Command::new("setsid")
            .arg(&exe)
            .arg("--project")
            .arg(&project)
            .arg("--data-dir")
            .arg(&data_dir)
            .arg("_transition")
            .arg(op_id.as_str())
            .env_remove("GYUMU_LEASE_TOKEN")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        if spawn_res.is_err() {
            Command::new(&exe)
                .arg("--project")
                .arg(&project)
                .arg("--data-dir")
                .arg(&data_dir)
                .arg("_transition")
                .arg(op_id.as_str())
                .env_remove("GYUMU_LEASE_TOKEN")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?;
        }
        Ok(())
    }

    pub fn execute_rebirth_transition(
        &self,
        op_id: &OperationId,
        stop_wait: Duration,
    ) -> Result<RebirthResult> {
        let op = self
            .store
            .get_operation(op_id)?
            .ok_or_else(|| GyumuError::NotFound(format!("operation '{op_id}'")))?;
        if op.kind != "rebirth" {
            return Err(GyumuError::Conflict(format!(
                "operation '{op_id}' is not a rebirth"
            )));
        }
        let payload: RebirthTransitionPayload = serde_json::from_str(&op.payload_json)?;
        let individual_id = &payload.individual_id;
        self.store.claim_rebirth(
            individual_id,
            op_id,
            payload.from_generation,
            &LocalEnvironment::capture_identity(std::process::id(), None),
        )?;

        let result = self.execute_rebirth_inner(op_id, &payload, stop_wait);
        if let Err(error) = &result {
            let tx = self.store.immediate_transaction()?;
            self.store.update_operation_status(
                op_id,
                OperationStatus::ReconciliationRequired,
                None,
                Some(&error.to_string()),
            )?;
            self.store.release_transition_lock(individual_id, op_id)?;
            tx.commit()?;
        }
        result
    }

    fn execute_rebirth_inner(
        &self,
        op_id: &OperationId,
        payload: &RebirthTransitionPayload,
        stop_wait: Duration,
    ) -> Result<RebirthResult> {
        let individual_id = &payload.individual_id;
        let ind = self
            .store
            .get_individual(individual_id)?
            .ok_or_else(|| GyumuError::NotFound(format!("individual '{individual_id}'")))?;
        let old_gen = self
            .store
            .get_generation(individual_id, payload.from_generation)?
            .ok_or_else(|| {
                GyumuError::NotFound(format!("generation {}", payload.from_generation))
            })?;

        let new_gen_num = old_gen.number + 1;
        let gen_dir = self.checked_generation_dir(individual_id, new_gen_num)?;

        // 1. Stop old AI safely with PID-reuse guard (T25 / T26).
        self.store.update_generation_state(
            individual_id,
            old_gen.number,
            RuntimeState::Stopping,
            None,
        )?;

        if let Some(pid_id) = &old_gen.process_identity {
            let _ = LocalEnvironment::send_sigterm_if_same(pid_id)?;
            let deadline = Instant::now() + stop_wait;
            loop {
                match self.env.verify_stopped(pid_id)? {
                    StopEvidence::ConfirmedStopped => break,
                    StopEvidence::StillRunning => {
                        if Instant::now() >= deadline {
                            // T25: Refuse to start successor generation if old process stop is unconfirmed.
                            self.store.update_generation_state(
                                individual_id,
                                old_gen.number,
                                RuntimeState::Unknown,
                                None,
                            )?;
                            return Err(GyumuError::Conflict(format!(
                                "cannot confirm stop of old AI pid {} for {}; rebirth held (T25)",
                                pid_id.pid, individual_id
                            )));
                        }
                        thread::sleep(Duration::from_millis(100));
                    }
                    StopEvidence::Unknown => {
                        self.store.update_generation_state(
                            individual_id,
                            old_gen.number,
                            RuntimeState::Unknown,
                            None,
                        )?;
                        return Err(GyumuError::Conflict(format!(
                            "stop verification unavailable for {}; rebirth held (T25)",
                            individual_id
                        )));
                    }
                }
            }
        }

        // Revoke old generation lease immediately.
        self.store
            .revoke_leases_for_generation(individual_id, old_gen.number)?;
        self.store.update_generation_state(
            individual_id,
            old_gen.number,
            RuntimeState::Exited,
            None,
        )?;

        // 2. Build fresh Context Pack for new generation (old full conversation NOT carried over: T17).
        let profile = self.profiles.load(&ind.profile_id)?;
        let provider = payload.request.provider.unwrap_or(old_gen.provider);
        let manager = self.context_manager(old_gen.work_ref.as_ref())?;
        let work_context = old_gen
            .work_ref
            .as_ref()
            .map(|reference| manager.load_context(reference))
            .transpose()?;
        let slots = manager.bundle(&profile, &self.memory, work_context)?;

        let context_pack = ContextBuilder::build(ContextBuildRequest {
            individual_id,
            generation: new_gen_num,
            work_scope: &ind.work_scope,
            profile: &profile,
            slots: &slots,
            extra_context_refs: &payload.request.context_refs,
            initial_prompt: None,
            workdir: &ind.workdir,
            generation_dir: &gen_dir,
        })?;

        let reservation = self.store.immediate_transaction()?;
        let new_lease = self.store.issue_lease(individual_id, new_gen_num, None)?;
        let base_env = self.build_ai_env(
            individual_id,
            new_gen_num,
            &ind.profile_id,
            &ind.work_scope,
            &new_lease.lease_token,
        );
        let adapter = build_adapter(provider)?;
        let prepared = adapter.prepare(&context_pack, &ind.workdir, base_env)?;

        let now = Utc::now();
        self.store.insert_generation(&Generation {
            individual_id: individual_id.clone(),
            number: new_gen_num,
            provider,
            provider_session_id: prepared.assigned_session_id.clone(),
            work_ref: old_gen.work_ref.clone(),
            runtime_state: RuntimeState::Prepared,
            context_manifest_hash: context_pack.manifest.sha256.clone(),
            process_identity: None,
            created_at: now,
            updated_at: now,
        })?;

        // 3. Start fresh native CLI inside the SAME tmux session's `ai` window (Shell preserved!).
        let term_handle = self.terminal.ensure_session(individual_id)?;
        let old_shell = self
            .observe_individual(individual_id)?
            .and_then(|obs| obs.shell_pane)
            .filter(|pane| !pane.dead);
        reservation.commit()?;
        let launched = (|| {
            let ai_proc = self.terminal.start_ai(&term_handle, &prepared.spec)?;
            let shell_pane = self.terminal.ensure_shell(
                &term_handle,
                &ShellSpec {
                    shell: None,
                    initial_command: None,
                    workdir: ind.workdir.clone(),
                    env: self.build_shell_env(individual_id, &ind.work_scope),
                },
            )?;

            let tx = self.store.immediate_transaction()?;
            self.store
                .update_lease_pid(&new_lease.lease_token, ai_proc.process_identity.pid)?;
            self.store
                .update_individual_generation(individual_id, new_gen_num)?;
            self.store.update_generation_state(
                individual_id,
                new_gen_num,
                RuntimeState::Running,
                Some(&ai_proc.process_identity),
            )?;
            self.store.upsert_terminal_session(&TerminalSession {
                individual_id: individual_id.clone(),
                backend: "tmux".to_string(),
                socket_name: term_handle.socket_name.clone(),
                session_handle: term_handle.session_name.clone(),
                ai_handle: Some(ai_proc.pane.pane_id),
                shell_handle: Some(shell_pane.pane_id),
                updated_at: Utc::now(),
            })?;
            self.store
                .record_launch(&ind.work_scope, individual_id, new_gen_num, true)?;
            self.store.record_event(
                Some(individual_id),
                Some(new_gen_num),
                "rebirth.committed",
                &json!({
                    "from_generation": old_gen.number,
                    "to_generation": new_gen_num,
                    "reason": payload.request.reason
                }),
            )?;

            let result = RebirthResult {
                operation_id: op_id.clone(),
                individual_id: individual_id.clone(),
                previous_generation: old_gen.number,
                new_generation: new_gen_num,
                status: "committed".to_string(),
                context_file: Some(context_pack.context_file.to_string_lossy().to_string()),
                replayed: false,
            };
            self.store.update_operation_status(
                op_id,
                OperationStatus::Committed,
                Some(&serde_json::to_string(&result)?),
                None,
            )?;
            self.store.release_transition_lock(individual_id, op_id)?;
            tx.commit()?;
            Ok(result)
        })();
        if launched.is_err() {
            let cleanup = self
                .terminal
                .rollback_ai_launch(&term_handle, old_shell.is_some());
            let tx = self.store.immediate_transaction()?;
            self.store
                .revoke_leases_for_generation(individual_id, new_gen_num)?;
            self.store
                .discard_uncommitted_generation(individual_id, new_gen_num)?;
            tx.commit()?;
            cleanup?;
        }
        launched
    }

    // ---- Work Operations (Local Adapter: set / inspect / checkpoint / finish / block / collect) ----

    pub fn set_context(
        &self,
        individual_id: &IndividualId,
        mut req: SetWorkRequest,
        op_id: Option<OperationId>,
    ) -> Result<WorkRef> {
        let ind = self
            .store
            .get_individual(individual_id)?
            .ok_or_else(|| GyumuError::NotFound(format!("individual '{individual_id}'")))?;
        let gen_rec = self
            .store
            .get_current_generation(individual_id)?
            .ok_or_else(|| GyumuError::NotFound(format!("generation for '{individual_id}'")))?;

        let op_id = op_id.unwrap_or_else(|| OperationId::generate("work-set"));
        let payload_json = serde_json::to_string(&req)?;
        if let OperationBegin::Replay(rec) = self.store.begin_operation(
            &op_id,
            "work_set",
            &payload_json,
            Some(individual_id.as_str()),
        )? {
            return match &rec.result_json {
                Some(result) => Ok(serde_json::from_str(result)?),
                None => {
                    self.replay_context_mutation(rec)?;
                    Err(GyumuError::Conflict(format!(
                        "operation '{op_id}' has no saved result"
                    )))
                }
            };
        }

        req.work_scope = ind.work_scope.clone();
        req.individual_id = Some(individual_id.clone());
        let result = self.context_manager(gen_rec.work_ref.as_ref())?.set_work(
            gen_rec.work_ref.as_ref(),
            &req,
            &op_id,
        );
        let wref = self.resolve_context_mutation(&op_id, result)?;
        self.store
            .update_generation_work_ref(individual_id, gen_rec.number, &wref)?;
        let res_json = serde_json::to_string(&wref)?;
        self.store.update_operation_status(
            &op_id,
            OperationStatus::Committed,
            Some(&res_json),
            None,
        )?;
        Ok(wref)
    }

    pub fn retain_context(
        &self,
        individual_id: &IndividualId,
        cp: Checkpoint,
        op_id: Option<OperationId>,
    ) -> Result<()> {
        let gen_rec = self
            .store
            .get_current_generation(individual_id)?
            .ok_or_else(|| GyumuError::NotFound(format!("generation for '{individual_id}'")))?;
        let wref = gen_rec.work_ref.ok_or_else(|| {
            GyumuError::NotFound(format!(
                "no work registered for '{individual_id}'; run `gyumu slots context set` first"
            ))
        })?;
        let op_id = op_id.unwrap_or_else(|| OperationId::generate("checkpoint"));
        let payload_json = serde_json::to_string(&cp)?;
        if let OperationBegin::Replay(record) = self.store.begin_operation(
            &op_id,
            "checkpoint",
            &payload_json,
            Some(individual_id.as_str()),
        )? {
            return self.replay_context_mutation(record);
        }
        let result = self
            .context_manager(Some(&wref))?
            .checkpoint(&wref, &cp, &op_id);
        self.resolve_context_mutation(&op_id, result)?;
        self.store.update_operation_status(
            &op_id,
            OperationStatus::Committed,
            Some("{\"ok\":true}"),
            None,
        )?;
        Ok(())
    }

    pub fn finish_context(&self, individual_id: &IndividualId, req: FinishRequest) -> Result<()> {
        let gen_rec = self
            .store
            .get_current_generation(individual_id)?
            .ok_or_else(|| GyumuError::NotFound(format!("generation for '{individual_id}'")))?;
        let wref = gen_rec.work_ref.ok_or_else(|| {
            GyumuError::NotFound(format!(
                "no work registered for '{individual_id}'; cannot finish unregistered work"
            ))
        })?;
        let verified_pass = if req.status.unwrap_or(WorkState::Completed) == WorkState::Completed {
            self.check_fidelity_gate_for_finish(individual_id, &wref)?
        } else {
            None
        };
        let op_id = req
            .operation_id
            .clone()
            .unwrap_or_else(|| OperationId::generate("finish"));
        let payload_json = serde_json::to_string(&req)?;
        if let OperationBegin::Replay(record) = self.store.begin_operation(
            &op_id,
            "finish",
            &payload_json,
            Some(individual_id.as_str()),
        )? {
            return self.replay_context_mutation(record);
        }

        let manager = self.context_manager(Some(&wref))?;
        let mut outcome = req.to_outcome();
        if let Some((ref ver_row, ref bundle)) = verified_pass {
            if !outcome.artifact_refs.contains(&ver_row.bundle_path) {
                outcome.artifact_refs.push(ver_row.bundle_path.clone());
            }
            let summary = bundle
                .report
                .as_ref()
                .map(|r| {
                    format!(
                        "FIDEL {} (expected={}, satisfied={}, proposals={})",
                        r.summary.result,
                        r.summary.expected,
                        r.summary.satisfied,
                        r.summary.proposals
                    )
                })
                .unwrap_or_else(|| format!("FIDEL PASS ({})", ver_row.verify_id));
            if let Ok(art_op) = OperationId::parse(format!("{}-art-{}", op_id, ver_row.verify_id))
                && let Ok(Some(art_id)) = manager.record_verification_artifact(
                    &wref,
                    &format!("Fidelity Report {}", ver_row.verify_id),
                    &ver_row.bundle_path,
                    &summary,
                    &art_op,
                )
            {
                outcome.evidence_artifacts.push(art_id);
            }
        }

        let result = manager.report_outcome(&wref, &outcome, &op_id);
        self.resolve_context_mutation(&op_id, result)?;

        if let Some((ref ver_row, ref bundle)) = verified_pass
            && let Some(ref review) = bundle.review
        {
            for (idx, prop) in review.proposals.iter().enumerate() {
                if let Ok(fnd_op) =
                    OperationId::parse(format!("{}-prop-{}-{}", op_id, ver_row.verify_id, idx + 1))
                {
                    let detail = (!prop.reason.trim().is_empty()).then_some(prop.reason.as_str());
                    let _ = manager.report_finding(
                        &wref,
                        "proposal",
                        &prop.description,
                        detail,
                        &bundle.work.scope_paths,
                        &fnd_op,
                    );
                }
            }
        }
        self.store.record_event(
            Some(individual_id),
            Some(gen_rec.number),
            "work.finished",
            &json!({ "work_id": wref.reference, "summary": req.summary, "evidence_count": req.evidence.len() }),
        )?;
        self.store.update_operation_status(
            &op_id,
            OperationStatus::Committed,
            Some("{\"ok\":true}"),
            None,
        )?;
        if req.stop_ai {
            let _ = self.stop_ai(individual_id);
        }
        Ok(())
    }

    pub fn block_context(&self, individual_id: &IndividualId, req: BlockRequest) -> Result<()> {
        let gen_rec = self
            .store
            .get_current_generation(individual_id)?
            .ok_or_else(|| GyumuError::NotFound(format!("generation for '{individual_id}'")))?;
        let wref = gen_rec.work_ref.ok_or_else(|| {
            GyumuError::NotFound(format!("no work registered for '{individual_id}'"))
        })?;
        let op_id = req
            .operation_id
            .clone()
            .unwrap_or_else(|| OperationId::generate("block"));
        let payload_json = serde_json::to_string(&req)?;
        if let OperationBegin::Replay(record) = self.store.begin_operation(
            &op_id,
            "block",
            &payload_json,
            Some(individual_id.as_str()),
        )? {
            return self.replay_context_mutation(record);
        }
        let result =
            self.context_manager(Some(&wref))?
                .report_blocked(&wref, &req.to_blocker(), &op_id);
        self.resolve_context_mutation(&op_id, result)?;
        self.store.record_event(
            Some(individual_id),
            Some(gen_rec.number),
            "work.blocked",
            &json!({ "work_id": wref.reference, "reason": req.reason }),
        )?;
        self.store.update_operation_status(
            &op_id,
            OperationStatus::Committed,
            Some("{\"ok\":true}"),
            None,
        )?;
        Ok(())
    }

    fn replay_context_mutation(&self, record: crate::core::model::OperationRecord) -> Result<()> {
        if record.status == OperationStatus::Committed {
            return Ok(());
        }
        Err(GyumuError::Conflict(record.error_message.unwrap_or_else(
            || {
                format!(
                    "operation '{}' is in state {}",
                    record.operation_id,
                    record.status.as_str()
                )
            },
        )))
    }

    fn resolve_context_mutation<T>(&self, operation: &OperationId, result: Result<T>) -> Result<T> {
        if let Err(error) = &result {
            let status = self
                .store
                .get_operation(operation)?
                .map(|record| record.status);
            if status != Some(OperationStatus::ReconciliationRequired) {
                self.store.update_operation_status(
                    operation,
                    OperationStatus::Rejected,
                    None,
                    Some(&error.to_string()),
                )?;
            }
        }
        result
    }

    /// Gather work context and messages across independent sessions sharing a scope.
    pub fn collect_scope(&self, scope: &WorkScopeId) -> Result<ScopeCollection> {
        let _ = self.sync_all_observations();
        self.context_manager(None)?.collect_scope(scope)
    }

    // ---- Inter-Session Messaging & Cross-Session Input (Bot-to-Bot Conversation) ----

    pub fn send_message(
        &self,
        from_session: &str,
        to_session: Option<&IndividualId>,
        work_scope: Option<WorkScopeId>,
        kind: &str,
        body: &str,
        deliver_to_terminal: bool,
    ) -> Result<SessionMessage> {
        if body.trim().is_empty() {
            return Err(GyumuError::InvalidArgument(
                "message body must not be empty".to_string(),
            ));
        }
        let scope = if let Some(s) = work_scope {
            s
        } else if let Some(target) = to_session {
            self.store
                .get_individual(target)?
                .map(|i| i.work_scope)
                .ok_or_else(|| GyumuError::NotFound(format!("session '{target}'")))?
        } else if let Ok(from_id) = IndividualId::parse(from_session) {
            self.store
                .get_individual(&from_id)?
                .map(|i| i.work_scope)
                .unwrap_or_else(WorkScopeId::generate)
        } else {
            WorkScopeId::generate()
        };

        let msg = SessionMessage {
            id: MessageId::generate(),
            work_scope: scope,
            from_session: from_session.to_string(),
            to_session: to_session.map(|t| t.as_str().to_string()),
            kind: kind.to_string(),
            body: body.to_string(),
            read_at: None,
            created_at: Utc::now(),
        };
        self.store.insert_message(&msg)?;

        if deliver_to_terminal {
            if let Some(target) = to_session {
                let notice = format!(
                    "[gyumu msg {} from {} ({})]: {}",
                    msg.id, msg.from_session, msg.kind, msg.body
                );
                let ind = self
                    .store
                    .get_individual(target)?
                    .ok_or_else(|| GyumuError::NotFound(format!("session '{target}'")))?;
                let to_shell = ind.kind == SessionKind::Shell;
                let _ = self.send_terminal_input(target, to_shell, &notice, true);
            }
        }
        Ok(msg)
    }

    pub fn list_messages(
        &self,
        scope: Option<&WorkScopeId>,
        for_session: Option<&str>,
        unread_only: bool,
        mark_read: bool,
        limit: usize,
    ) -> Result<Vec<SessionMessage>> {
        let msgs = self
            .store
            .list_messages(scope, for_session, unread_only, limit)?;
        if mark_read && !msgs.is_empty() {
            let ids: Vec<MessageId> = msgs.iter().map(|m| m.id.clone()).collect();
            self.store.mark_messages_read(&ids)?;
        }
        Ok(msgs)
    }

    // ---- Terminal Operations (Attach / Detach / Switch / Peek / Send / Stop / Recover) ----

    pub fn resolve_pane(&self, id: &IndividualId, shell: bool) -> Result<PaneHandle> {
        let ind = self
            .store
            .get_individual(id)?
            .ok_or_else(|| GyumuError::NotFound(format!("individual '{id}'")))?;
        let ts = self
            .store
            .get_terminal_session(id)?
            .ok_or_else(|| GyumuError::NotFound(format!("terminal session for '{id}'")))?;
        let use_shell = shell || ind.kind == SessionKind::Shell;
        let (window_name, pane_id) = if use_shell {
            let pane = match ts.shell_handle {
                Some(p) => p,
                None => {
                    let th = TerminalHandle {
                        socket_name: ts.socket_name.clone(),
                        session_name: ts.session_handle.clone(),
                    };
                    let created = self.terminal.ensure_shell(
                        &th,
                        &ShellSpec {
                            shell: None,
                            initial_command: None,
                            workdir: ind.workdir,
                            env: self.build_shell_env(id, &ind.work_scope),
                        },
                    )?;
                    self.store.upsert_terminal_session(&TerminalSession {
                        shell_handle: Some(created.pane_id.clone()),
                        updated_at: Utc::now(),
                        ..ts.clone()
                    })?;
                    created.pane_id
                }
            };
            ("shell".to_string(), pane)
        } else {
            let pane = ts
                .ai_handle
                .ok_or_else(|| GyumuError::NotFound(format!("AI pane for '{id}'")))?;
            ("ai".to_string(), pane)
        };
        Ok(PaneHandle {
            socket_name: ts.socket_name,
            session_name: ts.session_handle,
            window_name,
            pane_id,
        })
    }

    pub fn attach(&self, id: &IndividualId, shell: bool, read_only: bool) -> Result<()> {
        let pane = self.resolve_pane(id, shell)?;
        let mode = if read_only {
            AttachMode::ReadOnly
        } else {
            AttachMode::ReadWrite
        };
        self.terminal.attach(&pane, mode)
    }

    pub fn switch(&self, id: &IndividualId, shell: bool, read_only: bool) -> Result<()> {
        let pane = self.resolve_pane(id, shell)?;
        let mode = if read_only {
            AttachMode::ReadOnly
        } else {
            AttachMode::ReadWrite
        };
        self.terminal.switch(&pane, mode)
    }

    pub fn detach(&self, id: Option<&IndividualId>) -> Result<()> {
        if let Some(target_id) = id {
            let ts = self.store.get_terminal_session(target_id)?.ok_or_else(|| {
                GyumuError::NotFound(format!("terminal session for '{target_id}'"))
            })?;
            return self.terminal.detach(&TerminalHandle {
                socket_name: ts.socket_name,
                session_name: ts.session_handle,
            });
        }
        // Detach all managed sessions on this project's tmux socket.
        for ind in self.store.list_individuals()? {
            if let Some(ts) = self.store.get_terminal_session(&ind.id)? {
                let _ = self.terminal.detach(&TerminalHandle {
                    socket_name: ts.socket_name,
                    session_name: ts.session_handle,
                });
            }
        }
        Ok(())
    }

    pub fn peek(&self, id: &IndividualId, shell: bool, lines: usize) -> Result<String> {
        let pane = self.resolve_pane(id, shell)?;
        self.terminal.capture(&pane, lines)
    }

    pub fn send_terminal_input(
        &self,
        id: &IndividualId,
        shell: bool,
        text: &str,
        press_enter: bool,
    ) -> Result<()> {
        let pane = self.resolve_pane(id, shell)?;
        self.terminal.send_input(&pane, text, press_enter)
    }

    /// Stop AI process only; preserves user Shell window (T14).
    /// Sends SIGTERM -> SIGHUP (with PID reuse guard) and waits for confirmed stop before recording Exited.
    pub fn stop_ai(&self, id: &IndividualId) -> Result<RuntimeState> {
        let ind = self
            .store
            .get_individual(id)?
            .ok_or_else(|| GyumuError::NotFound(format!("individual '{id}'")))?;
        let gen_rec = self
            .store
            .get_current_generation(id)?
            .ok_or_else(|| GyumuError::NotFound(format!("generation for '{id}'")))?;

        if self.store.has_transition_lock(id)? {
            return Err(GyumuError::Conflict(format!(
                "rebirth in progress for '{id}'"
            )));
        }
        if gen_rec.runtime_state == RuntimeState::Prepared
            && self.store.get_terminal_session(id)?.is_none()
        {
            return Ok(RuntimeState::Unknown);
        }
        self.store
            .update_generation_state(id, gen_rec.number, RuntimeState::Stopping, None)?;
        self.store
            .revoke_leases_for_generation(id, gen_rec.number)?;

        let mut confirmed = gen_rec.runtime_state == RuntimeState::Exited;
        if gen_rec.process_identity.is_none() && !confirmed {
            confirmed = self.observe_individual(id)?.is_some_and(|obs| {
                let pane = if ind.kind == SessionKind::Shell {
                    obs.shell_pane
                } else {
                    obs.ai_pane
                };
                obs.server_alive && obs.session_exists && pane.is_none_or(|pane| pane.dead)
            });
        }
        if let Some(pid_id) = &gen_rec.process_identity {
            let _ = LocalEnvironment::send_signal_if_same(pid_id, "TERM")?;
            let deadline_term = Instant::now() + Duration::from_millis(1200);
            while self.env.verify_stopped(pid_id)? == StopEvidence::StillRunning
                && Instant::now() < deadline_term
            {
                thread::sleep(Duration::from_millis(100));
            }
            if self.env.verify_stopped(pid_id)? == StopEvidence::StillRunning {
                // Interactive TUI CLIs (Claude / agy) often handle SIGHUP/SIGINT cleanly when SIGTERM is trapped.
                let _ = LocalEnvironment::send_signal_if_same(pid_id, "HUP")?;
                let _ = LocalEnvironment::send_signal_if_same(pid_id, "INT")?;
                let deadline_hup = Instant::now() + Duration::from_millis(1200);
                while self.env.verify_stopped(pid_id)? == StopEvidence::StillRunning
                    && Instant::now() < deadline_hup
                {
                    thread::sleep(Duration::from_millis(100));
                }
            }
            if self.env.verify_stopped(pid_id)? == StopEvidence::StillRunning {
                let _ = LocalEnvironment::send_signal_if_same(pid_id, "KILL")?;
                let deadline_kill = Instant::now() + Duration::from_millis(800);
                while self.env.verify_stopped(pid_id)? == StopEvidence::StillRunning
                    && Instant::now() < deadline_kill
                {
                    thread::sleep(Duration::from_millis(80));
                }
            }
            confirmed = self.env.verify_stopped(pid_id)? == StopEvidence::ConfirmedStopped;
        }

        let final_state = if confirmed {
            RuntimeState::Exited
        } else {
            RuntimeState::Unknown
        };
        self.store
            .update_generation_state(id, gen_rec.number, final_state, None)?;
        self.store.record_event(
            Some(id),
            Some(gen_rec.number),
            if !confirmed {
                "runtime.stop_unconfirmed"
            } else if ind.kind == SessionKind::Shell {
                "shell.stopped"
            } else {
                "ai.stopped"
            },
            &json!({ "shell_preserved": ind.kind == SessionKind::Llm, "confirmed": confirmed }),
        )?;
        Ok(final_state)
    }

    pub fn close_shell(&self, id: &IndividualId) -> Result<()> {
        let pane = self.resolve_pane(id, true)?;
        self.terminal.close_pane(&pane)?;
        if let Some(mut ts) = self.store.get_terminal_session(id)? {
            ts.shell_handle = None;
            ts.updated_at = Utc::now();
            self.store.upsert_terminal_session(&ts)?;
        }
        Ok(())
    }

    pub fn close_terminal(&self, id: &IndividualId) -> Result<()> {
        let _ = self.stop_ai(id);
        if let Some(ts) = self.store.get_terminal_session(id)? {
            self.terminal.close(&TerminalHandle {
                socket_name: ts.socket_name,
                session_name: ts.session_handle,
            })?;
            self.store.delete_terminal_session(id)?;
        }
        Ok(())
    }

    // ---- Observation & Recovery (T22 / T39 / T40) ----

    pub fn observe_individual(&self, id: &IndividualId) -> Result<Option<TerminalObservation>> {
        let Some(ts) = self.store.get_terminal_session(id)? else {
            return Ok(None);
        };
        let obs = self.terminal.observe(&TerminalHandle {
            socket_name: ts.socket_name,
            session_name: ts.session_handle,
        })?;
        Ok(Some(obs))
    }

    /// Reconcile live tmux + OS process state with persisted SQLite state.
    /// NEVER marks WorkState as Completed solely because a process exited with 0 (T22).
    /// NEVER fakes liveness when tmux server disappeared (T39).
    pub fn sync_individual(&self, id: &IndividualId) -> Result<RuntimeState> {
        let ind = self
            .store
            .get_individual(id)?
            .ok_or_else(|| GyumuError::NotFound(format!("individual '{id}'")))?;
        let gen_rec = self
            .store
            .get_current_generation(id)?
            .ok_or_else(|| GyumuError::NotFound(format!("generation for '{id}'")))?;

        if self.store.has_transition_lock(id)? {
            return Ok(gen_rec.runtime_state);
        }
        let obs = self.observe_individual(id)?;
        if obs.is_none() && gen_rec.runtime_state == RuntimeState::Prepared {
            return Ok(RuntimeState::Prepared);
        }
        let observed_state =
            Self::observed_runtime_state(ind.kind, gen_rec.runtime_state, obs.as_ref());

        if observed_state != gen_rec.runtime_state {
            self.store
                .update_generation_state(id, gen_rec.number, observed_state, None)?;
            if !observed_state.is_active() {
                let _ = self.store.revoke_leases_for_generation(id, gen_rec.number);
            }
            self.store.record_event(
                Some(id),
                Some(gen_rec.number),
                "runtime.state_reconciled",
                &json!({ "from": gen_rec.runtime_state.as_str(), "to": observed_state.as_str() }),
            )?;
        }
        Ok(observed_state)
    }

    fn observed_runtime_state(
        kind: SessionKind,
        state: RuntimeState,
        observation: Option<&TerminalObservation>,
    ) -> RuntimeState {
        match observation {
            None => {
                if state.is_active() {
                    RuntimeState::Unknown
                } else {
                    state
                }
            }
            Some(o) if !o.server_alive || !o.session_exists => {
                // T39: tmux server or session vanished; never pretend it is running.
                if state.is_active() {
                    RuntimeState::Faulted
                } else {
                    state
                }
            }
            Some(o) => {
                let target_pane = match kind {
                    SessionKind::Llm => &o.ai_pane,
                    SessionKind::Shell => &o.shell_pane,
                };
                match target_pane {
                    Some(p) if p.dead => match p.dead_status {
                        Some(0) => RuntimeState::Exited,
                        _ => RuntimeState::Faulted,
                    },
                    Some(_) if matches!(state, RuntimeState::Waiting | RuntimeState::Stopping) => {
                        state
                    }
                    Some(_) => RuntimeState::Running,
                    None => {
                        if state.is_active() {
                            RuntimeState::Exited
                        } else {
                            state
                        }
                    }
                }
            }
        }
    }

    pub fn sync_all_observations(&self) -> Result<()> {
        for ind in self.store.list_individuals()? {
            let _ = self.sync_individual(&ind.id);
        }
        Ok(())
    }

    pub fn list_sessions(&self) -> Result<Vec<SessionStatusRow>> {
        self.session_rows(true)
    }

    #[allow(dead_code)]
    pub(crate) fn observe_sessions(&self) -> Result<Vec<SessionStatusRow>> {
        self.session_rows(false)
    }

    fn session_rows(&self, reconcile: bool) -> Result<Vec<SessionStatusRow>> {
        let mut rows = Vec::new();
        for ind in self.store.list_individuals()? {
            let reconciled = reconcile
                .then(|| self.sync_individual(&ind.id))
                .transpose()?;
            let gen_rec = self.store.get_current_generation(&ind.id)?;
            let obs = self.observe_individual(&ind.id)?;
            let observed_state = reconciled.unwrap_or_else(|| {
                let state = gen_rec
                    .as_ref()
                    .map_or(RuntimeState::Unknown, |g| g.runtime_state);
                Self::observed_runtime_state(ind.kind, state, obs.as_ref())
            });
            let (provider, work_backend, work_state) = match &gen_rec {
                Some(g) => {
                    let wb = g
                        .work_ref
                        .as_ref()
                        .map(|w| w.backend.clone())
                        .unwrap_or_else(|| self.config.context_manager.backend().to_owned());
                    let ws = match &g.work_ref {
                        Some(w) if w.backend == "local" => self
                            .store
                            .get_local_work(&w.reference)?
                            .map(|lw| lw.work_state),
                        _ => None,
                    };
                    (g.provider, wb, ws)
                }
                None => (
                    ProviderKind::Mock,
                    self.config.context_manager.backend().to_owned(),
                    None,
                ),
            };
            let attached = obs
                .as_ref()
                .map(|o| o.attached_clients > 0)
                .unwrap_or(false);
            let shell_alive = obs
                .as_ref()
                .and_then(|o| o.shell_pane.as_ref())
                .map(|p| !p.dead)
                .unwrap_or(false);
            let (subagent_running, inline_shell_running) =
                self.auxiliary_activity(&ind, gen_rec.as_ref())?;
            let effective_state =
                effective_runtime_state(observed_state, subagent_running, inline_shell_running);
            rows.push(SessionStatusRow {
                id: ind.id,
                kind: ind.kind,
                generation: ind.current_generation,
                provider,
                profile: ind.profile_id,
                work_scope: ind.work_scope,
                label: ind.label,
                runtime_state: observed_state,
                subagent_running,
                inline_shell_running,
                effective_state,
                work_backend,
                work_state,
                attached,
                shell_alive,
            });
        }
        Ok(rows)
    }

    fn auxiliary_activity(
        &self,
        individual: &Individual,
        generation: Option<&Generation>,
    ) -> Result<(bool, bool)> {
        let Some(generation) = generation.filter(|_| individual.kind == SessionKind::Llm) else {
            return Ok((false, false));
        };
        let provider = build_adapter(generation.provider)?.observe(&ProviderSession {
            provider: generation.provider,
            provider_session_id: generation.provider_session_id.clone(),
            workdir: individual.workdir.clone(),
        })?;
        let subagent_running = provider.subagent_running;
        if provider.inline_shell_running {
            return Ok((subagent_running, true));
        }
        for shell in self
            .store
            .shells_launched_by(&individual.id, &individual.work_scope)?
        {
            if self.observe_individual(&shell)?.is_some_and(|obs| {
                obs.server_alive
                    && obs.session_exists
                    && obs.shell_pane.is_some_and(|pane| !pane.dead)
            }) {
                return Ok((subagent_running, true));
            }
        }
        let inline_shell_running = generation.runtime_state.is_active()
            && generation
                .process_identity
                .as_ref()
                .is_some_and(LocalEnvironment::has_shell_descendant);
        Ok((subagent_running, inline_shell_running))
    }

    pub fn inspect(&self, id: &IndividualId) -> Result<InspectReport> {
        let _ = self.sync_individual(id)?;
        let individual = self
            .store
            .get_individual(id)?
            .ok_or_else(|| GyumuError::NotFound(format!("individual '{id}'")))?;
        let generation = self
            .store
            .get_current_generation(id)?
            .ok_or_else(|| GyumuError::NotFound(format!("generation for '{id}'")))?;
        let terminal_session = self.store.get_terminal_session(id)?;
        let terminal_observation = self.observe_individual(id)?;
        let work = match &generation.work_ref {
            Some(w) if w.backend == "local" => self.store.get_local_work(&w.reference)?,
            _ => None,
        };
        let unread_messages = self
            .store
            .list_messages(Some(&individual.work_scope), Some(id.as_str()), true, 100)?
            .len();
        let transition_in_progress = self.store.has_transition_lock(id)?;
        let (subagent_running, inline_shell_running) =
            self.auxiliary_activity(&individual, Some(&generation))?;
        let effective_state = effective_runtime_state(
            generation.runtime_state,
            subagent_running,
            inline_shell_running,
        );
        Ok(InspectReport {
            individual,
            generation,
            terminal_session,
            terminal_observation,
            subagent_running,
            inline_shell_running,
            effective_state,
            work,
            unread_messages,
            transition_in_progress,
        })
    }

    /// T40: Reconcile persisted state against reality without blindly restarting.
    pub fn recover(&self, id: &IndividualId) -> Result<RecoverReport> {
        let gen_before = self
            .store
            .get_current_generation(id)?
            .ok_or_else(|| GyumuError::NotFound(format!("individual '{id}'")))?;
        let previous_state = gen_before.runtime_state;
        let mut observed_state = self.sync_individual(id)?;
        let obs = self.observe_individual(id)?;
        let terminal_alive = obs
            .as_ref()
            .map(|o| o.server_alive && o.session_exists)
            .unwrap_or(false);

        let mut notes = Vec::new();
        if !terminal_alive {
            notes.push("tmux terminal session is missing or server stopped; state reconciled without auto-restarting".to_string());
        }
        if let Some(pid_id) = &gen_before.process_identity {
            let stop_ev = self.env.verify_stopped(pid_id)?;
            notes.push(format!(
                "process {} stop evidence: {:?}",
                pid_id.pid, stop_ev
            ));
        }

        let mut cleared_stale_transition = false;
        if let Some((op, worker_json)) = self.store.transition_owner(id)? {
            let worker = worker_json
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?;
            let worker_stopped = match &worker {
                Some(worker) => self.env.verify_stopped(worker)? == StopEvidence::ConfirmedStopped,
                None => true,
            };
            let process_stopped = match &gen_before.process_identity {
                Some(process) => {
                    self.env.verify_stopped(process)? == StopEvidence::ConfirmedStopped
                }
                None => !observed_state.is_active(),
            };
            if worker_stopped && process_stopped {
                cleared_stale_transition = self.store.clear_stale_transition(
                    id,
                    &op,
                    worker_json.as_deref(),
                    gen_before.number,
                )?;
                if cleared_stale_transition {
                    observed_state = self.sync_individual(id)?;
                    self.store.record_event(
                        Some(id),
                        Some(gen_before.number),
                        "recover.stale_transition_cleared",
                        &json!({ "operation_id": op.as_str() }),
                    )?;
                }
            } else {
                notes.push(
                    "transition lock kept because process or worker stop is unconfirmed".into(),
                );
            }
        }

        Ok(RecoverReport {
            individual_id: id.clone(),
            previous_state,
            observed_state,
            terminal_alive,
            cleared_stale_transition,
            notes,
        })
    }

    pub fn gc(&self, dry_run: bool) -> Result<Vec<PathBuf>> {
        let mut candidates = Vec::new();
        for ind in self.store.list_individuals()? {
            let current = ind.current_generation;
            let base = self
                .config
                .paths
                .individuals_dir
                .join(ind.id.as_str())
                .join("generations");
            if let Ok(entries) = std::fs::read_dir(&base) {
                for entry in entries.flatten() {
                    if let Ok(num) = entry.file_name().to_string_lossy().parse::<u32>() {
                        if num + 2 < current {
                            candidates.push(entry.path());
                        }
                    }
                }
            }
        }
        if !dry_run {
            for p in &candidates {
                let _ = std::fs::remove_dir_all(p);
            }
        }
        Ok(candidates)
    }

    // ---- Internal Helpers ----

    fn checked_generation_dir(&self, id: &IndividualId, generation: u32) -> Result<PathBuf> {
        use std::io::ErrorKind;

        IndividualId::parse(id.as_str())?;
        let root = &self.config.paths.individuals_dir;
        let dir = self.config.paths.generation_dir(id.as_str(), generation);
        for (path, directory) in [
            (root.clone(), true),
            (root.join(id.as_str()), true),
            (root.join(id.as_str()).join("generations"), true),
            (dir.clone(), true),
            (dir.join("context.md"), false),
            (dir.join("manifest.json"), false),
        ] {
            match std::fs::symlink_metadata(path) {
                Ok(metadata)
                    if is_link(&metadata)
                        || (directory && !metadata.is_dir())
                        || (!directory && !metadata.is_file()) =>
                {
                    return Err(GyumuError::Unauthorized(
                        "unsupported generation path".into(),
                    ));
                }
                Ok(_) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(dir)
    }

    fn check_launch_limits(
        &self,
        profile: &Profile,
        work_scope: &WorkScopeId,
        auto_launched: bool,
    ) -> Result<()> {
        let active = self.store.count_active_llm_individuals()?;
        if active >= profile.config.limits.max_active_individuals {
            return Err(GyumuError::LimitExceeded(format!(
                "max_active_individuals ({}) reached (currently active: {active})",
                profile.config.limits.max_active_individuals
            )));
        }
        let scope_gens = self.store.count_generations_in_scope(work_scope)?;
        if scope_gens >= profile.config.limits.max_generations_per_work_scope {
            return Err(GyumuError::LimitExceeded(format!(
                "max_generations_per_work_scope ({}) reached for scope '{work_scope}'",
                profile.config.limits.max_generations_per_work_scope
            )));
        }
        if auto_launched {
            let scope_auto = self.store.count_auto_launches_in_scope(work_scope)?;
            if scope_auto >= profile.config.limits.max_auto_launches_per_work_scope {
                return Err(GyumuError::LimitExceeded(format!(
                    "max_auto_launches_per_work_scope ({}) reached for scope '{work_scope}'",
                    profile.config.limits.max_auto_launches_per_work_scope
                )));
            }
            let hour_auto = self.store.count_auto_launches_last_hour()?;
            if hour_auto >= profile.config.limits.max_auto_launches_per_project_per_hour {
                return Err(GyumuError::LimitExceeded(format!(
                    "max_auto_launches_per_project_per_hour ({}) reached",
                    profile.config.limits.max_auto_launches_per_project_per_hour
                )));
            }
        }
        Ok(())
    }

    fn check_rebirth_limits(&self, profile: &Profile, work_scope: &WorkScopeId) -> Result<()> {
        let scope_gens = self.store.count_generations_in_scope(work_scope)?;
        if scope_gens >= profile.config.limits.max_generations_per_work_scope {
            return Err(GyumuError::LimitExceeded(format!(
                "max_generations_per_work_scope ({}) reached for scope '{work_scope}'",
                profile.config.limits.max_generations_per_work_scope
            )));
        }
        let scope_auto = self.store.count_auto_launches_in_scope(work_scope)?;
        if scope_auto >= profile.config.limits.max_auto_launches_per_work_scope {
            return Err(GyumuError::LimitExceeded(format!(
                "max_auto_launches_per_work_scope ({}) reached for scope '{work_scope}'",
                profile.config.limits.max_auto_launches_per_work_scope
            )));
        }
        let hour_auto = self.store.count_auto_launches_last_hour()?;
        if hour_auto >= profile.config.limits.max_auto_launches_per_project_per_hour {
            return Err(GyumuError::LimitExceeded(format!(
                "max_auto_launches_per_project_per_hour ({}) reached",
                profile.config.limits.max_auto_launches_per_project_per_hour
            )));
        }
        Ok(())
    }

    fn build_ai_env(
        &self,
        id: &IndividualId,
        generation: u32,
        profile_id: &ProfileId,
        work_scope: &WorkScopeId,
        lease_token: &str,
    ) -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        env.insert("GYUMU_INDIVIDUAL_ID".to_string(), id.as_str().to_string());
        env.insert("GYUMU_GENERATION".to_string(), generation.to_string());
        env.insert("GYUMU_PROFILE".to_string(), profile_id.as_str().to_string());
        env.insert(
            "GYUMU_WORK_SCOPE".to_string(),
            work_scope.as_str().to_string(),
        );
        env.insert("GYUMU_LEASE_TOKEN".to_string(), lease_token.to_string());
        env.insert(
            "GYUMU_PROJECT_ROOT".to_string(),
            self.config.paths.project_root.to_string_lossy().to_string(),
        );
        env.insert(
            "GYUMU_DATA_DIR".to_string(),
            self.config
                .paths
                .user_data_root
                .to_string_lossy()
                .to_string(),
        );
        env
    }

    /// Proposal 6 / Section 15.6: Shell terminals NEVER receive `GYUMU_LEASE_TOKEN`.
    fn build_shell_env(
        &self,
        id: &IndividualId,
        work_scope: &WorkScopeId,
    ) -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        env.insert("GYUMU_SESSION_ID".to_string(), id.as_str().to_string());
        env.insert(
            "GYUMU_WORK_SCOPE".to_string(),
            work_scope.as_str().to_string(),
        );
        env.insert(
            "GYUMU_PROJECT_ROOT".to_string(),
            self.config.paths.project_root.to_string_lossy().to_string(),
        );
        env.insert(
            "GYUMU_DATA_DIR".to_string(),
            self.config
                .paths
                .user_data_root
                .to_string_lossy()
                .to_string(),
        );
        env
    }
}
