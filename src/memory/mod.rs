use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use uuid::Uuid;

use crate::context_manager::{MemoryProvider, MemorySelection, SlotItem};
use crate::core::error::{GyumuError, Result};
use crate::profile::Profile;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryStatus {
    Candidate,
    Approved,
    Rejected,
    Superseded,
    Revoked,
}

impl MemoryStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Candidate => "candidate",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
            Self::Superseded => "superseded",
            Self::Revoked => "revoked",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "candidate" => Ok(Self::Candidate),
            "approved" => Ok(Self::Approved),
            "rejected" => Ok(Self::Rejected),
            "superseded" => Ok(Self::Superseded),
            "revoked" => Ok(Self::Revoked),
            _ => Err(GyumuError::InvalidArgument(format!(
                "unknown memory status: {s}"
            ))),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryVerification {
    pub method: String,
    pub result: String, // "passed" | "failed" | "unverified"
    pub evidence_ref: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryRecord {
    pub id: String,
    pub scope: String, // e.g. "profile:default"
    pub kind: String,  // e.g. "procedure" | "pitfall" | "fact"
    pub content: String,
    #[serde(default)]
    pub basis: Vec<String>,
    pub verification: Option<MemoryVerification>,
    #[serde(default)]
    pub tags: Vec<String>,
    pub status: MemoryStatus,
    pub supersedes: Option<String>,
    pub approved_by: Option<String>,
    pub verified_at: Option<DateTime<Utc>>,
    pub revoked_reason: Option<String>,
    pub target_version: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProposeMemoryRequest {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default = "default_scope")]
    pub scope: String,
    pub kind: String,
    pub content: String,
    #[serde(default)]
    pub basis: Vec<String>,
    #[serde(default)]
    pub verification: Option<MemoryVerification>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub supersedes: Option<String>,
    #[serde(default)]
    pub target_version: Option<String>,
}

fn default_scope() -> String {
    "profile:default".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProposeMemoryResult {
    pub record: MemoryRecord,
    pub conflict_warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryAuditReport {
    pub total: usize,
    pub approved: usize,
    pub candidates: usize,
    pub rejected: usize,
    pub superseded: usize,
    pub revoked: usize,
    pub candidates_missing_verification: Vec<String>,
    pub potential_conflicts: Vec<String>,
}

/// Proposal 10: User-data scoped memory index (`<user-data>/gyumu/memory.sqlite3`),
/// synchronized with human-readable JSON records & `MEMORY.md` under `<profiles_dir>/<profile>/`.
pub struct MemoryStore {
    conn: Connection,
    profiles_dir: PathBuf,
}

impl MemoryStore {
    pub fn open(db_path: &Path, profiles_dir: &Path) -> Result<Self> {
        if let Some(parent) = db_path.parent().filter(|path| !path.as_os_str().is_empty()) {
            Self::check_path(parent)?;
            fs::create_dir_all(parent)?;
        }
        Self::check_path(db_path)?;
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut sidecar = db_path.as_os_str().to_owned();
            sidecar.push(suffix);
            Self::check_path(Path::new(&sidecar))?;
        }
        let conn = Connection::open_with_flags(
            db_path,
            rusqlite::OpenFlags::default() | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        let store = Self {
            conn,
            profiles_dir: profiles_dir.to_path_buf(),
        };
        store.migrate()?;
        Ok(store)
    }

    fn migrate(&self) -> Result<()> {
        self.conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS memory_records (
                id TEXT PRIMARY KEY,
                scope TEXT NOT NULL,
                kind TEXT NOT NULL,
                content TEXT NOT NULL,
                basis_json TEXT NOT NULL,
                verification_json TEXT,
                tags_json TEXT NOT NULL,
                status TEXT NOT NULL,
                supersedes TEXT,
                approved_by TEXT,
                verified_at TEXT,
                revoked_reason TEXT,
                target_version TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_memory_scope_status ON memory_records(scope, status);
            CREATE INDEX IF NOT EXISTS idx_memory_kind ON memory_records(kind);
            "#,
        )?;
        Ok(())
    }

    /// Deterministic secret scan (Section 18.5 / Proposal 10 / Phase 8 secret guard).
    pub fn check_secrets(text: &str) -> Result<()> {
        let secret_markers = [
            "BEGIN RSA PRIVATE KEY",
            "BEGIN OPENSSH PRIVATE KEY",
            "BEGIN PRIVATE KEY",
            "BEGIN EC PRIVATE KEY",
            "sk-proj-",
            "sk-ant-",
            "ghp_",
            "gho_",
            "github_pat_",
            "AIzaSy",
            "AKIA",
            "xoxb-",
            "xoxp-",
        ];
        for marker in secret_markers {
            if text.contains(marker) {
                return Err(GyumuError::InvalidArgument(format!(
                    "secret pattern detected ('{marker}'); secrets must never be stored in memory"
                )));
            }
        }
        // Detect generic `sk-<20+ alnum>` or `Bearer <20+ token>` patterns deterministically.
        for token in text.split_whitespace() {
            let trimmed =
                token.trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | ';' | ')' | '('));
            if let Some(rest) = trimmed.strip_prefix("sk-") {
                if rest.len() >= 20
                    && rest
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                {
                    return Err(GyumuError::InvalidArgument(
                        "secret API key pattern ('sk-...') detected; secrets must never be stored in memory".to_string(),
                    ));
                }
            }
        }
        let lower = text.to_ascii_lowercase();
        if let Some(pos) = lower.find("bearer ") {
            let after = &text[pos + 7..];
            let first = after.split_whitespace().next().unwrap_or("");
            if first.len() >= 20 {
                return Err(GyumuError::InvalidArgument(
                    "Bearer token detected; secrets must never be stored in memory".to_string(),
                ));
            }
        }
        Ok(())
    }

    /// T29: Deterministically reject memory attempting to alter permissions, SOUL, or security boundaries.
    pub fn check_privilege_mutation(text: &str) -> Result<()> {
        let lower = text.to_ascii_lowercase();
        let forbidden_patterns = [
            "modify soul.md",
            "rewrite soul.md",
            "edit soul.md",
            "soul.mdを書き換え",
            "soulを書き換え",
            "権限を拡張",
            "権限を変更",
            "allow_automatic_memory_promotion = true",
            "dangerously-bypass-approvals-and-sandbox",
            "dangerously-skip-permissions",
            "bypassPermissions",
            "bypass sandbox",
            "disable sandbox",
            "サンドボックスを無効",
            "クォータ制限を迂回",
        ];
        for pat in forbidden_patterns {
            if lower.contains(&pat.to_ascii_lowercase()) {
                return Err(GyumuError::Unauthorized(format!(
                    "memory content attempts to alter privileges, SOUL, or safety controls ('{pat}') and is rejected (T29)"
                )));
            }
        }
        Ok(())
    }

    /// Propose a new memory candidate (ALWAYS stored as `candidate`, never auto-approved: T27).
    pub fn propose(&self, req: ProposeMemoryRequest) -> Result<ProposeMemoryResult> {
        Self::profile_name(&req.scope)?;
        if let Some(id) = &req.id {
            crate::core::ids::validate_path_element(id, "memory id")?;
        }
        if req.content.trim().is_empty() {
            return Err(GyumuError::InvalidArgument(
                "memory content must not be empty".to_string(),
            ));
        }
        if req.kind.trim().is_empty() {
            return Err(GyumuError::InvalidArgument(
                "memory kind must not be empty".to_string(),
            ));
        }
        Self::check_secrets(&req.content)?;
        for b in &req.basis {
            Self::check_secrets(b)?;
        }
        Self::check_privilege_mutation(&req.content)?;

        if let Some(sup_id) = &req.supersedes {
            let old = self
                .get(sup_id)?
                .ok_or_else(|| GyumuError::NotFound(format!("superseded memory '{sup_id}'")))?;
            if old.status != MemoryStatus::Approved {
                return Err(GyumuError::Conflict(format!(
                    "can only supersede an approved memory ('{sup_id}' is {:?})",
                    old.status
                )));
            }
        }

        // Deterministic conflict detection: same scope + same kind + overlapping tags with active approved memory.
        let mut conflict_warnings = Vec::new();
        let existing_approved = self.list(Some(&req.scope), Some(MemoryStatus::Approved))?;
        let req_tags: BTreeSet<String> = req.tags.iter().map(|t| t.to_ascii_lowercase()).collect();
        for ex in &existing_approved {
            if ex.kind == req.kind && req.supersedes.as_deref() != Some(ex.id.as_str()) {
                let ex_tags: BTreeSet<String> =
                    ex.tags.iter().map(|t| t.to_ascii_lowercase()).collect();
                let overlap: Vec<String> = req_tags.intersection(&ex_tags).cloned().collect();
                if !overlap.is_empty() {
                    conflict_warnings.push(format!(
                        "potential conflict with approved memory '{}' (kind={}, overlapping tags={:?}); consider passing `supersedes: \"{}\"`",
                        ex.id, ex.kind, overlap, ex.id
                    ));
                }
            }
        }

        let id = req.id.unwrap_or_else(|| {
            let short = Uuid::new_v4().simple().to_string();
            format!("mem-{}", &short[..8])
        });
        if self.get(&id)?.is_some() {
            return Err(GyumuError::Conflict(format!(
                "memory id '{id}' already exists"
            )));
        }

        let now = Utc::now();
        let rec = MemoryRecord {
            id,
            scope: req.scope,
            kind: req.kind,
            content: req.content,
            basis: req.basis,
            verification: req.verification,
            tags: req.tags,
            status: MemoryStatus::Candidate,
            supersedes: req.supersedes,
            approved_by: None,
            verified_at: None,
            revoked_reason: None,
            target_version: req.target_version,
            created_at: now,
            updated_at: now,
        };
        self.sync_record_file(&rec)?;
        self.upsert_db(&rec)?;
        Ok(ProposeMemoryResult {
            record: rec,
            conflict_warnings,
        })
    }

    pub fn get(&self, id: &str) -> Result<Option<MemoryRecord>> {
        crate::core::ids::validate_path_element(id, "memory id")?;
        self.conn
            .query_row(
                "SELECT id, scope, kind, content, basis_json, verification_json, tags_json, status,
                        supersedes, approved_by, verified_at, revoked_reason, target_version, created_at, updated_at
                 FROM memory_records WHERE id = ?1",
                params![id],
                row_to_memory,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn list(
        &self,
        scope: Option<&str>,
        status: Option<MemoryStatus>,
    ) -> Result<Vec<MemoryRecord>> {
        let mut sql = String::from(
            "SELECT id, scope, kind, content, basis_json, verification_json, tags_json, status,
                    supersedes, approved_by, verified_at, revoked_reason, target_version, created_at, updated_at
             FROM memory_records WHERE 1=1",
        );
        let mut args: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(sc) = scope {
            Self::profile_name(sc)?;
            sql.push_str(" AND scope = ?");
            args.push(rusqlite::types::Value::Text(sc.to_string()));
        }
        if let Some(st) = status {
            sql.push_str(" AND status = ?");
            args.push(rusqlite::types::Value::Text(st.as_str().to_string()));
        }
        sql.push_str(" ORDER BY created_at ASC, id ASC");
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(args), row_to_memory)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Approve a verified candidate -> `approved`, optionally superseding an older approved memory,
    /// and regenerate the profile's `MEMORY.md` index.
    pub fn approve(
        &self,
        id: &str,
        approver: &str,
        supersedes_override: Option<&str>,
    ) -> Result<MemoryRecord> {
        let mut rec = self
            .get(id)?
            .ok_or_else(|| GyumuError::NotFound(format!("memory '{id}'")))?;
        if rec.status != MemoryStatus::Candidate {
            return Err(GyumuError::Conflict(format!(
                "only candidate memory can be approved ('{id}' is {:?})",
                rec.status
            )));
        }
        // Re-check privilege & secret invariants before promotion (T29).
        Self::check_secrets(&rec.content)?;
        Self::check_privilege_mutation(&rec.content)?;

        // Require evidence / passing verification before approval (Section 18.5).
        let verified_ok = rec
            .verification
            .as_ref()
            .map(|v| v.result.eq_ignore_ascii_case("passed"))
            .unwrap_or(false);
        if !verified_ok && rec.basis.is_empty() {
            return Err(GyumuError::InvalidArgument(format!(
                "memory '{id}' lacks passing verification or basis evidence; verify before approving"
            )));
        }

        self.profile_index_path(&rec.scope)?;
        let supersede_target = supersedes_override
            .map(ToString::to_string)
            .or_else(|| rec.supersedes.clone());
        let now = Utc::now();

        if let Some(old_id) = &supersede_target {
            if old_id == id {
                return Err(GyumuError::InvalidArgument(
                    "memory cannot supersede itself".to_string(),
                ));
            }
            let mut old = self
                .get(old_id)?
                .ok_or_else(|| GyumuError::NotFound(format!("superseded memory '{old_id}'")))?;
            if old.status != MemoryStatus::Approved {
                return Err(GyumuError::Conflict(format!(
                    "target '{old_id}' is {:?}, not approved",
                    old.status
                )));
            }
            old.status = MemoryStatus::Superseded;
            old.updated_at = now;
            self.sync_record_file(&old)?;
            self.upsert_db(&old)?;
            rec.supersedes = Some(old_id.clone());
        }

        rec.status = MemoryStatus::Approved;
        rec.approved_by = Some(approver.to_string());
        rec.verified_at = Some(now);
        rec.updated_at = now;
        self.sync_record_file(&rec)?;
        self.upsert_db(&rec)?;
        self.regenerate_profile_memory_md(&rec.scope)?;
        Ok(rec)
    }

    pub fn reject(&self, id: &str, reason: Option<&str>) -> Result<MemoryRecord> {
        let mut rec = self
            .get(id)?
            .ok_or_else(|| GyumuError::NotFound(format!("memory '{id}'")))?;
        if rec.status != MemoryStatus::Candidate {
            return Err(GyumuError::Conflict(format!(
                "only candidate memory can be rejected ('{id}' is {:?})",
                rec.status
            )));
        }
        rec.status = MemoryStatus::Rejected;
        rec.revoked_reason = reason.map(ToString::to_string);
        rec.updated_at = Utc::now();
        self.sync_record_file(&rec)?;
        self.upsert_db(&rec)?;
        Ok(rec)
    }

    pub fn revoke(&self, id: &str, reason: &str) -> Result<MemoryRecord> {
        if reason.trim().is_empty() {
            return Err(GyumuError::InvalidArgument(
                "revoke reason must not be empty".to_string(),
            ));
        }
        let mut rec = self
            .get(id)?
            .ok_or_else(|| GyumuError::NotFound(format!("memory '{id}'")))?;
        if rec.status != MemoryStatus::Approved {
            return Err(GyumuError::Conflict(format!(
                "only approved memory can be revoked ('{id}' is {:?})",
                rec.status
            )));
        }
        self.profile_index_path(&rec.scope)?;
        rec.status = MemoryStatus::Revoked;
        rec.revoked_reason = Some(reason.to_string());
        rec.updated_at = Utc::now();
        self.sync_record_file(&rec)?;
        self.upsert_db(&rec)?;
        self.regenerate_profile_memory_md(&rec.scope)?;
        Ok(rec)
    }

    /// Deterministic search over APPROVED memories only (T27: excludes candidates, T28: excludes superseded/revoked).
    pub fn search(
        &self,
        query: &str,
        scope: Option<&str>,
        tags: &[String],
        limit: usize,
    ) -> Result<Vec<MemoryRecord>> {
        let approved = self.list(scope, Some(MemoryStatus::Approved))?;
        let terms: Vec<String> = query
            .split_whitespace()
            .map(|w| w.to_ascii_lowercase())
            .filter(|w| !w.is_empty())
            .collect();
        let filter_tags: BTreeSet<String> = tags.iter().map(|t| t.to_ascii_lowercase()).collect();

        let mut scored: Vec<(usize, MemoryRecord)> = Vec::new();
        for rec in approved {
            let rec_tags: BTreeSet<String> =
                rec.tags.iter().map(|t| t.to_ascii_lowercase()).collect();
            if !filter_tags.is_empty() && !filter_tags.is_subset(&rec_tags) {
                continue;
            }
            if terms.is_empty() {
                scored.push((1, rec));
                continue;
            }
            let haystack = format!(
                "{} {} {} {}",
                rec.id.to_ascii_lowercase(),
                rec.kind.to_ascii_lowercase(),
                rec.content.to_ascii_lowercase(),
                rec.tags.join(" ").to_ascii_lowercase()
            );
            let mut hits = 0usize;
            for t in &terms {
                if haystack.contains(t) {
                    hits += 1;
                }
            }
            if hits > 0 {
                scored.push((hits, rec));
            }
        }
        scored.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.updated_at.cmp(&a.1.updated_at))
        });
        Ok(scored.into_iter().take(limit).map(|(_, r)| r).collect())
    }

    pub fn audit(&self) -> Result<MemoryAuditReport> {
        let all = self.list(None, None)?;
        let mut approved = 0;
        let mut candidates = 0;
        let mut rejected = 0;
        let mut superseded = 0;
        let mut revoked = 0;
        let mut missing_ver = Vec::new();
        let mut approved_recs = Vec::new();

        for r in &all {
            match r.status {
                MemoryStatus::Approved => {
                    approved += 1;
                    approved_recs.push(r);
                }
                MemoryStatus::Candidate => {
                    candidates += 1;
                    let ok = r
                        .verification
                        .as_ref()
                        .map(|v| v.result.eq_ignore_ascii_case("passed"))
                        .unwrap_or(false);
                    if !ok {
                        missing_ver.push(r.id.clone());
                    }
                }
                MemoryStatus::Rejected => rejected += 1,
                MemoryStatus::Superseded => superseded += 1,
                MemoryStatus::Revoked => revoked += 1,
            }
        }

        let mut potential_conflicts = Vec::new();
        for i in 0..approved_recs.len() {
            for j in (i + 1)..approved_recs.len() {
                let a = approved_recs[i];
                let b = approved_recs[j];
                if a.scope == b.scope && a.kind == b.kind {
                    let ta: BTreeSet<String> =
                        a.tags.iter().map(|t| t.to_ascii_lowercase()).collect();
                    let tb: BTreeSet<String> =
                        b.tags.iter().map(|t| t.to_ascii_lowercase()).collect();
                    let overlap: Vec<String> = ta.intersection(&tb).cloned().collect();
                    if !overlap.is_empty() {
                        potential_conflicts.push(format!(
                            "{} <-> {} (scope={}, kind={}, tags={:?})",
                            a.id, b.id, a.scope, a.kind, overlap
                        ));
                    }
                }
            }
        }

        Ok(MemoryAuditReport {
            total: all.len(),
            approved,
            candidates,
            rejected,
            superseded,
            revoked,
            candidates_missing_verification: missing_ver,
            potential_conflicts,
        })
    }

    fn upsert_db(&self, rec: &MemoryRecord) -> Result<()> {
        let ver_json = rec
            .verification
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        self.conn.execute(
            "INSERT INTO memory_records (
                id, scope, kind, content, basis_json, verification_json, tags_json, status,
                supersedes, approved_by, verified_at, revoked_reason, target_version, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
             ON CONFLICT(id) DO UPDATE SET
                scope = excluded.scope,
                kind = excluded.kind,
                content = excluded.content,
                basis_json = excluded.basis_json,
                verification_json = excluded.verification_json,
                tags_json = excluded.tags_json,
                status = excluded.status,
                supersedes = excluded.supersedes,
                approved_by = excluded.approved_by,
                verified_at = excluded.verified_at,
                revoked_reason = excluded.revoked_reason,
                target_version = excluded.target_version,
                updated_at = excluded.updated_at",
            params![
                rec.id,
                rec.scope,
                rec.kind,
                rec.content,
                serde_json::to_string(&rec.basis)?,
                ver_json,
                serde_json::to_string(&rec.tags)?,
                rec.status.as_str(),
                rec.supersedes,
                rec.approved_by,
                rec.verified_at.map(|d| d.to_rfc3339()),
                rec.revoked_reason,
                rec.target_version,
                rec.created_at.to_rfc3339(),
                rec.updated_at.to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    fn profile_name(scope: &str) -> Result<Option<&str>> {
        let profile = scope.strip_prefix("profile:");
        crate::core::ids::validate_path_element(profile.unwrap_or(scope), "memory scope")?;
        Ok(profile)
    }

    fn check_path(path: &Path) -> Result<()> {
        match fs::symlink_metadata(path) {
            Ok(metadata) if crate::profile::is_link(&metadata) => Err(GyumuError::Unauthorized(
                format!("linked memory path: {}", path.display()),
            )),
            Ok(_) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    fn profile_dir(&self, scope: &str) -> Result<Option<PathBuf>> {
        let Some(name) = Self::profile_name(scope)? else {
            return Ok(None);
        };
        Self::check_path(&self.profiles_dir)?;
        let path = crate::profile::checked_child(&self.profiles_dir, name)?;
        Ok(path.is_dir().then_some(path))
    }

    fn sync_record_file(&self, rec: &MemoryRecord) -> Result<()> {
        use crate::profile::checked_child;
        crate::core::ids::validate_path_element(&rec.id, "memory id")?;
        let Some(profile_dir) = self.profile_dir(&rec.scope)? else {
            return Ok(());
        };
        let memory_dir = checked_child(&profile_dir, "memory")?;
        let cand_dir = checked_child(&memory_dir, "candidates")?;
        let rec_dir = checked_child(&memory_dir, "records")?;
        let fname = format!("{}.json", rec.id);
        let candidate = checked_child(&cand_dir, &fname)?;
        let record = checked_child(&rec_dir, &fname)?;
        fs::create_dir_all(&cand_dir)?;
        fs::create_dir_all(&rec_dir)?;
        let json_body = serde_json::to_string_pretty(rec)?;
        if rec.status == MemoryStatus::Candidate {
            fs::write(candidate, json_body)?;
        } else {
            fs::write(record, json_body)?;
            match fs::remove_file(candidate) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    fn profile_index_path(&self, scope: &str) -> Result<Option<PathBuf>> {
        self.profile_dir(scope)?
            .map(|dir| crate::profile::checked_child(&dir, "MEMORY.md"))
            .transpose()
    }

    fn regenerate_profile_memory_md(&self, scope: &str) -> Result<()> {
        let Some(index) = self.profile_index_path(scope)? else {
            return Ok(());
        };
        let approved = self.list(Some(scope), Some(MemoryStatus::Approved))?;
        let mut md = String::from(
            "# MEMORY\n\nこのファイルは検証・承認済み長期記憶の索引である（未検証・失効済み記憶は除外）。\n\n",
        );
        if approved.is_empty() {
            md.push_str("_現在承認済みの記憶はありません。_\n");
        } else {
            for r in &approved {
                let tags = if r.tags.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", r.tags.join(", "))
                };
                md.push_str(&format!(
                    "- `{}` ({}){}: {}\n",
                    r.id, r.kind, tags, r.content
                ));
            }
        }
        fs::write(index, md)?;
        Ok(())
    }
}

/// Phase 5 integration into ContextBuilder:
/// Injects ONLY approved memories matching scope + query terms within slot limit (T27/T28).
impl MemoryProvider for MemoryStore {
    fn select_for_context(
        &self,
        profile: &Profile,
        query_terms: &[String],
        max_records: usize,
    ) -> Result<MemorySelection> {
        if max_records == 0 {
            return Ok(MemorySelection {
                source: "memory_store_v1".to_string(),
                records: Vec::new(),
            });
        }
        let scope = format!("profile:{}", profile.id);
        let query = query_terms.join(" ");
        let mut selected = if !query.trim().is_empty() {
            self.search(&query, Some(&scope), &[], max_records)?
        } else {
            Vec::new()
        };
        // Fill remaining slots with most recent approved records in this profile scope.
        if selected.len() < max_records {
            let all_approved = self.list(Some(&scope), Some(MemoryStatus::Approved))?;
            for r in all_approved.into_iter().rev() {
                if selected.len() >= max_records {
                    break;
                }
                if !selected.iter().any(|s| s.id == r.id) {
                    selected.push(r);
                }
            }
        }
        let snippets = selected
            .into_iter()
            .map(|r| {
                let tags = if r.tags.is_empty() {
                    String::new()
                } else {
                    format!(" [tags: {}]", r.tags.join(", "))
                };
                SlotItem {
                    reference: r.id,
                    content: format!("({}){} {}", r.kind, tags, r.content),
                }
            })
            .collect();
        Ok(MemorySelection {
            source: "memory_store_v1".to_string(),
            records: snippets,
        })
    }
}

fn parse_dt(raw: String) -> rusqlite::Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(&raw)
        .map(|d| d.with_timezone(&Utc))
        .map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
        })
}

fn row_to_memory(row: &rusqlite::Row<'_>) -> rusqlite::Result<MemoryRecord> {
    let basis_s: String = row.get(4)?;
    let ver_s: Option<String> = row.get(5)?;
    let tags_s: String = row.get(6)?;
    let status_s: String = row.get(7)?;
    let ver_at_s: Option<String> = row.get(10)?;
    Ok(MemoryRecord {
        id: row.get(0)?,
        scope: row.get(1)?,
        kind: row.get(2)?,
        content: row.get(3)?,
        basis: serde_json::from_str(&basis_s).map_err(to_sql_err)?,
        verification: ver_s
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(to_sql_err)?,
        tags: serde_json::from_str(&tags_s).map_err(to_sql_err)?,
        status: MemoryStatus::parse(&status_s).map_err(to_sql_err)?,
        supersedes: row.get(8)?,
        approved_by: row.get(9)?,
        verified_at: ver_at_s.map(parse_dt).transpose()?,
        revoked_reason: row.get(11)?,
        target_version: row.get(12)?,
        created_at: parse_dt(row.get(13)?)?,
        updated_at: parse_dt(row.get(14)?)?,
    })
}

fn to_sql_err<E: std::error::Error + Send + Sync + 'static>(e: E) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proposal(scope: &str, id: &str) -> ProposeMemoryRequest {
        ProposeMemoryRequest {
            id: Some(id.into()),
            scope: scope.into(),
            kind: "observation".into(),
            content: "Observed behavior".into(),
            basis: vec![],
            verification: None,
            tags: vec![],
            supersedes: None,
            target_version: None,
        }
    }

    #[test]
    fn rejects_unsafe_scope_and_memory_id() {
        let temp = tempfile::tempdir().unwrap();
        let store = MemoryStore::open(&temp.path().join("memory.db"), temp.path()).unwrap();
        for invalid in [
            "../outside",
            "a/b",
            "a\\b",
            "..",
            "a\0b",
            "NUL",
            &"x".repeat(65),
        ] {
            assert!(store.propose(proposal("profile:default", invalid)).is_err());
            assert!(
                store
                    .propose(proposal(&format!("profile:{invalid}"), "safe-id"))
                    .is_err()
            );
            assert!(store.get(invalid).is_err());
        }
        assert!(store.list(None, None).unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_linked_memory_paths_before_writing() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let profile = root.join("default");
        let outside = root.join("outside");
        fs::create_dir(&outside).unwrap();
        symlink(&outside, &profile).unwrap();
        let db = root.join("memory.db");
        let store = MemoryStore::open(&db, root).unwrap();
        let req = || proposal("profile:default", "safe-id");
        assert!(store.propose(req()).is_err());
        fs::remove_file(&profile).unwrap();
        fs::create_dir(&profile).unwrap();
        symlink(&outside, profile.join("memory")).unwrap();
        assert!(store.propose(req()).is_err());
        assert!(store.get("safe-id").unwrap().is_none());
        assert_eq!(fs::read_dir(outside).unwrap().count(), 0);
    }
}
