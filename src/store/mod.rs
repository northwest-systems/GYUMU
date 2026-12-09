use chrono::{DateTime, Duration, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;
use uuid::Uuid;

use crate::core::error::{GyumuError, Result};
use crate::core::ids::{IndividualId, MessageId, OperationId, ProfileId, WorkScopeId};
use crate::core::model::{
    Generation, Individual, LeaseRecord, OperationRecord, OperationStatus, ProcessIdentity,
    ProviderKind, RuntimeEvent, RuntimeState, SessionKind, SessionMessage, TerminalSession,
    WorkRef, WorkState,
};
use crate::verify::{VerificationRow, VerifyStatus};

const LEASE_TOKEN_PREFIX: &str = "lease-";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalWorkRecord {
    pub work_id: String,
    pub work_scope: WorkScopeId,
    pub individual_id: Option<IndividualId>,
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
    pub checkpoint_json: Option<String>,
    pub outcome_json: Option<String>,
    pub blocker_reason: Option<String>,
    pub blocker_unblock_condition: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug)]
pub enum OperationBegin {
    Proceed(OperationRecord),
    Replay(OperationRecord),
}

pub struct RuntimeStore {
    conn: Connection,
}

impl RuntimeStore {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let store = Self { conn };
        let mut last_busy = None;
        for attempt in 0..30 {
            let setup = (|| -> rusqlite::Result<()> {
                store.conn.pragma_update(None, "journal_mode", "WAL")?;
                store.conn.pragma_update(None, "foreign_keys", "ON")?;
                store.migrate_sql()
            })();
            match setup {
                Ok(()) => return Ok(store),
                Err(rusqlite::Error::SqliteFailure(err, _))
                    if matches!(
                        err.code,
                        rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                    ) && attempt < 29 =>
                {
                    last_busy = Some(err);
                    std::thread::sleep(std::time::Duration::from_millis(15));
                }
                Err(err) => return Err(err.into()),
            }
        }
        Err(rusqlite::Error::SqliteFailure(
            last_busy.unwrap_or_else(|| rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY)),
            Some("database remained busy during initialization".to_string()),
        )
        .into())
    }

    pub(crate) fn immediate_transaction(&self) -> Result<rusqlite::Transaction<'_>> {
        Ok(rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?)
    }

    fn migrate_sql(&self) -> rusqlite::Result<()> {
        self.conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS individuals (
                id TEXT PRIMARY KEY,
                kind TEXT NOT NULL,
                profile_id TEXT NOT NULL,
                current_generation INTEGER NOT NULL,
                work_scope TEXT NOT NULL,
                label TEXT,
                workdir TEXT NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS generations (
                individual_id TEXT NOT NULL,
                number INTEGER NOT NULL,
                provider TEXT NOT NULL,
                provider_session_id TEXT,
                work_backend TEXT,
                work_reference TEXT,
                runtime_state TEXT NOT NULL,
                context_manifest_hash TEXT NOT NULL,
                process_identity_json TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                PRIMARY KEY (individual_id, number),
                FOREIGN KEY (individual_id) REFERENCES individuals(id) ON DELETE CASCADE
            );

            CREATE TABLE IF NOT EXISTS terminal_sessions (
                individual_id TEXT PRIMARY KEY,
                backend TEXT NOT NULL,
                socket_name TEXT NOT NULL,
                session_handle TEXT NOT NULL,
                ai_handle TEXT,
                shell_handle TEXT,
                updated_at TEXT NOT NULL,
                FOREIGN KEY (individual_id) REFERENCES individuals(id) ON DELETE CASCADE
            );

            CREATE TABLE IF NOT EXISTS operations (
                operation_id TEXT PRIMARY KEY,
                kind TEXT NOT NULL,
                payload_hash TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                status TEXT NOT NULL,
                result_json TEXT,
                error_message TEXT,
                actor_individual_id TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS leases (
                lease_token TEXT PRIMARY KEY,
                individual_id TEXT NOT NULL,
                generation INTEGER NOT NULL,
                ai_pid INTEGER,
                active INTEGER NOT NULL,
                created_at TEXT NOT NULL,
                revoked_at TEXT,
                FOREIGN KEY (individual_id) REFERENCES individuals(id) ON DELETE CASCADE
            );

            CREATE TABLE IF NOT EXISTS runtime_events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                individual_id TEXT,
                generation INTEGER,
                event_type TEXT NOT NULL,
                detail_json TEXT NOT NULL,
                created_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS local_work (
                work_id TEXT PRIMARY KEY,
                work_scope TEXT NOT NULL,
                individual_id TEXT,
                objective TEXT NOT NULL,
                criteria_json TEXT NOT NULL,
                constraints_json TEXT NOT NULL,
                artifact_refs_json TEXT NOT NULL,
                knowledge_refs_json TEXT NOT NULL,
                work_state TEXT NOT NULL,
                checkpoint_json TEXT,
                outcome_json TEXT,
                blocker_reason TEXT,
                blocker_unblock_condition TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                paths_json TEXT NOT NULL DEFAULT '[]',
                exclusions_json TEXT NOT NULL DEFAULT '[]',
                instructions TEXT
            );

            CREATE TABLE IF NOT EXISTS verifications (
                verify_id TEXT PRIMARY KEY,
                work_scope TEXT NOT NULL,
                work_ref_backend TEXT,
                work_ref_id TEXT,
                implementer_id TEXT NOT NULL,
                implementer_generation INTEGER NOT NULL,
                reviewer_id TEXT,
                reviewer_generation INTEGER,
                status TEXT NOT NULL,
                snapshot_hash TEXT,
                bundle_path TEXT NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS messages (
                id TEXT PRIMARY KEY,
                work_scope TEXT NOT NULL,
                from_session TEXT NOT NULL,
                to_session TEXT,
                kind TEXT NOT NULL,
                body TEXT NOT NULL,
                read_at TEXT,
                created_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS launch_log (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                work_scope TEXT NOT NULL,
                individual_id TEXT NOT NULL,
                generation INTEGER NOT NULL,
                auto_launched INTEGER NOT NULL,
                created_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS active_transitions (
                individual_id TEXT PRIMARY KEY,
                operation_id TEXT NOT NULL,
                created_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS transition_workers (
                individual_id TEXT PRIMARY KEY REFERENCES active_transitions(individual_id) ON DELETE CASCADE,
                process_identity_json TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_individuals_scope ON individuals(work_scope);
            CREATE INDEX IF NOT EXISTS idx_messages_scope ON messages(work_scope, created_at);
            CREATE INDEX IF NOT EXISTS idx_messages_to ON messages(to_session, created_at);
            CREATE INDEX IF NOT EXISTS idx_launch_scope ON launch_log(work_scope);
            CREATE INDEX IF NOT EXISTS idx_launch_created ON launch_log(created_at);
            CREATE INDEX IF NOT EXISTS idx_verifications_scope ON verifications(work_scope, updated_at);
            CREATE INDEX IF NOT EXISTS idx_verifications_impl ON verifications(implementer_id, updated_at);
            "#,
        )?;
        for alter in [
            "ALTER TABLE local_work ADD COLUMN paths_json TEXT NOT NULL DEFAULT '[]'",
            "ALTER TABLE local_work ADD COLUMN exclusions_json TEXT NOT NULL DEFAULT '[]'",
            "ALTER TABLE local_work ADD COLUMN instructions TEXT",
        ] {
            let _ = self.conn.execute(alter, []);
        }
        self.conn.execute(
            "UPDATE operations SET result_json = json_remove(result_json, '$.lease_token')
             WHERE kind = 'start_llm' AND json_type(result_json, '$.lease_token') IS NOT NULL",
            [],
        )?;
        Ok(())
    }

    pub fn next_individual_id(&self, kind: SessionKind) -> Result<IndividualId> {
        let prefix = match kind {
            SessionKind::Llm => "gym",
            SessionKind::Shell => "sh",
        };
        let pattern = format!("{prefix}-%");
        let mut stmt = self
            .conn
            .prepare("SELECT id FROM individuals WHERE id LIKE ?1")?;
        let mut max_seq: u32 = 0;
        let rows = stmt.query_map(params![pattern], |row| row.get::<_, String>(0))?;
        for r in rows {
            let id = r?;
            if let Some(num_str) = id.strip_prefix(&format!("{prefix}-")) {
                if let Ok(n) = num_str.parse::<u32>() {
                    max_seq = max_seq.max(n);
                }
            }
        }
        Ok(IndividualId::from_seq(prefix, max_seq + 1))
    }

    pub fn insert_individual(&self, ind: &Individual) -> Result<()> {
        self.conn.execute(
            "INSERT INTO individuals (id, kind, profile_id, current_generation, work_scope, label, workdir, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                ind.id.as_str(),
                ind.kind.as_str(),
                ind.profile_id.as_str(),
                ind.current_generation,
                ind.work_scope.as_str(),
                ind.label,
                ind.workdir,
                ind.created_at.to_rfc3339(),
                ind.updated_at.to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    pub fn update_individual_generation(
        &self,
        id: &IndividualId,
        new_generation: u32,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let changed = self.conn.execute(
            "UPDATE individuals SET current_generation = ?1, updated_at = ?2 WHERE id = ?3",
            params![new_generation, now, id.as_str()],
        )?;
        if changed == 0 {
            return Err(GyumuError::NotFound(format!("individual {id}")));
        }
        Ok(())
    }

    pub fn get_individual(&self, id: &IndividualId) -> Result<Option<Individual>> {
        self.conn
            .query_row(
                "SELECT id, kind, profile_id, current_generation, work_scope, label, workdir, created_at, updated_at
                 FROM individuals WHERE id = ?1",
                params![id.as_str()],
                row_to_individual,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn list_individuals(&self) -> Result<Vec<Individual>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, kind, profile_id, current_generation, work_scope, label, workdir, created_at, updated_at
             FROM individuals ORDER BY created_at ASC, id ASC",
        )?;
        let rows = stmt.query_map([], row_to_individual)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn list_individuals_by_scope(&self, scope: &WorkScopeId) -> Result<Vec<Individual>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, kind, profile_id, current_generation, work_scope, label, workdir, created_at, updated_at
             FROM individuals WHERE work_scope = ?1 ORDER BY created_at ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![scope.as_str()], row_to_individual)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn insert_generation(&self, gen_rec: &Generation) -> Result<()> {
        let pid_json = gen_rec
            .process_identity
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        self.conn.execute(
            "INSERT INTO generations (individual_id, number, provider, provider_session_id, work_backend, work_reference, runtime_state, context_manifest_hash, process_identity_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                gen_rec.individual_id.as_str(),
                gen_rec.number,
                gen_rec.provider.as_str(),
                gen_rec.provider_session_id,
                gen_rec.work_ref.as_ref().map(|w| w.backend.as_str()),
                gen_rec.work_ref.as_ref().map(|w| w.reference.as_str()),
                gen_rec.runtime_state.as_str(),
                gen_rec.context_manifest_hash,
                pid_json,
                gen_rec.created_at.to_rfc3339(),
                gen_rec.updated_at.to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    pub fn get_generation(
        &self,
        individual_id: &IndividualId,
        number: u32,
    ) -> Result<Option<Generation>> {
        self.conn
            .query_row(
                "SELECT individual_id, number, provider, provider_session_id, work_backend, work_reference, runtime_state, context_manifest_hash, process_identity_json, created_at, updated_at
                 FROM generations WHERE individual_id = ?1 AND number = ?2",
                params![individual_id.as_str(), number],
                row_to_generation,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn get_current_generation(
        &self,
        individual_id: &IndividualId,
    ) -> Result<Option<Generation>> {
        let Some(ind) = self.get_individual(individual_id)? else {
            return Ok(None);
        };
        self.get_generation(individual_id, ind.current_generation)
    }

    pub fn update_generation_state(
        &self,
        individual_id: &IndividualId,
        number: u32,
        state: RuntimeState,
        process_identity: Option<&ProcessIdentity>,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        if let Some(pid) = process_identity {
            let pid_json = serde_json::to_string(pid)?;
            self.conn.execute(
                "UPDATE generations SET runtime_state = ?1, process_identity_json = ?2, updated_at = ?3
                 WHERE individual_id = ?4 AND number = ?5",
                params![state.as_str(), pid_json, now, individual_id.as_str(), number],
            )?;
        } else {
            self.conn.execute(
                "UPDATE generations SET runtime_state = ?1, updated_at = ?2
                 WHERE individual_id = ?3 AND number = ?4",
                params![state.as_str(), now, individual_id.as_str(), number],
            )?;
        }
        Ok(())
    }

    /// Proposal 5: Bind provider_session_id after launch once observed (Codex / agy).
    pub fn bind_provider_session_id(
        &self,
        individual_id: &IndividualId,
        number: u32,
        provider_session_id: &str,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "UPDATE generations SET provider_session_id = ?1, updated_at = ?2
             WHERE individual_id = ?3 AND number = ?4",
            params![provider_session_id, now, individual_id.as_str(), number],
        )?;
        Ok(())
    }

    pub fn update_generation_work_ref(
        &self,
        individual_id: &IndividualId,
        number: u32,
        work_ref: &WorkRef,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "UPDATE generations SET work_backend = ?1, work_reference = ?2, updated_at = ?3
             WHERE individual_id = ?4 AND number = ?5",
            params![
                work_ref.backend,
                work_ref.reference,
                now,
                individual_id.as_str(),
                number
            ],
        )?;
        Ok(())
    }

    pub fn upsert_terminal_session(&self, ts: &TerminalSession) -> Result<()> {
        self.conn.execute(
            "INSERT INTO terminal_sessions (individual_id, backend, socket_name, session_handle, ai_handle, shell_handle, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(individual_id) DO UPDATE SET
               backend = excluded.backend,
               socket_name = excluded.socket_name,
               session_handle = excluded.session_handle,
               ai_handle = excluded.ai_handle,
               shell_handle = excluded.shell_handle,
               updated_at = excluded.updated_at",
            params![
                ts.individual_id.as_str(),
                ts.backend,
                ts.socket_name,
                ts.session_handle,
                ts.ai_handle,
                ts.shell_handle,
                ts.updated_at.to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    pub fn get_terminal_session(
        &self,
        individual_id: &IndividualId,
    ) -> Result<Option<TerminalSession>> {
        self.conn
            .query_row(
                "SELECT individual_id, backend, socket_name, session_handle, ai_handle, shell_handle, updated_at
                 FROM terminal_sessions WHERE individual_id = ?1",
                params![individual_id.as_str()],
                row_to_terminal_session,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn delete_terminal_session(&self, individual_id: &IndividualId) -> Result<()> {
        self.conn.execute(
            "DELETE FROM terminal_sessions WHERE individual_id = ?1",
            params![individual_id.as_str()],
        )?;
        Ok(())
    }

    // ---- Operations Ledger (Idempotency T20 / Conflict T21) ----

    pub fn begin_operation(
        &self,
        op_id: &OperationId,
        kind: &str,
        payload_json: &str,
        actor_individual_id: Option<&str>,
    ) -> Result<OperationBegin> {
        if contains_lease_token(payload_json) {
            return Err(GyumuError::InvalidArgument(
                "operation payload contains a lease token".into(),
            ));
        }
        let payload_hash = operation_payload_hash(kind, payload_json)?;

        let now = Utc::now();
        let rec = OperationRecord {
            operation_id: op_id.clone(),
            kind: kind.to_string(),
            payload_hash,
            payload_json: payload_json.to_string(),
            status: OperationStatus::Requested,
            result_json: None,
            error_message: None,
            actor_individual_id: actor_individual_id.map(ToString::to_string),
            created_at: now,
            updated_at: now,
        };
        let inserted = self.conn.execute(
            "INSERT OR IGNORE INTO operations (operation_id, kind, payload_hash, payload_json, status, result_json, error_message, actor_individual_id, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                rec.operation_id.as_str(),
                rec.kind,
                rec.payload_hash,
                rec.payload_json,
                rec.status.as_str(),
                rec.result_json,
                rec.error_message,
                rec.actor_individual_id,
                rec.created_at.to_rfc3339(),
                rec.updated_at.to_rfc3339(),
            ],
        )?;
        if inserted != 0 {
            return Ok(OperationBegin::Proceed(rec));
        }
        let existing = self
            .get_operation(op_id)?
            .ok_or_else(|| GyumuError::Conflict(format!("operation '{op_id}' disappeared")))?;
        if existing.kind != kind
            || (existing.payload_hash != rec.payload_hash
                && operation_payload_hash(kind, &existing.payload_json)? != rec.payload_hash)
            || existing.actor_individual_id != rec.actor_individual_id
        {
            return Err(GyumuError::Conflict(format!(
                "operation_id '{op_id}' already exists with different input"
            )));
        }
        Ok(OperationBegin::Replay(existing))
    }

    pub fn get_operation(&self, op_id: &OperationId) -> Result<Option<OperationRecord>> {
        self.conn
            .query_row(
                "SELECT operation_id, kind, payload_hash, payload_json, status, result_json, error_message, actor_individual_id, created_at, updated_at
                 FROM operations WHERE operation_id = ?1",
                params![op_id.as_str()],
                row_to_operation,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn update_operation_status(
        &self,
        op_id: &OperationId,
        status: OperationStatus,
        result_json: Option<&str>,
        error_message: Option<&str>,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "UPDATE operations SET status = ?1, result_json = COALESCE(?2, result_json), error_message = COALESCE(?3, error_message), updated_at = ?4
             WHERE operation_id = ?5",
            params![status.as_str(), result_json, error_message, now, op_id.as_str()],
        )?;
        Ok(())
    }

    // ---- Leases (Proposal 6) ----

    pub fn issue_lease(
        &self,
        individual_id: &IndividualId,
        generation: u32,
        ai_pid: Option<u32>,
    ) -> Result<LeaseRecord> {
        let token = format!(
            "{LEASE_TOKEN_PREFIX}{}-{}",
            Uuid::new_v4().simple(),
            Uuid::new_v4().simple()
        );
        let now = Utc::now();
        let rec = LeaseRecord {
            lease_token: token,
            individual_id: individual_id.clone(),
            generation,
            ai_pid,
            active: true,
            created_at: now,
            revoked_at: None,
        };
        self.conn.execute(
            "INSERT INTO leases (lease_token, individual_id, generation, ai_pid, active, created_at, revoked_at)
             VALUES (?1, ?2, ?3, ?4, 1, ?5, NULL)",
            params![
                rec.lease_token,
                rec.individual_id.as_str(),
                rec.generation,
                rec.ai_pid,
                rec.created_at.to_rfc3339(),
            ],
        )?;
        Ok(rec)
    }

    pub fn update_lease_pid(&self, lease_token: &str, ai_pid: u32) -> Result<()> {
        self.conn.execute(
            "UPDATE leases SET ai_pid = ?1 WHERE lease_token = ?2",
            params![ai_pid, lease_token],
        )?;
        Ok(())
    }

    pub fn verify_lease(
        &self,
        lease_token: &str,
        expected_individual: Option<&IndividualId>,
        expected_generation: Option<u32>,
    ) -> Result<LeaseRecord> {
        let lease = self
            .conn
            .query_row(
                "SELECT l.lease_token, l.individual_id, l.generation, l.ai_pid, l.active, l.created_at, l.revoked_at
                 FROM leases l JOIN individuals i ON i.id = l.individual_id
                 JOIN generations g ON g.individual_id = i.id AND g.number = i.current_generation
                 WHERE l.lease_token = ?1 AND l.generation = i.current_generation AND i.kind = 'llm'
                   AND g.runtime_state IN ('running', 'waiting')",
                params![lease_token],
                row_to_lease,
            )
            .optional()?
            .ok_or_else(|| GyumuError::Unauthorized("invalid or missing lease token".to_string()))?;

        if !lease.active {
            return Err(GyumuError::Unauthorized(
                "lease token has been revoked".to_string(),
            ));
        }
        if let Some(ind) = expected_individual {
            if &lease.individual_id != ind {
                return Err(GyumuError::Unauthorized(
                    "lease token does not match individual_id".to_string(),
                ));
            }
        }
        if let Some(expected_gen) = expected_generation {
            if lease.generation != expected_gen {
                return Err(GyumuError::Unauthorized(
                    "lease token does not match generation".to_string(),
                ));
            }
        }
        Ok(lease)
    }

    pub fn revoke_leases_for_generation(
        &self,
        individual_id: &IndividualId,
        generation: u32,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "UPDATE leases SET active = 0, revoked_at = ?1
             WHERE individual_id = ?2 AND generation = ?3 AND active = 1",
            params![now, individual_id.as_str(), generation],
        )?;
        Ok(())
    }

    // ---- Transition Lock (T18: Reject concurrent rebirth on same individual) ----

    pub fn acquire_transition_lock(
        &self,
        individual_id: &IndividualId,
        op_id: &OperationId,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let res = self.conn.execute(
            "INSERT INTO active_transitions (individual_id, operation_id, created_at)
             VALUES (?1, ?2, ?3)",
            params![individual_id.as_str(), op_id.as_str(), now],
        );
        match res {
            Ok(_) => Ok(()),
            Err(rusqlite::Error::SqliteFailure(e, _))
                if e.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                Err(GyumuError::Conflict(format!(
                    "concurrent transition already in progress for {individual_id}"
                )))
            }
            Err(e) => Err(e.into()),
        }
    }

    pub fn release_transition_lock(
        &self,
        individual_id: &IndividualId,
        op_id: &OperationId,
    ) -> Result<()> {
        self.conn.execute(
            "DELETE FROM active_transitions WHERE individual_id = ?1 AND operation_id = ?2",
            params![individual_id.as_str(), op_id.as_str()],
        )?;
        Ok(())
    }

    pub(crate) fn claim_rebirth(
        &self,
        individual_id: &IndividualId,
        op_id: &OperationId,
        from_generation: u32,
        worker: &ProcessIdentity,
    ) -> Result<()> {
        let tx = self.immediate_transaction()?;
        let changed = tx.execute(
            "UPDATE operations SET status = 'effect_requested', updated_at = ?1
             WHERE operation_id = ?2 AND kind = 'rebirth' AND status = 'intent_persisted'
               AND EXISTS (
                   SELECT 1 FROM active_transitions t JOIN individuals i ON i.id = t.individual_id
                   WHERE t.operation_id = ?2 AND i.id = ?3 AND i.current_generation = ?4
               )",
            params![
                Utc::now().to_rfc3339(),
                op_id.as_str(),
                individual_id.as_str(),
                from_generation
            ],
        )?;
        if changed == 0 {
            return Err(GyumuError::Conflict(format!(
                "rebirth '{op_id}' cannot claim generation {from_generation} of '{individual_id}'"
            )));
        }
        tx.execute(
            "INSERT INTO transition_workers VALUES (?1, ?2)",
            params![individual_id.as_str(), serde_json::to_string(worker)?],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn transition_owner(
        &self,
        id: &IndividualId,
    ) -> Result<Option<(OperationId, Option<String>)>> {
        let row = self
            .conn
            .query_row(
                "SELECT t.operation_id, w.process_identity_json FROM active_transitions t
             LEFT JOIN transition_workers w ON w.individual_id = t.individual_id
             WHERE t.individual_id = ?1",
                [id.as_str()],
                |row| Ok((row.get::<_, String>(0)?, row.get(1)?)),
            )
            .optional()?;
        row.map(|(op, worker)| Ok((OperationId::parse(op)?, worker)))
            .transpose()
    }

    pub(crate) fn clear_stale_transition(
        &self,
        id: &IndividualId,
        op: &OperationId,
        worker: Option<&str>,
        generation: u32,
    ) -> Result<bool> {
        let tx = self.immediate_transaction()?;
        let deleted = tx.execute(
            "DELETE FROM active_transitions WHERE individual_id = ?1 AND operation_id = ?2
             AND (SELECT process_identity_json FROM transition_workers WHERE individual_id = ?1) IS ?3
             AND EXISTS (SELECT 1 FROM individuals WHERE id = ?1 AND current_generation = ?4)",
            params![id.as_str(), op.as_str(), worker, generation],
        )?;
        if deleted != 0 {
            tx.execute(
                "UPDATE operations SET status = 'reconciliation_required', updated_at = ?1
                 WHERE operation_id = ?2 AND status NOT IN ('committed', 'rejected')",
                params![Utc::now().to_rfc3339(), op.as_str()],
            )?;
        }
        tx.commit()?;
        Ok(deleted != 0)
    }

    pub fn has_transition_lock(&self, individual_id: &IndividualId) -> Result<bool> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM active_transitions WHERE individual_id = ?1",
            params![individual_id.as_str()],
            |r| r.get(0),
        )?;
        Ok(count > 0)
    }

    // ---- Events & Launch Budgets (Section 10.5) ----

    pub fn record_event(
        &self,
        individual_id: Option<&IndividualId>,
        generation: Option<u32>,
        event_type: &str,
        detail: &serde_json::Value,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "INSERT INTO runtime_events (individual_id, generation, event_type, detail_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                individual_id.map(|i| i.as_str()),
                generation,
                event_type,
                detail.to_string(),
                now
            ],
        )?;
        Ok(())
    }

    pub fn list_events(
        &self,
        individual_id: Option<&IndividualId>,
        limit: usize,
    ) -> Result<Vec<RuntimeEvent>> {
        let mut out = Vec::new();
        if let Some(ind) = individual_id {
            let mut stmt = self.conn.prepare(
                "SELECT id, individual_id, generation, event_type, detail_json, created_at
                 FROM runtime_events WHERE individual_id = ?1 ORDER BY id DESC LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![ind.as_str(), limit as i64], row_to_event)?;
            for r in rows {
                out.push(r?);
            }
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT id, individual_id, generation, event_type, detail_json, created_at
                 FROM runtime_events ORDER BY id DESC LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![limit as i64], row_to_event)?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    pub fn record_launch(
        &self,
        work_scope: &WorkScopeId,
        individual_id: &IndividualId,
        generation: u32,
        auto_launched: bool,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "INSERT INTO launch_log (work_scope, individual_id, generation, auto_launched, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                work_scope.as_str(),
                individual_id.as_str(),
                generation,
                if auto_launched { 1 } else { 0 },
                now
            ],
        )?;
        Ok(())
    }

    pub(crate) fn shells_launched_by(
        &self,
        actor: &IndividualId,
        scope: &WorkScopeId,
    ) -> Result<Vec<IndividualId>> {
        let mut stmt = self.conn.prepare(
            "SELECT i.id FROM individuals i
             WHERE i.work_scope = ?1 AND i.kind = 'shell' AND EXISTS (
                 SELECT 1 FROM operations o
                 WHERE o.kind = 'start_shell' AND o.status = 'committed' AND o.actor_individual_id = ?2
                   AND json_extract(o.result_json, '$.individual_id') = i.id
             )",
        )?;
        let rows = stmt.query_map(params![scope.as_str(), actor.as_str()], |row| {
            row.get::<_, String>(0)
        })?;
        rows.map(|row| IndividualId::parse(row?)).collect()
    }

    pub(crate) fn discard_uncommitted_generation(
        &self,
        id: &IndividualId,
        generation: u32,
    ) -> Result<()> {
        self.conn.execute(
            "DELETE FROM generations WHERE individual_id = ?1 AND number = ?2 AND EXISTS (
                SELECT 1 FROM individuals WHERE id = ?1 AND current_generation < ?2
            )",
            params![id.as_str(), generation],
        )?;
        Ok(())
    }

    pub(crate) fn discard_launch(&self, id: &IndividualId, generation: u32) -> Result<()> {
        self.conn.execute(
            "DELETE FROM launch_log WHERE individual_id = ?1 AND generation = ?2",
            params![id.as_str(), generation],
        )?;
        Ok(())
    }

    pub fn count_active_llm_individuals(&self) -> Result<u32> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM individuals i
             JOIN generations g ON i.id = g.individual_id AND i.current_generation = g.number
             WHERE i.kind = 'llm' AND g.runtime_state IN ('prepared','starting','running','waiting','stopping')",
            [],
            |r| r.get(0),
        )?;
        Ok(count as u32)
    }

    pub fn count_generations_in_scope(&self, scope: &WorkScopeId) -> Result<u32> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM launch_log WHERE work_scope = ?1",
            params![scope.as_str()],
            |r| r.get(0),
        )?;
        Ok(count as u32)
    }

    pub fn count_auto_launches_in_scope(&self, scope: &WorkScopeId) -> Result<u32> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM launch_log WHERE work_scope = ?1 AND auto_launched = 1",
            params![scope.as_str()],
            |r| r.get(0),
        )?;
        Ok(count as u32)
    }

    pub fn count_auto_launches_last_hour(&self) -> Result<u32> {
        let cutoff = (Utc::now() - Duration::hours(1)).to_rfc3339();
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM launch_log WHERE auto_launched = 1 AND created_at >= ?1",
            params![cutoff],
            |r| r.get(0),
        )?;
        Ok(count as u32)
    }

    pub fn find_active_llm_using_workdir(
        &self,
        workdir: &str,
        exclude_individual: Option<&IndividualId>,
    ) -> Result<Vec<IndividualId>> {
        let mut stmt = self.conn.prepare(
            "SELECT i.id FROM individuals i
             JOIN generations g ON i.id = g.individual_id AND i.current_generation = g.number
             WHERE i.kind = 'llm' AND i.workdir = ?1
               AND g.runtime_state IN ('prepared','starting','running','waiting','stopping')",
        )?;
        let rows = stmt.query_map(params![workdir], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            let id = IndividualId::parse(r?)?;
            if exclude_individual != Some(&id) {
                out.push(id);
            }
        }
        Ok(out)
    }

    // ---- Local Work ----

    pub fn upsert_local_work(&self, work: &LocalWorkRecord) -> Result<()> {
        self.conn.execute(
            "INSERT INTO local_work (
                work_id, work_scope, individual_id, objective, criteria_json, constraints_json,
                artifact_refs_json, knowledge_refs_json, work_state, checkpoint_json, outcome_json,
                blocker_reason, blocker_unblock_condition, created_at, updated_at,
                paths_json, exclusions_json, instructions
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)
             ON CONFLICT(work_id) DO UPDATE SET
                work_scope = excluded.work_scope,
                individual_id = excluded.individual_id,
                objective = excluded.objective,
                criteria_json = excluded.criteria_json,
                constraints_json = excluded.constraints_json,
                artifact_refs_json = excluded.artifact_refs_json,
                knowledge_refs_json = excluded.knowledge_refs_json,
                work_state = excluded.work_state,
                checkpoint_json = excluded.checkpoint_json,
                outcome_json = excluded.outcome_json,
                blocker_reason = excluded.blocker_reason,
                blocker_unblock_condition = excluded.blocker_unblock_condition,
                updated_at = excluded.updated_at,
                paths_json = excluded.paths_json,
                exclusions_json = excluded.exclusions_json,
                instructions = excluded.instructions",
            params![
                work.work_id,
                work.work_scope.as_str(),
                work.individual_id.as_ref().map(|i| i.as_str()),
                work.objective,
                serde_json::to_string(&work.criteria)?,
                serde_json::to_string(&work.constraints)?,
                serde_json::to_string(&work.artifact_refs)?,
                serde_json::to_string(&work.knowledge_refs)?,
                work.work_state.as_str(),
                work.checkpoint_json,
                work.outcome_json,
                work.blocker_reason,
                work.blocker_unblock_condition,
                work.created_at.to_rfc3339(),
                work.updated_at.to_rfc3339(),
                serde_json::to_string(&work.paths)?,
                serde_json::to_string(&work.exclusions)?,
                work.instructions,
            ],
        )?;
        Ok(())
    }

    pub(crate) fn update_open_local_work(&self, work: &LocalWorkRecord) -> Result<()> {
        let changed = self.conn.execute(
            "UPDATE local_work SET artifact_refs_json = ?1, work_state = ?2, checkpoint_json = ?3,
                outcome_json = ?4, blocker_reason = ?5, blocker_unblock_condition = ?6, updated_at = ?7
             WHERE work_id = ?8 AND work_state NOT IN ('completed', 'blocked', 'canceled')",
            params![
                serde_json::to_string(&work.artifact_refs)?, work.work_state.as_str(),
                work.checkpoint_json, work.outcome_json, work.blocker_reason,
                work.blocker_unblock_condition, work.updated_at.to_rfc3339(), work.work_id,
            ],
        )?;
        if changed == 0 {
            return Err(GyumuError::Conflict(format!(
                "local work '{}' is no longer open",
                work.work_id
            )));
        }
        Ok(())
    }

    pub fn get_local_work(&self, work_id: &str) -> Result<Option<LocalWorkRecord>> {
        self.conn
            .query_row(
                "SELECT work_id, work_scope, individual_id, objective, criteria_json, constraints_json,
                        artifact_refs_json, knowledge_refs_json, work_state, checkpoint_json, outcome_json,
                        blocker_reason, blocker_unblock_condition, created_at, updated_at,
                        paths_json, exclusions_json, instructions
                 FROM local_work WHERE work_id = ?1",
                params![work_id],
                row_to_local_work,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn list_local_work_by_scope(&self, scope: &WorkScopeId) -> Result<Vec<LocalWorkRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT work_id, work_scope, individual_id, objective, criteria_json, constraints_json,
                    artifact_refs_json, knowledge_refs_json, work_state, checkpoint_json, outcome_json,
                    blocker_reason, blocker_unblock_condition, created_at, updated_at,
                    paths_json, exclusions_json, instructions
             FROM local_work WHERE work_scope = ?1 ORDER BY created_at ASC",
        )?;
        let rows = stmt.query_map(params![scope.as_str()], row_to_local_work)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    // ---- Fidelity Verifications (GYUMU x FIDEL) ----

    pub fn upsert_verification(&self, row: &VerificationRow) -> Result<()> {
        self.conn.execute(
            "INSERT INTO verifications (
                verify_id, work_scope, work_ref_backend, work_ref_id,
                implementer_id, implementer_generation, reviewer_id, reviewer_generation,
                status, snapshot_hash, bundle_path, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(verify_id) DO UPDATE SET
                reviewer_id = excluded.reviewer_id,
                reviewer_generation = excluded.reviewer_generation,
                status = excluded.status,
                snapshot_hash = excluded.snapshot_hash,
                bundle_path = excluded.bundle_path,
                updated_at = excluded.updated_at",
            params![
                row.verify_id,
                row.work_scope.as_str(),
                row.work_ref.as_ref().map(|w| w.backend.as_str()),
                row.work_ref.as_ref().map(|w| w.reference.as_str()),
                row.implementer_id.as_str(),
                row.implementer_generation,
                row.reviewer_id.as_ref().map(|r| r.as_str()),
                row.reviewer_generation,
                row.status.as_str(),
                row.snapshot_hash,
                row.bundle_path,
                row.created_at.to_rfc3339(),
                row.updated_at.to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    pub fn get_verification(&self, verify_id: &str) -> Result<Option<VerificationRow>> {
        self.conn
            .query_row(
                "SELECT verify_id, work_scope, work_ref_backend, work_ref_id,
                        implementer_id, implementer_generation, reviewer_id, reviewer_generation,
                        status, snapshot_hash, bundle_path, created_at, updated_at
                 FROM verifications WHERE verify_id = ?1",
                params![verify_id],
                row_to_verification,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn list_verifications(&self, limit: usize) -> Result<Vec<VerificationRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT verify_id, work_scope, work_ref_backend, work_ref_id,
                    implementer_id, implementer_generation, reviewer_id, reviewer_generation,
                    status, snapshot_hash, bundle_path, created_at, updated_at
             FROM verifications ORDER BY updated_at DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], row_to_verification)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn list_verifications_by_scope(&self, scope: &WorkScopeId) -> Result<Vec<VerificationRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT verify_id, work_scope, work_ref_backend, work_ref_id,
                    implementer_id, implementer_generation, reviewer_id, reviewer_generation,
                    status, snapshot_hash, bundle_path, created_at, updated_at
             FROM verifications WHERE work_scope = ?1 ORDER BY updated_at DESC",
        )?;
        let rows = stmt.query_map(params![scope.as_str()], row_to_verification)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn latest_verification_for_work(
        &self,
        individual_id: &IndividualId,
        work_ref: &WorkRef,
    ) -> Result<Option<VerificationRow>> {
        self.conn
            .query_row(
                "SELECT verify_id, work_scope, work_ref_backend, work_ref_id,
                        implementer_id, implementer_generation, reviewer_id, reviewer_generation,
                        status, snapshot_hash, bundle_path, created_at, updated_at
                 FROM verifications
                 WHERE implementer_id = ?1 AND work_ref_backend = ?2 AND work_ref_id = ?3
                 ORDER BY updated_at DESC, rowid DESC
                 LIMIT 1",
                params![
                    individual_id.as_str(),
                    work_ref.backend.as_str(),
                    work_ref.reference.as_str()
                ],
                row_to_verification,
            )
            .optional()
            .map_err(Into::into)
    }

    // ---- Inter-Session Messages (Bot-to-Bot / Session Conversation) ----

    pub fn insert_message(&self, msg: &SessionMessage) -> Result<()> {
        self.conn.execute(
            "INSERT INTO messages (id, work_scope, from_session, to_session, kind, body, read_at, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                msg.id.as_str(),
                msg.work_scope.as_str(),
                msg.from_session,
                msg.to_session,
                msg.kind,
                msg.body,
                msg.read_at.map(|t| t.to_rfc3339()),
                msg.created_at.to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    pub fn list_messages(
        &self,
        work_scope: Option<&WorkScopeId>,
        for_session: Option<&str>,
        unread_only: bool,
        limit: usize,
    ) -> Result<Vec<SessionMessage>> {
        let mut sql = String::from(
            "SELECT id, work_scope, from_session, to_session, kind, body, read_at, created_at
             FROM messages WHERE 1=1",
        );
        let mut args: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(scope) = work_scope {
            sql.push_str(" AND work_scope = ?");
            args.push(rusqlite::types::Value::Text(scope.as_str().to_string()));
        }
        if let Some(target) = for_session {
            sql.push_str(" AND (to_session = ? OR to_session IS NULL)");
            args.push(rusqlite::types::Value::Text(target.to_string()));
        }
        if unread_only {
            sql.push_str(" AND read_at IS NULL");
        }
        sql.push_str(" ORDER BY created_at ASC LIMIT ?");
        args.push(rusqlite::types::Value::Integer(limit as i64));

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(args), row_to_message)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn mark_messages_read(&self, ids: &[MessageId]) -> Result<usize> {
        let now = Utc::now().to_rfc3339();
        let mut updated = 0usize;
        for id in ids {
            updated += self.conn.execute(
                "UPDATE messages SET read_at = ?1 WHERE id = ?2 AND read_at IS NULL",
                params![now, id.as_str()],
            )?;
        }
        Ok(updated)
    }

    pub(crate) fn connection(&self) -> &Connection {
        &self.conn
    }
}

pub(crate) fn contains_lease_token(text: &str) -> bool {
    text.match_indices(LEASE_TOKEN_PREFIX)
        .any(|(offset, prefix)| {
            text[offset + prefix.len()..]
                .get(..65)
                .and_then(|token| token.split_once('-'))
                .is_some_and(|(first, second)| {
                    [first, second].iter().all(|part| {
                        part.len() == 32 && part.bytes().all(|byte| byte.is_ascii_hexdigit())
                    })
                })
        })
}

fn operation_payload_hash(kind: &str, payload_json: &str) -> Result<String> {
    if kind == "rebirth" {
        let mut payload: serde_json::Value = serde_json::from_str(payload_json)?;
        if let Some(fields) = payload.as_object_mut() {
            fields.remove("from_generation");
        }
        return Ok(sha256_hex(&serde_json::to_string(&payload)?));
    }
    Ok(sha256_hex(payload_json))
}

pub fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    hex::encode(hasher.finalize())
}

fn parse_dt(raw: String) -> rusqlite::Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(&raw)
        .map(|d| d.with_timezone(&Utc))
        .map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
        })
}

fn row_to_individual(row: &rusqlite::Row<'_>) -> rusqlite::Result<Individual> {
    let id_s: String = row.get(0)?;
    let kind_s: String = row.get(1)?;
    let profile_s: String = row.get(2)?;
    let current_generation: u32 = row.get(3)?;
    let scope_s: String = row.get(4)?;
    let label: Option<String> = row.get(5)?;
    let workdir: String = row.get(6)?;
    let created_at = parse_dt(row.get(7)?)?;
    let updated_at = parse_dt(row.get(8)?)?;
    Ok(Individual {
        id: IndividualId::parse(id_s).map_err(to_sql_err)?,
        kind: SessionKind::parse(&kind_s).map_err(to_sql_err)?,
        profile_id: ProfileId::parse(profile_s).map_err(to_sql_err)?,
        current_generation,
        work_scope: WorkScopeId::parse(scope_s).map_err(to_sql_err)?,
        label,
        workdir,
        created_at,
        updated_at,
    })
}

fn row_to_generation(row: &rusqlite::Row<'_>) -> rusqlite::Result<Generation> {
    let id_s: String = row.get(0)?;
    let number: u32 = row.get(1)?;
    let prov_s: String = row.get(2)?;
    let provider_session_id: Option<String> = row.get(3)?;
    let wb: Option<String> = row.get(4)?;
    let wr: Option<String> = row.get(5)?;
    let state_s: String = row.get(6)?;
    let context_manifest_hash: String = row.get(7)?;
    let pid_json: Option<String> = row.get(8)?;
    let created_at = parse_dt(row.get(9)?)?;
    let updated_at = parse_dt(row.get(10)?)?;
    let work_ref = match (wb, wr) {
        (Some(backend), Some(reference)) => Some(WorkRef { backend, reference }),
        _ => None,
    };
    let process_identity = match pid_json {
        Some(j) => Some(serde_json::from_str(&j).map_err(to_sql_err)?),
        None => None,
    };
    Ok(Generation {
        individual_id: IndividualId::parse(id_s).map_err(to_sql_err)?,
        number,
        provider: ProviderKind::parse(&prov_s).map_err(to_sql_err)?,
        provider_session_id,
        work_ref,
        runtime_state: RuntimeState::parse(&state_s).map_err(to_sql_err)?,
        context_manifest_hash,
        process_identity,
        created_at,
        updated_at,
    })
}

fn row_to_terminal_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<TerminalSession> {
    let id_s: String = row.get(0)?;
    Ok(TerminalSession {
        individual_id: IndividualId::parse(id_s).map_err(to_sql_err)?,
        backend: row.get(1)?,
        socket_name: row.get(2)?,
        session_handle: row.get(3)?,
        ai_handle: row.get(4)?,
        shell_handle: row.get(5)?,
        updated_at: parse_dt(row.get(6)?)?,
    })
}

fn row_to_operation(row: &rusqlite::Row<'_>) -> rusqlite::Result<OperationRecord> {
    let op_s: String = row.get(0)?;
    let status_s: String = row.get(4)?;
    Ok(OperationRecord {
        operation_id: OperationId::parse(op_s).map_err(to_sql_err)?,
        kind: row.get(1)?,
        payload_hash: row.get(2)?,
        payload_json: row.get(3)?,
        status: OperationStatus::parse(&status_s).map_err(to_sql_err)?,
        result_json: row.get(5)?,
        error_message: row.get(6)?,
        actor_individual_id: row.get(7)?,
        created_at: parse_dt(row.get(8)?)?,
        updated_at: parse_dt(row.get(9)?)?,
    })
}

fn row_to_lease(row: &rusqlite::Row<'_>) -> rusqlite::Result<LeaseRecord> {
    let id_s: String = row.get(1)?;
    let active_i: i64 = row.get(4)?;
    let revoked_raw: Option<String> = row.get(6)?;
    Ok(LeaseRecord {
        lease_token: row.get(0)?,
        individual_id: IndividualId::parse(id_s).map_err(to_sql_err)?,
        generation: row.get(2)?,
        ai_pid: row.get(3)?,
        active: active_i != 0,
        created_at: parse_dt(row.get(5)?)?,
        revoked_at: revoked_raw.map(parse_dt).transpose()?,
    })
}

fn row_to_event(row: &rusqlite::Row<'_>) -> rusqlite::Result<RuntimeEvent> {
    Ok(RuntimeEvent {
        id: row.get(0)?,
        individual_id: row.get(1)?,
        generation: row.get(2)?,
        event_type: row.get(3)?,
        detail_json: row.get(4)?,
        created_at: parse_dt(row.get(5)?)?,
    })
}

fn row_to_local_work(row: &rusqlite::Row<'_>) -> rusqlite::Result<LocalWorkRecord> {
    let scope_s: String = row.get(1)?;
    let ind_s: Option<String> = row.get(2)?;
    let criteria_s: String = row.get(4)?;
    let constraints_s: String = row.get(5)?;
    let artifacts_s: String = row.get(6)?;
    let knowledge_s: String = row.get(7)?;
    let state_s: String = row.get(8)?;
    let paths_s: String = row.get(15)?;
    let exclusions_s: String = row.get(16)?;
    Ok(LocalWorkRecord {
        work_id: row.get(0)?,
        work_scope: WorkScopeId::parse(scope_s).map_err(to_sql_err)?,
        individual_id: ind_s
            .map(|s| IndividualId::parse(s).map_err(to_sql_err))
            .transpose()?,
        objective: row.get(3)?,
        criteria: serde_json::from_str(&criteria_s).map_err(to_sql_err)?,
        constraints: serde_json::from_str(&constraints_s).map_err(to_sql_err)?,
        paths: serde_json::from_str(&paths_s).map_err(to_sql_err)?,
        exclusions: serde_json::from_str(&exclusions_s).map_err(to_sql_err)?,
        instructions: row.get(17)?,
        artifact_refs: serde_json::from_str(&artifacts_s).map_err(to_sql_err)?,
        knowledge_refs: serde_json::from_str(&knowledge_s).map_err(to_sql_err)?,
        work_state: WorkState::parse(&state_s).map_err(to_sql_err)?,
        checkpoint_json: row.get(9)?,
        outcome_json: row.get(10)?,
        blocker_reason: row.get(11)?,
        blocker_unblock_condition: row.get(12)?,
        created_at: parse_dt(row.get(13)?)?,
        updated_at: parse_dt(row.get(14)?)?,
    })
}

fn row_to_verification(row: &rusqlite::Row<'_>) -> rusqlite::Result<VerificationRow> {
    let scope_s: String = row.get(1)?;
    let backend: Option<String> = row.get(2)?;
    let ref_id: Option<String> = row.get(3)?;
    let work_ref = match (backend, ref_id) {
        (Some(b), Some(r)) => Some(WorkRef {
            backend: b,
            reference: r,
        }),
        _ => None,
    };
    let impl_s: String = row.get(4)?;
    let rev_s: Option<String> = row.get(6)?;
    let status_s: String = row.get(8)?;
    Ok(VerificationRow {
        verify_id: row.get(0)?,
        work_scope: WorkScopeId::parse(scope_s).map_err(to_sql_err)?,
        work_ref,
        implementer_id: IndividualId::parse(impl_s).map_err(to_sql_err)?,
        implementer_generation: row.get(5)?,
        reviewer_id: rev_s
            .map(|s| IndividualId::parse(s).map_err(to_sql_err))
            .transpose()?,
        reviewer_generation: row.get(7)?,
        status: VerifyStatus::parse(&status_s).map_err(to_sql_err)?,
        snapshot_hash: row.get(9)?,
        bundle_path: row.get(10)?,
        created_at: parse_dt(row.get(11)?)?,
        updated_at: parse_dt(row.get(12)?)?,
    })
}

fn row_to_message(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionMessage> {
    let scope_s: String = row.get(1)?;
    let read_raw: Option<String> = row.get(6)?;
    Ok(SessionMessage {
        id: MessageId::from_raw(row.get(0)?),
        work_scope: WorkScopeId::parse(scope_s).map_err(to_sql_err)?,
        from_session: row.get(2)?,
        to_session: row.get(3)?,
        kind: row.get(4)?,
        body: row.get(5)?,
        read_at: read_raw.map(parse_dt).transpose()?,
        created_at: parse_dt(row.get(7)?)?,
    })
}

fn to_sql_err<E: std::error::Error + Send + Sync + 'static>(e: E) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_operation_begin_has_one_winner() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("runtime.db");
        let ready = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            let workers: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        let id = OperationId::parse("concurrent-start").unwrap();
                        ready.wait();
                        let store = RuntimeStore::open(&db).unwrap();
                        let operation =
                            store.begin_operation(&id, "start_llm", "{}", None).unwrap();
                        assert!(matches!(
                            store.begin_operation(&id, "start_llm", "{\"different\":true}", None),
                            Err(GyumuError::Conflict(_))
                        ));
                        matches!(operation, OperationBegin::Proceed(_))
                    })
                })
                .collect();
            assert_eq!(
                workers
                    .into_iter()
                    .map(|worker| worker.join().unwrap())
                    .filter(|won| *won)
                    .count(),
                1
            );
        });
    }

    #[test]
    fn rebirth_claim_and_stale_recovery_check_generation_and_lock_owner() {
        let store = RuntimeStore::open(Path::new(":memory:")).unwrap();
        let id = IndividualId::parse("gym-fixture").unwrap();
        let now = Utc::now();
        store
            .insert_individual(&Individual {
                id: id.clone(),
                kind: SessionKind::Llm,
                profile_id: ProfileId::default_profile(),
                current_generation: 2,
                work_scope: WorkScopeId::generate(),
                label: None,
                workdir: ".".into(),
                created_at: now,
                updated_at: now,
            })
            .unwrap();
        let op = OperationId::parse("rebirth-fixture").unwrap();
        let other = OperationId::parse("other-owner").unwrap();
        let payload = |generation: u32| {
            serde_json::json!({
                "individual_id": id, "from_generation": generation, "request": {"reason": "handoff"}
            })
            .to_string()
        };
        store
            .begin_operation(&op, "rebirth", &payload(2), Some(id.as_str()))
            .unwrap();
        store
            .update_operation_status(&op, OperationStatus::IntentPersisted, None, None)
            .unwrap();
        store.acquire_transition_lock(&id, &other).unwrap();
        let worker = ProcessIdentity {
            pid: 123,
            start_time_ticks: Some(456),
            tmux_pane_id: None,
        };
        assert!(store.claim_rebirth(&id, &op, 2, &worker).is_err());
        store.release_transition_lock(&id, &other).unwrap();
        store.acquire_transition_lock(&id, &op).unwrap();
        assert!(store.claim_rebirth(&id, &op, 1, &worker).is_err());
        store.claim_rebirth(&id, &op, 2, &worker).unwrap();
        assert!(store.claim_rebirth(&id, &op, 2, &worker).is_err());
        assert!(!store.clear_stale_transition(&id, &op, None, 2).unwrap());
        let (_, worker_json) = store.transition_owner(&id).unwrap().unwrap();
        assert!(
            !store
                .clear_stale_transition(&id, &other, worker_json.as_deref(), 2)
                .unwrap()
        );
        assert!(
            store
                .clear_stale_transition(&id, &op, worker_json.as_deref(), 2)
                .unwrap()
        );
        assert!(!store.has_transition_lock(&id).unwrap());
        assert!(
            !store
                .clear_stale_transition(&id, &op, worker_json.as_deref(), 2)
                .unwrap()
        );
        assert!(matches!(
            store.begin_operation(&op, "rebirth", &payload(3), Some(id.as_str())).unwrap(),
            OperationBegin::Replay(record) if record.status == OperationStatus::ReconciliationRequired
        ));
    }
}
