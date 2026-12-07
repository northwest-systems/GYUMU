use std::collections::BTreeMap;

use crate::context::ContextPack;
use crate::core::error::{GyumuError, Result};
use crate::core::model::ProviderKind;
use crate::provider::{
    PreparedLaunch, ProviderAdapter, ProviderCapabilities, ProviderObservation, ProviderSession,
    SupportStatus, check_wsl_cross_os, probe_version, which_binary,
};
use crate::terminal::LaunchSpec;

/// Antigravity CLI adapter (Section 11.6 / T32):
/// Strictly launches the normal interactive agent; NEVER passes `--agent`.
#[derive(Debug, Default, Clone)]
pub struct AgyAdapter;

impl ProviderAdapter for AgyAdapter {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Agy
    }

    fn doctor(&self) -> Result<ProviderCapabilities> {
        let bin = which_binary("agy");
        let version = bin.as_deref().and_then(probe_version);
        let cross_os_warning = check_wsl_cross_os(&bin);
        let available = bin.is_some() && cross_os_warning.is_none();
        Ok(ProviderCapabilities {
            provider: ProviderKind::Agy,
            binary_path: bin,
            version,
            available,
            cross_os_warning,
            interactive_launch: SupportStatus::Supported,
            initial_prompt: SupportStatus::Supported,
            session_scoped_settings: SupportStatus::Supported,
            pre_assigned_session_id: SupportStatus::Unsupported,
            official_resume: SupportStatus::Supported,
            official_context_usage: SupportStatus::Unsupported,
            tool_control: SupportStatus::Unknown,
            unattended_auto_launch: SupportStatus::Unknown,
        })
    }

    fn prepare(
        &self,
        context: &ContextPack,
        workdir: &str,
        mut base_env: BTreeMap<String, String>,
    ) -> Result<PreparedLaunch> {
        let bin = which_binary("agy").unwrap_or_else(|| "agy".to_string());
        if let Some(warn) = check_wsl_cross_os(&Some(bin.clone())) {
            return Err(GyumuError::Unsupported(warn));
        }
        base_env.insert(
            "GYUMU_CONTEXT_FILE".to_string(),
            context.context_file.to_string_lossy().to_string(),
        );
        // Unified 2-layer model + Section 11.6 / T32:
        // Keep repository AGENTS.md/GEMINI.md native, inject GYUMU's dynamic context layer directly
        // via official `--prompt-interactive`. NEVER pass `--agent`.
        Ok(PreparedLaunch {
            spec: LaunchSpec {
                program: bin,
                args: super::model_args(context.model.as_deref())
                    .into_iter()
                    .chain([
                        "--prompt-interactive".to_string(),
                        context.rendered_markdown.clone(),
                    ])
                    .collect(),
                workdir: workdir.to_string(),
                env: base_env,
            },
            assigned_session_id: None,
        })
    }

    fn observe(&self, session: &ProviderSession) -> Result<ProviderObservation> {
        let discovered = session
            .provider_session_id
            .clone()
            .or_else(|| std::env::var("ANTIGRAVITY_CONVERSATION_ID").ok());
        Ok(ProviderObservation {
            provider_session_id: discovered,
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
        let bin = which_binary("agy").unwrap_or_else(|| "agy".to_string());
        let args = match &session.provider_session_id {
            Some(id) => vec!["--conversation".to_string(), id.clone()],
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
