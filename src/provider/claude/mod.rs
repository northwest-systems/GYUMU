use std::collections::BTreeMap;
use uuid::Uuid;

use crate::context::ContextPack;
use crate::core::error::{GyumuError, Result};
use crate::core::model::ProviderKind;
use crate::provider::{
    PreparedLaunch, ProviderAdapter, ProviderCapabilities, ProviderObservation, ProviderSession,
    SupportStatus, check_wsl_cross_os, probe_version, which_binary,
};
use crate::terminal::LaunchSpec;

#[derive(Debug, Default, Clone)]
pub struct ClaudeAdapter;

impl ProviderAdapter for ClaudeAdapter {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Claude
    }

    fn doctor(&self) -> Result<ProviderCapabilities> {
        let bin = which_binary("claude");
        let version = bin.as_deref().and_then(probe_version);
        let cross_os_warning = check_wsl_cross_os(&bin);
        let available = bin.is_some() && cross_os_warning.is_none();
        Ok(ProviderCapabilities {
            provider: ProviderKind::Claude,
            binary_path: bin,
            version,
            available,
            cross_os_warning,
            interactive_launch: SupportStatus::Supported,
            initial_prompt: SupportStatus::Supported,
            session_scoped_settings: SupportStatus::Supported,
            pre_assigned_session_id: SupportStatus::Supported,
            official_resume: SupportStatus::Supported,
            official_context_usage: SupportStatus::Unsupported,
            tool_control: SupportStatus::Supported,
            unattended_auto_launch: SupportStatus::Unknown,
        })
    }

    fn prepare(
        &self,
        context: &ContextPack,
        workdir: &str,
        mut base_env: BTreeMap<String, String>,
    ) -> Result<PreparedLaunch> {
        let bin = which_binary("claude").unwrap_or_else(|| "claude".to_string());
        if let Some(warn) = check_wsl_cross_os(&Some(bin.clone())) {
            return Err(GyumuError::Unsupported(warn));
        }
        let session_uuid = Uuid::new_v4().to_string();
        base_env.insert(
            "GYUMU_CONTEXT_FILE".to_string(),
            context.context_file.to_string_lossy().to_string(),
        );
        // Unified 2-layer model: keep repository CLAUDE.md native and inject GYUMU's dynamic context layer
        // directly via official `--append-system-prompt`.
        let args = super::model_args(context.model.as_deref())
            .into_iter()
            .chain([
                "--session-id".to_string(),
                session_uuid.clone(),
                "--append-system-prompt".to_string(),
                context.rendered_markdown.clone(),
            ])
            .collect();
        Ok(PreparedLaunch {
            spec: LaunchSpec {
                program: bin,
                args,
                workdir: workdir.to_string(),
                env: base_env,
            },
            assigned_session_id: Some(session_uuid),
        })
    }

    fn observe(&self, session: &ProviderSession) -> Result<ProviderObservation> {
        Ok(ProviderObservation {
            provider_session_id: session.provider_session_id.clone(),
            context_usage_ratio: None,
            subagent_running: false,
            inline_shell_running: false,
        })
    }

    fn prepare_resume(
        &self,
        session: &ProviderSession,
        base_env: BTreeMap<String, String>,
    ) -> Result<LaunchSpec> {
        let bin = which_binary("claude").unwrap_or_else(|| "claude".to_string());
        let args = match &session.provider_session_id {
            Some(id) => vec!["--resume".to_string(), id.clone()],
            None => vec!["--continue".to_string()],
        };
        Ok(LaunchSpec {
            program: bin,
            args,
            workdir: session.workdir.clone(),
            env: base_env,
        })
    }
}
