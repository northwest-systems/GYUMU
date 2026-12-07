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
            binary_path: Some(
                if cfg!(windows) {
                    "powershell.exe"
                } else {
                    "/bin/sh"
                }
                .into(),
            ),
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
        #[cfg(unix)]
        let (program, args) = ("/bin/sh", posix_args());
        #[cfg(windows)]
        let (program, args) = {
            let script = r#"
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
[Console]::WriteLine("[mock-ai] id=$env:GYUMU_INDIVIDUAL_ID gen=$env:GYUMU_GENERATION profile=$env:GYUMU_PROFILE session=$env:GYUMU_MOCK_SESSION_ID")
[Console]::WriteLine("[mock-ai] context=$env:GYUMU_CONTEXT_FILE")
while ($null -ne ($line = [Console]::ReadLine())) {
  switch -Regex ($line) {
    '^(exit|quit)$' { exit 0 }
    '^crash$' { exit 42 }
    '^show-context$' { [Console]::WriteLine([IO.File]::ReadAllText($env:GYUMU_CONTEXT_FILE)); break }
    '^osc(7501|7577) (.*)$' { [Console]::Write([string][char]27 + ']' + $Matches[1] + ';' + $Matches[2] + [char]7); break }
    default { [Console]::WriteLine("[mock-ai echo] $line") }
  }
}
"#;
            let encoded = crate::ui::encode_base64(
                &script
                    .encode_utf16()
                    .flat_map(u16::to_le_bytes)
                    .collect::<Vec<_>>(),
            );
            let program = std::path::PathBuf::from(
                std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into()),
            )
            .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
            (
                program.to_string_lossy().into_owned(),
                vec!["-NoProfile".into(), "-EncodedCommand".into(), encoded],
            )
        };
        Ok(PreparedLaunch {
            spec: LaunchSpec {
                program: program.to_string(),
                args,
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

pub(crate) fn posix_args() -> Vec<String> {
    vec!["-c".into(), r#"
printf '[mock-ai] id=%s gen=%s profile=%s session=%s\n' "$GYUMU_INDIVIDUAL_ID" "$GYUMU_GENERATION" "$GYUMU_PROFILE" "$GYUMU_MOCK_SESSION_ID"
printf '[mock-ai] context=%s\n' "$GYUMU_CONTEXT_FILE"
trap 'printf "[mock-ai] sigterm received\n"; exit 0' TERM INT
while IFS= read -r line; do
  case "$line" in
    exit|quit) printf '[mock-ai] bye\n'; exit 0 ;;
    crash) printf '[mock-ai] simulated crash\n'; exit 42 ;;
    show-context) cat "$GYUMU_CONTEXT_FILE" ;;
    osc7501\ *) printf '\033]7501;%s\007' "${line#* }" ;;
    osc7577\ *) printf '\033]7577;%s\007' "${line#* }" ;;
    *) printf '[mock-ai echo] %s\n' "$line" ;;
  esac
done
"#.into()]
}
