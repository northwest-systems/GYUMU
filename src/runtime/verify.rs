use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;

use crate::core::error::{GyumuError, Result};
use crate::core::ids::{IndividualId, ProfileId, WorkScopeId};
use crate::core::model::{ProviderKind, WorkRef};
use crate::lifecycle::StartLlmRequest;
use crate::profile::FidelityGate;
use crate::runtime::GyumuRuntime;
use crate::verify::{
    AmendmentRecord, ExpectedFile, ProposalItem, ReportData, ReportSummary, ReviewFile,
    SpecDocument, VerificationBundle, VerificationRow, VerifyStatus, VerifyWorkRecord,
    apply_loop_guard, assemble_instruction, evaluate_review, read_bundle, report, snapshot,
    write_bundle,
};

#[derive(Debug, Clone)]
pub struct VerifyBeginRequest {
    pub implementer_id: IndividualId,
    pub scope_paths: Vec<String>,
    pub instruction_file: Option<PathBuf>,
    pub instruction_text: Option<String>,
    pub expected_file: Option<PathBuf>,
    pub spec_files: Vec<PathBuf>,
    pub artifact_paths: Vec<String>,
    pub workdir_override: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyBeginResult {
    pub verify_id: String,
    pub work_scope: WorkScopeId,
    pub work_ref: Option<WorkRef>,
    pub implementer_id: IndividualId,
    pub implementer_generation: u32,
    pub scope_paths: Vec<String>,
    pub expected_count: usize,
    pub bundle_path: String,
}

#[derive(Debug, Clone)]
pub struct VerifyAmendRequest {
    pub verify_id: String,
    pub instruction_file: Option<PathBuf>,
    pub instruction_text: Option<String>,
    pub expected_file: Option<PathBuf>,
    pub supersede_ids: Vec<String>,
    pub scope_paths: Vec<String>,
    pub spec_files: Vec<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyAmendResult {
    pub verify_id: String,
    pub amendment_id: String,
    pub active_expected: usize,
    pub superseded: Vec<String>,
    pub scope_paths: Vec<String>,
    pub bundle_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyCollectResult {
    pub verify_id: String,
    pub snapshot_hash: String,
    pub bundle_path: String,
    pub scope_paths: Vec<String>,
    pub diffs: usize,
    pub artifacts: usize,
    pub unverified: usize,
}

#[derive(Debug, Clone)]
pub struct VerifyReviewRequest {
    pub verify_id: String,
    pub provider: Option<ProviderKind>,
    pub profile: Option<ProfileId>,
    pub proposals: Vec<ProposalItem>,
    pub wait: bool,
    pub timeout_secs: u64,
    pub keep_reviewer: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyReviewResult {
    pub verify_id: String,
    pub reviewer_id: IndividualId,
    pub reviewer_generation: u32,
    pub review_output_path: String,
    pub status: VerifyStatus,
    pub passed: Option<bool>,
    pub report_markdown: Option<String>,
}

#[derive(Debug, Clone)]
pub struct VerifySubmitRequest {
    pub verify_id: String,
    pub review_file: PathBuf,
    pub caller_individual_id: Option<IndividualId>,
    pub caller_generation: Option<u32>,
    pub allow_operator_review: bool,
    pub operator_label: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyCheckResult {
    pub verify_id: String,
    pub status: VerifyStatus,
    pub passed: bool,
    pub stale: bool,
    pub report: ReportData,
    pub report_markdown: String,
    pub bundle_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyWaitResult {
    pub verify_id: String,
    pub status: VerifyStatus,
    pub timed_out: bool,
    pub passed: Option<bool>,
    pub report_markdown: Option<String>,
    pub bundle_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyShowResult {
    pub row: VerificationRow,
    pub live_stale: Option<bool>,
    pub report: Option<ReportData>,
    pub report_markdown: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyListItem {
    pub row: VerificationRow,
    pub attempts: u32,
    pub scope_paths: Vec<String>,
    pub summary: Option<ReportSummary>,
    pub escalation_notice: Option<String>,
}

impl GyumuRuntime {
    pub fn verify_begin(&self, req: VerifyBeginRequest) -> Result<VerifyBeginResult> {
        let ind = self
            .store
            .get_individual(&req.implementer_id)?
            .ok_or_else(|| GyumuError::NotFound(format!("individual '{}'", req.implementer_id)))?;
        let gen_rec = self
            .store
            .get_current_generation(&req.implementer_id)?
            .ok_or_else(|| {
                GyumuError::NotFound(format!("generation for '{}'", req.implementer_id))
            })?;
        let work_context = self.inspect_context(&req.implementer_id)?;

        let extra_instruction = match (&req.instruction_file, &req.instruction_text) {
            (Some(path), _) => Some(fs::read_to_string(path)?),
            (None, Some(text)) => Some(text.clone()),
            (None, None) => None,
        };
        let instruction = assemble_instruction(work_context.as_ref(), extra_instruction.as_deref());
        if instruction.trim().is_empty() {
            return Err(GyumuError::InvalidArgument(
                "verify begin requires a bound WorkContext or --instruction <FILE>".into(),
            ));
        }

        let expected = if let Some(exp_path) = &req.expected_file {
            let raw = fs::read_to_string(exp_path)?;
            let parsed: ExpectedFile = serde_json::from_str(&raw)?;
            parsed.validate()?;
            parsed
        } else if let Some(wc) = work_context.as_ref() {
            let derived = ExpectedFile::from_work_context(wc);
            derived.validate()?;
            derived
        } else {
            return Err(GyumuError::InvalidArgument(
                "verify begin requires a bound WorkContext or --expected <FILE>".into(),
            ));
        };

        let mut specs = Vec::new();
        for sp in &req.spec_files {
            let content = fs::read_to_string(sp)?;
            specs.push(SpecDocument {
                path: snapshot::normalize_path_str(sp),
                content,
            });
        }

        let raw_scope_paths = if !req.scope_paths.is_empty() {
            req.scope_paths.clone()
        } else {
            work_context
                .as_ref()
                .map(|wc| wc.paths.clone())
                .unwrap_or_default()
        };

        let workdir = req
            .workdir_override
            .clone()
            .unwrap_or_else(|| PathBuf::from(&ind.workdir));
        let (baseline, target_artifacts, resolved_scope_paths) =
            snapshot::capture_baseline(&workdir, &req.artifact_paths, &raw_scope_paths)?;

        let verify_id = format!("ver-{}", &Uuid::new_v4().simple().to_string()[..10]);
        let bundle_file = self
            .config
            .paths
            .verifications_dir
            .join(format!("{verify_id}.json"));
        let bundle_path = snapshot::normalize_path_str(&bundle_file);

        let work_record = VerifyWorkRecord {
            verify_id: verify_id.clone(),
            work_scope: ind.work_scope.as_str().to_owned(),
            work_ref: gen_rec.work_ref.clone(),
            instruction,
            specs,
            expected: expected.clone(),
            implementer_id: ind.id.as_str().to_owned(),
            implementer_generation: gen_rec.number,
            baseline,
            target_artifacts,
            scope_paths: resolved_scope_paths.clone(),
            amendments: Vec::new(),
        };
        let bundle = VerificationBundle {
            work: work_record,
            snapshot: None,
            review: None,
            report: None,
            report_markdown: None,
            review_attempts: 0,
            last_checked_snapshot: None,
            last_delta_keys: Vec::new(),
        };
        write_bundle(&bundle_file, &bundle)?;

        let now = Utc::now();
        let row = VerificationRow {
            verify_id: verify_id.clone(),
            work_scope: ind.work_scope.clone(),
            work_ref: gen_rec.work_ref.clone(),
            implementer_id: ind.id.clone(),
            implementer_generation: gen_rec.number,
            reviewer_id: None,
            reviewer_generation: None,
            status: VerifyStatus::Begun,
            snapshot_hash: None,
            bundle_path: bundle_path.clone(),
            created_at: now,
            updated_at: now,
        };
        self.store.upsert_verification(&row)?;
        self.store.record_event(
            Some(&ind.id),
            Some(gen_rec.number),
            "verify.begun",
            &json!({
                "verify_id": verify_id,
                "scope_paths": resolved_scope_paths,
                "expected_count": expected.items.len(),
                "bundle_path": bundle_path,
            }),
        )?;

        Ok(VerifyBeginResult {
            verify_id,
            work_scope: ind.work_scope,
            work_ref: gen_rec.work_ref,
            implementer_id: ind.id,
            implementer_generation: gen_rec.number,
            scope_paths: resolved_scope_paths,
            expected_count: expected.items.len(),
            bundle_path,
        })
    }

    pub fn verify_amend(&self, req: VerifyAmendRequest) -> Result<VerifyAmendResult> {
        let mut row = self
            .store
            .get_verification(&req.verify_id)?
            .ok_or_else(|| GyumuError::NotFound(format!("verification '{}'", req.verify_id)))?;
        if row.status == VerifyStatus::Canceled {
            return Err(GyumuError::Conflict(format!(
                "cannot amend canceled verification '{}'",
                req.verify_id
            )));
        }
        if req.expected_file.is_none()
            && req.supersede_ids.is_empty()
            && req.scope_paths.is_empty()
            && req.spec_files.is_empty()
        {
            return Err(GyumuError::InvalidArgument(
                "verify amend requires at least one of --expected, --supersede, --path, or --spec"
                    .into(),
            ));
        }

        let instruction = match (&req.instruction_file, &req.instruction_text) {
            (Some(path), _) => fs::read_to_string(path)?,
            (None, Some(text)) => text.clone(),
            (None, None) => {
                return Err(GyumuError::InvalidArgument(
                    "verify amend requires --instruction <FILE>".into(),
                ));
            }
        };
        if instruction.trim().is_empty() {
            return Err(GyumuError::InvalidArgument(
                "amendment instruction must not be empty".into(),
            ));
        }

        let bundle_file = PathBuf::from(&row.bundle_path);
        let mut bundle = read_bundle(&bundle_file)?;

        let existing_ids: HashSet<String> = bundle
            .work
            .all_expected_items()
            .into_iter()
            .map(|item| item.id.clone())
            .collect();
        let active_ids: HashSet<String> = bundle
            .work
            .active_expected_items()
            .into_iter()
            .map(|item| item.id.clone())
            .collect();

        let added_expected = if let Some(exp_path) = &req.expected_file {
            let raw = fs::read_to_string(exp_path)?;
            let parsed: ExpectedFile = serde_json::from_str(&raw)?;
            parsed.validate()?;
            for item in &parsed.items {
                if existing_ids.contains(&item.id) {
                    return Err(GyumuError::InvalidArgument(format!(
                        "amendment expected item '{}' already exists; use a new ID and --supersede if replacing",
                        item.id
                    )));
                }
            }
            parsed.items
        } else {
            Vec::new()
        };

        let mut dedup_supersede = Vec::new();
        let mut seen_sup = HashSet::new();
        for id in req.supersede_ids {
            if !active_ids.contains(&id) {
                return Err(GyumuError::InvalidArgument(format!(
                    "cannot supersede '{id}': not an active Expected ID"
                )));
            }
            if seen_sup.insert(id.clone()) {
                dedup_supersede.push(id);
            }
        }

        let added_scope_paths = if !req.scope_paths.is_empty() {
            if bundle.work.scope_paths.is_empty() {
                return Err(GyumuError::Conflict(
                    "cannot add --path to a whole-repository verification (would narrow verification scope mid-work)"
                        .into(),
                ));
            }
            let workdir = PathBuf::from(&bundle.work.baseline.workdir);
            let resolved = snapshot::resolve_additional_scope_paths(
                &workdir,
                bundle.work.baseline.git_root.as_deref(),
                &req.scope_paths,
            )?;
            let mut merged: BTreeSet<String> = bundle.work.scope_paths.iter().cloned().collect();
            let mut newly_added = Vec::new();
            for p in resolved {
                if merged.insert(p.clone()) {
                    newly_added.push(p);
                }
            }
            bundle.work.scope_paths = merged.into_iter().collect();
            newly_added
        } else {
            Vec::new()
        };

        let mut added_specs = Vec::new();
        for sp in &req.spec_files {
            let content = fs::read_to_string(sp)?;
            added_specs.push(SpecDocument {
                path: snapshot::normalize_path_str(sp),
                content,
            });
        }

        let now = Utc::now();
        let amendment_id = format!("AMD-{:03}", bundle.work.amendments.len() + 1);
        bundle.work.amendments.push(AmendmentRecord {
            id: amendment_id.clone(),
            instruction,
            added_expected,
            superseded_expected_ids: dedup_supersede.clone(),
            added_scope_paths: added_scope_paths.clone(),
            added_specs,
            created_at: now,
        });

        // Clean up any stale reviewer session and invalidate prior snapshot/review.
        self.cleanup_reviewer_session(&row);
        bundle.snapshot = None;
        bundle.review = None;
        bundle.report = None;
        bundle.report_markdown = None;
        bundle.review_attempts = 0;
        bundle.last_checked_snapshot = None;
        bundle.last_delta_keys.clear();
        write_bundle(&bundle_file, &bundle)?;

        row.status = VerifyStatus::Begun;
        row.snapshot_hash = None;
        row.reviewer_id = None;
        row.reviewer_generation = None;
        row.updated_at = now;
        self.store.upsert_verification(&row)?;
        self.store.record_event(
            Some(&row.implementer_id),
            Some(row.implementer_generation),
            "verify.amended",
            &json!({
                "verify_id": row.verify_id,
                "amendment_id": amendment_id,
                "superseded": dedup_supersede,
                "added_scope_paths": added_scope_paths,
            }),
        )?;

        Ok(VerifyAmendResult {
            verify_id: row.verify_id,
            amendment_id,
            active_expected: bundle.work.active_expected_items().len(),
            superseded: dedup_supersede,
            scope_paths: bundle.work.scope_paths,
            bundle_path: row.bundle_path,
        })
    }

    pub fn verify_collect(
        &self,
        verify_id: &str,
        extra_artifacts: &[String],
    ) -> Result<VerifyCollectResult> {
        let mut row = self
            .store
            .get_verification(verify_id)?
            .ok_or_else(|| GyumuError::NotFound(format!("verification '{verify_id}'")))?;
        if row.status == VerifyStatus::Canceled {
            return Err(GyumuError::Conflict(format!(
                "cannot collect canceled verification '{verify_id}'"
            )));
        }
        let bundle_file = PathBuf::from(&row.bundle_path);
        let mut bundle = read_bundle(&bundle_file)?;

        let snap = snapshot::collect_snapshot(&bundle.work, extra_artifacts, false)?;
        let res = VerifyCollectResult {
            verify_id: row.verify_id.clone(),
            snapshot_hash: snap.snapshot_hash.clone(),
            bundle_path: row.bundle_path.clone(),
            scope_paths: bundle.work.scope_paths.clone(),
            diffs: snap.diffs.len(),
            artifacts: snap.artifacts.len(),
            unverified: snap.unverified.len(),
        };
        bundle.snapshot = Some(snap);
        bundle.review = None;
        bundle.report = None;
        bundle.report_markdown = None;
        write_bundle(&bundle_file, &bundle)?;

        row.status = VerifyStatus::Collected;
        row.snapshot_hash = Some(res.snapshot_hash.clone());
        row.reviewer_id = None;
        row.reviewer_generation = None;
        row.updated_at = Utc::now();
        self.store.upsert_verification(&row)?;
        self.store.record_event(
            Some(&row.implementer_id),
            Some(row.implementer_generation),
            "verify.collected",
            &json!({
                "verify_id": row.verify_id,
                "snapshot_hash": res.snapshot_hash,
                "diffs": res.diffs,
                "artifacts": res.artifacts,
                "unverified": res.unverified,
            }),
        )?;
        Ok(res)
    }

    pub fn verify_review(&self, req: VerifyReviewRequest) -> Result<VerifyReviewResult> {
        let mut row = self
            .store
            .get_verification(&req.verify_id)?
            .ok_or_else(|| GyumuError::NotFound(format!("verification '{}'", req.verify_id)))?;
        if row.status == VerifyStatus::Canceled {
            return Err(GyumuError::Conflict(format!(
                "cannot review canceled verification '{}'",
                req.verify_id
            )));
        }
        let bundle_file = PathBuf::from(&row.bundle_path);
        let bundle = read_bundle(&bundle_file)?;
        if bundle.snapshot.is_none() {
            return Err(GyumuError::Conflict(format!(
                "verification '{}' has no snapshot; run `gyumu verify collect {}` first",
                req.verify_id, req.verify_id
            )));
        }

        let review_output_file = self
            .config
            .paths
            .verifications_dir
            .join(format!("{}-review.json", row.verify_id));
        if review_output_file.exists() {
            let _ = fs::remove_file(&review_output_file);
        }
        let review_output_path = snapshot::normalize_path_str(&review_output_file);
        let proposals_json = serde_json::to_string_pretty(&req.proposals)?;

        let reviewer_prompt = format!(
            "\
あなたは独立した読み取り専用 FIDEL Reviewer である。リポジトリの成果物を一切変更せず、指示適合性のみを検証せよ。

- Verify ID: `{verify_id}`
- Bundle: `{bundle_path}`
- Review JSON 出力先: `{review_output_path}`
- 未実装 Proposal（Implementer 申告）:
```json
{proposals_json}
```

手順:
1. `{bundle_path}` を読み、`work`（`instruction`, `specs`, `expected`, `amendments[]`, `scope_paths`）と `snapshot`（`snapshot_hash`, `diffs`, `artifacts`, `unverified`）を確認する。
2. 4 方向（指示原本・`amendments[]`→Expected / Expected→Actual / Actual→指示原本 / Proposal→Actual）で忠実性を検査する。
   - ユーザー指示に根拠のない改訂や過剰実装は `unauthorized`。要求実現に不可欠な周辺追従（型・import・対象テスト追従）は許可。
   - 設計・改善意見は `findings` に書かず `proposals` へ分離する（`findings` は明確なブロッカーのみ）。
   - `superseded` 項目は通常 `expected` に含めない（改訂自体が根拠無しのときのみ `unauthorized`）。`authorized` の Actual は有効な `expected_ids` と必ず紐づけ、`snapshot.diffs` の全 ID を `actual[].evidence` で網羅する。
3. 以下のスキーマ厳守で `{review_output_path}` に書き出す:
```json
{{
  \"snapshot\": \"<snapshot.snapshot_hash>\",
  \"expected\": [{{\"id\":\"E-001\",\"verdict\":\"satisfied|missing|unauthorized|uncertain\",\"actual_ids\":[\"A-001\"],\"reason\":\"...\"}}],
  \"actual\": [{{\"id\":\"A-001\",\"description\":\"...\",\"evidence\":[\"D-001\"],\"expected_ids\":[\"E-001\"],\"basis\":\"E-001\",\"verdict\":\"authorized|unauthorized|uncertain\"}}],
  \"proposals\": [{{\"description\":\"...\",\"reason\":\"...\"}}],
  \"findings\": []
}}
```
4. `gyumu verify submit {verify_id} --review \"{review_output_path}\" --format delta` を実行して結果を確定する。",
            verify_id = row.verify_id,
            bundle_path = row.bundle_path,
            review_output_path = review_output_path,
            proposals_json = proposals_json,
        );

        let impl_ind = self.store.get_individual(&row.implementer_id)?;
        let provider = match req.provider {
            Some(p) => Some(p),
            None => self
                .store
                .get_current_generation(&row.implementer_id)?
                .map(|g| g.provider),
        };
        let profile = req
            .profile
            .or_else(|| impl_ind.map(|i| i.profile_id))
            .unwrap_or_else(ProfileId::default_profile);

        // Transition to Reviewing BEFORE launching the Reviewer to prevent a race where a fast
        // Reviewer submits before start_llm returns and gets overwritten back to Reviewing.
        let prev_status = row.status;
        row.status = VerifyStatus::Reviewing;
        row.reviewer_id = None;
        row.reviewer_generation = None;
        row.updated_at = Utc::now();
        self.store.upsert_verification(&row)?;

        let started = match self.start_llm(
            StartLlmRequest {
                operation_id: None,
                provider,
                profile: Some(profile),
                work_scope: Some(row.work_scope.clone()),
                label: Some(format!("verify-{}", row.verify_id)),
                workdir: Some(bundle.work.baseline.workdir.clone()),
                detach: true,
                auto_launched: false,
                allow_shared_workdir: true,
                initial_prompt: Some(reviewer_prompt),
                initial_work: None,
                context_ref: None,
                context_refs: vec![row.bundle_path.clone()],
            },
            Some(row.implementer_id.as_str()),
        ) {
            Ok(started) => started,
            Err(err) => {
                row.status = prev_status;
                row.updated_at = Utc::now();
                let _ = self.store.upsert_verification(&row);
                return Err(err);
            }
        };

        // Only persist reviewer metadata / Reviewing status if Reviewer has not already submitted.
        if let Some(mut latest) = self.store.get_verification(&row.verify_id)? {
            if !latest.status.is_terminal() {
                latest.reviewer_id = Some(started.individual_id.clone());
                latest.reviewer_generation = Some(started.generation);
                latest.status = VerifyStatus::Reviewing;
                latest.updated_at = Utc::now();
                self.store.upsert_verification(&latest)?;
                row = latest;
            } else {
                row = latest;
            }
        }
        self.store.record_event(
            Some(&started.individual_id),
            Some(started.generation),
            "verify.reviewer_started",
            &json!({
                "verify_id": row.verify_id,
                "implementer_id": row.implementer_id.as_str(),
                "reviewer_id": started.individual_id.as_str(),
                "read_only": true,
            }),
        )?;

        if req.wait {
            let waited = self.verify_wait(&row.verify_id, req.timeout_secs, req.keep_reviewer)?;
            return Ok(VerifyReviewResult {
                verify_id: row.verify_id,
                reviewer_id: started.individual_id,
                reviewer_generation: started.generation,
                review_output_path,
                status: waited.status,
                passed: waited.passed,
                report_markdown: waited.report_markdown,
            });
        }

        Ok(VerifyReviewResult {
            verify_id: row.verify_id,
            reviewer_id: started.individual_id,
            reviewer_generation: started.generation,
            review_output_path,
            status: row.status,
            passed: if row.status.is_terminal() {
                Some(row.status == VerifyStatus::Passed)
            } else {
                None
            },
            report_markdown: None,
        })
    }

    pub fn verify_submit(&self, req: VerifySubmitRequest) -> Result<VerifyCheckResult> {
        let mut row = self
            .store
            .get_verification(&req.verify_id)?
            .ok_or_else(|| GyumuError::NotFound(format!("verification '{}'", req.verify_id)))?;
        if row.status == VerifyStatus::Canceled {
            return Err(GyumuError::Conflict(format!(
                "cannot submit review for canceled verification '{}'",
                req.verify_id
            )));
        }
        let bundle_file = PathBuf::from(&row.bundle_path);
        let mut bundle = read_bundle(&bundle_file)?;
        let saved_snapshot = bundle.snapshot.clone().ok_or_else(|| {
            GyumuError::Conflict(format!(
                "verification '{}' has no snapshot; run `gyumu verify collect {}` first",
                req.verify_id, req.verify_id
            ))
        })?;

        let verified_reviewer_id = match (&req.caller_individual_id, req.allow_operator_review) {
            (Some(caller_id), _) => {
                if caller_id == &row.implementer_id {
                    return Err(GyumuError::Unauthorized(format!(
                        "self-review is forbidden: caller '{}' is the implementer of '{}'",
                        caller_id, row.verify_id
                    )));
                }
                if let Some(assigned) = &row.reviewer_id
                    && assigned != caller_id
                {
                    return Err(GyumuError::Unauthorized(format!(
                        "verification '{}' is assigned to reviewer '{}', not '{}'",
                        row.verify_id, assigned, caller_id
                    )));
                }
                row.reviewer_id = Some(caller_id.clone());
                row.reviewer_generation = req.caller_generation;
                caller_id.as_str().to_owned()
            }
            (None, true) => req
                .operator_label
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "operator-review".to_owned()),
            (None, false) => {
                return Err(GyumuError::Unauthorized(
                    "verify submit requires an independent Reviewer session lease (or --allow-operator-review)".into(),
                ));
            }
        };

        let raw_review = fs::read_to_string(&req.review_file)?;
        let mut review: ReviewFile = serde_json::from_str(&raw_review)?;
        review.reviewer_session = Some(verified_reviewer_id.clone());

        let live_snapshot = snapshot::collect_live_snapshot(&bundle.work, &saved_snapshot)?;
        let is_new_snapshot_check =
            bundle.last_checked_snapshot.as_deref() != Some(saved_snapshot.snapshot_hash.as_str());
        let attempt = if is_new_snapshot_check {
            bundle.review_attempts.saturating_add(1)
        } else {
            bundle.review_attempts.max(1)
        };
        let prev_delta_keys = if is_new_snapshot_check {
            bundle.last_delta_keys.clone()
        } else {
            Vec::new()
        };

        let (mut report_data, passed, stale) = evaluate_review(
            &bundle.work,
            &saved_snapshot,
            &live_snapshot,
            &review,
            &verified_reviewer_id,
        );
        apply_loop_guard(&mut report_data, passed, attempt, &prev_delta_keys);
        let report_md = report::render_markdown(&report_data);

        if is_new_snapshot_check {
            bundle.review_attempts = attempt;
            bundle.last_checked_snapshot = Some(saved_snapshot.snapshot_hash.clone());
            bundle.last_delta_keys = if passed {
                Vec::new()
            } else {
                report_data.delta.delta_keys()
            };
        }
        bundle.review = Some(review);
        bundle.report = Some(report_data.clone());
        bundle.report_markdown = Some(report_md.clone());
        write_bundle(&bundle_file, &bundle)?;

        row.status = if passed {
            VerifyStatus::Passed
        } else if stale {
            VerifyStatus::Stale
        } else {
            VerifyStatus::Failed
        };
        row.updated_at = Utc::now();
        self.store.upsert_verification(&row)?;
        self.store.record_event(
            row.reviewer_id.as_ref().or(Some(&row.implementer_id)),
            row.reviewer_generation.or(Some(row.implementer_generation)),
            "verify.submitted",
            &json!({
                "verify_id": row.verify_id,
                "status": row.status.as_str(),
                "passed": passed,
                "stale": stale,
                "reviewer": verified_reviewer_id,
                "findings": report_data.findings.len(),
                "proposals": report_data.summary.proposals,
            }),
        )?;

        let summary_msg = if passed {
            format!(
                "verify {}: PASS (findings=0, proposals={})",
                row.verify_id, report_data.summary.proposals
            )
        } else {
            let missing_ids: Vec<&str> = report_data
                .delta
                .missing
                .iter()
                .map(|i| i.id.as_str())
                .collect();
            let excess_desc: Vec<String> = report_data
                .delta
                .excess
                .iter()
                .map(|i| {
                    if i.files.is_empty() {
                        i.id.clone()
                    } else {
                        format!("{}:{}", i.id, i.files.join(","))
                    }
                })
                .collect();
            format!(
                "verify {}: {} (missing=[{}], excess=[{}], unresolved={}, keep=[{}], proposals={})",
                row.verify_id,
                report_data.summary.result,
                missing_ids.join(", "),
                excess_desc.join(", "),
                report_data.delta.unresolved.len(),
                report_data.delta.keep_satisfied.join(", "),
                report_data.summary.proposals
            )
        };
        let _ = self.send_message(
            &verified_reviewer_id,
            Some(&row.implementer_id),
            Some(row.work_scope.clone()),
            "verify_result",
            &summary_msg,
            false,
        );

        Ok(VerifyCheckResult {
            verify_id: row.verify_id,
            status: row.status,
            passed,
            stale,
            report: report_data,
            report_markdown: report_md,
            bundle_path: row.bundle_path,
        })
    }

    pub fn verify_wait(
        &self,
        verify_id: &str,
        timeout_secs: u64,
        keep_reviewer: bool,
    ) -> Result<VerifyWaitResult> {
        let deadline = Instant::now() + Duration::from_secs(timeout_secs);
        loop {
            let row = self
                .store
                .get_verification(verify_id)?
                .ok_or_else(|| GyumuError::NotFound(format!("verification '{verify_id}'")))?;
            if row.status.is_terminal() {
                if !keep_reviewer {
                    self.cleanup_reviewer_session(&row);
                }
                let bundle = read_bundle(Path::new(&row.bundle_path)).ok();
                let passed = row.status == VerifyStatus::Passed;
                let returned_md = bundle.and_then(|b| {
                    if passed {
                        b.report_markdown
                    } else if let Some(rep) = &b.report {
                        Some(report::render_delta_markdown(rep))
                    } else {
                        b.report_markdown
                    }
                });
                return Ok(VerifyWaitResult {
                    verify_id: row.verify_id,
                    status: row.status,
                    timed_out: false,
                    passed: Some(passed),
                    report_markdown: returned_md,
                    bundle_path: row.bundle_path,
                });
            }
            if Instant::now() >= deadline {
                return Ok(VerifyWaitResult {
                    verify_id: row.verify_id,
                    status: row.status,
                    timed_out: true,
                    passed: None,
                    report_markdown: None,
                    bundle_path: row.bundle_path,
                });
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    pub fn verify_list(&self, limit: usize) -> Result<Vec<VerifyListItem>> {
        let rows = self.store.list_verifications(limit)?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let bundle = read_bundle(Path::new(&row.bundle_path)).ok();
            let attempts = bundle.as_ref().map(|b| b.review_attempts).unwrap_or(0);
            let scope_paths = bundle
                .as_ref()
                .map(|b| b.work.scope_paths.clone())
                .unwrap_or_default();
            let summary = bundle
                .as_ref()
                .and_then(|b| b.report.as_ref().map(|r| r.summary.clone()));
            let escalation_notice = bundle.as_ref().and_then(|b| {
                b.report
                    .as_ref()
                    .and_then(|r| r.delta.escalation_notice.clone())
            });
            out.push(VerifyListItem {
                row,
                attempts,
                scope_paths,
                summary,
                escalation_notice,
            });
        }
        Ok(out)
    }

    pub fn verify_show(&self, verify_id: &str) -> Result<VerifyShowResult> {
        let row = self
            .store
            .get_verification(verify_id)?
            .ok_or_else(|| GyumuError::NotFound(format!("verification '{verify_id}'")))?;
        let bundle = read_bundle(Path::new(&row.bundle_path))?;
        let live_stale = if let Some(saved) = &bundle.snapshot {
            snapshot::collect_live_snapshot(&bundle.work, saved)
                .ok()
                .map(|live| live.snapshot_hash != saved.snapshot_hash)
        } else {
            None
        };
        Ok(VerifyShowResult {
            row,
            live_stale,
            report: bundle.report,
            report_markdown: bundle.report_markdown,
        })
    }

    pub fn verify_cancel(&self, verify_id: &str, reason: Option<&str>) -> Result<()> {
        let mut row = self
            .store
            .get_verification(verify_id)?
            .ok_or_else(|| GyumuError::NotFound(format!("verification '{verify_id}'")))?;
        self.cleanup_reviewer_session(&row);
        row.status = VerifyStatus::Canceled;
        row.updated_at = Utc::now();
        self.store.upsert_verification(&row)?;
        self.store.record_event(
            Some(&row.implementer_id),
            Some(row.implementer_generation),
            "verify.canceled",
            &json!({ "verify_id": row.verify_id, "reason": reason }),
        )?;
        Ok(())
    }

    fn cleanup_reviewer_session(&self, row: &VerificationRow) {
        if let Some(rev_id) = &row.reviewer_id {
            let _ = self.close_terminal(rev_id);
        }
        let temp_review = self
            .config
            .paths
            .verifications_dir
            .join(format!("{}-review.json", row.verify_id));
        let _ = fs::remove_file(temp_review);
    }

    /// Enforce profile `fidelity_gate` and return verified bundle when a fresh PASS exists.
    pub(crate) fn check_fidelity_gate_for_finish(
        &self,
        individual_id: &IndividualId,
        work_ref: &WorkRef,
    ) -> Result<Option<(VerificationRow, VerificationBundle)>> {
        let ind = self
            .store
            .get_individual(individual_id)?
            .ok_or_else(|| GyumuError::NotFound(format!("individual '{individual_id}'")))?;
        let profile = self.profiles.load(&ind.profile_id)?;
        let gate = profile.config.policy.fidelity_gate;

        let latest = self
            .store
            .latest_verification_for_work(individual_id, work_ref)?;

        let mut fresh_pass: Option<(VerificationRow, VerificationBundle)> = None;
        if let Some(mut row) = latest
            && row.status == VerifyStatus::Passed
            && let Ok(bundle) = read_bundle(Path::new(&row.bundle_path))
            && let Some(saved) = &bundle.snapshot
        {
            let live = snapshot::collect_live_snapshot(&bundle.work, saved)?;
            if live.snapshot_hash == saved.snapshot_hash {
                fresh_pass = Some((row, bundle));
            } else {
                row.status = VerifyStatus::Stale;
                row.updated_at = Utc::now();
                self.store.upsert_verification(&row)?;
            }
        }

        if fresh_pass.is_none() {
            match gate {
                FidelityGate::Off => {}
                FidelityGate::Warn => {
                    let _ = self.store.record_event(
                        Some(individual_id),
                        Some(ind.current_generation),
                        "verify.gate_warning",
                        &json!({
                            "work_ref": work_ref.reference,
                            "message": "finishing work without a fresh passed fidelity verification",
                        }),
                    );
                }
                FidelityGate::Require => {
                    return Err(GyumuError::Conflict(format!(
                        "fidelity_gate=require: work '{}' requires a fresh passed verification before finish (run `gyumu verify begin`, `collect`, and `review`)",
                        work_ref.reference
                    )));
                }
            }
        }
        Ok(fresh_pass)
    }
}

pub fn render_verification_report_json(data: &ReportData) -> Result<String> {
    report::render_json(data)
}
