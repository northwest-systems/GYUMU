use chrono::Utc;
use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::store::{RuntimeStore, sha256_hex};

use super::local::LocalContextManager;
use super::{
    BlockerReport, Checkpoint, ContextManager, ContextManagerCapabilities, ContextManagerDoctor,
    ContextManagerSettings, ContextManagerSyncReport, Outcome, ScopeCollection, SetWorkRequest,
    SuccessorRequest, WorkContext,
};
use crate::core::error::{GyumuError, Result};
use crate::core::ids::{OperationId, WorkScopeId};
use crate::core::model::{OperationStatus, WorkRef, WorkState};

pub(super) const BACKEND: &str = "ttjcore";
const REPOSITORY: &str = "https://github.com/northwest-systems/TTJCore";

#[derive(Debug, Default, Clone, Deserialize)]
pub(crate) struct LegacySettings {
    ttj: Option<LegacyConnection>,
}

#[derive(Debug, Clone, Deserialize)]
struct LegacyConnection {
    home: Option<String>,
    profile: Option<String>,
    project: Option<String>,
}

pub(super) fn normalize_settings(settings: &mut ContextManagerSettings) {
    if settings.backend.as_deref() == Some("ttj") {
        settings.backend = Some(BACKEND.to_owned());
    }
    if let Some(previous) = settings.legacy.ttj.take() {
        settings.home = settings.home.take().or(previous.home);
        settings.profile = settings.profile.take().or(previous.profile);
        settings.project = settings.project.take().or(previous.project);
    }
}

#[allow(dead_code)]
pub(super) fn remove_legacy_field(table: &mut toml::Table, key: &str) {
    if matches!(key, "home" | "profile" | "project")
        && let Some(previous) = table.get_mut("ttj").and_then(toml::Value::as_table_mut)
    {
        previous.remove(key);
    }
}

pub(super) fn supports_backend(backend: &str) -> bool {
    matches!(backend, BACKEND | "ttj")
}

struct PendingUpdate {
    operation: String,
    action: String,
    target: String,
    payload: String,
}

struct ConnectionSettings {
    binary: PathBuf,
    home: Option<String>,
    profile: Option<String>,
    project: Option<String>,
}

#[derive(Debug)]
struct TtjSnapshot {
    pub project_id: String,
    pub task_id: String,
    pub ticket_id: String,
    pub ticket_revision: i64,
    pub ticket_title: String,
    pub ticket_status: String,
    pub worker_id: String,
    pub paths: Vec<String>,
    pub exclusions: Vec<String>,
    pub artifacts: Vec<String>,
    pub knowledges: Vec<String>,
    pub job_id: Option<String>,
    pub job_revision: Option<i64>,
    pub job_title: Option<String>,
    pub job_criteria: Vec<String>,
    pub job_instructions: Option<String>,
    pub job_status: Option<String>,
    pub context: Vec<String>,
    pub resume: Option<String>,
    pub result: Option<String>,
}

/// Official TTJ 2.0.0 / TTJCore v0.3.1 adapter over `ttjcore` CLI / port-free local IPC.
/// Never touches TTJCore's SQLite files directly, and never creates TTJ Session records.
pub struct TtjCoreContextManager<'a> {
    cfg: ConnectionSettings,
    store: &'a RuntimeStore,
}

impl<'a> TtjCoreContextManager<'a> {
    pub(super) fn new(settings: &ContextManagerSettings, store: &'a RuntimeStore) -> Self {
        Self {
            cfg: ConnectionSettings {
                binary: installed_binary(),
                home: settings.home.clone().or_else(|| {
                    if settings.profile.is_none() {
                        std::env::var("TTJCORE_HOME").ok()
                    } else {
                        None
                    }
                }),
                profile: settings.profile.clone(),
                project: settings.project.clone(),
            },
            store,
        }
    }

    fn base_cmd(&self) -> Command {
        self.command(&self.cfg.binary)
    }

    fn command(&self, binary: &Path) -> Command {
        let mut cmd = Command::new(binary);
        if let Some(h) = &self.cfg.home {
            cmd.arg("--home").arg(h);
        } else if let Some(p) = &self.cfg.profile {
            cmd.arg("--profile").arg(p);
        }
        cmd
    }

    fn verify_protocol(&self, binary: &Path) -> Result<()> {
        let output = checked_output(
            "ttjcore methods",
            self.command(binary).arg("methods").output(),
        )?;
        let methods: Value = serde_json::from_slice(&output.stdout)?;
        let names = methods["result"]["methods"].as_array();
        let required = [
            "ticket.snapshot",
            "handoff.set",
            "status.set",
            "task.create_one_shot",
            "worker.create",
            "artifact.create",
            "finding.report",
        ];
        if methods["protocol"] == "TTJ/2.0.0"
            && required.iter().all(|method| {
                names.is_some_and(|entries| {
                    entries
                        .iter()
                        .any(|entry| entry["name"].as_str() == Some(*method))
                })
            })
        {
            return Ok(());
        }
        Err(GyumuError::External {
            tool: BACKEND.to_owned(),
            message: "TTJ/2.0.0 with all required methods is unavailable (TTJCore 0.3.1 or compatible required)".to_owned(),
        })
    }

    /// Call an existing running TTJCore daemon via `ttjcore call`.
    /// Does NOT auto-start a stopped daemon so TTJ outage scenarios (T35/T36) are accurately detected.
    fn call_rpc(&self, method: &str, params: &Value) -> Result<Value> {
        let params_str = serde_json::to_string(params)?;
        let out = self
            .base_cmd()
            .arg("call")
            .arg(method)
            .arg("--params")
            .arg(&params_str)
            .output()
            .map_err(|e| GyumuError::External {
                tool: "ttjcore IPC".to_string(),
                message: format!("failed to run ttjcore: {e}"),
            })?;

        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();

        if !out.status.success() {
            // Try parsing JSON-RPC error if exit code is 2.
            if let Ok(v) = serde_json::from_str::<Value>(&stdout) {
                if let Some(err) = v.get("error") {
                    let code = err["code"].as_i64().unwrap_or(0);
                    let msg = err["message"].as_str().unwrap_or("TTJCore RPC error");
                    return match code {
                        -32004 => Err(GyumuError::NotFound(format!("TTJCore: {msg}"))),
                        -32009 => Err(GyumuError::Conflict(format!("TTJCore conflict: {msg}"))),
                        -32010 => Err(GyumuError::Conflict(format!("TTJ rule violation: {msg}"))),
                        -32001 => Err(GyumuError::Unauthorized(format!("TTJCore auth: {msg}"))),
                        _ => Err(GyumuError::External {
                            tool: "ttjcore".to_string(),
                            message: format!("RPC error {code}: {msg}"),
                        }),
                    };
                }
            }
            return Err(GyumuError::External {
                tool: "ttjcore IPC".to_string(),
                message: if !stderr.is_empty() {
                    stderr
                } else if !stdout.is_empty() {
                    stdout
                } else {
                    format!("ttjcore call {method} failed with status {}", out.status)
                },
            });
        }

        let resp: Value = serde_json::from_str(&stdout).map_err(|e| GyumuError::External {
            tool: "ttjcore IPC".to_string(),
            message: format!("invalid JSON response from ttjcore call {method}: {e} ({stdout})"),
        })?;
        if let Some(err) = resp.get("error") {
            let msg = err["message"].as_str().unwrap_or("TTJCore RPC error");
            return Err(GyumuError::External {
                tool: "ttjcore".to_string(),
                message: msg.to_string(),
            });
        }
        resp.get("result")
            .cloned()
            .ok_or_else(|| GyumuError::External {
                tool: "ttjcore IPC".to_string(),
                message: format!("missing result in ttjcore response for {method}"),
            })
    }

    fn is_connection_error(err: &GyumuError) -> bool {
        matches!(err, GyumuError::External { tool, .. } if tool == "ttjcore IPC")
    }

    /// T33: Atomically fetch Project/Ticket/Task/Job/Run/context via `ticket.snapshot` (TTJ/2.0.0).
    fn ticket_snapshot(&self, ticket_or_job_id: &str) -> Result<TtjSnapshot> {
        let res = self.call_rpc("ticket.snapshot", &json!({ "id": ticket_or_job_id }))?;
        let task = &res["task"];
        let ticket = &res["ticket"];
        let job = &res["job"];

        let task_rec = &task["record"];
        let ticket_rec = &ticket["record"];
        let job_rec = &job["record"];

        let project_id = required_id(&res["project"], "ticket.snapshot")?;
        let task_id = required_id(&task_rec["id"], "ticket.snapshot")?;

        let ticket_id = required_id(&ticket_rec["id"], "ticket.snapshot")?;
        let ticket_revision = ticket["revision"].as_i64().unwrap_or(0);
        let ticket_title = ticket_rec["title"].as_str().unwrap_or("").to_string();
        let ticket_status = ticket_rec["status"].as_str().unwrap_or("todo").to_string();
        let worker_id = required_id(&ticket_rec["worker"], "ticket.snapshot")?;

        let mut paths = json_str_array(&ticket_rec["paths"]);
        for p in json_str_array(&job_rec["paths"]) {
            if !paths.contains(&p) {
                paths.push(p);
            }
        }
        let exclusions = json_str_array(&ticket_rec["exclusions"]);
        let mut artifacts = json_str_array(&task_rec["artifacts"]);
        for a in json_str_array(&job_rec["evidence"]) {
            if !artifacts.contains(&a) {
                artifacts.push(a);
            }
        }
        let knowledges = json_str_array(&ticket_rec["knowledges"]);

        let job_id = job_rec["id"].as_str().map(ToString::to_string);
        let job_revision = job["revision"].as_i64();
        let job_title = job_rec["title"].as_str().map(ToString::to_string);
        let job_criteria = json_str_array(&job_rec["criteria"]);
        let job_instructions = job_rec["instructions"].as_str().map(ToString::to_string);
        let job_status = job_rec["status"].as_str().map(ToString::to_string);
        let context = json_str_array(&res["context"]);
        let resume = job_rec["resume"].as_str().map(str::to_owned);
        let result = job_rec["result"].as_str().map(str::to_owned);

        Ok(TtjSnapshot {
            project_id,
            task_id,
            ticket_id,
            ticket_revision,
            ticket_title,
            ticket_status,
            worker_id,
            paths,
            exclusions,
            artifacts,
            knowledges,
            job_id,
            job_revision,
            job_title,
            job_criteria,
            job_instructions,
            job_status,
            context,
            resume,
            result,
        })
    }

    fn load_work_context(&self, ticket_or_job_id: &str) -> Result<WorkContext> {
        let snap = self.ticket_snapshot(ticket_or_job_id)?;
        let objective = snap
            .job_title
            .clone()
            .unwrap_or_else(|| snap.ticket_title.clone());
        let criteria = if !snap.job_criteria.is_empty() {
            snap.job_criteria.clone()
        } else {
            vec![format!("Complete work reference {}", snap.ticket_id)]
        };
        let work_state = map_ttj_status(
            snap.job_status
                .as_deref()
                .unwrap_or(snap.ticket_status.as_str()),
        );
        let checkpoint = if snap.context.is_empty() {
            None
        } else {
            Some(Checkpoint {
                summary: snap.context.join("\n---\n"),
                next_step: snap.resume.or_else(|| {
                    snap.job_id
                        .as_ref()
                        .map(|job| format!("Continue job {job} on reference {}", snap.ticket_id))
                }),
                artifact_refs: snap.artifacts.clone(),
            })
        };

        let mut context = WorkContext {
            reference: WorkRef {
                backend: BACKEND.to_owned(),
                reference: snap.ticket_id.clone(),
            },
            scope_id: snap.task_id,
            objective,
            criteria,
            constraints: snap.exclusions.clone(),
            paths: snap.paths,
            exclusions: snap.exclusions,
            instructions: snap.job_instructions,
            artifact_refs: snap.artifacts,
            knowledge_refs: snap.knowledges,
            work_state,
            checkpoint,
            result: snap.result,
        };
        self.initialize_storage()?;
        let fields: Option<String> = self
            .store
            .connection()
            .query_row(
                "SELECT fields FROM ttj_slot_context WHERE reference = ?1",
                [&context.reference.reference],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(fields) = fields {
            let fields: SetWorkRequest = serde_json::from_str(&fields)?;
            context.objective = fields.objective;
            context.criteria = fields.criteria;
            for constraint in fields.constraints {
                if !context.constraints.contains(&constraint) {
                    context.constraints.push(constraint);
                }
            }
            for path in fields.paths {
                if !context.paths.contains(&path) {
                    context.paths.push(path);
                }
            }
            for exclusion in fields.exclusions {
                if !context.exclusions.contains(&exclusion) {
                    context.exclusions.push(exclusion);
                }
            }
            if fields.instructions.is_some() {
                context.instructions = fields.instructions;
            }
            for artifact in fields.artifact_refs {
                if !context.artifact_refs.contains(&artifact) {
                    context.artifact_refs.push(artifact);
                }
            }
            for knowledge in fields.knowledge_refs {
                if !context.knowledge_refs.contains(&knowledge) {
                    context.knowledge_refs.push(knowledge);
                }
            }
        }
        Ok(context)
    }

    /// T34: Scoped `Ticket.handoff` update via `handoff.set` preserving `worker`, Ticket, and Job plan.
    /// Used on GYUMU rebirth/checkpoint so conversation resets NEVER cancel or recreate the Ticket.
    fn handoff_params(
        &self,
        ticket_id: &str,
        summary: &str,
        stop_position: Option<&str>,
        blockers: &[String],
        operation_id: &OperationId,
    ) -> Result<Value> {
        let snap = self.ticket_snapshot(ticket_id)?;
        if matches!(snap.ticket_status.as_str(), "completed" | "canceled") {
            return Err(GyumuError::Conflict(format!(
                "cannot update handoff on terminal TTJ ticket '{}' ({})",
                snap.ticket_id, snap.ticket_status
            )));
        }

        let mut lines = vec![summary.trim().to_owned()];
        if let Some(pos) = stop_position.filter(|p| !p.trim().is_empty()) {
            lines.push(format!("Next step: {}", pos.trim()));
        }
        if !blockers.is_empty() {
            lines.push(format!("Blockers: {}", blockers.join("; ")));
        }
        let content = lines
            .into_iter()
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join("\n");

        let params = json!({
            "actor": [snap.worker_id],
            "id": snap.ticket_id,
            "revision": snap.ticket_revision,
            "content": content,
            "operation": operation_id.as_str()
        });
        Ok(params)
    }

    /// Report Job status transition (e.g. `doing`, `completed`, `blocked`) using fixed `actor: [worker]`.
    fn status_params(
        &self,
        ticket_id: &str,
        status: &str,
        result_text: Option<&str>,
        reason: Option<&str>,
        block: Option<&str>,
        evidence_artifacts: &[String],
        operation_id: &OperationId,
    ) -> Result<Value> {
        let snap = self.ticket_snapshot(ticket_id)?;
        let job_id = snap.job_id.ok_or_else(|| {
            GyumuError::Conflict(format!(
                "TTJ ticket '{}' has no current job",
                snap.ticket_id
            ))
        })?;
        let job_rev = snap.job_revision.ok_or_else(|| GyumuError::External {
            tool: "ttjcore".to_string(),
            message: "missing job revision in ticket.snapshot".to_string(),
        })?;

        let mut params = json!({
            "actor": [snap.worker_id],
            "id": job_id,
            "revision": job_rev,
            "status": status,
            "operation": operation_id.as_str()
        });
        if let Some(r) = result_text {
            params["result"] = json!(r);
        }
        if let Some(rsn) = reason {
            params["reason"] = json!(rsn);
        }
        if status == "blocked" {
            let category = match block {
                Some("ambiguity" | "defect" | "dependency" | "external") => block.unwrap(),
                _ => "external",
            };
            params["block"] = json!(category);
        }
        if !evidence_artifacts.is_empty() {
            params["evidence"] = json!(evidence_artifacts);
        }
        Ok(params)
    }

    fn create_one_shot(&self, req: &SetWorkRequest, operation: &OperationId) -> Result<WorkRef> {
        let project = match &self.cfg.project {
            Some(project) => project.clone(),
            None => {
                let database = self.store.connection().path().unwrap_or_default();
                let created = self.call_rpc(
                    "project.create",
                    &json!({
                        "actor": ["operator"],
                        "operation": format!("gyumu-project-{}", sha256_hex(database)),
                        "record": { "name": "GYUMU" }
                    }),
                )?;
                required_id(&created["value"]["record"]["id"], "project.create")?
            }
        };
        let worker_name = req
            .individual_id
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("gyumu-{operation}"));
        let worker = self.call_rpc(
            "worker.create",
            &json!({
                "actor": ["operator"],
                "operation": format!("gyumu-worker-{operation}"),
                "record": { "name": worker_name }
            }),
        )?;
        let worker_id = required_id(&worker["value"]["record"]["id"], "worker.create")?;
        let mut params = json!({
            "actor": ["operator"],
            "parent": project,
            "worker": worker_id,
            "operation": operation.as_str(),
            "record": { "title": req.objective, "criteria": req.criteria }
        });
        if !req.exclusions.is_empty() {
            params["exclusions"] = json!(req.exclusions);
        }
        let created = self.call_rpc("task.create_one_shot", &params)?;
        let ticket = &created["value"]["ticket"];
        let work = WorkRef {
            backend: BACKEND.to_owned(),
            reference: required_id(&ticket["record"]["id"], "task.create_one_shot")?,
        };
        self.save_context_fields(&work, req)?;
        Ok(work)
    }

    // User-supplied slot fields are scoped to this GYUMU project. Remote job plans
    // stay authoritative for references that have no explicit GYUMU slot edit.
    fn save_context_fields(&self, work: &WorkRef, req: &SetWorkRequest) -> Result<()> {
        self.initialize_storage()?;
        self.store.connection().execute(
            "INSERT INTO ttj_slot_context (reference, fields) VALUES (?1, ?2)
             ON CONFLICT(reference) DO UPDATE SET fields = excluded.fields",
            params![work.reference, serde_json::to_string(req)?],
        )?;
        Ok(())
    }

    fn initialize_storage(&self) -> Result<()> {
        self.store.connection().execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS ttj_outbox (
                operation_id TEXT PRIMARY KEY,
                action_kind TEXT NOT NULL,
                target_ticket_id TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                status TEXT NOT NULL,
                last_error TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );


            CREATE TABLE IF NOT EXISTS ttj_slot_setup (
                identity TEXT PRIMARY KEY,
                warnings TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS ttj_slot_context (
                reference TEXT PRIMARY KEY,
                fields TEXT NOT NULL
            );
        "#,
        )?;
        Ok(())
    }

    fn setup_identity(&self) -> String {
        serde_json::to_string(&(&self.cfg.home, &self.cfg.profile))
            .expect("serializing strings is infallible")
    }

    fn setup_warnings(&self) -> Result<Option<Vec<String>>> {
        self.initialize_storage()?;
        let value: Option<String> = self
            .store
            .connection()
            .query_row(
                "SELECT warnings FROM ttj_slot_setup WHERE identity = ?1",
                [self.setup_identity()],
                |row| row.get(0),
            )
            .optional()?;
        value
            .map(|warnings| serde_json::from_str(&warnings).map_err(Into::into))
            .transpose()
    }

    fn deliver_or_hold(
        &self,
        work: &WorkRef,
        operation: &OperationId,
        action: &str,
        mut payload: Value,
    ) -> Result<()> {
        let result = self
            .prepare_delivery(&work.reference, operation, action, &mut payload)
            .and_then(|method| self.call_rpc(method, &payload["rpc_params"]));
        if let Err(error) = &result
            && Self::is_connection_error(error)
        {
            self.initialize_storage()?;
            self.enqueue_ttj_outbox(
                operation,
                action,
                &work.reference,
                &payload.to_string(),
                &error.to_string(),
            )?;
            if self.store.get_operation(operation)?.is_some() {
                self.store.update_operation_status(
                    operation,
                    OperationStatus::ReconciliationRequired,
                    None,
                    Some(&error.to_string()),
                )?;
            }
        }
        result.map(|_| ())
    }

    fn prepare_delivery(
        &self,
        target: &str,
        operation: &OperationId,
        action: &str,
        payload: &mut Value,
    ) -> Result<&'static str> {
        let method = match action {
            "handoff" => "handoff.set",
            "status_set" => "status.set",
            _ => {
                return Err(GyumuError::InvalidArgument(format!(
                    "unknown outbox action '{action}'"
                )));
            }
        };
        if payload["rpc_params"].is_object() {
            // The previous send may have committed before its response was lost.
            return Ok(method);
        }
        let parameters = match action {
            "handoff" => self.handoff_params(
                target,
                payload["summary"].as_str().unwrap_or_default(),
                payload["stop_position"].as_str(),
                &json_str_array(&payload["blockers"]),
                operation,
            )?,
            _ => self.status_params(
                target,
                payload["status"].as_str().unwrap_or_default(),
                payload["result"].as_str(),
                payload["reason"].as_str(),
                payload["block"].as_str(),
                &json_str_array(&payload["evidence_artifacts"]),
                operation,
            )?,
        };
        payload["rpc_params"] = parameters;
        Ok(method)
    }

    fn pending(&self) -> Result<Vec<PendingUpdate>> {
        self.initialize_storage()?;
        let mut statement = self.store.connection().prepare(
            "SELECT operation_id, action_kind, target_ticket_id, payload_json
             FROM ttj_outbox WHERE status = 'pending' ORDER BY created_at, rowid",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(PendingUpdate {
                operation: row.get(0)?,
                action: row.get(1)?,
                target: row.get(2)?,
                payload: row.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
    // ---- TTJ Outbox (T36 / T37: Queue mutations safely during TTJ outage & resync idempotently) ----

    fn enqueue_ttj_outbox(
        &self,
        op_id: &OperationId,
        action_kind: &str,
        target_ticket_id: &str,
        payload_json: &str,
        last_error: &str,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        self.store.connection().execute(
            "INSERT INTO ttj_outbox (operation_id, action_kind, target_ticket_id, payload_json, status, last_error, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, 'pending', ?5, ?6, ?7)
             ON CONFLICT(operation_id) DO UPDATE SET
               last_error = excluded.last_error,
               updated_at = excluded.updated_at",
            params![
                op_id.as_str(),
                action_kind,
                target_ticket_id,
                payload_json,
                last_error,
                now,
                now
            ],
        )?;
        Ok(())
    }

    fn mark_ttj_outbox_status(
        &self,
        op_id: &OperationId,
        status: &str,
        last_error: Option<&str>,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        self.store.connection().execute(
            "UPDATE ttj_outbox SET status = ?1, last_error = ?2, updated_at = ?3 WHERE operation_id = ?4",
            params![status, last_error, now, op_id.as_str()],
        )?;
        Ok(())
    }
}

impl ContextManager for TtjCoreContextManager<'_> {
    fn initialize_if_needed(&self) -> Result<Vec<String>> {
        match self.setup_warnings()? {
            Some(warnings) => Ok(warnings),
            None => self.ensure_ready(),
        }
    }

    fn ensure_ready(&self) -> Result<Vec<String>> {
        let binary = match Command::new(&self.cfg.binary).arg("--version").output() {
            Err(error) if error.kind() == ErrorKind::NotFound => install_release()?,
            result => {
                checked_output("ttjcore --version", result)?;
                self.cfg.binary.clone()
            }
        };
        self.verify_protocol(&binary)?;
        checked_output(
            "ttjcore ensure",
            self.command(&binary).arg("ensure").output(),
        )?;
        if let Some(warnings) = self.setup_warnings()? {
            return Ok(warnings);
        }
        let warnings: Vec<_> = configure_autostart(self, &binary)
            .err()
            .into_iter()
            .map(|error| format!("Autostart registration failed: {error}"))
            .collect();
        self.store.connection().execute(
            "INSERT INTO ttj_slot_setup (identity, warnings) VALUES (?1, ?2)
             ON CONFLICT(identity) DO UPDATE SET warnings = excluded.warnings",
            params![self.setup_identity(), serde_json::to_string(&warnings)?],
        )?;
        Ok(warnings)
    }

    fn doctor(&self) -> ContextManagerDoctor {
        let version = checked_output(
            "ttjcore --version",
            Command::new(&self.cfg.binary).arg("--version").output(),
        );
        let protocol = self.verify_protocol(&self.cfg.binary);
        let compatible = protocol.is_ok();
        let pending = self.pending();
        let error = version
            .as_ref()
            .err()
            .map(ToString::to_string)
            .or_else(|| {
                protocol
                    .and_then(|()| self.call_rpc("project.list", &json!({})))
                    .err()
                    .map(|err| err.to_string())
            })
            .or_else(|| pending.as_ref().err().map(ToString::to_string));
        ContextManagerDoctor {
            backend: BACKEND.to_owned(),
            available: error.is_none(),
            version: version
                .ok()
                .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned()),
            compatible,
            supports_successor: compatible,
            pending: pending.map_or(0, |items| items.len()),
            warnings: self
                .setup_warnings()
                .unwrap_or_default()
                .unwrap_or_default(),
            error,
        }
    }

    fn capabilities(&self) -> ContextManagerCapabilities {
        ContextManagerCapabilities {
            backend: BACKEND.to_owned(),
            supports_set_work: true,
            supports_checkpoint: true,
            supports_successor: true,
            supports_scope_collect: true,
        }
    }

    fn sync(&self) -> Result<ContextManagerSyncReport> {
        let mut report = ContextManagerSyncReport::default();
        for update in self.pending()? {
            let operation = OperationId::parse(update.operation)?;
            let mut payload: Value = serde_json::from_str(&update.payload)?;
            let result = self
                .prepare_delivery(&update.target, &operation, &update.action, &mut payload)
                .and_then(|method| {
                    self.store.connection().execute(
                        "UPDATE ttj_outbox SET payload_json = ?1 WHERE operation_id = ?2",
                        params![payload.to_string(), operation.as_str()],
                    )?;
                    self.call_rpc(method, &payload["rpc_params"])
                });
            match result {
                Ok(_) => {
                    if self.store.get_operation(&operation)?.is_some() {
                        self.store.update_operation_status(
                            &operation,
                            OperationStatus::Committed,
                            Some(r#"{"ok":true}"#),
                            None,
                        )?;
                    }
                    self.mark_ttj_outbox_status(&operation, "synced", None)?;
                    report.synced.push(operation.to_string());
                }
                Err(error) => {
                    let message = error.to_string();
                    let status = if Self::is_connection_error(&error) {
                        report.still_pending.push(operation.to_string());
                        "pending"
                    } else {
                        if self.store.get_operation(&operation)?.is_some() {
                            self.store.update_operation_status(
                                &operation,
                                OperationStatus::Rejected,
                                None,
                                Some(&message),
                            )?;
                        }
                        "failed"
                    };
                    self.mark_ttj_outbox_status(&operation, status, Some(&message))?;
                    report.errors.push(format!("{operation}: {message}"));
                }
            }
        }
        Ok(report)
    }

    fn bind(&self, reference: &str) -> Result<WorkContext> {
        self.load_work_context(reference)
    }

    fn set_work(
        &self,
        existing: Option<&WorkRef>,
        req: &SetWorkRequest,
        operation: &OperationId,
    ) -> Result<WorkRef> {
        if req.objective.trim().is_empty()
            || req.criteria.is_empty()
            || req
                .criteria
                .iter()
                .any(|criterion| criterion.trim().is_empty())
        {
            return Err(GyumuError::InvalidArgument(
                "work requires an objective and non-empty criteria".to_owned(),
            ));
        }
        let Some(existing) = existing else {
            return self.create_one_shot(req, operation);
        };
        let context = self.load_context(existing)?;
        if matches!(
            context.work_state,
            WorkState::Completed | WorkState::Canceled
        ) {
            return Err(GyumuError::Conflict(format!(
                "cannot modify terminal work '{}'",
                existing.reference
            )));
        }
        self.save_context_fields(&context.reference, req)?;
        Ok(context.reference)
    }

    fn load_context(&self, work: &WorkRef) -> Result<WorkContext> {
        self.bind(&work.reference)
    }

    fn checkpoint(
        &self,
        work: &WorkRef,
        checkpoint: &Checkpoint,
        operation: &OperationId,
    ) -> Result<()> {
        let mut summary = checkpoint.summary.clone();
        if !checkpoint.artifact_refs.is_empty() {
            summary.push_str("\n\nArtifacts: ");
            summary.push_str(&checkpoint.artifact_refs.join(", "));
        }
        self.deliver_or_hold(
            work,
            operation,
            "handoff",
            json!({
                "summary": summary,
                "stop_position": checkpoint.next_step,
            }),
        )
    }

    fn prepare_successor(
        &self,
        req: &SuccessorRequest,
        operation: &OperationId,
    ) -> Result<WorkRef> {
        self.set_work(
            None,
            &SetWorkRequest {
                work_scope: req.work_scope.clone(),
                individual_id: req.individual_id.clone(),
                objective: req.objective.clone(),
                criteria: req.criteria.clone(),
                constraints: req.constraints.clone(),
                paths: req.paths.clone(),
                exclusions: req.exclusions.clone(),
                instructions: req.instructions.clone(),
                artifact_refs: req.artifact_refs.clone(),
                knowledge_refs: req.knowledge_refs.clone(),
            },
            operation,
        )
    }

    fn report_outcome(
        &self,
        work: &WorkRef,
        outcome: &Outcome,
        operation: &OperationId,
    ) -> Result<()> {
        let status = match outcome.status {
            WorkState::Completed => {
                if outcome.evidence.iter().all(|item| item.trim().is_empty()) {
                    return Err(GyumuError::InvalidArgument(
                        "completing work requires non-empty verifiable evidence".to_owned(),
                    ));
                }
                "completed"
            }
            WorkState::Canceled => "canceled",
            _ => {
                return Err(GyumuError::InvalidArgument(
                    "outcome status must be completed or canceled".to_owned(),
                ));
            }
        };
        let mut result = format!(
            "{} | evidence: {}",
            outcome.summary,
            outcome.evidence.join("; ")
        );
        if !outcome.artifact_refs.is_empty() {
            result.push_str(" | artifacts: ");
            result.push_str(&outcome.artifact_refs.join(", "));
        }
        self.deliver_or_hold(
            work,
            operation,
            "status_set",
            json!({
                "status": status,
                "result": result,
                "reason": (status == "canceled").then_some(&outcome.summary),
                "evidence_artifacts": outcome.evidence_artifacts,
            }),
        )
    }

    fn report_blocked(
        &self,
        work: &WorkRef,
        blocker: &BlockerReport,
        operation: &OperationId,
    ) -> Result<()> {
        if blocker.reason.trim().is_empty() {
            return Err(GyumuError::InvalidArgument(
                "blocker reason must not be empty".to_owned(),
            ));
        }
        let reason = match &blocker.unblock_condition {
            Some(condition) => format!("{} | unblock: {condition}", blocker.reason),
            None => blocker.reason.clone(),
        };
        self.deliver_or_hold(
            work,
            operation,
            "status_set",
            json!({ "status": "blocked", "reason": reason, "block": blocker.block }),
        )
    }

    fn record_verification_artifact(
        &self,
        work: &WorkRef,
        title: &str,
        uri: &str,
        summary: &str,
        operation: &OperationId,
    ) -> Result<Option<String>> {
        let snap = self.ticket_snapshot(&work.reference)?;
        let mut record = json!({
            "title": title,
            "kind": "report",
            "uri": uri,
            "summary": summary,
            "task": snap.task_id,
        });
        if let Some(job_id) = snap.job_id {
            record["job"] = json!(job_id);
        }
        let created = self.call_rpc(
            "artifact.create",
            &json!({
                "actor": [snap.worker_id],
                "parent": snap.project_id,
                "operation": operation.as_str(),
                "record": record,
            }),
        )?;
        Ok(created["value"]["record"]["id"]
            .as_str()
            .map(ToString::to_string))
    }

    fn report_finding(
        &self,
        work: &WorkRef,
        kind: &str,
        summary: &str,
        detail: Option<&str>,
        paths: &[String],
        operation: &OperationId,
    ) -> Result<Option<String>> {
        let snap = self.ticket_snapshot(&work.reference)?;
        let mut params = json!({
            "actor": [snap.worker_id],
            "project": snap.project_id,
            "kind": kind,
            "summary": summary,
            "tickets": [snap.ticket_id],
            "operation": operation.as_str(),
        });
        if let Some(d) = detail.filter(|s| !s.trim().is_empty()) {
            params["detail"] = json!(d);
        }
        if !paths.is_empty() {
            params["paths"] = json!(paths);
        }
        let created = self.call_rpc("finding.report", &params)?;
        Ok(created["value"]["record"]["id"]
            .as_str()
            .map(ToString::to_string))
    }

    fn collect_scope(&self, scope: &WorkScopeId) -> Result<ScopeCollection> {
        let mut collection = LocalContextManager::new(self.store).collect_scope(scope)?;
        let mut seen = std::collections::HashSet::new();
        for individual in self.store.list_individuals_by_scope(scope)? {
            if let Some(generation) = self.store.get_current_generation(&individual.id)?
                && let Some(reference) = generation.work_ref
                && supports_backend(&reference.backend)
                && seen.insert(reference.reference.clone())
            {
                collection.contexts.push(self.load_context(&reference)?);
            }
        }
        Ok(collection)
    }
}

fn required_id(value: &Value, method: &str) -> Result<String> {
    value
        .as_str()
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| GyumuError::External {
            tool: BACKEND.to_owned(),
            message: format!("{method} did not return an id"),
        })
}

fn cargo_install_root() -> Option<PathBuf> {
    std::env::var_os("CARGO_INSTALL_ROOT")
        .or_else(|| std::env::var_os("CARGO_HOME"))
        .map(PathBuf::from)
        .or_else(|| Some(dirs::home_dir()?.join(".cargo")))
}

fn installed_binary() -> PathBuf {
    let filename = format!("ttjcore{}", std::env::consts::EXE_SUFFIX);
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|dir| dir.join(&filename))
        .chain(cargo_install_root().map(|dir| dir.join("bin").join(&filename)))
        .chain(dirs::home_dir().map(|dir| dir.join(".local").join("bin").join(&filename)))
        .find(|candidate| candidate.is_file())
        .unwrap_or_else(|| PathBuf::from(filename))
}

fn checked_output(tool: &str, result: std::io::Result<Output>) -> Result<Output> {
    match result {
        Ok(output) if output.status.success() => Ok(output),
        Ok(output) => Err(GyumuError::External {
            tool: tool.to_owned(),
            message: format!(
                "{} {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        }),
        Err(error) => Err(GyumuError::External {
            tool: tool.to_owned(),
            message: error.to_string(),
        }),
    }
}

fn install_release() -> Result<PathBuf> {
    if std::env::var("GYUMU_NO_AUTO_INSTALL").as_deref() == Ok("1") {
        return Err(GyumuError::External {
            tool: BACKEND.to_owned(),
            message:
                "executable not found; automatic installation disabled by GYUMU_NO_AUTO_INSTALL=1"
                    .to_owned(),
        });
    }
    let release_url = checked_output(
        "curl (GitHub Releases)",
        Command::new("curl")
            .args([
                "--fail",
                "--silent",
                "--show-error",
                "--location",
                "--max-time",
                "60",
                "--proto",
                "=https",
                "--proto-redir",
                "=https",
                "--output",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
                "--write-out",
                "%{url_effective}",
                &format!("{REPOSITORY}/releases/latest"),
            ])
            .output(),
    )?;
    let url = String::from_utf8_lossy(&release_url.stdout);
    let tag = url
        .trim()
        .strip_prefix(&format!("{REPOSITORY}/releases/tag/"))
        .filter(|tag| {
            !tag.is_empty()
                && tag
                    .bytes()
                    .all(|ch| ch.is_ascii_alphanumeric() || b".-_".contains(&ch))
        })
        .ok_or_else(|| GyumuError::External {
            tool: BACKEND.to_owned(),
            message: format!("GitHub Releases did not return an official release tag: {url}"),
        })?;
    let source =
        std::env::temp_dir().join(format!("gyumu-ttjcore-{}", uuid::Uuid::new_v4().simple()));
    let install = (|| {
        checked_output(
            "git clone (TTJCore)",
            Command::new("git")
                .args(["clone", "--depth", "1", "--branch", tag, REPOSITORY])
                .arg(&source)
                .output(),
        )?;
        let root = cargo_install_root().ok_or_else(|| {
            GyumuError::InvalidArgument("cannot determine Cargo install directory".to_owned())
        })?;
        checked_output(
            "cargo install (TTJCore)",
            Command::new("cargo")
                .current_dir(&source)
                .args(["install", "--path", ".", "--locked", "--root"])
                .arg(&root)
                .output(),
        )?;
        Ok(root
            .join("bin")
            .join(format!("ttjcore{}", std::env::consts::EXE_SUFFIX)))
    })();
    let _ = fs::remove_dir_all(source);
    install
}

#[cfg(windows)]
fn configure_autostart(manager: &TtjCoreContextManager<'_>, binary: &Path) -> Result<()> {
    if manager.cfg.profile.is_some() && manager.cfg.home.is_none() {
        checked_output(
            "ttjcore autostart register",
            manager
                .command(binary)
                .args(["autostart", "register"])
                .output(),
        )?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn configure_autostart(manager: &TtjCoreContextManager<'_>, binary: &Path) -> Result<()> {
    checked_output(
        "systemctl --user show-environment",
        Command::new("systemctl")
            .args(["--user", "show-environment"])
            .output(),
    )?;
    let config = dirs::config_dir().ok_or_else(|| {
        GyumuError::InvalidArgument("cannot determine systemd user unit directory".to_owned())
    })?;
    let units = config.join("systemd").join("user");
    fs::create_dir_all(&units)?;
    let binary = fs::canonicalize(binary)?;
    let command = manager.command(&binary);
    let args = std::iter::once(command.get_program())
        .chain(command.get_args())
        .map(|arg| {
            let literal = arg.to_string_lossy().replace('%', "%%").replace('$', "$$");
            serde_json::to_string(&literal)
        })
        .collect::<std::result::Result<Vec<_>, _>>()?
        .join(" ");
    let identity = sha256_hex(&manager.setup_identity());
    let unit = format!("gyumu-ttjcore-{}.service", &identity[..12]);
    fs::write(
        units.join(&unit),
        format!(
            "[Unit]\nDescription=GYUMU context backend\n\n[Service]\nType=oneshot\nRemainAfterExit=yes\nExecStart={args} ensure\n\n[Install]\nWantedBy=default.target\n"
        ),
    )?;
    checked_output(
        "systemctl --user daemon-reload",
        Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .output(),
    )?;
    checked_output(
        "systemctl --user enable",
        Command::new("systemctl")
            .args(["--user", "enable", &unit])
            .output(),
    )?;
    Ok(())
}

#[cfg(not(any(windows, target_os = "linux")))]
fn configure_autostart(_manager: &TtjCoreContextManager<'_>, _binary: &Path) -> Result<()> {
    Ok(())
}

fn json_str_array(val: &Value) -> Vec<String> {
    val.as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(ToString::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn map_ttj_status(status: &str) -> WorkState {
    match status {
        "todo" => WorkState::NotStarted,
        "doing" => WorkState::InProgress,
        "waiting" | "paused" => WorkState::Waiting,
        "blocked" => WorkState::Blocked,
        "completed" => WorkState::Completed,
        "canceled" => WorkState::Canceled,
        _ => WorkState::InProgress,
    }
}
