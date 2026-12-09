pub mod report;
pub mod snapshot;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::Path;

use crate::context_manager::WorkContext;
use crate::core::error::{GyumuError, Result};
use crate::core::ids::{IndividualId, WorkScopeId};
use crate::core::model::WorkRef;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerifyStatus {
    Begun,
    Collected,
    Reviewing,
    Passed,
    Failed,
    Stale,
    Canceled,
}

impl VerifyStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Begun => "begun",
            Self::Collected => "collected",
            Self::Reviewing => "reviewing",
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Stale => "stale",
            Self::Canceled => "canceled",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "begun" => Ok(Self::Begun),
            "collected" => Ok(Self::Collected),
            "reviewing" => Ok(Self::Reviewing),
            "passed" => Ok(Self::Passed),
            "failed" => Ok(Self::Failed),
            "stale" => Ok(Self::Stale),
            "canceled" => Ok(Self::Canceled),
            _ => Err(GyumuError::InvalidArgument(format!(
                "unknown verification status: {s}"
            ))),
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Passed | Self::Failed | Self::Stale | Self::Canceled
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerificationRow {
    pub verify_id: String,
    pub work_scope: WorkScopeId,
    pub work_ref: Option<WorkRef>,
    pub implementer_id: IndividualId,
    pub implementer_generation: u32,
    pub reviewer_id: Option<IndividualId>,
    pub reviewer_generation: Option<u32>,
    pub status: VerifyStatus,
    pub snapshot_hash: Option<String>,
    pub bundle_path: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExpectedFile {
    pub items: Vec<ExpectedItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExpectedItem {
    pub id: String,
    pub description: String,
    pub basis: String,
    pub verification: String,
}

impl ExpectedFile {
    pub fn validate(&self) -> Result<()> {
        let mut seen = HashSet::new();
        for item in &self.items {
            if item.id.trim().is_empty() {
                return Err(GyumuError::InvalidArgument(
                    "expected items contain an empty id".into(),
                ));
            }
            if !seen.insert(item.id.clone()) {
                return Err(GyumuError::InvalidArgument(format!(
                    "expected items contain duplicate id: {}",
                    item.id
                )));
            }
            if item.description.trim().is_empty() {
                return Err(GyumuError::InvalidArgument(format!(
                    "expected item '{}' has empty description",
                    item.id
                )));
            }
            if item.basis.trim().is_empty() {
                return Err(GyumuError::InvalidArgument(format!(
                    "expected item '{}' has empty basis",
                    item.id
                )));
            }
            if item.verification.trim().is_empty() {
                return Err(GyumuError::InvalidArgument(format!(
                    "expected item '{}' has empty verification",
                    item.id
                )));
            }
        }
        Ok(())
    }

    /// Deterministically derive baseline Expected items from the authoritative WorkContext.
    pub fn from_work_context(wc: &WorkContext) -> Self {
        let mut items = Vec::new();
        for (idx, criterion) in wc.criteria.iter().enumerate() {
            items.push(ExpectedItem {
                id: format!("E-{:03}", idx + 1),
                description: criterion.clone(),
                basis: format!("work.criteria[{idx}] ({})", wc.reference.reference),
                verification: format!(
                    "Verify criterion '{}' against actual diff/deliverables",
                    criterion
                ),
            });
        }
        if !wc.exclusions.is_empty() {
            let idx = items.len() + 1;
            items.push(ExpectedItem {
                id: format!("E-{:03}", idx),
                description: format!("Respect exclusions: {}", wc.exclusions.join("; ")),
                basis: format!("work.exclusions ({})", wc.reference.reference),
                verification: "Confirm no excluded actions or out-of-scope edits appear in diff"
                    .to_string(),
            });
        }
        Self { items }
    }
}

/// Assemble an immutable verbatim instruction snapshot from WorkContext and optional extra text.
pub fn assemble_instruction(wc: Option<&WorkContext>, extra_instruction: Option<&str>) -> String {
    let mut sections = Vec::new();
    if let Some(wc) = wc {
        let mut block = format!(
            "# Work Context ({}: {})\n\n## Objective\n{}\n",
            wc.reference.backend, wc.reference.reference, wc.objective
        );
        if !wc.criteria.is_empty() {
            block.push_str("\n## Completion Criteria\n");
            for c in &wc.criteria {
                block.push_str(&format!("- {c}\n"));
            }
        }
        if let Some(instr) = wc.instructions.as_deref().filter(|s| !s.trim().is_empty()) {
            block.push_str("\n## Instructions\n");
            block.push_str(instr.trim());
            block.push('\n');
        }
        if !wc.exclusions.is_empty() {
            block.push_str("\n## Exclusions\n");
            for e in &wc.exclusions {
                block.push_str(&format!("- {e}\n"));
            }
        }
        if !wc.paths.is_empty() {
            block.push_str("\n## Target Scope Paths\n");
            for p in &wc.paths {
                block.push_str(&format!("- `{p}`\n"));
            }
        }
        sections.push(block);
    }
    if let Some(extra) = extra_instruction.filter(|s| !s.trim().is_empty()) {
        if sections.is_empty() {
            sections.push(extra.to_owned());
        } else {
            sections.push(format!(
                "## Additional Verbatim Instruction\n\n{}",
                extra.trim()
            ));
        }
    }
    sections.join("\n")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpecDocument {
    pub path: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BaselineArtifact {
    pub path: String,
    pub existed: bool,
    pub content: Option<String>,
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BaselineState {
    pub workdir: String,
    pub git_root: Option<String>,
    pub base_commit: Option<String>,
    pub baseline_artifacts: Vec<BaselineArtifact>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AmendmentRecord {
    pub id: String,
    pub instruction: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub added_expected: Vec<ExpectedItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub superseded_expected_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub added_scope_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub added_specs: Vec<SpecDocument>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyWorkRecord {
    pub verify_id: String,
    pub work_scope: String,
    pub work_ref: Option<WorkRef>,
    pub instruction: String,
    pub specs: Vec<SpecDocument>,
    pub expected: ExpectedFile,
    pub implementer_id: String,
    pub implementer_generation: u32,
    pub baseline: BaselineState,
    pub target_artifacts: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scope_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub amendments: Vec<AmendmentRecord>,
}

impl VerifyWorkRecord {
    pub fn all_expected_items(&self) -> Vec<&ExpectedItem> {
        let mut items: Vec<&ExpectedItem> = self.expected.items.iter().collect();
        for amend in &self.amendments {
            items.extend(amend.added_expected.iter());
        }
        items
    }

    pub fn superseded_map(&self) -> BTreeMap<&str, &str> {
        let mut map = BTreeMap::new();
        for amend in &self.amendments {
            for id in &amend.superseded_expected_ids {
                map.insert(id.as_str(), amend.id.as_str());
            }
        }
        map
    }

    pub fn active_expected_items(&self) -> Vec<&ExpectedItem> {
        let superseded = self.superseded_map();
        self.all_expected_items()
            .into_iter()
            .filter(|item| !superseded.contains_key(item.id.as_str()))
            .collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffEntry {
    pub id: String,
    pub source: String,
    pub path: String,
    pub status: String,
    pub diff: String,
    pub content_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactEntry {
    pub diff_id: String,
    pub path: String,
    pub content: String,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnverifiedEntry {
    pub source: String,
    pub path: String,
    pub reason: String,
    pub content_sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotRecord {
    pub verify_id: String,
    pub snapshot_hash: String,
    pub target_files: Vec<String>,
    pub diffs: Vec<DiffEntry>,
    pub artifacts: Vec<ArtifactEntry>,
    pub unverified: Vec<UnverifiedEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ExpectedVerdict {
    Satisfied,
    Missing,
    Unauthorized,
    Uncertain,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ActualVerdict {
    Authorized,
    Unauthorized,
    Uncertain,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewExpectedItem {
    pub id: String,
    pub verdict: ExpectedVerdict,
    #[serde(default)]
    pub actual_ids: Vec<String>,
    #[serde(default)]
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewActualItem {
    pub id: String,
    pub description: String,
    #[serde(default)]
    pub evidence: Vec<String>,
    #[serde(default)]
    pub expected_ids: Vec<String>,
    pub basis: Option<String>,
    pub verdict: ActualVerdict,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProposalItem {
    pub description: String,
    #[serde(default)]
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FindingEntry {
    Structured(StructuredFinding),
    Text(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StructuredFinding {
    pub issue: String,
    #[serde(default)]
    pub basis: String,
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub action: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewFile {
    pub snapshot: String,
    #[serde(default)]
    pub reviewer_session: Option<String>,
    pub expected: Vec<ReviewExpectedItem>,
    pub actual: Vec<ReviewActualItem>,
    #[serde(default)]
    pub proposals: Vec<ProposalItem>,
    #[serde(default)]
    pub findings: Vec<FindingEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComparisonRow {
    pub expected: String,
    pub actual: String,
    pub proposal: String,
    pub verdict: String,
    pub expected_ref: Option<String>,
    pub actual_ref: Option<String>,
    pub evidence_refs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReportFinding {
    pub issue: String,
    pub basis: String,
    pub target: String,
    pub action: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReportSummary {
    pub expected: usize,
    pub actual: usize,
    pub satisfied: usize,
    pub missing: usize,
    pub unauthorized: usize,
    pub unverified: usize,
    pub proposals: usize,
    pub result: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DeltaItem {
    pub id: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub action: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReportDelta {
    #[serde(default)]
    pub attempt: u32,
    #[serde(default)]
    pub repeated_delta: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escalation_notice: Option<String>,
    #[serde(default)]
    pub missing: Vec<DeltaItem>,
    #[serde(default)]
    pub excess: Vec<DeltaItem>,
    #[serde(default)]
    pub unresolved: Vec<DeltaItem>,
    #[serde(default)]
    pub keep_satisfied: Vec<String>,
}

impl ReportDelta {
    pub fn has_gaps(&self) -> bool {
        !self.missing.is_empty() || !self.excess.is_empty() || !self.unresolved.is_empty()
    }

    pub fn delta_keys(&self) -> Vec<String> {
        let mut keys = Vec::new();
        for item in &self.missing {
            keys.push(format!("M:{}", item.id));
        }
        for item in &self.excess {
            keys.push(format!("X:{}:{}", item.id, item.files.join(",")));
        }
        for item in &self.unresolved {
            keys.push(format!("U:{}:{}", item.id, item.summary));
        }
        keys.sort();
        keys.dedup();
        keys
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReportData {
    pub verify_id: String,
    pub work_ref: Option<WorkRef>,
    pub instruction: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub amendments: Vec<AmendmentRecord>,
    pub specs: Vec<String>,
    pub comparison: Vec<ComparisonRow>,
    pub findings: Vec<ReportFinding>,
    #[serde(default)]
    pub delta: ReportDelta,
    pub summary: ReportSummary,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerificationBundle {
    pub work: VerifyWorkRecord,
    #[serde(default)]
    pub snapshot: Option<SnapshotRecord>,
    #[serde(default)]
    pub review: Option<ReviewFile>,
    #[serde(default)]
    pub report: Option<ReportData>,
    #[serde(default)]
    pub report_markdown: Option<String>,
    #[serde(default)]
    pub review_attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_checked_snapshot: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub last_delta_keys: Vec<String>,
}

pub fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

pub fn write_bundle(path: &Path, bundle: &VerificationBundle) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let content = serde_json::to_string_pretty(bundle)?;
    fs::write(path, format!("{content}\n"))?;
    Ok(())
}

pub fn read_bundle(path: &Path) -> Result<VerificationBundle> {
    let raw = fs::read_to_string(path).map_err(|e| {
        GyumuError::NotFound(format!("verification bundle '{}': {e}", path.display()))
    })?;
    Ok(serde_json::from_str(&raw)?)
}

fn resolve_diff_files(evidence: &[String], diff_map: &BTreeMap<&str, &DiffEntry>) -> Vec<String> {
    let mut files = Vec::new();
    for did in evidence {
        let label = match diff_map.get(did.as_str()) {
            Some(d) => format!("{} ({})", d.path, d.id),
            None => did.clone(),
        };
        if !files.contains(&label) {
            files.push(label);
        }
    }
    files
}

pub fn evaluate_review(
    work: &VerifyWorkRecord,
    saved_snapshot: &SnapshotRecord,
    live_snapshot: &SnapshotRecord,
    review: &ReviewFile,
    verified_reviewer_id: &str,
) -> (ReportData, bool, bool) {
    let mut findings: Vec<ReportFinding> = Vec::new();
    let mut delta = ReportDelta::default();
    let mut passed = true;
    let mut stale = false;

    let mut satisfied_count: usize = 0;
    let mut missing_count: usize = 0;
    let mut unauthorized_count: usize = 0;
    let mut unverified_count: usize = 0;

    let imp = work.implementer_id.trim();
    let rev = verified_reviewer_id.trim();
    if imp.is_empty() || rev.is_empty() {
        passed = false;
        unverified_count += 1;
        let f = ReportFinding {
            issue: "Implementer または Reviewer のセッション識別情報が欠落しています".into(),
            basis: "独立セッションによる検証が必須".into(),
            target: "work / review".into(),
            action: "Implementer とは別の独立 Reviewer セッションで検証を実行する".into(),
        };
        delta.unresolved.push(DeltaItem {
            id: "SESSION".into(),
            summary: f.issue.clone(),
            files: Vec::new(),
            reason: f.basis.clone(),
            action: f.action.clone(),
        });
        findings.push(f);
    } else if imp == rev {
        passed = false;
        unverified_count += 1;
        let f = ReportFinding {
            issue: format!("Implementer と Reviewer のセッションが同一です ({imp})"),
            basis: "同一セッションでの自己レビューは禁止".into(),
            target: "work / review".into(),
            action: "Implementer とは別の独立 Reviewer セッションで再検証する".into(),
        };
        delta.unresolved.push(DeltaItem {
            id: "SESSION".into(),
            summary: f.issue.clone(),
            files: Vec::new(),
            reason: f.basis.clone(),
            action: f.action.clone(),
        });
        findings.push(f);
    }

    if review.snapshot != saved_snapshot.snapshot_hash {
        passed = false;
        unverified_count += 1;
        let f = ReportFinding {
            issue: "review の snapshot ハッシュが collect 時のスナップショットと一致しません"
                .into(),
            basis: format!(
                "expected={}, review={}",
                saved_snapshot.snapshot_hash, review.snapshot
            ),
            target: "review.snapshot".into(),
            action: "最新の snapshot に対して独立レビューを再実施する".into(),
        };
        delta.unresolved.push(DeltaItem {
            id: "SNAPSHOT".into(),
            summary: f.issue.clone(),
            files: Vec::new(),
            reason: f.basis.clone(),
            action: f.action.clone(),
        });
        findings.push(f);
    }

    if live_snapshot.snapshot_hash != saved_snapshot.snapshot_hash {
        passed = false;
        stale = true;
        unverified_count += 1;
        let f = ReportFinding {
            issue: "検証後にスコープ内の成果物が変更されています（検証結果が失効しました）".into(),
            basis: format!(
                "collected={}, current={}",
                saved_snapshot.snapshot_hash, live_snapshot.snapshot_hash
            ),
            target: work.baseline.workdir.clone(),
            action: "gyumu verify collect を再実行し、更新された成果物を再レビューする".into(),
        };
        delta.unresolved.push(DeltaItem {
            id: "STALE".into(),
            summary: f.issue.clone(),
            files: Vec::new(),
            reason: f.basis.clone(),
            action: f.action.clone(),
        });
        findings.push(f);
    }

    let all_expected = work.all_expected_items();
    let superseded_map = work.superseded_map();
    let active_expected = work.active_expected_items();
    let active_expected_ids: BTreeSet<&str> = active_expected
        .iter()
        .map(|item| item.id.as_str())
        .collect();

    let expected_map: BTreeMap<&str, _> = all_expected
        .iter()
        .map(|item| (item.id.as_str(), *item))
        .collect();
    let diff_map: BTreeMap<&str, _> = saved_snapshot
        .diffs
        .iter()
        .map(|d| (d.id.as_str(), d))
        .collect();

    let mut actual_map: BTreeMap<&str, &ReviewActualItem> = BTreeMap::new();
    for item in &review.actual {
        if item.id.trim().is_empty() {
            passed = false;
            unverified_count += 1;
            let f = ReportFinding {
                issue: "review.actual に空の ID が含まれています".into(),
                basis: "全 Actual 項目には一意な ID が必要".into(),
                target: "review.actual".into(),
                action: "一意な Actual ID を付与する".into(),
            };
            delta.unresolved.push(DeltaItem {
                id: "SCHEMA".into(),
                summary: f.issue.clone(),
                files: Vec::new(),
                reason: f.basis.clone(),
                action: f.action.clone(),
            });
            findings.push(f);
            continue;
        }
        if actual_map.insert(item.id.as_str(), item).is_some() {
            passed = false;
            unverified_count += 1;
            let f = ReportFinding {
                issue: format!("review.actual に重複 ID が含まれています: {}", item.id),
                basis: "Actual ID は一意である必要がある".into(),
                target: format!("review.actual ({})", item.id),
                action: "重複する Actual ID を修正する".into(),
            };
            delta.unresolved.push(DeltaItem {
                id: item.id.clone(),
                summary: f.issue.clone(),
                files: Vec::new(),
                reason: f.basis.clone(),
                action: f.action.clone(),
            });
            findings.push(f);
        }
    }

    let mut reviewed_expected_map: BTreeMap<&str, &ReviewExpectedItem> = BTreeMap::new();
    let mut active_linked_actual_ids: BTreeSet<&str> = BTreeSet::new();
    let mut unauthorized_expected_actual_ids: BTreeSet<&str> = BTreeSet::new();
    for re in &review.expected {
        if !expected_map.contains_key(re.id.as_str()) {
            passed = false;
            unverified_count += 1;
            let f = ReportFinding {
                issue: format!("不正な Expected 参照 ID が含まれています: {}", re.id),
                basis: "保存済み work に存在しない Expected ID は参照できない".into(),
                target: format!("review.expected ({})", re.id),
                action: "保存済み work の Expected ID と一致させる".into(),
            };
            delta.unresolved.push(DeltaItem {
                id: re.id.clone(),
                summary: f.issue.clone(),
                files: Vec::new(),
                reason: f.basis.clone(),
                action: f.action.clone(),
            });
            findings.push(f);
            continue;
        }
        if reviewed_expected_map.insert(re.id.as_str(), re).is_some() {
            passed = false;
            unverified_count += 1;
            let f = ReportFinding {
                issue: format!("review.expected に重複 ID が含まれています: {}", re.id),
                basis: "各 Expected 項目は 1 回のみ判定する".into(),
                target: format!("review.expected ({})", re.id),
                action: "重複する Expected 判定を解消する".into(),
            };
            delta.unresolved.push(DeltaItem {
                id: re.id.clone(),
                summary: f.issue.clone(),
                files: Vec::new(),
                reason: f.basis.clone(),
                action: f.action.clone(),
            });
            findings.push(f);
            continue;
        }
        for aid in &re.actual_ids {
            if !actual_map.contains_key(aid.as_str()) {
                passed = false;
                unverified_count += 1;
                let f = ReportFinding {
                    issue: format!(
                        "Expected '{}' が存在しない Actual ID '{}' を参照しています",
                        re.id, aid
                    ),
                    basis: "review.actual に存在しない ID は参照できない".into(),
                    target: format!("review.expected ({})", re.id),
                    action: "存在する Actual ID へ修正する".into(),
                };
                delta.unresolved.push(DeltaItem {
                    id: re.id.clone(),
                    summary: f.issue.clone(),
                    files: Vec::new(),
                    reason: f.basis.clone(),
                    action: f.action.clone(),
                });
                findings.push(f);
            }
        }
        if let Some(amd_id) = superseded_map.get(re.id.as_str()) {
            if re.verdict != ExpectedVerdict::Unauthorized {
                passed = false;
                unverified_count += 1;
                let f = ReportFinding {
                    issue: format!(
                        "廃止済み Expected 項目 '{}' ({amd_id}) に不要な判定 ({:?}) が含まれています",
                        re.id, re.verdict
                    ),
                    basis: "superseded 項目は有効な Expected 判定対象外（改訂自体を否認する場合のみ unauthorized）"
                        .into(),
                    target: format!("review.expected ({})", re.id),
                    action: "有効な Expected 項目のみを review.expected で判定する".into(),
                };
                delta.unresolved.push(DeltaItem {
                    id: re.id.clone(),
                    summary: f.issue.clone(),
                    files: Vec::new(),
                    reason: f.basis.clone(),
                    action: f.action.clone(),
                });
                findings.push(f);
                continue;
            }
        } else {
            for aid in &re.actual_ids {
                if actual_map.contains_key(aid.as_str()) {
                    active_linked_actual_ids.insert(aid.as_str());
                }
            }
        }
        let exp_item = expected_map.get(re.id.as_str()).copied();
        match re.verdict {
            ExpectedVerdict::Satisfied => {
                satisfied_count += 1;
                delta.keep_satisfied.push(re.id.clone());
            }
            ExpectedVerdict::Missing => {
                passed = false;
                missing_count += 1;
                let basis = exp_item.map(|e| e.basis.clone()).unwrap_or_default();
                let desc = exp_item
                    .map(|e| e.description.clone())
                    .unwrap_or_else(|| re.id.clone());
                let action = exp_item
                    .filter(|e| !e.verification.trim().is_empty())
                    .map(|e| format!("{} を満たす最小限の変更のみ追加する", e.verification))
                    .unwrap_or_else(|| "指示された要求のみ最小限で追加実装する".into());
                let reason = if re.reason.trim().is_empty() {
                    "未実装".to_string()
                } else {
                    re.reason.clone()
                };
                delta.missing.push(DeltaItem {
                    id: re.id.clone(),
                    summary: desc,
                    files: Vec::new(),
                    reason: reason.clone(),
                    action: action.clone(),
                });
                findings.push(ReportFinding {
                    issue: format!("想定実装項目が未実装です: {} ({})", re.id, reason),
                    basis,
                    target: re.id.clone(),
                    action,
                });
            }
            ExpectedVerdict::Unauthorized => {
                passed = false;
                unauthorized_count += 1;
                let basis = exp_item.map(|e| e.basis.clone()).unwrap_or_default();
                let desc = exp_item
                    .map(|e| e.description.clone())
                    .unwrap_or_else(|| re.id.clone());
                let mut linked_evidence = Vec::new();
                for aid in &re.actual_ids {
                    if let Some(ra) = actual_map.get(aid.as_str()) {
                        unauthorized_expected_actual_ids.insert(ra.id.as_str());
                        for did in &ra.evidence {
                            if !linked_evidence.contains(did) {
                                linked_evidence.push(did.clone());
                            }
                        }
                    }
                }
                let files = resolve_diff_files(&linked_evidence, &diff_map);
                let reason = if re.reason.trim().is_empty() {
                    "指示原本に根拠のない仕様".to_string()
                } else {
                    re.reason.clone()
                };
                let action = "未承認仕様の実装を取り除き、必要であれば Proposal へ分離するかユーザー承認を得る"
                    .to_string();
                delta.excess.push(DeltaItem {
                    id: re.id.clone(),
                    summary: desc,
                    files,
                    reason: reason.clone(),
                    action: action.clone(),
                });
                findings.push(ReportFinding {
                    issue: format!(
                        "想定実装項目に未承認の仕様が含まれています: {} ({})",
                        re.id, reason
                    ),
                    basis,
                    target: re.id.clone(),
                    action,
                });
            }
            ExpectedVerdict::Uncertain => {
                passed = false;
                unverified_count += 1;
                let desc = exp_item
                    .map(|e| e.description.clone())
                    .unwrap_or_else(|| re.id.clone());
                let reason = if re.reason.trim().is_empty() {
                    "uncertain".to_string()
                } else {
                    re.reason.clone()
                };
                let action = "検証根拠を明確にして再検証する".to_string();
                delta.unresolved.push(DeltaItem {
                    id: re.id.clone(),
                    summary: desc,
                    files: Vec::new(),
                    reason: reason.clone(),
                    action: action.clone(),
                });
                findings.push(ReportFinding {
                    issue: format!("想定実装項目の検証が未確定です: {} ({})", re.id, reason),
                    basis: exp_item.map(|e| e.basis.clone()).unwrap_or_default(),
                    target: re.id.clone(),
                    action,
                });
            }
        }
    }

    for exp in &active_expected {
        if !reviewed_expected_map.contains_key(exp.id.as_str()) {
            passed = false;
            unverified_count += 1;
            let action = "すべての有効な想定実装項目を review で判定する".to_string();
            delta.unresolved.push(DeltaItem {
                id: exp.id.clone(),
                summary: format!("未判定の想定実装項目: {}", exp.description),
                files: Vec::new(),
                reason: "review.expected に判定が含まれていない".into(),
                action: action.clone(),
            });
            findings.push(ReportFinding {
                issue: format!("想定実装項目が検証結果に含まれていません: {}", exp.id),
                basis: exp.basis.clone(),
                target: exp.id.clone(),
                action,
            });
        }
    }

    let mut covered_diffs: BTreeSet<&str> = BTreeSet::new();
    for ra in &review.actual {
        for did in &ra.evidence {
            if !diff_map.contains_key(did.as_str()) {
                passed = false;
                unverified_count += 1;
                let f = ReportFinding {
                    issue: format!(
                        "Actual '{}' が存在しない差分 ID '{}' を参照しています",
                        ra.id, did
                    ),
                    basis: "保存済み snapshot に存在しない差分 ID は参照できない".into(),
                    target: format!("review.actual ({})", ra.id),
                    action: "有効な差分 ID へ修正する".into(),
                };
                delta.unresolved.push(DeltaItem {
                    id: ra.id.clone(),
                    summary: f.issue.clone(),
                    files: Vec::new(),
                    reason: f.basis.clone(),
                    action: f.action.clone(),
                });
                findings.push(f);
            } else {
                covered_diffs.insert(did.as_str());
            }
        }
        let mut has_active_expected_link = active_linked_actual_ids.contains(ra.id.as_str());
        for eid in &ra.expected_ids {
            if !expected_map.contains_key(eid.as_str()) {
                passed = false;
                unverified_count += 1;
                let f = ReportFinding {
                    issue: format!(
                        "Actual '{}' が存在しない Expected ID '{}' を参照しています",
                        ra.id, eid
                    ),
                    basis: "保存済み work に存在しない Expected ID は参照できない".into(),
                    target: format!("review.actual ({})", ra.id),
                    action: "有効な Expected ID へ修正する".into(),
                };
                delta.unresolved.push(DeltaItem {
                    id: ra.id.clone(),
                    summary: f.issue.clone(),
                    files: Vec::new(),
                    reason: f.basis.clone(),
                    action: f.action.clone(),
                });
                findings.push(f);
            } else if let Some(amd_id) = superseded_map.get(eid.as_str()) {
                passed = false;
                unverified_count += 1;
                let f = ReportFinding {
                    issue: format!(
                        "Actual '{}' が廃止済み Expected ID '{}' ({amd_id}) を参照しています",
                        ra.id, eid
                    ),
                    basis: "superseded された Expected ID は実装根拠として参照できない".into(),
                    target: format!("review.actual ({})", ra.id),
                    action: "有効な Expected ID へ修正するか、不要な変更を削除する".into(),
                };
                delta.unresolved.push(DeltaItem {
                    id: ra.id.clone(),
                    summary: f.issue.clone(),
                    files: resolve_diff_files(&ra.evidence, &diff_map),
                    reason: f.basis.clone(),
                    action: f.action.clone(),
                });
                findings.push(f);
            } else if active_expected_ids.contains(eid.as_str()) {
                has_active_expected_link = true;
            }
        }
        let resolved_files = resolve_diff_files(&ra.evidence, &diff_map);
        let target_label = if resolved_files.is_empty() {
            ra.id.clone()
        } else {
            format!("{} ({})", ra.id, resolved_files.join(", "))
        };
        match ra.verdict {
            ActualVerdict::Authorized => {
                if !has_active_expected_link {
                    passed = false;
                    unverified_count += 1;
                    let f = ReportFinding {
                        issue: format!(
                            "Authorized 判定の Actual '{}' が有効な Expected と紐づいていません",
                            ra.id
                        ),
                        basis: "承認済み変更は有効な Expected 項目と対応づく必要がある".into(),
                        target: target_label,
                        action:
                            "対応する Expected ID を紐づけるか、根拠がなければ unauthorized とする"
                                .into(),
                    };
                    delta.unresolved.push(DeltaItem {
                        id: ra.id.clone(),
                        summary: f.issue.clone(),
                        files: resolved_files,
                        reason: f.basis.clone(),
                        action: f.action.clone(),
                    });
                    findings.push(f);
                }
            }
            ActualVerdict::Unauthorized => {
                passed = false;
                if !unauthorized_expected_actual_ids.contains(ra.id.as_str()) {
                    unauthorized_count += 1;
                    let reason = ra
                        .basis
                        .clone()
                        .unwrap_or_else(|| "指示原本および対象仕様に根拠なし".into());
                    let action = "この変更を削除（元に戻す）し、改善案なら Proposal へ分離。ユーザー追加指示なら gyumu verify amend で記録する"
                        .to_string();
                    delta.excess.push(DeltaItem {
                        id: ra.id.clone(),
                        summary: ra.description.clone(),
                        files: resolved_files,
                        reason: reason.clone(),
                        action: action.clone(),
                    });
                    findings.push(ReportFinding {
                        issue: format!(
                            "未承認の変更が含まれています: {} - {}",
                            ra.id, ra.description
                        ),
                        basis: reason,
                        target: target_label,
                        action,
                    });
                }
            }
            ActualVerdict::Uncertain => {
                passed = false;
                unverified_count += 1;
                let reason = ra.basis.clone().unwrap_or_else(|| "根拠未確定".into());
                let action = "根拠を確認して独立レビューを再実施する".to_string();
                delta.unresolved.push(DeltaItem {
                    id: ra.id.clone(),
                    summary: ra.description.clone(),
                    files: resolved_files,
                    reason: reason.clone(),
                    action: action.clone(),
                });
                findings.push(ReportFinding {
                    issue: format!(
                        "実実装項目の適合性が未確定です: {} - {}",
                        ra.id, ra.description
                    ),
                    basis: reason,
                    target: target_label,
                    action,
                });
            }
        }
    }

    for d in &saved_snapshot.diffs {
        if !covered_diffs.contains(d.id.as_str()) {
            passed = false;
            unverified_count += 1;
            let action = "該当差分を Actual 項目として抽出し適合性を判定する".to_string();
            delta.unresolved.push(DeltaItem {
                id: d.id.clone(),
                summary: format!("未検証の差分: {}", d.path),
                files: vec![format!("{} ({})", d.path, d.id)],
                reason: "review.actual.evidence に含まれていない".into(),
                action: action.clone(),
            });
            findings.push(ReportFinding {
                issue: format!("未検証の差分が存在します: {} ({})", d.id, d.path),
                basis: "全差分が review.actual.evidence で検証される必要がある".into(),
                target: format!("{} ({})", d.id, d.path),
                action,
            });
        }
    }

    for u in &saved_snapshot.unverified {
        passed = false;
        unverified_count += 1;
        let action = "未検証対象を確認し、不要であれば除外・削除する".to_string();
        delta.unresolved.push(DeltaItem {
            id: "UNVERIFIED".into(),
            summary: format!("未検証の成果物: {}", u.path),
            files: vec![u.path.clone()],
            reason: u.reason.clone(),
            action: action.clone(),
        });
        findings.push(ReportFinding {
            issue: format!("未検証の成果物が存在します: {} ({})", u.path, u.reason),
            basis: "意味的な確認が困難または取得できない成果物は未検証として扱う".into(),
            target: u.path.clone(),
            action,
        });
    }

    for (idx, entry) in review.findings.iter().enumerate() {
        passed = false;
        unverified_count += 1;
        let f = match entry {
            FindingEntry::Structured(sf) => ReportFinding {
                issue: sf.issue.clone(),
                basis: sf.basis.clone(),
                target: sf.target.clone(),
                action: sf.action.clone(),
            },
            FindingEntry::Text(text) => ReportFinding {
                issue: text.clone(),
                basis: "Reviewer finding".into(),
                target: "-".into(),
                action: "指摘事項を修正し再検証する".into(),
            },
        };
        delta.unresolved.push(DeltaItem {
            id: format!("F-{:03}", idx + 1),
            summary: f.issue.clone(),
            files: if f.target.trim().is_empty() || f.target.trim() == "-" {
                Vec::new()
            } else {
                vec![f.target.clone()]
            },
            reason: f.basis.clone(),
            action: f.action.clone(),
        });
        findings.push(f);
    }

    let mut comparison: Vec<ComparisonRow> = Vec::new();
    let mut linked_actual_ids: BTreeSet<&str> = BTreeSet::new();
    for exp in &all_expected {
        let rev_exp = reviewed_expected_map.get(exp.id.as_str()).copied();
        let expected_cell = format!("[{}] {} (basis: {})", exp.id, exp.description, exp.basis);
        if let Some(amd_id) = superseded_map.get(exp.id.as_str()) {
            let verdict = if rev_exp.is_some_and(|re| re.verdict == ExpectedVerdict::Unauthorized) {
                "UNAUTHORIZED".to_string()
            } else {
                format!("SUPERSEDED ({amd_id})")
            };
            comparison.push(ComparisonRow {
                expected: expected_cell,
                actual: "-".into(),
                proposal: "-".into(),
                verdict,
                expected_ref: Some(exp.id.clone()),
                actual_ref: None,
                evidence_refs: Vec::new(),
            });
            continue;
        }
        let (actual_cell, actual_ref, evidence_refs, verdict_str) = match rev_exp {
            Some(re) => {
                let mut actual_parts = Vec::new();
                let mut ev_refs = Vec::new();
                let mut first_actual_ref = None;
                for aid in &re.actual_ids {
                    if let Some(ra) = actual_map.get(aid.as_str()) {
                        linked_actual_ids.insert(ra.id.as_str());
                        if first_actual_ref.is_none() {
                            first_actual_ref = Some(ra.id.clone());
                        }
                        for ev in &ra.evidence {
                            if !ev_refs.contains(ev) {
                                ev_refs.push(ev.clone());
                            }
                        }
                        let ev_suffix = if ra.evidence.is_empty() {
                            String::new()
                        } else {
                            format!(" [{}]", ra.evidence.join(", "))
                        };
                        actual_parts.push(format!("[{}] {}{}", ra.id, ra.description, ev_suffix));
                    }
                }
                let actual_text = if actual_parts.is_empty() {
                    if re.verdict == ExpectedVerdict::Missing {
                        "未実施".to_string()
                    } else {
                        "-".to_string()
                    }
                } else {
                    actual_parts.join("; ")
                };
                let verdict = match re.verdict {
                    ExpectedVerdict::Satisfied => "PASS",
                    ExpectedVerdict::Missing => "MISSING",
                    ExpectedVerdict::Unauthorized => "UNAUTHORIZED",
                    ExpectedVerdict::Uncertain => "UNVERIFIED",
                };
                (actual_text, first_actual_ref, ev_refs, verdict.to_string())
            }
            None => ("未検証".into(), None, Vec::new(), "UNVERIFIED".into()),
        };
        comparison.push(ComparisonRow {
            expected: expected_cell,
            actual: actual_cell,
            proposal: "-".into(),
            verdict: verdict_str,
            expected_ref: Some(exp.id.clone()),
            actual_ref,
            evidence_refs,
        });
    }

    for ra in &review.actual {
        if linked_actual_ids.contains(ra.id.as_str()) && ra.verdict == ActualVerdict::Authorized {
            continue;
        }
        let ev_suffix = if ra.evidence.is_empty() {
            String::new()
        } else {
            format!(" [{}]", ra.evidence.join(", "))
        };
        comparison.push(ComparisonRow {
            expected: if ra.expected_ids.is_empty() {
                "-".into()
            } else {
                ra.expected_ids.join(", ")
            },
            actual: format!("[{}] {}{}", ra.id, ra.description, ev_suffix),
            proposal: "-".into(),
            verdict: match ra.verdict {
                ActualVerdict::Authorized => "PASS",
                ActualVerdict::Unauthorized => "UNAUTHORIZED",
                ActualVerdict::Uncertain => "UNVERIFIED",
            }
            .to_string(),
            expected_ref: ra.expected_ids.first().cloned(),
            actual_ref: Some(ra.id.clone()),
            evidence_refs: ra.evidence.clone(),
        });
    }

    for prop in &review.proposals {
        let proposal_cell = if prop.reason.trim().is_empty() {
            prop.description.clone()
        } else {
            format!("{} ({})", prop.description, prop.reason)
        };
        comparison.push(ComparisonRow {
            expected: "-".into(),
            actual: "-".into(),
            proposal: proposal_cell,
            verdict: "PROPOSED".into(),
            expected_ref: None,
            actual_ref: None,
            evidence_refs: Vec::new(),
        });
    }

    let summary = ReportSummary {
        expected: active_expected.len(),
        actual: review.actual.len(),
        satisfied: satisfied_count,
        missing: missing_count,
        unauthorized: unauthorized_count,
        unverified: unverified_count,
        proposals: review.proposals.len(),
        result: if passed { "PASS".into() } else { "FAIL".into() },
    };

    let mut specs: Vec<String> = work.specs.iter().map(|s| s.path.clone()).collect();
    for amend in &work.amendments {
        for s in &amend.added_specs {
            if !specs.contains(&s.path) {
                specs.push(s.path.clone());
            }
        }
    }

    let report = ReportData {
        verify_id: work.verify_id.clone(),
        work_ref: work.work_ref.clone(),
        instruction: work.instruction.clone(),
        amendments: work.amendments.clone(),
        specs,
        comparison,
        findings,
        delta,
        summary,
    };

    (report, passed, stale)
}

pub fn apply_loop_guard(
    report: &mut ReportData,
    passed: bool,
    attempt: u32,
    prev_delta_keys: &[String],
) {
    report.delta.attempt = attempt;
    if passed {
        report.delta.repeated_delta = false;
        report.delta.escalation_notice = None;
        return;
    }
    let current_keys = report.delta.delta_keys();
    let repeated =
        !prev_delta_keys.is_empty() && !current_keys.is_empty() && current_keys == prev_delta_keys;
    report.delta.repeated_delta = repeated;
    if repeated {
        report.delta.escalation_notice = Some(format!(
            "試行 {attempt} 回目で前回と同一の差分が再発しました。自動ループを停止し、以下の Required Delta を人間へ提示して判断（追加修正 / gyumu verify amend / 取り消し）を仰いでください。"
        ));
    } else if attempt >= 3 {
        report.delta.escalation_notice = Some(format!(
            "自動手戻り上限（試行 {attempt} 回目）に達しました。これ以上ループせず停止し、以下の Required Delta を人間へ提示して判断を仰いでください。"
        ));
    } else {
        report.delta.escalation_notice = None;
    }
}
