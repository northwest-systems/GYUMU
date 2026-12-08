use gyumu::context::{ContextBuildRequest, ContextBuilder};
use gyumu::context_manager::{
    Checkpoint, ContextManager, MemoryProvider, MemorySelection, ProfileMemorySummaryProvider,
    SetWorkRequest, SlotItem, local::LocalContextManager,
};
use gyumu::core::{
    IndividualId, OperationId, ProcessIdentity, ProfileId, ProviderKind, RuntimeState, WorkScopeId,
    WorkState,
};
use gyumu::environment::{ExecutionEnvironment, LocalEnvironment, StopEvidence};
use gyumu::lifecycle::{
    BlockRequest, FinishRequest, RebirthRequest, SplitRequest, SplitWorkSpec, StartLlmRequest,
    StartShellRequest,
};
use gyumu::profile::{LimitsConfig, PolicyConfig, ProfileConfig, SlotConfig};
use gyumu::provider::ProviderAdapter;
use gyumu::provider::agy::AgyAdapter;
use gyumu::provider::claude::ClaudeAdapter;
use gyumu::runtime::GyumuRuntime;
use gyumu::terminal::TerminalBackend;
use std::collections::BTreeMap;
use std::fs;
use std::thread;
use std::time::Duration;
use tempfile::TempDir;

fn active_lease(db_path: &std::path::Path, id: &str, generation: u32) -> String {
    rusqlite::Connection::open(db_path)
        .unwrap()
        .query_row(
            "SELECT lease_token FROM leases WHERE individual_id = ?1 AND generation = ?2 AND active = 1",
            rusqlite::params![id, generation],
            |row| row.get(0),
        )
        .unwrap()
}

#[test]
fn failed_terminal_registration_rolls_back_session_and_lease() {
    let h = TestHarness::new();
    let db = rusqlite::Connection::open(&h.rt.config.paths.runtime_db_path).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_terminal_registration BEFORE INSERT ON terminal_sessions
         BEGIN SELECT RAISE(ABORT, 'test terminal registration failure'); END;",
    )
    .unwrap();
    let result = h.rt.start_llm(
        StartLlmRequest {
            operation_id: None,
            provider: Some(ProviderKind::Mock),
            profile: None,
            work_scope: None,
            label: None,
            workdir: None,
            detach: true,
            auto_launched: false,
            allow_shared_workdir: false,
            initial_work: None,
            initial_prompt: None,
            context_ref: None,
            context_refs: Vec::new(),
        },
        None,
    );
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("test terminal registration failure")
    );
    let active_leases: u32 = db
        .query_row("SELECT count(*) FROM leases WHERE active = 1", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(active_leases, 0);
    let id = IndividualId::parse("gym-001").unwrap();
    assert_eq!(
        h.rt.store
            .get_current_generation(&id)
            .unwrap()
            .unwrap()
            .runtime_state,
        RuntimeState::Faulted
    );
    let terminal = h.rt.terminal.ensure_session(&id).unwrap();
    assert!(!h.rt.terminal.observe(&terminal).unwrap().session_exists);
}

#[test]
fn launched_shell_makes_waiting_owner_effectively_running() {
    let h = TestHarness::new();
    let profile_id = ProfileId::parse("shell-launcher").unwrap();
    let mut config: ProfileConfig = toml::from_str(gyumu::profile::DEFAULT_PROFILE_TOML).unwrap();
    config.policy.allow_shell_launch = true;
    h.rt.profiles
        .create_profile(&profile_id, &config, "# Shell launcher", "# Memory")
        .unwrap();

    let owner = h.start_mock(None, Some(profile_id.as_str()), None, false);
    h.rt.store
        .update_generation_state(&owner.individual_id, 1, RuntimeState::Waiting, None)
        .unwrap();
    let workdir =
        h.rt.config
            .paths
            .project_root
            .join("#{pane_id} #(echo literal)");
    let shell =
        h.rt.start_shell(
            StartShellRequest {
                operation_id: None,
                work_scope: None,
                label: None,
                workdir: Some(workdir.to_string_lossy().into_owned()),
                shell: None,
                command: Some("pwd; sleep 20".into()),
            },
            Some(owner.individual_id.as_str()),
        )
        .unwrap();
    assert_eq!(shell.work_scope, owner.work_scope);
    let inspect = h.rt.inspect(&owner.individual_id).unwrap();
    assert_eq!(inspect.generation.runtime_state, RuntimeState::Waiting);
    assert!(inspect.inline_shell_running);
    assert_eq!(inspect.effective_state, RuntimeState::Running);
    let row =
        h.rt.list_sessions()
            .unwrap()
            .into_iter()
            .find(|row| row.id == owner.individual_id)
            .unwrap();
    assert!(row.inline_shell_running);
    assert_eq!(row.effective_state, RuntimeState::Running);
    let pane = h.rt.peek(&shell.individual_id, true, 20).unwrap();
    assert!(pane.contains("#{pane_id} #(echo literal)"), "{pane}");
    h.rt.close_terminal(&shell.individual_id).unwrap();
    assert_eq!(
        h.rt.inspect(&owner.individual_id).unwrap().effective_state,
        RuntimeState::Waiting
    );
}

struct TestHarness {
    _tmp: TempDir,
    rt: GyumuRuntime,
}

impl TestHarness {
    fn new() -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let proj = tmp.path().join("project");
        let data = tmp.path().join("data");
        fs::create_dir_all(&proj).unwrap();
        fs::create_dir_all(&data).unwrap();
        let rt = GyumuRuntime::init_with_backend(&proj, Some(&data), Some("local"))
            .expect("init runtime");
        Self { _tmp: tmp, rt }
    }

    fn start_mock(
        &self,
        op_id: Option<&str>,
        profile: Option<&str>,
        scope: Option<&WorkScopeId>,
        allow_shared_workdir: bool,
    ) -> gyumu::lifecycle::StartLlmResult {
        self.rt
            .start_llm(
                StartLlmRequest {
                    operation_id: op_id.map(|s| OperationId::parse(s).unwrap()),
                    provider: Some(ProviderKind::Mock),
                    profile: profile.map(|s| ProfileId::parse(s).unwrap()),
                    work_scope: scope.cloned(),
                    label: Some("test-session".to_string()),
                    workdir: None,
                    detach: true,
                    auto_launched: false,
                    allow_shared_workdir,
                    initial_prompt: None,
                    initial_work: None,
                    context_ref: None,
                    context_refs: Vec::new(),
                },
                None,
            )
            .expect("start mock llm")
    }
    fn wait_screen_contains(&self, id: &IndividualId, shell: bool, needle: &str) -> String {
        let mut last = String::new();
        for _ in 0..40 {
            if let Ok(screen) = self.rt.peek(id, shell, 50) {
                if screen.contains(needle) {
                    return screen;
                }
                last = screen;
            }
            thread::sleep(Duration::from_millis(100));
        }
        panic!("screen for {id} (shell={shell}) did not contain '{needle}'. Last output:\n{last}");
    }

    fn wait_state(&self, id: &IndividualId, expected: RuntimeState) -> RuntimeState {
        let mut last = RuntimeState::Unknown;
        for _ in 0..40 {
            if let Ok(st) = self.rt.sync_individual(id) {
                if st == expected {
                    return st;
                }
                last = st;
            }
            thread::sleep(Duration::from_millis(100));
        }
        last
    }
}

impl Drop for TestHarness {
    fn drop(&mut self) {
        let _ = self.rt.terminal.kill_server();
    }
}

#[test]
fn t01_local_doctor_and_starts_mock_session() {
    let h = TestHarness::new();
    let doc = h.rt.doctor().unwrap();
    assert_eq!(doc.context_backend, "local");
    assert!(h.rt.slots_doctor().unwrap().available);
    assert!(
        doc.terminal.available,
        "tmux must be available in WSL/Linux"
    );
    assert!(doc.healthy);

    let started = h.start_mock(Some("op-t01"), None, None, false);
    assert_eq!(started.individual_id.as_str(), "gym-001");
    assert_eq!(started.generation, 1);

    h.wait_screen_contains(&started.individual_id, false, "[mock-ai] id=gym-001 gen=1");
}

#[test]
fn t02_t22_local_work_requires_evidence_and_exit_zero_does_not_complete_work() {
    let h = TestHarness::new();
    let started = h.start_mock(None, None, None, false);
    h.wait_screen_contains(&started.individual_id, false, "[mock-ai] id=gym-001 gen=1");

    let wref =
        h.rt.set_context(
            &started.individual_id,
            SetWorkRequest {
                work_scope: started.work_scope.clone(),
                individual_id: Some(started.individual_id.clone()),
                objective: "Implement feature X".to_string(),
                criteria: vec!["cargo test passes".to_string()],
                constraints: vec!["Do not touch unrelated files".to_string()],
                paths: Vec::new(),
                exclusions: Vec::new(),
                instructions: None,
                artifact_refs: vec!["artifact:plan".to_string()],
                knowledge_refs: Vec::new(),
            },
            None,
        )
        .unwrap();
    assert_eq!(wref.backend, "local");

    // T22: Empty evidence MUST be rejected.
    let err = h.rt.finish_context(
        &started.individual_id,
        FinishRequest {
            operation_id: Some(OperationId::parse("fin-empty").unwrap()),
            status: Some(WorkState::Completed),
            summary: "Claimed done".to_string(),
            evidence: vec![],
            artifact_refs: vec![],
            stop_ai: false,
        },
    );
    assert!(err.is_err(), "finish without evidence must fail");

    // T22: Exit code 0 of AI process MUST NOT automatically complete WorkState.
    h.rt.send_terminal_input(&started.individual_id, false, "exit", true)
        .unwrap();
    let state = h.wait_state(&started.individual_id, RuntimeState::Exited);
    assert_eq!(state, RuntimeState::Exited);
    let rep = h.rt.inspect(&started.individual_id).unwrap();
    assert_eq!(rep.work.as_ref().unwrap().work_state, WorkState::InProgress);

    // Valid completion with verifiable evidence succeeds.
    h.rt.finish_context(
        &started.individual_id,
        FinishRequest {
            operation_id: Some(OperationId::parse("fin-ok").unwrap()),
            status: Some(WorkState::Completed),
            summary: "Implemented and verified".to_string(),
            evidence: vec!["cargo test passed: 12/12".to_string()],
            artifact_refs: vec!["artifact:test-log".to_string()],
            stop_ai: false,
        },
    )
    .unwrap();
    let rep2 = h.rt.inspect(&started.individual_id).unwrap();
    assert_eq!(rep2.work.as_ref().unwrap().work_state, WorkState::Completed);
}

#[test]
fn t08_t09_t14_shell_is_independent_persists_state_and_has_no_ai_lease() {
    let h = TestHarness::new();
    let started = h.start_mock(None, None, None, false);
    h.wait_screen_contains(&started.individual_id, false, "[mock-ai] id=gym-001 gen=1");
    thread::sleep(Duration::from_millis(300));

    // Set state inside user Shell window and verify GYUMU_LEASE_TOKEN is absent (Proposal 6).
    h.rt.send_terminal_input(
        &started.individual_id,
        true,
        "export MY_SHELL_VAR=kept_42; printf 'TOKEN=[%s] VAR=%s\\n' \"${GYUMU_LEASE_TOKEN:-NONE}\" \"$MY_SHELL_VAR\"",
        true,
    )
    .unwrap();
    h.wait_screen_contains(&started.individual_id, true, "TOKEN=[NONE] VAR=kept_42");

    // T14: Stop AI only -> user Shell window remains alive with state intact.
    h.rt.stop_ai(&started.individual_id).unwrap();
    h.rt.send_terminal_input(
        &started.individual_id,
        true,
        "echo STILL_ALIVE_$MY_SHELL_VAR",
        true,
    )
    .unwrap();
    h.wait_screen_contains(&started.individual_id, true, "STILL_ALIVE_kept_42");
}

#[test]
fn t04_t16_t17_t18_rebirth_preserves_id_and_shell_clears_old_context_and_blocks_concurrent() {
    let h = TestHarness::new();
    let started = h.start_mock(None, None, None, false);
    thread::sleep(Duration::from_millis(300));

    h.rt.set_context(
        &started.individual_id,
        SetWorkRequest {
            work_scope: started.work_scope.clone(),
            individual_id: Some(started.individual_id.clone()),
            objective: "Research then implement".to_string(),
            criteria: vec!["Tests pass".to_string()],
            constraints: vec![],
            paths: vec![],
            exclusions: vec![],
            instructions: None,
            artifact_refs: vec![],
            knowledge_refs: vec![],
        },
        None,
    )
    .unwrap();

    // Put transient conversation noise into gen 1 AI and persistent state into Shell.
    h.rt.send_terminal_input(&started.individual_id, false, "TRANSIENT_NOISE_GEN1", true)
        .unwrap();
    h.rt.send_terminal_input(
        &started.individual_id,
        true,
        "export SHELL_SURVIVED=yes",
        true,
    )
    .unwrap();
    thread::sleep(Duration::from_millis(250));

    // T18: Acquire lock manually to verify concurrent rebirth is rejected.
    let lock_op = OperationId::parse("fake-concurrent").unwrap();
    h.rt.store
        .acquire_transition_lock(&started.individual_id, &lock_op)
        .unwrap();
    let concurrent_err = h.rt.request_rebirth(
        &started.individual_id,
        RebirthRequest {
            operation_id: Some(OperationId::parse("rebirth-blocked").unwrap()),
            reason: "should fail due to concurrent lock".to_string(),
            provider: None,
            checkpoint: None,
            context_refs: vec![],
            clear_only: false,
        },
        false,
    );
    assert!(
        concurrent_err.is_err(),
        "concurrent rebirth must be rejected (T18)"
    );
    h.rt.store
        .release_transition_lock(&started.individual_id, &lock_op)
        .unwrap();

    let lease = active_lease(
        &h.rt.config.paths.runtime_db_path,
        started.individual_id.as_str(),
        1,
    );
    // Perform synchronous rebirth (same logic as detached _transition).
    let req = RebirthRequest {
        operation_id: Some(OperationId::parse("rebirth-001").unwrap()),
        reason: "Research complete; clear context for implementation".to_string(),
        provider: None,
        checkpoint: Some(Checkpoint {
            summary: "Root cause identified in module A".to_string(),
            next_step: Some("Patch module A".to_string()),
            artifact_refs: vec!["artifact:research-note".to_string()],
        }),
        context_refs: vec![],
        clear_only: true,
    };
    let res =
        h.rt.request_rebirth(&started.individual_id, req.clone(), false)
            .unwrap();
    let replay =
        h.rt.request_rebirth(&started.individual_id, req, false)
            .unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.status, "committed");
    assert_eq!((replay.previous_generation, replay.new_generation), (1, 2));
    assert!(
        h.rt.execute_rebirth_transition(&res.operation_id, Duration::ZERO)
            .is_err()
    );

    // T16: Individual ID preserved, generation incremented.
    assert_eq!(res.individual_id, started.individual_id);
    assert_eq!(res.previous_generation, 1);
    assert_eq!(res.new_generation, 2);

    // Old lease must be revoked.
    assert!(
        h.rt.verify_lease_token(&lease, None, None, false).is_err(),
        "old generation lease must be revoked"
    );

    thread::sleep(Duration::from_millis(350));
    let ai_screen = h.rt.peek(&started.individual_id, false, 50).unwrap();
    assert!(
        ai_screen.contains("gen=2"),
        "new gen did not start: {ai_screen}"
    );
    // T17: Old conversation noise NOT carried over into gen 2.
    assert!(
        !ai_screen.contains("TRANSIENT_NOISE_GEN1"),
        "old conversation leaked into gen 2: {ai_screen}"
    );
    // Checkpoint IS in gen 2 context.md.
    let ctx_text = fs::read_to_string(res.context_file.unwrap()).unwrap();
    assert!(ctx_text.contains("Root cause identified in module A"));

    // User shell survived rebirth intact.
    h.rt.send_terminal_input(
        &started.individual_id,
        true,
        "echo REBIRTH_SHELL=$SHELL_SURVIVED",
        true,
    )
    .unwrap();
    thread::sleep(Duration::from_millis(250));
    let sh_out = h.rt.peek(&started.individual_id, true, 30).unwrap();
    assert!(
        sh_out.contains("REBIRTH_SHELL=yes"),
        "shell lost on rebirth: {sh_out}"
    );
}

#[test]
fn t03_t15_t19_split_is_independent_respects_limits_and_supports_scope_convergence() {
    let h = TestHarness::new();
    // Create a tighter profile with max_active_individuals = 2 to test T19.
    let prof_id = ProfileId::parse("tight").unwrap();
    let mut cfg = ProfileConfig {
        model: None,
        avatar: None,
        tagline: None,
        schema_version: 1,
        name: "tight".to_string(),
        provider: "mock".to_string(),
        slots: SlotConfig::default(),
        limits: LimitsConfig {
            max_active_individuals: 2,
            ..LimitsConfig::default()
        },
        policy: PolicyConfig::default(),
        external_tools: vec![],
        equipped_skill_ids: vec![],
        equipped_tool_ids: vec![],
    };
    cfg.policy.allow_split = true;
    cfg.policy.allow_auto_split = true;
    h.rt.profiles
        .create_profile(&prof_id, &cfg, "# SOUL tight", "# MEMORY")
        .unwrap();

    let first = h.start_mock(None, Some("tight"), None, false);
    thread::sleep(Duration::from_millis(250));

    let review = SplitRequest {
        operation_id: Some(OperationId::parse("split-review-read-only").unwrap()),
        reason: "Independent code review".to_string(),
        profile: Some(prof_id.clone()),
        provider: Some(ProviderKind::Mock),
        work_scope: None,
        label: Some("reviewer".to_string()),
        workdir: None,
        read_only: true,
        allow_shared_workdir: false,
        work: SplitWorkSpec {
            objective: "Review implementation diff".to_string(),
            criteria: vec!["Report findings".to_string()],
            constraints: vec!["Do not modify source files".to_string()],
        },
        context_refs: vec!["artifact:diff-1".to_string()],
    };
    assert!(matches!(
        h.rt.split(Some(&first.individual_id), review.clone()),
        Err(gyumu::core::error::GyumuError::Conflict(_))
    ));
    let second =
        h.rt.split(
            Some(&first.individual_id),
            SplitRequest {
                operation_id: Some(OperationId::parse("split-review-1").unwrap()),
                allow_shared_workdir: true,
                ..review
            },
        )
        .unwrap();
    assert_eq!(second.individual_id.as_str(), "gym-002");
    assert_eq!(second.work_scope, first.work_scope);

    // T19: Third active individual exceeds max_active_individuals = 2 -> rejected.
    let third_err = h.rt.split(
        Some(&first.individual_id),
        SplitRequest {
            operation_id: Some(OperationId::parse("split-over-limit").unwrap()),
            reason: "Should exceed limit".to_string(),
            profile: Some(prof_id),
            provider: Some(ProviderKind::Mock),
            work_scope: None,
            label: None,
            workdir: Some(
                h.rt.config
                    .paths
                    .project_root
                    .join("separate-workdir")
                    .to_string_lossy()
                    .into_owned(),
            ),
            read_only: true,
            allow_shared_workdir: false,
            work: SplitWorkSpec {
                objective: "Extra".to_string(),
                criteria: vec!["Done".to_string()],
                constraints: vec![],
            },
            context_refs: vec![],
        },
    );
    assert!(matches!(
        third_err,
        Err(gyumu::core::error::GyumuError::LimitExceeded(_))
    ));

    // Bot-to-bot messaging + terminal delivery.
    h.rt.send_message(
        first.individual_id.as_str(),
        Some(&second.individual_id),
        Some(first.work_scope.clone()),
        "request",
        "Please inspect diff-1 and reply with findings",
        true,
    )
    .unwrap();
    thread::sleep(Duration::from_millis(250));
    let second_screen = h.rt.peek(&second.individual_id, false, 30).unwrap();
    assert!(
        second_screen.contains("Please inspect diff-1"),
        "delivered message not visible in target session: {second_screen}"
    );
    let inbox =
        h.rt.list_messages(
            Some(&first.work_scope),
            Some(second.individual_id.as_str()),
            true,
            true,
            20,
        )
        .unwrap();
    assert_eq!(inbox.len(), 1);

    // T15: Closing origin session (gym-001) MUST NOT affect independent session (gym-002).
    h.rt.close_terminal(&first.individual_id).unwrap();
    thread::sleep(Duration::from_millis(250));
    let second_state = h.rt.sync_individual(&second.individual_id).unwrap();
    assert_eq!(second_state, RuntimeState::Running);

    // Ticket-level convergence via work_scope.
    let col = h.rt.collect_scope(&first.work_scope).unwrap();
    assert_eq!(col.sessions.len(), 2);
    assert_eq!(col.works.len(), 1);
    assert_eq!(col.messages.len(), 1);
}

#[test]
fn standalone_shell_session_runs_without_tool_timeout_and_supports_monitoring() {
    let h = TestHarness::new();
    let scope = WorkScopeId::parse("ticket-build-1").unwrap();

    // Default profile disallows LLM-initiated shell launches.
    let denied_actor = h.start_mock(Some("sh-denied-actor"), None, Some(&scope), true);
    let denied = h.rt.start_shell(
        StartShellRequest {
            operation_id: Some(OperationId::parse("sh-op-denied").unwrap()),
            work_scope: Some(scope.clone()),
            label: Some("denied-build".to_string()),
            workdir: None,
            shell: None,
            command: Some("echo SHOULD_NOT_RUN".to_string()),
        },
        Some(denied_actor.individual_id.as_str()),
    );
    assert!(matches!(
        denied,
        Err(gyumu::core::GyumuError::Unauthorized(_))
    ));

    // Profile with allow_shell_launch = true can launch and monitor an independent Shell session.
    let builder_profile = ProfileId::parse("shell-builder").unwrap();
    let mut builder_cfg: ProfileConfig =
        toml::from_str(gyumu::profile::DEFAULT_PROFILE_TOML).unwrap();
    builder_cfg.name = "shell-builder".to_string();
    builder_cfg.provider = "mock".to_string();
    builder_cfg.policy.allow_shell_launch = true;
    h.rt.profiles
        .create_profile(&builder_profile, &builder_cfg, "# Builder\n", "# Memory\n")
        .unwrap();
    let allowed_actor = h.start_mock(
        Some("sh-allowed-actor"),
        Some("shell-builder"),
        Some(&scope),
        true,
    );

    // Start a long-running command in an independent Shell session.
    let sh =
        h.rt.start_shell(
            StartShellRequest {
                operation_id: Some(OperationId::parse("sh-op-1").unwrap()),
                work_scope: Some(scope.clone()),
                label: Some("long-build".to_string()),
                workdir: None,
                shell: None,
                command: Some("echo STEP_1; sleep 1; echo STEP_2_DONE".to_string()),
            },
            Some(allowed_actor.individual_id.as_str()),
        )
        .unwrap();
    assert_eq!(sh.individual_id.as_str(), "sh-001");

    // Waiting with 0s timeout reports running without killing the command.
    let w1 = h.rt.wait_shell(&sh.individual_id, 0, 20).unwrap();
    assert!(!w1.finished);
    assert_eq!(w1.runtime_state, RuntimeState::Running);

    // Waiting longer observes completion with exit status 0 and full output.
    let w2 = h.rt.wait_shell(&sh.individual_id, 5, 30).unwrap();
    assert!(w2.finished);
    assert_eq!(w2.exit_status, Some(0));
    assert!(
        w2.output_tail.contains("STEP_2_DONE"),
        "missing expected output: {}",
        w2.output_tail
    );
}

#[test]
fn t20_t21_operation_ledger_idempotent_replay_and_conflict_rejection() {
    let h = TestHarness::new();
    let r1 = h.start_mock(Some("op-idem-1"), None, None, false);
    assert!(!r1.replayed);

    // T20: Same operation_id + identical payload replays existing result without spawning a 2nd session.
    let r2 = h.start_mock(Some("op-idem-1"), None, None, false);
    assert!(r2.replayed);
    assert_eq!(r1.individual_id, r2.individual_id);

    // T21: Same operation_id + different payload is rejected with Conflict.
    let conflict = h.rt.start_llm(
        StartLlmRequest {
            operation_id: Some(OperationId::parse("op-idem-1").unwrap()),
            provider: Some(ProviderKind::Mock),
            profile: None,
            work_scope: None,
            label: Some("DIFFERENT-PAYLOAD".to_string()),
            workdir: None,
            detach: true,
            auto_launched: false,
            allow_shared_workdir: true,
            initial_prompt: None,
            initial_work: None,
            context_ref: None,
            context_refs: vec![],
        },
        None,
    );
    assert!(
        conflict.is_err(),
        "conflicting operation_id payload must be rejected (T21)"
    );
}

#[test]
fn t26_pid_reuse_guard_refuses_mismatch_and_t39_t40_tmux_loss_reconciliation() {
    let h = TestHarness::new();
    let my_pid = std::process::id();
    let real_start = LocalEnvironment::read_process_start_time(my_pid).expect("/proc start_time");

    // T26: Same PID with wrong start_time_ticks simulates PID reuse -> must NOT match.
    let reused = ProcessIdentity {
        pid: my_pid,
        start_time_ticks: Some(real_start.wrapping_add(999999)),
        tmux_pane_id: None,
    };
    assert!(!LocalEnvironment::is_same_process(&reused));
    assert_eq!(
        h.rt.env.verify_stopped(&reused).unwrap(),
        StopEvidence::ConfirmedStopped
    );
    assert!(!LocalEnvironment::send_sigterm_if_same(&reused).unwrap());

    // T39 / T40: Kill tmux server and verify sync/recover does NOT fake liveness.
    let started = h.start_mock(None, None, None, false);
    h.rt.terminal.kill_server().unwrap();
    let rec = h.rt.recover(&started.individual_id).unwrap();
    assert!(!rec.terminal_alive);
    assert_eq!(rec.observed_state, RuntimeState::Faulted);
}

#[test]
fn t30_t31_t32_context_budget_profile_isolation_and_agy_normal_agent() {
    let h = TestHarness::new();

    // T30: Budget exceeded by mandatory criteria MUST error instead of silently truncating.
    let tiny_id = ProfileId::parse("tiny").unwrap();
    let tiny_cfg = ProfileConfig {
        model: None,
        avatar: None,
        tagline: None,
        schema_version: 1,
        name: "tiny".to_string(),
        provider: "mock".to_string(),
        slots: SlotConfig::default(),
        limits: LimitsConfig {
            context_pack_tokens_estimated: 30,
            ..LimitsConfig::default()
        },
        policy: PolicyConfig::default(),
        external_tools: vec![],
        equipped_skill_ids: vec![],
        equipped_tool_ids: vec![],
    };
    let tiny_prof =
        h.rt.profiles
            .create_profile(
                &tiny_id,
                &tiny_cfg,
                "# SOUL\nNever silently drop criteria.",
                "",
            )
            .unwrap();
    let gen_dir = h.rt.config.paths.generation_dir("gym-999", 1);
    let manager = LocalContextManager::new(&h.rt.store);
    let tiny_slots = manager
        .bundle(&tiny_prof, &ProfileMemorySummaryProvider, None)
        .unwrap();
    let err = ContextBuilder::build(ContextBuildRequest {
        individual_id: &IndividualId::parse("gym-999").unwrap(),
        generation: 1,
        work_scope: &WorkScopeId::parse("scope-tiny").unwrap(),
        profile: &tiny_prof,
        slots: &tiny_slots,
        initial_prompt: None,
        extra_context_refs: &[],
        workdir: "/tmp",
        generation_dir: &gen_dir,
    });
    assert!(
        err.is_err(),
        "mandatory content over budget must error (T30)"
    );

    // T31 + Proposal 3: Two distinct profiles launched concurrently do not mix instructions
    // and never create/pollute repository AGENTS.md / CLAUDE.md / GEMINI.md.
    let p_a = ProfileId::parse("alpha").unwrap();
    let p_b = ProfileId::parse("beta").unwrap();
    let base_cfg = ProfileConfig {
        model: None,
        avatar: None,
        tagline: None,
        schema_version: 1,
        name: "alpha".to_string(),
        provider: "mock".to_string(),
        slots: SlotConfig::default(),
        limits: LimitsConfig::default(),
        policy: PolicyConfig::default(),
        external_tools: vec![],
        equipped_skill_ids: vec![],
        equipped_tool_ids: vec![],
    };
    h.rt.profiles
        .create_profile(&p_a, &base_cfg, "# SOUL ALPHA_ONLY_DIRECTIVE", "")
        .unwrap();
    let mut cfg_b = base_cfg;
    cfg_b.name = "beta".to_string();
    h.rt.profiles
        .create_profile(&p_b, &cfg_b, "# SOUL BETA_ONLY_DIRECTIVE", "")
        .unwrap();

    let s_a = h.start_mock(None, Some("alpha"), None, true);
    let s_b = h.start_mock(None, Some("beta"), None, true);
    let ctx_a = fs::read_to_string(&s_a.context_file).unwrap();
    let ctx_b = fs::read_to_string(&s_b.context_file).unwrap();
    assert!(ctx_a.contains("ALPHA_ONLY_DIRECTIVE") && !ctx_a.contains("BETA_ONLY_DIRECTIVE"));
    assert!(ctx_b.contains("BETA_ONLY_DIRECTIVE") && !ctx_b.contains("ALPHA_ONLY_DIRECTIVE"));
    assert!(!h.rt.config.paths.project_root.join("AGENTS.md").exists());
    assert!(!h.rt.config.paths.project_root.join("CLAUDE.md").exists());
    assert!(!h.rt.config.paths.project_root.join("GEMINI.md").exists());

    // T32 + Unified 2-layer model: AgyAdapter and ClaudeAdapter inject GYUMU dynamic context directly
    // without overwriting or blocking repo AGENTS.md/CLAUDE.md, and agy NEVER passes --agent.
    let default_prof = h.rt.profiles.load(&ProfileId::default_profile()).unwrap();
    struct StubMemoryProvider;
    impl MemoryProvider for StubMemoryProvider {
        fn select_for_context(
            &self,
            _profile: &gyumu::profile::Profile,
            _query_terms: &[String],
            _max_records: usize,
        ) -> gyumu::core::Result<MemorySelection> {
            Ok(MemorySelection {
                source: "phase5_memory_store".to_string(),
                records: vec![SlotItem {
                    reference: "mem-verified-001".to_string(),
                    content: "Verified lesson from prior generation".to_string(),
                }],
            })
        }
    }
    let slots = manager
        .bundle(&default_prof, &StubMemoryProvider, None)
        .unwrap();
    let pack = ContextBuilder::build(ContextBuildRequest {
        individual_id: &IndividualId::parse("gym-agy").unwrap(),
        generation: 1,
        work_scope: &WorkScopeId::parse("scope-agy").unwrap(),
        profile: &default_prof,
        slots: &slots,
        initial_prompt: None,
        extra_context_refs: &[],
        workdir: "/tmp",
        generation_dir: &h.rt.config.paths.generation_dir("gym-agy", 1),
    })
    .unwrap();
    assert_eq!(pack.manifest.repo_rules_mode, "native_passthrough");
    assert_eq!(pack.manifest.memory_source, "phase5_memory_store");
    assert_eq!(pack.manifest.memory_record_ids, vec!["mem-verified-001"]);
    assert!(
        pack.rendered_markdown
            .contains("Verified lesson from prior generation")
    );

    let agy_launch = AgyAdapter.prepare(&pack, "/tmp", BTreeMap::new()).unwrap();
    assert!(
        !agy_launch.spec.args.iter().any(|a| a == "--agent"),
        "agy must never pass --agent (T32)"
    );
    assert!(
        agy_launch
            .spec
            .args
            .iter()
            .any(|a| a == "--prompt-interactive"),
        "agy should use official --prompt-interactive"
    );
    assert!(
        agy_launch
            .spec
            .args
            .iter()
            .any(|a| a.contains("Verified lesson from prior generation")),
        "agy should receive unified dynamic context body directly"
    );

    let claude_launch = ClaudeAdapter
        .prepare(&pack, "/tmp", BTreeMap::new())
        .unwrap();
    assert!(
        claude_launch
            .spec
            .args
            .iter()
            .any(|a| a == "--append-system-prompt"),
        "claude should inject dynamic context via --append-system-prompt"
    );
    assert!(
        claude_launch
            .spec
            .args
            .iter()
            .any(|a| a.contains("Verified lesson from prior generation")),
        "claude should receive unified dynamic context body directly"
    );
    assert!(
        !claude_launch.spec.args.iter().any(|a| a == "--bare"),
        "claude must not use --bare (disables personal subscription auth)"
    );

    // Block work check
    h.rt.set_context(
        &s_a.individual_id,
        SetWorkRequest {
            work_scope: s_a.work_scope.clone(),
            individual_id: Some(s_a.individual_id.clone()),
            objective: "Needs auth".to_string(),
            criteria: vec!["Done".to_string()],
            constraints: vec![],
            paths: vec![],
            exclusions: vec![],
            instructions: None,
            artifact_refs: vec![],
            knowledge_refs: vec![],
        },
        None,
    )
    .unwrap();
    h.rt.block_context(
        &s_a.individual_id,
        BlockRequest {
            operation_id: None,
            reason: "API quota exhausted".to_string(),
            unblock_condition: Some("Quota reset".to_string()),
            block: None,
        },
    )
    .unwrap();
    let blocked_rep = h.rt.inspect(&s_a.individual_id).unwrap();
    assert_eq!(blocked_rep.work.unwrap().work_state, WorkState::Blocked);
}

#[test]
fn t25_unconfirmed_stop_holds_rebirth_without_launching_successor() {
    let h = TestHarness::new();
    let started = h.start_mock(None, None, None, false);
    thread::sleep(Duration::from_millis(250));

    // Spawn a separate process that ignores SIGTERM to simulate a wedged old AI process.
    let mut stubborn = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg("trap '' TERM; sleep 15")
        .spawn()
        .expect("spawn stubborn");
    let stub_pid = stubborn.id();
    let stub_identity = LocalEnvironment::capture_identity(stub_pid, None);

    // Point generation 1's process_identity to the stubborn process.
    h.rt.store
        .update_generation_state(
            &started.individual_id,
            1,
            RuntimeState::Running,
            Some(&stub_identity),
        )
        .unwrap();

    // Request rebirth with short stop wait -> MUST fail and NOT increment generation (T25).
    let op_id = OperationId::parse("rebirth-t25").unwrap();
    let _ =
        h.rt.store
            .acquire_transition_lock(&started.individual_id, &op_id);
    let payload = gyumu::lifecycle::RebirthTransitionPayload {
        individual_id: started.individual_id.clone(),
        from_generation: 1,
        request: RebirthRequest {
            operation_id: Some(op_id.clone()),
            reason: "test unconfirmed stop".to_string(),
            provider: Some(ProviderKind::Mock),
            checkpoint: None,
            context_refs: vec![],
            clear_only: true,
        },
    };
    let _ = h.rt.store.begin_operation(
        &op_id,
        "rebirth",
        &serde_json::to_string(&payload).unwrap(),
        Some(started.individual_id.as_str()),
    );
    h.rt.store
        .update_operation_status(
            &op_id,
            gyumu::core::model::OperationStatus::IntentPersisted,
            None,
            None,
        )
        .unwrap();
    let err =
        h.rt.execute_rebirth_transition(&op_id, Duration::from_millis(300));
    assert!(
        err.is_err(),
        "unconfirmed stop must reject successor launch (T25)"
    );

    let ind =
        h.rt.store
            .get_individual(&started.individual_id)
            .unwrap()
            .unwrap();
    assert_eq!(ind.current_generation, 1, "generation must stay at 1");
    let gen1 =
        h.rt.store
            .get_generation(&started.individual_id, 1)
            .unwrap()
            .unwrap();
    assert_eq!(gen1.runtime_state, RuntimeState::Unknown);

    let _ = stubborn.kill();
    let _ = stubborn.wait();
}

#[test]
fn cli_e2e_async_clear_handoff_and_cross_session_workflow() {
    let tmp = TempDir::new().unwrap();
    let proj = tmp.path().join("proj");
    let data = tmp.path().join("data");
    fs::create_dir_all(&proj).unwrap();
    fs::create_dir_all(&data).unwrap();
    let bin = env!("CARGO_BIN_EXE_gyumu");

    let run = |args: &[&str], extra_env: &[(&str, &str)]| -> std::process::Output {
        let mut cmd = std::process::Command::new(bin);
        cmd.arg("--project")
            .arg(&proj)
            .arg("--data-dir")
            .arg(&data)
            .args(args);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().expect("run gyumu cli")
    };

    // Init & doctor
    let init = run(&["init", "--context-backend", "local"], &[]);
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );
    let doc = run(&["doctor", "--json"], &[]);
    assert!(doc.status.success());

    // Start mock LLM detached
    let st = run(&["start", "--provider", "mock", "--detach", "--json"], &[]);
    assert!(
        st.status.success(),
        "{}",
        String::from_utf8_lossy(&st.stderr)
    );
    let started: serde_json::Value = serde_json::from_slice(&st.stdout).unwrap();
    let ind_id = started["individual_id"].as_str().unwrap().to_string();
    assert!(started.get("lease_token").is_none());
    let paths = gyumu::core::config::DataPaths::resolve(&proj, Some(&data)).unwrap();
    let lease = active_lease(&paths.runtime_db_path, &ind_id, 1);
    let process = rusqlite::Connection::open(&paths.runtime_db_path)
        .unwrap()
        .query_row(
            "SELECT ai_pid FROM leases WHERE lease_token = ?1",
            [&lease],
            |row| row.get::<_, u32>(0),
        )
        .unwrap();
    let args = fs::read(format!("/proc/{process}/cmdline")).unwrap();
    assert!(!String::from_utf8_lossy(&args).contains(&lease));
    let env = fs::read(format!("/proc/{process}/environ")).unwrap();
    assert!(
        env.split(|byte| *byte == 0)
            .any(|var| var == format!("GYUMU_LEASE_TOKEN={lease}").as_bytes())
    );
    let invalid_generation = run(
        &["self", "--json"],
        &[
            ("GYUMU_LEASE_TOKEN", &lease),
            ("GYUMU_INDIVIDUAL_ID", &ind_id),
            ("GYUMU_GENERATION", "invalid"),
        ],
    );
    assert!(!invalid_generation.status.success());
    let denied_shell = run(
        &["shell", "start", "--json"],
        &[
            ("GYUMU_LEASE_TOKEN", &lease),
            ("GYUMU_INDIVIDUAL_ID", &ind_id),
            ("GYUMU_GENERATION", "1"),
        ],
    );
    assert!(!denied_shell.status.success());
    assert!(
        String::from_utf8_lossy(&denied_shell.stderr)
            .contains("does not allow launching shell sessions")
    );
    let scope = started["work_scope"].as_str().unwrap().to_string();

    // Verify self --json with lease token succeeds, and without lease token fails (Proposal 6).
    let no_lease = run(&["self", "--json"], &[]);
    assert!(
        !no_lease.status.success(),
        "self without lease token must fail"
    );
    let with_lease = run(
        &["self", "--json"],
        &[
            ("GYUMU_LEASE_TOKEN", &lease),
            ("GYUMU_INDIVIDUAL_ID", &ind_id),
            ("GYUMU_GENERATION", "1"),
        ],
    );
    assert!(
        with_lease.status.success(),
        "{}",
        String::from_utf8_lossy(&with_lease.stderr)
    );

    // Proposal 2: Two-stage async clear (`gyumu clear` spawns detached `_transition` helper)
    let clr = run(
        &["clear", "--reason", "Async clear test", "--json"],
        &[
            ("GYUMU_LEASE_TOKEN", &lease),
            ("GYUMU_INDIVIDUAL_ID", &ind_id),
            ("GYUMU_GENERATION", "1"),
        ],
    );
    assert!(
        clr.status.success(),
        "{}",
        String::from_utf8_lossy(&clr.stderr)
    );
    let clr_json: serde_json::Value = serde_json::from_slice(&clr.stdout).unwrap();
    assert_eq!(clr_json["status"], "scheduled");

    // Wait up to 4s for detached one-shot helper to complete transition to gen 2.
    let mut reached_gen2 = false;
    for _ in 0..25 {
        thread::sleep(Duration::from_millis(160));
        let insp = run(&["inspect", &ind_id, "--json"], &[]);
        if insp.status.success() {
            let v: serde_json::Value = serde_json::from_slice(&insp.stdout).unwrap();
            if v["individual"]["current_generation"] == 2
                && v["generation"]["runtime_state"] == "running"
            {
                reached_gen2 = true;
                break;
            }
        }
    }
    assert!(
        reached_gen2,
        "detached async clear helper did not transition to gen 2"
    );

    // Clean up project tmux socket
    let _ = run(&["terminal", "close", &ind_id], &[]);
    let _ = scope;
}

#[test]
fn osc7501_bypass_relays_raw_sequences_from_tmux_pane_without_leaking_normal_output() {
    let tmp = TempDir::new().unwrap();
    let proj = tmp.path().join("proj");
    let data = tmp.path().join("data");
    let sink = tmp.path().join("osc7501.sink");
    fs::create_dir_all(&proj).unwrap();
    fs::create_dir_all(&data).unwrap();
    let bin = env!("CARGO_BIN_EXE_gyumu");

    let run = |args: &[&str]| -> std::process::Output {
        std::process::Command::new(bin)
            .arg("--project")
            .arg(&proj)
            .arg("--data-dir")
            .arg(&data)
            .env("GYUMU_BIN", bin)
            .env("GYUMU_OSC7501_SINK", &sink)
            .env_remove("TMUX")
            .args(args)
            .output()
            .expect("run gyumu")
    };

    let init = run(&["init", "--context-backend", "local"]);
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );

    // Start a standalone shell session (initially interactive) so pipe-pane attaches cleanly,
    // then emit normal text + raw OSC 7501 (both ST and BEL terminators).
    let sh = run(&["shell", "start", "--label", "osc-test", "--json"]);
    assert!(
        sh.status.success(),
        "{}",
        String::from_utf8_lossy(&sh.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&sh.stdout).unwrap();
    let sh_id = v["individual_id"].as_str().unwrap().to_string();
    let sock = v["tmux_socket"].as_str().unwrap().to_string();

    // Verify tmux server has allow-passthrough=all enabled.
    let opt = std::process::Command::new("tmux")
        .args(["-L", &sock, "show-options", "-g", "allow-passthrough"])
        .output()
        .unwrap();
    let opt_str = String::from_utf8_lossy(&opt.stdout);
    assert!(
        opt_str.contains("allow-passthrough all"),
        "expected allow-passthrough all, got: {opt_str}"
    );

    thread::sleep(Duration::from_millis(250));
    let cmd = r#"printf 'NORMAL_NOISE\n\033]7501;state=working:app=ttjcore:title=dGVzdA==:msg=b2s=\033\\\033]7577;event=notify:msg=aGVsbG8=\033\\\033]7577;event=bel\007\033]7501;state=done:app=ttjcore:title=dGVzdA==:msg=ZG9uZQ==\007\n'"#;
    assert!(run(&["shell", "send", &sh_id, cmd]).status.success());

    let expected_st = b"\x1b]7501;state=working:app=ttjcore:title=dGVzdA==:msg=b2s=\x1b\\";
    let expected_7577_st = b"\x1b]7577;event=notify:msg=aGVsbG8=\x1b\\";
    let expected_7577_bel = b"\x1b]7577;event=bel\x07";
    let expected_bel = b"\x1b]7501;state=done:app=ttjcore:title=dGVzdA==:msg=ZG9uZQ==\x07";
    let mut captured = Vec::new();
    for _ in 0..30 {
        if let Ok(bytes) = fs::read(&sink) {
            captured = bytes;
            if captured
                .windows(expected_bel.len())
                .any(|w| w == expected_bel)
            {
                break;
            }
        }
        thread::sleep(Duration::from_millis(100));
    }

    let _ = run(&["terminal", "close", &sh_id]);

    assert!(
        captured
            .windows(expected_st.len())
            .any(|w| w == expected_st),
        "ST-terminated OSC 7501 missing from sink: {:?}",
        String::from_utf8_lossy(&captured)
    );
    assert!(
        captured
            .windows(expected_7577_st.len())
            .any(|w| w == expected_7577_st),
        "ST-terminated OSC 7577 missing from sink: {:?}",
        String::from_utf8_lossy(&captured)
    );
    assert!(
        captured
            .windows(expected_7577_bel.len())
            .any(|w| w == expected_7577_bel),
        "BEL-terminated OSC 7577 missing from sink: {:?}",
        String::from_utf8_lossy(&captured)
    );
    assert!(
        captured
            .windows(expected_bel.len())
            .any(|w| w == expected_bel),
        "BEL-terminated OSC 7501 missing from sink: {:?}",
        String::from_utf8_lossy(&captured)
    );
    assert!(
        !captured
            .windows(b"NORMAL_NOISE".len())
            .any(|w| w == b"NORMAL_NOISE"),
        "normal pane output leaked into OSC 7501 relay: {:?}",
        String::from_utf8_lossy(&captured)
    );
}

#[test]
fn slots_cli_local_configuration_and_command_surface() {
    let temp = TempDir::new().unwrap();
    let project = temp.path().join("project");
    let data = temp.path().join("data");
    fs::create_dir_all(&project).unwrap();
    let run = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_gyumu"))
            .arg("--project")
            .arg(&project)
            .arg("--data-dir")
            .arg(&data)
            .env("GYUMU_NO_AUTO_INSTALL", "1")
            .args(args)
            .output()
            .unwrap()
    };
    let output = run(&["init", "--context-backend", "local"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let config = fs::read_to_string(project.join(".gyumu/project.toml")).unwrap();
    assert!(config.contains("[context_manager]") && config.contains("backend = \"local\""));
    for args in [
        &["slots", "doctor", "--json"][..],
        &["slots", "soul", "show", "--json"][..],
        &["slots", "memory", "list", "--json"][..],
        &["slots", "memory", "search", "--query", "example", "--json"][..],
        &["slots", "sync", "--json"][..],
    ] {
        let output = run(args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(serde_json::from_slice::<serde_json::Value>(&output.stdout).is_ok());
    }
    for removed in [
        "ttj",
        "work",
        "memory",
        "context",
        "checkpoint",
        "finish",
        "block",
    ] {
        assert!(
            !run(&[removed, "--help"]).status.success(),
            "{removed} is still accepted"
        );
    }
}

#[test]
fn t14_cli_start_detach_uses_profile_provider_and_inline_context() {
    let h = TestHarness::new();
    let profile_id = ProfileId::parse("abc").unwrap();
    let mut cfg: ProfileConfig = toml::from_str(gyumu::profile::DEFAULT_PROFILE_TOML).unwrap();
    cfg.name = "abc".to_string();
    cfg.provider = "mock".to_string();
    h.rt.profiles
        .create_profile(&profile_id, &cfg, "# ABC SOUL\n", "# ABC MEMORY\n")
        .unwrap();

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_gyumu"))
        .arg("--project")
        .arg(&h.rt.config.paths.project_root)
        .arg("--data-dir")
        .arg(&h.rt.config.paths.user_data_root)
        .env("GYUMU_NO_AUTO_INSTALL", "1")
        .args([
            "start",
            "--detach",
            "--profile",
            "abc",
            "--context",
            "あいうえお",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let started: gyumu::lifecycle::StartLlmResult =
        serde_json::from_slice(&output.stdout).expect("start json");
    assert_eq!(started.provider, ProviderKind::Mock);
    assert_eq!(started.profile_id.as_str(), "abc");
    let context_body = fs::read_to_string(&started.context_file).unwrap();
    assert!(
        context_body.contains("あいうえお"),
        "context file missing inline context:\n{context_body}"
    );

    let ps_out = std::process::Command::new(env!("CARGO_BIN_EXE_gyumu"))
        .arg("--project")
        .arg(&h.rt.config.paths.project_root)
        .arg("--data-dir")
        .arg(&h.rt.config.paths.user_data_root)
        .env("GYUMU_NO_AUTO_INSTALL", "1")
        .args(["ps", "--json"])
        .output()
        .unwrap();
    assert!(
        ps_out.status.success(),
        "{}",
        String::from_utf8_lossy(&ps_out.stderr)
    );
    let rows: serde_json::Value = serde_json::from_slice(&ps_out.stdout).unwrap();
    assert!(
        rows.as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == started.individual_id.as_str()),
        "ps output did not list started session: {rows}"
    );
}
