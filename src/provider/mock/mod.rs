use std::collections::BTreeMap;

use crate::context::ContextPack;
use crate::core::error::Result;
use crate::core::model::ProviderKind;
use crate::provider::{
    PreparedLaunch, ProviderAdapter, ProviderCapabilities, ProviderObservation, ProviderSession,
    SupportStatus,
};
use crate::terminal::LaunchSpec;

/// Deterministic mock interactive CLI provider for CI and local verification without an LLM.
#[derive(Debug, Default, Clone)]
pub struct MockAdapter;

impl ProviderAdapter for MockAdapter {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }

    fn doctor(&self) -> Result<ProviderCapabilities> {
        Ok(ProviderCapabilities {
            provider: ProviderKind::Mock,
            binary_path: Some("/bin/sh".to_string()),
            version: Some("gyumu-mock-1".to_string()),
            available: true,
            cross_os_warning: None,
            interactive_launch: SupportStatus::Supported,
            initial_prompt: SupportStatus::Supported,
            session_scoped_settings: SupportStatus::Supported,
            pre_assigned_session_id: SupportStatus::Supported,
            official_resume: SupportStatus::Supported,
            official_context_usage: SupportStatus::Unsupported,
            tool_control: SupportStatus::Supported,
            unattended_auto_launch: SupportStatus::Supported,
        })
    }

    fn prepare(
        &self,
        context: &ContextPack,
        workdir: &str,
        mut base_env: BTreeMap<String, String>,
    ) -> Result<PreparedLaunch> {
        if let Some(model) = context
            .model
            .as_ref()
            .filter(|model| !model.trim().is_empty())
        {
            base_env.insert("GYUMU_MODEL".into(), model.clone());
        }
        let session_id = format!("mock-{}-g{}", context.individual_id, context.generation);
        base_env.insert("GYUMU_MOCK_SESSION_ID".to_string(), session_id.clone());
        base_env.insert(
            "GYUMU_CONTEXT_FILE".to_string(),
            context.context_file.to_string_lossy().to_string(),
        );
        // Simple interactive loop that prints its banner & context hash, then echoes/handles commands.
        let script = r#"
printf '[mock-ai] id=%s gen=%s profile=%s session=%s\n' "$GYUMU_INDIVIDUAL_ID" "$GYUMU_GENERATION" "$GYUMU_PROFILE" "$GYUMU_MOCK_SESSION_ID"
printf '[mock-ai] context=%s\n' "$GYUMU_CONTEXT_FILE"
trap 'printf "[mock-ai] sigterm received\n"; exit 0' TERM INT
while IFS= read -r line; do
  case "$line" in
    exit|quit) printf '[mock-ai] bye\n'; exit 0 ;;
    crash) printf '[mock-ai] simulated crash\n'; exit 42 ;;
    show-context) cat "$GYUMU_CONTEXT_FILE" ;;
    *) printf '[mock-ai echo] %s\n' "$line" ;;
  esac
done
"#;
        Ok(PreparedLaunch {
            spec: LaunchSpec {
                program: "/bin/sh".to_string(),
                args: vec!["-c".to_string(), script.to_string()],
                workdir: workdir.to_string(),
                env: base_env,
            },
            assigned_session_id: Some(session_id),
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
        mut base_env: BTreeMap<String, String>,
    ) -> Result<LaunchSpec> {
        if let Some(id) = &session.provider_session_id {
            base_env.insert("GYUMU_MOCK_SESSION_ID".to_string(), id.clone());
        }
        let script = r#"
printf '[mock-ai resumed] session=%s\n' "$GYUMU_MOCK_SESSION_ID"
trap 'exit 0' TERM INT
while IFS= read -r line; do
  [ "$line" = "exit" ] && exit 0
  printf '[mock-ai echo] %s\n' "$line"
done
"#;
        Ok(LaunchSpec {
            program: "/bin/sh".to_string(),
            args: vec!["-c".to_string(), script.to_string()],
            workdir: session.workdir.clone(),
            env: base_env,
        })
    }
}
