use std::collections::BTreeMap;

use crate::context::ContextPack;
use crate::core::error::{GyumuError, Result};
use crate::core::model::ProviderKind;
use crate::provider::{
    PreparedLaunch, ProviderAdapter, ProviderCapabilities, ProviderObservation, ProviderSession,
    SupportStatus, check_wsl_cross_os, probe_version, which_binary,
};
use crate::terminal::LaunchSpec;

#[derive(Debug, Default, Clone)]
pub struct CodexAdapter;

impl CodexAdapter {
    fn toml_string_override(key: &str, value: &str) -> Result<String> {
        let quoted = serde_json::to_string(value)?;
        Ok(format!("{key}={quoted}"))
    }
}

impl ProviderAdapter for CodexAdapter {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Codex
    }

    fn doctor(&self) -> Result<ProviderCapabilities> {
        let bin = which_binary("codex");
        let version = bin.as_deref().and_then(probe_version);
        let cross_os_warning = check_wsl_cross_os(&bin);
        let available = bin.is_some() && cross_os_warning.is_none();
        Ok(ProviderCapabilities {
            provider: ProviderKind::Codex,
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
        let bin = which_binary("codex").unwrap_or_else(|| "codex".to_string());
        if let Some(warn) = check_wsl_cross_os(&Some(bin.clone())) {
            return Err(GyumuError::Unsupported(warn));
        }
        base_env.insert(
            "GYUMU_CONTEXT_FILE".to_string(),
            context.context_file.to_string_lossy().to_string(),
        );
        // Unified 2-layer model: keep repository AGENTS.md native (no provider-specific blocking),
        // and inject GYUMU's dynamic context layer directly via official session-scoped developer_instructions.
        let dev_override =
            Self::toml_string_override("developer_instructions", &context.rendered_markdown)?;
        Ok(PreparedLaunch {
            spec: LaunchSpec {
                program: bin,
                args: super::model_args(context.model.as_deref())
                    .into_iter()
                    .chain([
                        "-C".to_string(),
                        workdir.to_string(),
                        "-c".to_string(),
                        dev_override,
                    ])
                    .collect(),
                workdir: workdir.to_string(),
                env: base_env,
            },
            assigned_session_id: None,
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
        let bin = which_binary("codex").unwrap_or_else(|| "codex".to_string());
        let mut args = vec!["resume".to_string()];
        if let Some(id) = &session.provider_session_id {
            args.push(id.clone());
        } else {
            args.push("--last".to_string());
        }
        Ok(LaunchSpec {
            program: bin,
            args,
            workdir: session.workdir.clone(),
            env: base_env,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toml_override_escapes_multiline_japanese_without_blocking_repo_agents() {
        let override_arg = CodexAdapter::toml_string_override(
            "developer_instructions",
            "# GYUMU\n- 日本語\n\"quote\"",
        )
        .unwrap();
        assert!(override_arg.starts_with("developer_instructions=\""));
        assert!(override_arg.contains("日本語"));
        assert!(!override_arg.contains("project_doc_max_bytes"));
    }
}
