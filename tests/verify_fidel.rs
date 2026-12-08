use chrono::Utc;
use gyumu::context_manager::SetWorkRequest;
use gyumu::core::{
    Generation, Individual, IndividualId, OperationId, ProfileId, ProviderKind, RuntimeState,
    SessionKind, WorkRef, WorkScopeId, WorkState,
};
use gyumu::lifecycle::FinishRequest;
use gyumu::profile::FidelityGate;
use gyumu::runtime::{GyumuRuntime, VerifyAmendRequest, VerifyBeginRequest, VerifySubmitRequest};
use gyumu::verify::{VerifyStatus, read_bundle};
use serde_json::json;
use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

fn run_git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("git execution");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_git_repo(dir: &Path) {
    run_git(dir, &["init"]);
    run_git(dir, &["config", "user.name", "GYUMU Test"]);
    run_git(dir, &["config", "user.email", "test@example.com"]);
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(dir.join("src/target.rs"), "pub fn value() -> i32 { 1 }\n").unwrap();
    fs::write(dir.join("unrelated.txt"), "baseline\n").unwrap();
    run_git(dir, &["add", "."]);
    run_git(dir, &["commit", "-m", "initial"]);
}

fn seed_individual(
    rt: &GyumuRuntime,
    id: &str,
    scope: &WorkScopeId,
    workdir: &Path,
    work_ref: Option<WorkRef>,
) -> IndividualId {
    let ind_id = IndividualId::parse(id).unwrap();
    let now = Utc::now();
    rt.store
        .insert_individual(&Individual {
            id: ind_id.clone(),
            kind: SessionKind::Llm,
            profile_id: ProfileId::default_profile(),
            current_generation: 1,
            work_scope: scope.clone(),
            label: Some(id.to_owned()),
            workdir: workdir.to_string_lossy().into_owned(),
            created_at: now,
            updated_at: now,
        })
        .unwrap();
    rt.store
        .insert_generation(&Generation {
            individual_id: ind_id.clone(),
            number: 1,
            provider: ProviderKind::Mock,
            provider_session_id: None,
            work_ref,
            runtime_state: RuntimeState::Running,
            context_manifest_hash: "test-manifest".into(),
            process_identity: None,
            created_at: now,
            updated_at: now,
        })
        .unwrap();
    ind_id
}

fn set_fidelity_gate(rt: &GyumuRuntime, gate: FidelityGate) {
    let mut prof = rt.profiles.load(&ProfileId::default_profile()).unwrap();
    prof.config.policy.fidelity_gate = gate;
    fs::write(
        prof.dir.join("profile.toml"),
        toml::to_string_pretty(&prof.config).unwrap(),
    )
    .unwrap();
}

#[test]
fn verify_isolates_parallel_scoped_sessions_and_enforces_session_separation() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&data).unwrap();
    init_git_repo(&repo);

    let rt = GyumuRuntime::init_with_backend(&repo, Some(&data), Some("local")).unwrap();
    let scope = WorkScopeId::generate();
    let impl_id = seed_individual(&rt, "gym-001", &scope, &repo, None);
    let rev_id = seed_individual(&rt, "gym-002", &scope, &repo, None);

    rt.set_context(
        &impl_id,
        SetWorkRequest {
            work_scope: scope.clone(),
            individual_id: Some(impl_id.clone()),
            objective: "Update target value".into(),
            criteria: vec!["src/target.rs returns 42".into()],
            constraints: vec![],
            paths: vec!["src/target.rs".into()],
            exclusions: vec!["Do not touch unrelated.txt".into()],
            instructions: Some("Only change the return value".into()),
            artifact_refs: vec![],
            knowledge_refs: vec![],
        },
        None,
    )
    .unwrap();

    // Parallel session has dirty/untracked files outside our scope BEFORE verify begin.
    fs::write(repo.join("unrelated.txt"), "parallel edit 1\n").unwrap();
    fs::write(repo.join("parallel_untracked.txt"), "parallel new\n").unwrap();

    let begun = rt
        .verify_begin(VerifyBeginRequest {
            implementer_id: impl_id.clone(),
            scope_paths: vec![], // auto-inherited from WorkContext.paths
            instruction_file: None,
            instruction_text: None,
            expected_file: None, // auto-derived from WorkContext.criteria + exclusions
            spec_files: vec![],
            artifact_paths: vec![],
            workdir_override: None,
        })
        .unwrap();
    assert_eq!(begun.scope_paths, vec!["src/target.rs"]);
    assert_eq!(begun.expected_count, 2);

    // Implementer edits scoped file while parallel session commits out-of-scope changes.
    fs::write(repo.join("src/target.rs"), "pub fn value() -> i32 { 42 }\n").unwrap();
    fs::write(repo.join("parallel_commit.txt"), "other session commit\n").unwrap();
    run_git(&repo, &["add", "parallel_commit.txt"]);
    run_git(&repo, &["commit", "-m", "parallel session"]);

    let collected = rt.verify_collect(&begun.verify_id, &[]).unwrap();
    assert_eq!(collected.diffs, 1);
    let bundle = read_bundle(Path::new(&collected.bundle_path)).unwrap();
    assert_eq!(
        bundle.snapshot.as_ref().unwrap().diffs[0].path,
        "src/target.rs"
    );
    let diff_id = bundle.snapshot.as_ref().unwrap().diffs[0].id.clone();

    // Parallel session mutates out-of-scope file AFTER collect — must NOT invalidate check!
    fs::write(
        repo.join("unrelated.txt"),
        "parallel edit 2 after collect\n",
    )
    .unwrap();

    let review_path = tmp.path().join("review.json");
    fs::write(
        &review_path,
        serde_json::to_string_pretty(&json!({
            "snapshot": collected.snapshot_hash,
            "expected": [
                {"id": "E-001", "verdict": "satisfied", "actual_ids": ["A-001"], "reason": "Returns 42"},
                {"id": "E-002", "verdict": "satisfied", "actual_ids": ["A-001"], "reason": "Exclusions respected"}
            ],
            "actual": [
                {
                    "id": "A-001",
                    "description": "Updated src/target.rs to return 42",
                    "evidence": [diff_id],
                    "expected_ids": ["E-001", "E-002"],
                    "basis": "E-001",
                    "verdict": "authorized"
                }
            ],
            "proposals": [{"description": "Add unit test for value()", "reason": "Optional future test"}],
            "findings": []
        }))
        .unwrap(),
    )
    .unwrap();

    // Self-review MUST be rejected!
    let self_err = rt.verify_submit(VerifySubmitRequest {
        verify_id: begun.verify_id.clone(),
        review_file: review_path.clone(),
        caller_individual_id: Some(impl_id.clone()),
        caller_generation: Some(1),
        allow_operator_review: false,
        operator_label: None,
    });
    assert!(self_err.is_err(), "self-review must be rejected");

    // Missing caller lease without operator override MUST be rejected!
    let unauth_err = rt.verify_submit(VerifySubmitRequest {
        verify_id: begun.verify_id.clone(),
        review_file: review_path.clone(),
        caller_individual_id: None,
        caller_generation: None,
        allow_operator_review: false,
        operator_label: None,
    });
    assert!(
        unauth_err.is_err(),
        "unauthenticated submit must be rejected"
    );

    // Independent Reviewer submits -> PASS!
    let checked = rt
        .verify_submit(VerifySubmitRequest {
            verify_id: begun.verify_id.clone(),
            review_file: review_path,
            caller_individual_id: Some(rev_id),
            caller_generation: Some(1),
            allow_operator_review: false,
            operator_label: None,
        })
        .unwrap();
    assert!(checked.passed);
    assert!(!checked.stale);
    assert_eq!(checked.status, VerifyStatus::Passed);
    assert_eq!(checked.report.summary.proposals, 1);

    // Implementer received verify_result message
    let msgs = rt
        .list_messages(Some(&scope), Some(impl_id.as_str()), true, false, 20)
        .unwrap();
    assert!(
        msgs.iter()
            .any(|m| m.kind == "verify_result" && m.body.contains("PASS"))
    );
}

#[test]
fn fidelity_gate_require_blocks_unverified_and_stale_finish_and_allows_fresh_pass() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&data).unwrap();
    init_git_repo(&repo);

    let rt = GyumuRuntime::init_with_backend(&repo, Some(&data), Some("local")).unwrap();
    set_fidelity_gate(&rt, FidelityGate::Require);

    let scope = WorkScopeId::generate();
    let impl_id = seed_individual(&rt, "gym-001", &scope, &repo, None);
    let rev_id = seed_individual(&rt, "gym-002", &scope, &repo, None);

    rt.set_context(
        &impl_id,
        SetWorkRequest {
            work_scope: scope.clone(),
            individual_id: Some(impl_id.clone()),
            objective: "Gate test".into(),
            criteria: vec!["Update src/target.rs".into()],
            constraints: vec![],
            paths: vec!["src/target.rs".into()],
            exclusions: vec![],
            instructions: None,
            artifact_refs: vec![],
            knowledge_refs: vec![],
        },
        None,
    )
    .unwrap();

    // Unverified finish MUST be rejected when fidelity_gate = require.
    let err = rt.finish_context(
        &impl_id,
        FinishRequest {
            operation_id: Some(OperationId::parse("fin-gate-1").unwrap()),
            status: Some(WorkState::Completed),
            summary: "Done without verify".into(),
            evidence: vec!["manual check".into()],
            artifact_refs: vec![],
            stop_ai: false,
        },
    );
    assert!(
        err.is_err(),
        "finish without verify must fail under fidelity_gate=require"
    );

    let begun = rt
        .verify_begin(VerifyBeginRequest {
            implementer_id: impl_id.clone(),
            scope_paths: vec![],
            instruction_file: None,
            instruction_text: None,
            expected_file: None,
            spec_files: vec![],
            artifact_paths: vec![],
            workdir_override: None,
        })
        .unwrap();

    fs::write(repo.join("src/target.rs"), "pub fn value() -> i32 { 7 }\n").unwrap();
    let col1 = rt.verify_collect(&begun.verify_id, &[]).unwrap();

    let write_pass_review = |path: &Path, hash: &str| {
        fs::write(
            path,
            serde_json::to_string_pretty(&json!({
                "snapshot": hash,
                "expected": [{"id": "E-001", "verdict": "satisfied", "actual_ids": ["A-001"]}],
                "actual": [{
                    "id": "A-001",
                    "description": "Updated src/target.rs",
                    "evidence": ["D-001"],
                    "expected_ids": ["E-001"],
                    "basis": "E-001",
                    "verdict": "authorized"
                }],
                "proposals": [],
                "findings": []
            }))
            .unwrap(),
        )
        .unwrap();
    };

    let rev_path = tmp.path().join("rev1.json");
    write_pass_review(&rev_path, &col1.snapshot_hash);
    let pass1 = rt
        .verify_submit(VerifySubmitRequest {
            verify_id: begun.verify_id.clone(),
            review_file: rev_path.clone(),
            caller_individual_id: Some(rev_id.clone()),
            caller_generation: Some(1),
            allow_operator_review: false,
            operator_label: None,
        })
        .unwrap();
    assert!(pass1.passed);

    // Tamper with scoped file AFTER PASS -> finish MUST fail as stale!
    fs::write(
        repo.join("src/target.rs"),
        "pub fn value() -> i32 { 999 }\n",
    )
    .unwrap();
    let stale_err = rt.finish_context(
        &impl_id,
        FinishRequest {
            operation_id: Some(OperationId::parse("fin-gate-1").unwrap()),
            status: Some(WorkState::Completed),
            summary: "Done after tampering".into(),
            evidence: vec!["verified".into()],
            artifact_refs: vec![],
            stop_ai: false,
        },
    );
    assert!(stale_err.is_err(), "stale verification must block finish");
    assert_eq!(
        rt.store
            .get_verification(&begun.verify_id)
            .unwrap()
            .unwrap()
            .status,
        VerifyStatus::Stale
    );

    // Re-collect + re-verify -> fresh PASS -> finish SUCCEEDS!
    let col2 = rt.verify_collect(&begun.verify_id, &[]).unwrap();
    write_pass_review(&rev_path, &col2.snapshot_hash);
    let pass2 = rt
        .verify_submit(VerifySubmitRequest {
            verify_id: begun.verify_id.clone(),
            review_file: rev_path,
            caller_individual_id: Some(rev_id),
            caller_generation: Some(1),
            allow_operator_review: false,
            operator_label: None,
        })
        .unwrap();
    assert!(pass2.passed);

    rt.finish_context(
        &impl_id,
        FinishRequest {
            operation_id: Some(OperationId::parse("fin-gate-1").unwrap()),
            status: Some(WorkState::Completed),
            summary: "Verified and complete".into(),
            evidence: vec!["fidel pass".into()],
            artifact_refs: vec![],
            stop_ai: false,
        },
    )
    .unwrap();
    let ctx = rt.inspect_context(&impl_id).unwrap().unwrap();
    assert_eq!(ctx.work_state, WorkState::Completed);
    assert!(ctx.artifact_refs.contains(&begun.bundle_path));
}

#[test]
fn ttj_2_0_0_verify_and_finish_registers_artifact_and_proposal_findings() {
    // Only run when a TTJ/2.0.0-compatible `ttjcore` is installed on PATH.
    let methods_out = match Command::new("ttjcore").arg("methods").output() {
        Ok(o) if o.status.success() => o,
        _ => return,
    };
    let methods: serde_json::Value = serde_json::from_slice(&methods_out.stdout).unwrap();
    if methods["protocol"] != "TTJ/2.0.0" {
        return;
    }

    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let ttj_home = tmp.path().join("ttj-home");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(&ttj_home).unwrap();
    init_git_repo(&repo);

    struct StopTtj(std::path::PathBuf);
    impl Drop for StopTtj {
        fn drop(&mut self) {
            let _ = Command::new("ttjcore")
                .arg("--home")
                .arg(&self.0)
                .arg("stop")
                .output();
        }
    }
    let _guard = StopTtj(ttj_home.clone());

    let ensure = Command::new("ttjcore")
        .arg("--home")
        .arg(&ttj_home)
        .arg("ensure")
        .output()
        .unwrap();
    assert!(
        ensure.status.success(),
        "{}",
        String::from_utf8_lossy(&ensure.stderr)
    );

    let ttj_call = |method: &str, params: serde_json::Value| -> serde_json::Value {
        let out = Command::new("ttjcore")
            .arg("--home")
            .arg(&ttj_home)
            .args(["call", method, "--params", &params.to_string()])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "ttjcore call {method} failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()["result"].clone()
    };

    let project_id = ttj_call(
        "project.create",
        json!({"actor": ["operator"], "record": {"name": "gyumu-fidel-2.0"}}),
    )["value"]["record"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let worker_id = ttj_call(
        "worker.create",
        json!({"actor": ["operator"], "record": {"name": "gym-001"}}),
    )["value"]["record"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let task_id = ttj_call(
        "task.create",
        json!({
            "actor": ["operator"],
            "parent": project_id,
            "record": {"title": "Deliver verified change", "criteria": ["Return 100 in src/target.rs"]}
        }),
    )["value"]["record"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let ticket_id = ttj_call(
        "ticket.create",
        json!({
            "actor": ["operator"],
            "record": {
                "task": task_id,
                "worker": worker_id,
                "title": "Update src/target.rs",
                "paths": ["src/target.rs"],
                "exclusions": ["Do not modify unrelated.txt"],
                "jobs": [{
                    "title": "Set value() to 100",
                    "criteria": ["src/target.rs returns 100"],
                    "instructions": "Edit only src/target.rs"
                }]
            }
        }),
    )["value"]["record"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let snap = ttj_call("ticket.snapshot", json!({"id": ticket_id}));
    let job_id = snap["job"]["record"]["id"].as_str().unwrap().to_owned();
    ttj_call(
        "status.set",
        json!({
            "actor": [worker_id],
            "id": job_id,
            "revision": snap["job"]["revision"],
            "status": "doing"
        }),
    );

    fs::create_dir_all(repo.join(".gyumu")).unwrap();
    fs::write(
        repo.join(".gyumu/project.toml"),
        format!(
            "schema_version = 1\n\n[project]\nname = \"ttj2-fidel\"\n\n[context_manager]\nbackend = \"ttjcore\"\nproject = \"{project_id}\"\nhome = '{}'\n",
            ttj_home.display()
        ),
    )
    .unwrap();

    let rt = GyumuRuntime::open(&repo, Some(&data)).unwrap();
    set_fidelity_gate(&rt, FidelityGate::Require);
    let doctor = rt.slots_doctor().unwrap();
    assert!(doctor.available, "doctor error: {:?}", doctor.error);
    assert!(doctor.compatible);

    let scope = WorkScopeId::parse(&task_id).unwrap();
    let work_ref = WorkRef {
        backend: "ttjcore".into(),
        reference: ticket_id.clone(),
    };
    let impl_id = seed_individual(&rt, "gym-001", &scope, &repo, Some(work_ref));
    let rev_id = seed_individual(&rt, "gym-002", &scope, &repo, None);

    // Checkpoint uses TTJ 2.0.0 `handoff.set` on Ticket.
    rt.retain_context(
        &impl_id,
        gyumu::context_manager::Checkpoint {
            summary: "CHECKPOINT_TTJ2_HANDOFF".into(),
            next_step: Some("Edit src/target.rs".into()),
            artifact_refs: vec![],
        },
        Some(OperationId::parse("cp-ttj2-1").unwrap()),
    )
    .unwrap();
    let snap_cp = ttj_call("ticket.snapshot", json!({"id": ticket_id}));
    assert!(
        snap_cp["ticket"]["record"]["handoff"]["content"]
            .as_str()
            .unwrap()
            .contains("CHECKPOINT_TTJ2_HANDOFF")
    );

    // Begin verify directly from bound TTJ 2.0.0 Ticket (auto-inherits paths/criteria/exclusions).
    let begun = rt
        .verify_begin(VerifyBeginRequest {
            implementer_id: impl_id.clone(),
            scope_paths: vec![],
            instruction_file: None,
            instruction_text: None,
            expected_file: None,
            spec_files: vec![],
            artifact_paths: vec![],
            workdir_override: None,
        })
        .unwrap();
    assert_eq!(begun.scope_paths, vec!["src/target.rs"]);
    assert_eq!(begun.expected_count, 2);

    fs::write(
        repo.join("src/target.rs"),
        "pub fn value() -> i32 { 100 }\n",
    )
    .unwrap();
    let col = rt.verify_collect(&begun.verify_id, &[]).unwrap();

    let rev_path = tmp.path().join("ttj2-review.json");
    fs::write(
        &rev_path,
        serde_json::to_string_pretty(&json!({
            "snapshot": col.snapshot_hash,
            "expected": [
                {"id": "E-001", "verdict": "satisfied", "actual_ids": ["A-001"]},
                {"id": "E-002", "verdict": "satisfied", "actual_ids": ["A-001"]}
            ],
            "actual": [{
                "id": "A-001",
                "description": "Updated value() to return 100",
                "evidence": ["D-001"],
                "expected_ids": ["E-001", "E-002"],
                "basis": "E-001",
                "verdict": "authorized"
            }],
            "proposals": [{
                "description": "Add const for default value",
                "reason": "Keep magic numbers documented"
            }],
            "findings": []
        }))
        .unwrap(),
    )
    .unwrap();

    let checked = rt
        .verify_submit(VerifySubmitRequest {
            verify_id: begun.verify_id.clone(),
            review_file: rev_path,
            caller_individual_id: Some(rev_id.clone()),
            caller_generation: Some(1),
            allow_operator_review: false,
            operator_label: None,
        })
        .unwrap();
    assert!(checked.passed);

    // Finish completes TTJ Job, attaches Artifact(report) to Job.evidence, and records Proposal into Project.findings!
    rt.finish_context(
        &impl_id,
        FinishRequest {
            operation_id: Some(OperationId::parse("fin-ttj2-1").unwrap()),
            status: Some(WorkState::Completed),
            summary: "Verified TTJ 2.0.0 work".into(),
            evidence: vec!["FIDEL PASS".into()],
            artifact_refs: vec![],
            stop_ai: false,
        },
    )
    .unwrap();

    let snap_done = ttj_call("ticket.snapshot", json!({"id": ticket_id}));
    assert_eq!(snap_done["ticket"]["record"]["status"], "completed");
    let job_done = ttj_call("job.get", json!({"id": job_id}));
    let evidence_ids = job_done["record"]["evidence"].as_array().unwrap();
    assert_eq!(
        evidence_ids.len(),
        1,
        "report artifact must be attached to Job.evidence"
    );

    let findings = ttj_call("finding.list", json!({"project": project_id}));
    let items = findings["items"].as_array().unwrap();
    assert_eq!(
        items.len(),
        1,
        "proposal must be recorded in TTJ Project.findings"
    );
    assert_eq!(items[0]["record"]["kind"], "proposal");
    assert_eq!(items[0]["record"]["summary"], "Add const for default value");
}

#[test]
fn verify_amend_preserves_history_invalidates_prior_pass_and_passes_after_recheck() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&data).unwrap();
    init_git_repo(&repo);
    fs::write(repo.join("src/extra.rs"), "pub fn extra() -> i32 { 0 }\n").unwrap();
    run_git(&repo, &["add", "src/extra.rs"]);
    run_git(&repo, &["commit", "-m", "add extra.rs"]);

    let rt = GyumuRuntime::init_with_backend(&repo, Some(&data), Some("local")).unwrap();
    set_fidelity_gate(&rt, FidelityGate::Require);

    let scope = WorkScopeId::generate();
    let impl_id = seed_individual(&rt, "gym-001", &scope, &repo, None);
    let rev_id = seed_individual(&rt, "gym-002", &scope, &repo, None);

    rt.set_context(
        &impl_id,
        SetWorkRequest {
            work_scope: scope,
            individual_id: Some(impl_id.clone()),
            objective: "Initial scoped work".into(),
            criteria: vec!["src/target.rs returns 10".into()],
            constraints: vec![],
            paths: vec!["src/target.rs".into()],
            exclusions: vec![],
            instructions: None,
            artifact_refs: vec![],
            knowledge_refs: vec![],
        },
        None,
    )
    .unwrap();

    let begun = rt
        .verify_begin(VerifyBeginRequest {
            implementer_id: impl_id.clone(),
            scope_paths: vec![],
            instruction_file: None,
            instruction_text: None,
            expected_file: None,
            spec_files: vec![],
            artifact_paths: vec![],
            workdir_override: None,
        })
        .unwrap();

    fs::write(repo.join("src/target.rs"), "pub fn value() -> i32 { 10 }\n").unwrap();
    let col1 = rt.verify_collect(&begun.verify_id, &[]).unwrap();
    let rev_path = tmp.path().join("review-amend.json");
    fs::write(
        &rev_path,
        serde_json::to_string_pretty(&json!({
            "snapshot": col1.snapshot_hash,
            "expected": [{"id": "E-001", "verdict": "satisfied", "actual_ids": ["A-001"]}],
            "actual": [{
                "id": "A-001",
                "description": "Updated src/target.rs to 10",
                "evidence": ["D-001"],
                "expected_ids": ["E-001"],
                "basis": "E-001",
                "verdict": "authorized"
            }],
            "proposals": [],
            "findings": []
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(
        rt.verify_submit(VerifySubmitRequest {
            verify_id: begun.verify_id.clone(),
            review_file: rev_path.clone(),
            caller_individual_id: Some(rev_id.clone()),
            caller_generation: Some(1),
            allow_operator_review: false,
            operator_label: None,
        })
        .unwrap()
        .passed
    );

    // Mid-work user change: change target.rs to 20 and add extra.rs -> amend invalidates prior PASS!
    let amend_exp = tmp.path().join("amend-expected.json");
    fs::write(
        &amend_exp,
        serde_json::to_string_pretty(&json!({
            "items": [
                {
                    "id": "E-002",
                    "description": "src/target.rs returns 20",
                    "basis": "user amendment",
                    "verification": "diff check"
                },
                {
                    "id": "E-003",
                    "description": "src/extra.rs returns 99",
                    "basis": "user amendment",
                    "verification": "diff check"
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let amended = rt
        .verify_amend(VerifyAmendRequest {
            verify_id: begun.verify_id.clone(),
            instruction_file: None,
            instruction_text: Some(
                "User update: change value() to 20 and update src/extra.rs to 99".into(),
            ),
            expected_file: Some(amend_exp),
            supersede_ids: vec!["E-001".into()],
            scope_paths: vec!["src/extra.rs".into()],
            spec_files: vec![],
        })
        .unwrap();
    assert_eq!(amended.amendment_id, "AMD-001");
    assert_eq!(amended.active_expected, 2);
    assert_eq!(amended.scope_paths, vec!["src/extra.rs", "src/target.rs"]);

    // Prior PASS was invalidated -> finish MUST fail under fidelity_gate=require!
    assert!(
        rt.finish_context(
            &impl_id,
            FinishRequest {
                operation_id: Some(OperationId::parse("fin-amend-1").unwrap()),
                status: Some(WorkState::Completed),
                summary: "Premature finish".into(),
                evidence: vec!["old pass".into()],
                artifact_refs: vec![],
                stop_ai: false,
            },
        )
        .is_err()
    );

    // Apply amended work, re-collect, re-review -> PASS & finish succeeds!
    fs::write(repo.join("src/target.rs"), "pub fn value() -> i32 { 20 }\n").unwrap();
    fs::write(repo.join("src/extra.rs"), "pub fn extra() -> i32 { 99 }\n").unwrap();
    let col2 = rt.verify_collect(&begun.verify_id, &[]).unwrap();
    assert_eq!(col2.diffs, 2);
    fs::write(
        &rev_path,
        serde_json::to_string_pretty(&json!({
            "snapshot": col2.snapshot_hash,
            "expected": [
                {"id": "E-002", "verdict": "satisfied", "actual_ids": ["A-001"]},
                {"id": "E-003", "verdict": "satisfied", "actual_ids": ["A-002"]}
            ],
            "actual": [
                {"id": "A-001", "description": "target.rs -> 20", "evidence": ["D-002"], "expected_ids": ["E-002"], "basis": "E-002", "verdict": "authorized"},
                {"id": "A-002", "description": "extra.rs -> 99", "evidence": ["D-001"], "expected_ids": ["E-003"], "basis": "E-003", "verdict": "authorized"}
            ],
            "proposals": [],
            "findings": []
        }))
        .unwrap(),
    )
    .unwrap();
    let checked = rt
        .verify_submit(VerifySubmitRequest {
            verify_id: begun.verify_id.clone(),
            review_file: rev_path,
            caller_individual_id: Some(rev_id.clone()),
            caller_generation: Some(1),
            allow_operator_review: false,
            operator_label: None,
        })
        .unwrap();
    assert!(checked.passed);
    assert!(checked.report_markdown.contains("## Amendments"));
    assert!(checked.report_markdown.contains("SUPERSEDED (AMD-001)"));

    rt.finish_context(
        &impl_id,
        FinishRequest {
            operation_id: Some(OperationId::parse("fin-amend-1").unwrap()),
            status: Some(WorkState::Completed),
            summary: "Completed after amendment".into(),
            evidence: vec!["FIDEL PASS after AMD-001".into()],
            artifact_refs: vec![],
            stop_ai: false,
        },
    )
    .unwrap();
}

#[test]
fn verify_delta_surfaces_only_missing_excess_and_keep_satisfied() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&data).unwrap();
    init_git_repo(&repo);

    let rt = GyumuRuntime::init_with_backend(&repo, Some(&data), Some("local")).unwrap();
    let scope = WorkScopeId::generate();
    let impl_id = seed_individual(&rt, "gym-001", &scope, &repo, None);
    let rev_id = seed_individual(&rt, "gym-002", &scope, &repo, None);

    rt.set_context(
        &impl_id,
        SetWorkRequest {
            work_scope: scope.clone(),
            individual_id: Some(impl_id.clone()),
            objective: "Delta reporting test".into(),
            criteria: vec![
                "src/target.rs returns 55".into(),
                "src/helper.rs exists".into(),
            ],
            constraints: vec![],
            paths: vec!["src".into()],
            exclusions: vec![],
            instructions: None,
            artifact_refs: vec![],
            knowledge_refs: vec![],
        },
        None,
    )
    .unwrap();

    let begun = rt
        .verify_begin(VerifyBeginRequest {
            implementer_id: impl_id.clone(),
            scope_paths: vec![],
            instruction_file: None,
            instruction_text: None,
            expected_file: None,
            spec_files: vec![],
            artifact_paths: vec![],
            workdir_override: None,
        })
        .unwrap();

    // Satisfy E-001, omit E-002, add unrequested src/unwanted.rs
    fs::write(repo.join("src/target.rs"), "pub fn value() -> i32 { 55 }\n").unwrap();
    fs::write(repo.join("src/unwanted.rs"), "pub fn extra() {}\n").unwrap();

    let col = rt.verify_collect(&begun.verify_id, &[]).unwrap();
    let bundle = read_bundle(Path::new(&col.bundle_path)).unwrap();
    let diffs = &bundle.snapshot.as_ref().unwrap().diffs;
    let target_diff = &diffs.iter().find(|d| d.path == "src/target.rs").unwrap().id;
    let unwanted_diff = &diffs
        .iter()
        .find(|d| d.path == "src/unwanted.rs")
        .unwrap()
        .id;

    let rev_path = tmp.path().join("delta-review.json");
    fs::write(
        &rev_path,
        serde_json::to_string_pretty(&json!({
            "snapshot": col.snapshot_hash,
            "expected": [
                {"id": "E-001", "verdict": "satisfied", "actual_ids": ["A-001"]},
                {"id": "E-002", "verdict": "missing", "actual_ids": [], "reason": "src/helper.rs is missing"}
            ],
            "actual": [
                {
                    "id": "A-001",
                    "description": "Updated src/target.rs to 55",
                    "evidence": [target_diff],
                    "expected_ids": ["E-001"],
                    "basis": "E-001",
                    "verdict": "authorized"
                },
                {
                    "id": "A-002",
                    "description": "Added unrequested src/unwanted.rs",
                    "evidence": [unwanted_diff],
                    "expected_ids": [],
                    "basis": null,
                    "verdict": "unauthorized"
                }
            ],
            "proposals": [],
            "findings": []
        }))
        .unwrap(),
    )
    .unwrap();

    let checked = rt
        .verify_submit(VerifySubmitRequest {
            verify_id: begun.verify_id.clone(),
            review_file: rev_path,
            caller_individual_id: Some(rev_id.clone()),
            caller_generation: Some(1),
            allow_operator_review: false,
            operator_label: None,
        })
        .unwrap();
    assert!(!checked.passed);
    assert_eq!(checked.report.delta.missing.len(), 1);
    assert_eq!(checked.report.delta.missing[0].id, "E-002");
    assert_eq!(checked.report.delta.excess.len(), 1);
    assert_eq!(checked.report.delta.excess[0].id, "A-002");
    assert_eq!(
        checked.report.delta.excess[0].files,
        vec![format!("src/unwanted.rs ({unwanted_diff})")]
    );
    assert_eq!(checked.report.delta.keep_satisfied, vec!["E-001"]);
    assert!(checked.report_markdown.contains("## Required Delta"));

    let delta_md = gyumu::verify::report::render_delta_markdown(&checked.report);
    assert!(delta_md.contains("不足（追加が必要）"), "{delta_md}");
    assert!(delta_md.contains("`E-002`"), "{delta_md}");
    assert!(delta_md.contains("src/unwanted.rs"), "{delta_md}");
    assert!(delta_md.contains("充足済み（変更不要）"), "{delta_md}");
    assert!(!delta_md.contains("## Comparison"), "{delta_md}");

    // verify_result message to implementer includes delta summary
    let msgs = rt
        .list_messages(Some(&scope), Some(impl_id.as_str()), true, false, 20)
        .unwrap();
    assert!(
        msgs.iter().any(|m| {
            m.kind == "verify_result"
                && m.body.contains("missing=[E-002]")
                && m.body.contains("src/unwanted.rs")
                && m.body.contains("keep=[E-001]")
        }),
        "expected delta summary in verify_result message: {msgs:?}"
    );

    // Second collect + identical FAIL delta triggers mechanical escalation banner and verify_wait returns delta
    fs::write(repo.join("src/target.rs"), "pub fn value() -> i32 { 56 }\n").unwrap();
    let col2 = rt.verify_collect(&begun.verify_id, &[]).unwrap();
    let bundle2 = read_bundle(Path::new(&col2.bundle_path)).unwrap();
    let diffs2 = &bundle2.snapshot.as_ref().unwrap().diffs;
    let target_diff2 = &diffs2
        .iter()
        .find(|d| d.path == "src/target.rs")
        .unwrap()
        .id;
    let unwanted_diff2 = &diffs2
        .iter()
        .find(|d| d.path == "src/unwanted.rs")
        .unwrap()
        .id;
    let rev_path2 = tmp.path().join("delta-review-2.json");
    fs::write(
        &rev_path2,
        serde_json::to_string_pretty(&json!({
            "snapshot": col2.snapshot_hash,
            "expected": [
                {"id": "E-001", "verdict": "satisfied", "actual_ids": ["A-001"]},
                {"id": "E-002", "verdict": "missing", "actual_ids": [], "reason": "still missing"}
            ],
            "actual": [
                {
                    "id": "A-001",
                    "description": "Updated src/target.rs",
                    "evidence": [target_diff2],
                    "expected_ids": ["E-001"],
                    "basis": "E-001",
                    "verdict": "authorized"
                },
                {
                    "id": "A-002",
                    "description": "Unrequested src/unwanted.rs",
                    "evidence": [unwanted_diff2],
                    "expected_ids": [],
                    "basis": null,
                    "verdict": "unauthorized"
                }
            ],
            "proposals": [],
            "findings": []
        }))
        .unwrap(),
    )
    .unwrap();
    let checked2 = rt
        .verify_submit(VerifySubmitRequest {
            verify_id: begun.verify_id.clone(),
            review_file: rev_path2,
            caller_individual_id: Some(rev_id.clone()),
            caller_generation: Some(1),
            allow_operator_review: false,
            operator_label: None,
        })
        .unwrap();
    assert!(!checked2.passed);
    assert!(checked2.report.delta.repeated_delta);
    assert!(checked2.report.delta.escalation_notice.is_some());

    // verify_wait on FAIL returns compact delta markdown (not full Comparison table)
    let waited = rt.verify_wait(&begun.verify_id, 1, true).unwrap();
    let wait_md = waited.report_markdown.unwrap();
    assert!(wait_md.contains("停止・人間確認が必要"), "{wait_md}");
    assert!(!wait_md.contains("## Comparison"), "{wait_md}");

    // verify_list exposes summary & escalation notice for UI table API
    let listed = rt.verify_list(10).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].row.verify_id, begun.verify_id);
    assert_eq!(listed[0].attempts, 2);
    assert!(listed[0].escalation_notice.is_some());

    // Canceled verification rejects collect
    rt.verify_cancel(&begun.verify_id, Some("stop")).unwrap();
    assert!(rt.verify_collect(&begun.verify_id, &[]).is_err());
}
