use chrono::Utc;
use uuid::Uuid;

use crate::context_manager::{
    BlockerReport, Checkpoint, ContextManager, ContextManagerCapabilities, ContextManagerDoctor,
    Outcome, ScopeCollection, ScopeSessionSummary, SetWorkRequest, SuccessorRequest, WorkContext,
};
use crate::core::error::{GyumuError, Result};
use crate::core::ids::{OperationId, WorkScopeId};
use crate::core::model::{WorkRef, WorkState};
use crate::store::{LocalWorkRecord, RuntimeStore};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocked_work_rejects_checkpoint_finish_and_repeated_block() {
        let store = RuntimeStore::open(std::path::Path::new(":memory:")).unwrap();
        let manager = LocalContextManager::new(&store);
        let operation = OperationId::parse("work-test").unwrap();
        let work = manager
            .set_work(
                None,
                &SetWorkRequest {
                    work_scope: WorkScopeId::generate(),
                    individual_id: None,
                    objective: "Review changes".into(),
                    criteria: vec!["Record findings".into()],
                    constraints: Vec::new(),
                    paths: Vec::new(),
                    exclusions: Vec::new(),
                    instructions: None,
                    artifact_refs: Vec::new(),
                    knowledge_refs: Vec::new(),
                },
                &operation,
            )
            .unwrap();
        let blocker = BlockerReport {
            reason: "Missing access".into(),
            unblock_condition: None,
            block: None,
        };
        manager.report_blocked(&work, &blocker, &operation).unwrap();
        assert!(matches!(
            manager.checkpoint(
                &work,
                &Checkpoint {
                    summary: "Progress".into(),
                    next_step: None,
                    artifact_refs: vec!["artifact:new".into()],
                },
                &operation,
            ),
            Err(GyumuError::Conflict(_))
        ));
        assert!(matches!(
            manager.report_outcome(
                &work,
                &Outcome {
                    status: WorkState::Completed,
                    summary: "Done".into(),
                    evidence: vec!["Existing report".into()],
                    artifact_refs: Vec::new(),
                    evidence_artifacts: Vec::new(),
                },
                &operation,
            ),
            Err(GyumuError::Conflict(_))
        ));
        assert!(matches!(
            manager.report_blocked(&work, &blocker, &operation),
            Err(GyumuError::Conflict(_))
        ));
        let record = store.get_local_work(&work.reference).unwrap().unwrap();
        assert_eq!(record.work_state, WorkState::Blocked);
        assert!(record.artifact_refs.is_empty());
    }
}

pub struct LocalContextManager<'a> {
    store: &'a RuntimeStore,
}

impl<'a> LocalContextManager<'a> {
    pub fn new(store: &'a RuntimeStore) -> Self {
        Self { store }
    }
}

impl<'a> ContextManager for LocalContextManager<'a> {
    fn doctor(&self) -> ContextManagerDoctor {
        ContextManagerDoctor {
            backend: "local".to_string(),
            available: true,
            version: None,
            compatible: true,
            supports_successor: true,
            pending: 0,
            warnings: Vec::new(),
            error: None,
        }
    }

    fn bind(&self, reference: &str) -> Result<WorkContext> {
        self.load_context(&WorkRef {
            backend: "local".to_owned(),
            reference: reference.to_owned(),
        })
    }

    fn capabilities(&self) -> ContextManagerCapabilities {
        ContextManagerCapabilities {
            backend: "local".to_string(),
            supports_set_work: true,
            supports_checkpoint: true,
            supports_successor: true,
            supports_scope_collect: true,
        }
    }

    fn set_work(
        &self,
        existing: Option<&WorkRef>,
        req: &SetWorkRequest,
        _operation: &OperationId,
    ) -> Result<WorkRef> {
        if req.objective.trim().is_empty() {
            return Err(GyumuError::InvalidArgument(
                "work objective must not be empty".to_string(),
            ));
        }
        if req.criteria.is_empty() || req.criteria.iter().any(|c| c.trim().is_empty()) {
            return Err(GyumuError::InvalidArgument(
                "work criteria must contain at least one non-empty item".to_string(),
            ));
        }

        let now = Utc::now();
        let (work_id, created_at, prior_checkpoint, prior_outcome, prior_state) =
            if let Some(wr) = existing {
                if let Some(old) = self.store.get_local_work(&wr.reference)? {
                    if matches!(old.work_state, WorkState::Completed | WorkState::Canceled) {
                        return Err(GyumuError::Conflict(format!(
                            "cannot modify terminal local work '{}'",
                            wr.reference
                        )));
                    }
                    (
                        old.work_id,
                        old.created_at,
                        old.checkpoint_json,
                        old.outcome_json,
                        old.work_state,
                    )
                } else {
                    (wr.reference.clone(), now, None, None, WorkState::InProgress)
                }
            } else {
                let short = Uuid::new_v4().simple().to_string();
                (
                    format!("wrk-{}", &short[..8]),
                    now,
                    None,
                    None,
                    WorkState::InProgress,
                )
            };

        let record = LocalWorkRecord {
            work_id: work_id.clone(),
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
            work_state: if prior_state == WorkState::NotStarted {
                WorkState::InProgress
            } else {
                prior_state
            },
            checkpoint_json: prior_checkpoint,
            outcome_json: prior_outcome,
            blocker_reason: None,
            blocker_unblock_condition: None,
            created_at,
            updated_at: now,
        };
        self.store.upsert_local_work(&record)?;
        Ok(WorkRef {
            backend: "local".to_string(),
            reference: work_id,
        })
    }

    fn load_context(&self, work: &WorkRef) -> Result<WorkContext> {
        let rec = self
            .store
            .get_local_work(&work.reference)?
            .ok_or_else(|| GyumuError::NotFound(format!("local work '{}'", work.reference)))?;
        let checkpoint = rec
            .checkpoint_json
            .as_deref()
            .map(serde_json::from_str::<Checkpoint>)
            .transpose()?;
        let result = rec
            .outcome_json
            .as_deref()
            .map(serde_json::from_str::<Outcome>)
            .transpose()?
            .map(|outcome| outcome.summary);
        Ok(WorkContext {
            reference: work.clone(),
            scope_id: rec.work_scope.as_str().to_string(),
            objective: rec.objective,
            criteria: rec.criteria,
            constraints: rec.constraints,
            paths: rec.paths,
            exclusions: rec.exclusions,
            instructions: rec.instructions,
            artifact_refs: rec.artifact_refs,
            knowledge_refs: rec.knowledge_refs,
            work_state: rec.work_state,
            checkpoint,
            result,
        })
    }

    fn checkpoint(
        &self,
        work: &WorkRef,
        checkpoint: &Checkpoint,
        _operation: &OperationId,
    ) -> Result<()> {
        let tx = self.store.immediate_transaction()?;
        let mut rec = self
            .store
            .get_local_work(&work.reference)?
            .ok_or_else(|| GyumuError::NotFound(format!("local work '{}'", work.reference)))?;
        rec.checkpoint_json = Some(serde_json::to_string(checkpoint)?);
        for a in &checkpoint.artifact_refs {
            if !rec.artifact_refs.contains(a) {
                rec.artifact_refs.push(a.clone());
            }
        }
        if rec.work_state == WorkState::NotStarted {
            rec.work_state = WorkState::InProgress;
        }
        rec.updated_at = Utc::now();
        self.store.update_open_local_work(&rec)?;
        tx.commit()?;
        Ok(())
    }

    fn prepare_successor(
        &self,
        request: &SuccessorRequest,
        operation: &OperationId,
    ) -> Result<WorkRef> {
        self.set_work(
            None,
            &SetWorkRequest {
                work_scope: request.work_scope.clone(),
                individual_id: request.individual_id.clone(),
                objective: request.objective.clone(),
                criteria: request.criteria.clone(),
                constraints: request.constraints.clone(),
                paths: request.paths.clone(),
                exclusions: request.exclusions.clone(),
                instructions: request.instructions.clone(),
                artifact_refs: request.artifact_refs.clone(),
                knowledge_refs: request.knowledge_refs.clone(),
            },
            operation,
        )
    }

    fn report_outcome(
        &self,
        work: &WorkRef,
        outcome: &Outcome,
        _operation: &OperationId,
    ) -> Result<()> {
        if !matches!(outcome.status, WorkState::Completed | WorkState::Canceled) {
            return Err(GyumuError::InvalidArgument(
                "outcome status must be completed or canceled".to_string(),
            ));
        }
        // Section 17.5 / T22: Completion MUST be backed by verifiable evidence.
        if outcome.status == WorkState::Completed
            && (outcome.evidence.is_empty() || outcome.evidence.iter().all(|e| e.trim().is_empty()))
        {
            return Err(GyumuError::InvalidArgument(
                "completing work requires non-empty verifiable evidence".to_string(),
            ));
        }

        let tx = self.store.immediate_transaction()?;
        let mut rec = self
            .store
            .get_local_work(&work.reference)?
            .ok_or_else(|| GyumuError::NotFound(format!("local work '{}'", work.reference)))?;
        rec.work_state = outcome.status;
        rec.outcome_json = Some(serde_json::to_string(outcome)?);
        for a in &outcome.artifact_refs {
            if !rec.artifact_refs.contains(a) {
                rec.artifact_refs.push(a.clone());
            }
        }
        rec.updated_at = Utc::now();
        self.store.update_open_local_work(&rec)?;
        tx.commit()?;
        Ok(())
    }

    fn report_blocked(
        &self,
        work: &WorkRef,
        blocker: &BlockerReport,
        _operation: &OperationId,
    ) -> Result<()> {
        if blocker.reason.trim().is_empty() {
            return Err(GyumuError::InvalidArgument(
                "blocker reason must not be empty".to_string(),
            ));
        }
        let tx = self.store.immediate_transaction()?;
        let mut rec = self
            .store
            .get_local_work(&work.reference)?
            .ok_or_else(|| GyumuError::NotFound(format!("local work '{}'", work.reference)))?;
        rec.work_state = WorkState::Blocked;
        rec.blocker_reason = Some(blocker.reason.clone());
        rec.blocker_unblock_condition = blocker.unblock_condition.clone();
        rec.updated_at = Utc::now();
        self.store.update_open_local_work(&rec)?;
        tx.commit()?;
        Ok(())
    }

    fn collect_scope(&self, scope: &WorkScopeId) -> Result<ScopeCollection> {
        let works = self.store.list_local_work_by_scope(scope)?;
        let individuals = self.store.list_individuals_by_scope(scope)?;
        let mut sessions = Vec::new();
        for ind in individuals {
            let gen_opt = self.store.get_current_generation(&ind.id)?;
            let (provider, runtime_state, work_reference) = match gen_opt {
                Some(g) => (
                    g.provider.as_str().to_string(),
                    g.runtime_state.as_str().to_string(),
                    g.work_ref.map(|w| w.reference),
                ),
                None => ("unknown".to_string(), "unknown".to_string(), None),
            };
            sessions.push(ScopeSessionSummary {
                individual_id: ind.id.as_str().to_string(),
                kind: ind.kind.as_str().to_string(),
                provider,
                generation: ind.current_generation,
                runtime_state,
                label: ind.label,
                work_reference,
            });
        }
        let messages = self.store.list_messages(Some(scope), None, false, 200)?;
        Ok(ScopeCollection {
            work_scope: scope.clone(),
            works,
            contexts: Vec::new(),
            sessions,
            messages,
        })
    }
}
