use std::io::{BufRead, BufReader};

use chrono::{DateTime, Utc};
use serde::Serialize;

use super::*;
use crate::core::ids::{IndividualId, WorkScopeId};
use crate::core::model::{RuntimeState, SessionKind};
use crate::lifecycle::{RebirthRequest, StartLlmRequest};
use crate::runtime::SessionStatusRow;
use crate::terminal::TerminalBackend;

const UNAVAILABLE: &str = "tmux is unavailable.";

#[derive(Serialize, Deserialize)]
struct ChatEntry {
    role: String,
    message: String,
    generation: u32,
    sent_at: DateTime<Utc>,
}

impl Settings {
    pub(super) fn bodies(&self, method: &str, path: &str, body: Value) -> Result<Value> {
        match (method, path) {
            ("GET", "/api/bodies") => {
                let runtime = self.open_runtime()?;
                if !runtime.terminal.doctor()?.available {
                    return Ok(json!({
                        "bodies": [], "runtime_available": false, "reason": UNAVAILABLE,
                    }));
                }
                let bodies = body_rows(&runtime)?
                    .into_iter()
                    .map(|row| {
                        let mut body = serde_json::to_value(&row)?;
                        body["subagentRunning"] = json!(row.subagent_running);
                        body["inlineShellRunning"] = json!(row.inline_shell_running);
                        Ok(body)
                    })
                    .collect::<Result<Vec<_>>>()?;
                let mut view = json!({
                    "bodies": bodies, "runtime_available": true, "reason": null,
                });
                redact_strings(&mut view);
                Ok(view)
            }
            ("POST", "/api/bodies/spawn") => self.spawn_body(body),
            _ => Err(not_found()),
        }
    }

    pub(super) fn observed_bodies(&self) -> Result<Vec<SessionStatusRow>> {
        body_rows(&self.available_runtime()?)
    }

    fn available_runtime(&self) -> Result<GyumuRuntime> {
        let runtime = self.open_runtime()?;
        require_terminal(&runtime)?;
        Ok(runtime)
    }

    fn spawn_body(&self, body: Value) -> Result<Value> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Spawn {
            persona_id: String,
            workdir: Option<PathBuf>,
            work_scope: Option<String>,
            initial_prompt: Option<String>,
            provider: Option<String>,
        }
        check_editable(&body)?;
        let request: Spawn = serde_json::from_value(body)?;
        let persona = ProfileId::parse(request.persona_id)?;
        self.check_profile(&persona)?;
        let profile = self.profiles()?.load(&persona)?;
        let provider = request
            .provider
            .as_deref()
            .map(ProviderKind::parse)
            .transpose()?;
        if provider.or_else(|| profile.default_provider().ok()) == Some(ProviderKind::Shell) {
            return Err(invalid());
        }
        let scope = request.work_scope.map(WorkScopeId::parse).transpose()?;
        let workdir = request
            .workdir
            .map(|path| {
                let path = self.project.join(path);
                if !path.is_dir() {
                    return Err(invalid());
                }
                Ok(path.canonicalize()?.to_string_lossy().into_owned())
            })
            .transpose()?;
        let runtime = self.available_runtime()?;
        let started = runtime.start_llm(
            StartLlmRequest {
                operation_id: None,
                provider,
                profile: Some(persona),
                work_scope: scope,
                label: None,
                workdir,
                detach: true,
                auto_launched: false,
                allow_shared_workdir: false,
                initial_work: None,
                initial_prompt: request.initial_prompt,
                context_ref: None,
                context_refs: Vec::new(),
            },
            None,
        )?;
        let mut view = json!({
            "id": started.individual_id,
            "persona_id": started.profile_id,
            "generation": started.generation,
            "provider": started.provider,
            "work_scope": started.work_scope,
        });
        redact_strings(&mut view);
        Ok(view)
    }

    pub(super) fn body(&self, method: &str, path: &str, body: Value) -> Result<Value> {
        let (session, action) = path.split_once('/').ok_or_else(not_found)?;
        if !matches!(
            (method, action),
            ("GET", "peek") | ("POST", "chat" | "rebirth" | "stop")
        ) {
            return Err(not_found());
        }
        let id = IndividualId::parse(editable_text(session.into())?)?;
        let runtime = self.open_runtime()?;
        let individual = runtime
            .store
            .get_individual(&id)?
            .filter(|record| record.kind == SessionKind::Llm)
            .ok_or_else(not_found)?;
        let generation = runtime
            .store
            .get_current_generation(&id)?
            .ok_or_else(not_found)?;
        let available = runtime.terminal.doctor()?.available;
        let mut view = match (method, action) {
            ("GET", "peek") => {
                let (state, effective, subagent_running, inline_shell_running, output) =
                    if available {
                        let current = runtime.inspect(&id)?;
                        let state = current.generation.runtime_state;
                        let pane = current.terminal_observation.and_then(|item| item.ai_pane);
                        let session = current.terminal_session;
                        let output = if pane.zip(session).is_some_and(|(pane, session)| {
                            session.session_handle == id.as_str()
                                && session.socket_name == runtime.terminal.socket_name()
                                && session.ai_handle.as_deref() == Some(pane.pane_id.as_str())
                        }) {
                            match runtime.peek(&id, false, 200) {
                                Ok(output) => Some(output),
                                Err(GyumuError::NotFound(_) | GyumuError::External { .. })
                                    if !state.is_active() =>
                                {
                                    None
                                }
                                Err(error) => return Err(error),
                            }
                        } else {
                            None
                        };
                        (
                            state,
                            current.effective_state,
                            current.subagent_running,
                            current.inline_shell_running,
                            output,
                        )
                    } else {
                        let state = generation.runtime_state;
                        let state = if state.is_active() {
                            RuntimeState::Unknown
                        } else {
                            state
                        };
                        (state, state, false, false, None)
                    };
                json!({
                    "id": id,
                    "persona_id": individual.profile_id,
                    "generation": generation.number,
                    "runtime_state": state,
                    "effective_state": effective,
                    "subagentRunning": subagent_running,
                    "inlineShellRunning": inline_shell_running,
                    "runtime_available": available,
                    "output": output,
                    "chat": read_chat(&chat_path(&runtime, &id)?)?,
                })
            }
            ("POST", "chat") => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Chat {
                    message: String,
                }
                let chat: Chat = serde_json::from_value(body)?;
                let message = editable_text(chat.message.replace("\r\n", "\n"))?;
                if message.trim().is_empty()
                    || message.chars().any(|ch| ch.is_control() && ch != '\n')
                {
                    return Err(invalid());
                }
                if !available {
                    return Err(unavailable());
                }
                let mut entry =
                    serde_json::to_value(send_chat(&runtime, &id, generation.number, message)?)?;
                entry["delivered"] = json!(true);
                entry
            }
            ("POST", "rebirth") => {
                if !available {
                    return Err(unavailable());
                }
                self.check_profile(&individual.profile_id)?;
                let result = runtime.request_rebirth(
                    &id,
                    RebirthRequest {
                        operation_id: None,
                        reason: "Context cleared from the local UI".into(),
                        provider: None,
                        checkpoint: None,
                        context_refs: Vec::new(),
                        clear_only: true,
                    },
                    false,
                )?;
                serde_json::to_value(result)?
            }
            ("POST", "stop") => {
                if !available {
                    return Err(unavailable());
                }
                runtime.stop_ai(&id)?;
                let state = runtime
                    .store
                    .get_current_generation(&id)?
                    .ok_or_else(not_found)?
                    .runtime_state;
                json!({ "id": id, "runtime_state": state })
            }
            _ => return Err(not_found()),
        };
        redact_strings(&mut view);
        Ok(view)
    }
}

fn body_rows(runtime: &GyumuRuntime) -> Result<Vec<SessionStatusRow>> {
    Ok(runtime
        .observe_sessions()?
        .into_iter()
        .filter(|row| row.kind == SessionKind::Llm)
        .collect())
}

fn unavailable() -> GyumuError {
    GyumuError::Unsupported(UNAVAILABLE.into())
}

fn require_terminal(runtime: &GyumuRuntime) -> Result<()> {
    if runtime.terminal.doctor()?.available {
        Ok(())
    } else {
        Err(unavailable())
    }
}

fn chat_path(runtime: &GyumuRuntime, id: &IndividualId) -> Result<PathBuf> {
    checked(
        &runtime.config.paths.project_data_dir,
        Path::new("chat").join(format!("{id}.jsonl")),
    )
}

fn read_chat(path: &Path) -> Result<Vec<ChatEntry>> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    BufReader::new(file)
        .lines()
        .map(|line| Ok(serde_json::from_str(&line?)?))
        .collect()
}

fn send_chat(
    runtime: &GyumuRuntime,
    id: &IndividualId,
    generation: u32,
    message: String,
) -> Result<ChatEntry> {
    if runtime.store.has_transition_lock(id)?
        || runtime.sync_individual(id)? != RuntimeState::Running
    {
        return Err(GyumuError::Conflict("body is not ready for input".into()));
    }
    let session = runtime
        .store
        .get_terminal_session(id)?
        .ok_or_else(not_found)?;
    if session.session_handle != id.as_str()
        || session.socket_name != runtime.terminal.socket_name()
    {
        return Err(GyumuError::Conflict("body terminal changed".into()));
    }
    let pane_id = session.ai_handle.as_deref().ok_or_else(not_found)?;
    let path = chat_path(runtime, id)?;
    fs::create_dir_all(path.parent().ok_or_else(invalid)?)?;
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut log = options.open(path)?;
    let entry = ChatEntry {
        role: "user".into(),
        message,
        generation,
        sent_at: Utc::now(),
    };
    let mut line = serde_json::to_vec(&entry)?;
    line.push(b'\n');
    runtime
        .terminal
        .send_chat(id.as_str(), pane_id, &entry.message)?;
    log.write_all(&line)?;
    log.sync_data()?;
    Ok(entry)
}
