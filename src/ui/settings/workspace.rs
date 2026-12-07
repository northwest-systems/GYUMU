use std::collections::{BTreeMap, HashSet};

use chrono::Utc;
use serde::Serialize;

use super::*;
use crate::context::{PersonaEquipment, compose_persona_markdown};
use crate::core::ids::IndividualId;
use crate::profile::SECRETARY_ID;
use crate::ui::pty_hub::{PtyCommand, PtyLaunchSpec, PtyTargetPlan, strip_windows_verbatim};
use crate::ui::shells::validate_shell;

#[derive(Serialize, Deserialize)]
pub(super) struct Workspace {
    teams: Vec<Team>,
    library: Library,
    secretary: Secretary,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    notifications: Vec<Notification>,
}

#[derive(Serialize, Deserialize)]
struct Notification {
    target: String,
    payload: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
    time: String,
}

#[derive(Serialize, Deserialize)]
struct Team {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    shell: Option<String>,
    id: String,
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
    bodies: Vec<Body>,
    machines: Vec<Machine>,
    artifacts: Vec<Artifact>,
    briefings: Vec<Briefing>,
}

#[derive(Serialize, Deserialize)]
struct Body {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    shell: Option<String>,
    id: String,
    persona_id: ProfileId,
    name: String,
    status: SessionStatus,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    status_from_osc: bool,
    #[serde(default, rename = "subagentRunning")]
    subagent_running: bool,
    #[serde(default, rename = "inlineShellRunning")]
    inline_shell_running: bool,
    generation: u32,
    chat: Vec<Message>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::ui) enum SessionStatus {
    Todo,
    Running,
    Working,
    Waiting,
    Idle,
    Ask,
    Blocked,
    Done,
    Cancelled,
    #[serde(alias = "stop", alias = "error", alias = "completed", alias = "exited")]
    Stopped,
}

impl SessionStatus {
    fn stopped(self) -> bool {
        matches!(self, Self::Blocked | Self::Cancelled | Self::Stopped)
    }

    fn working(self) -> bool {
        matches!(self, Self::Running | Self::Working)
    }
}

#[derive(Serialize, Deserialize)]
struct Machine {
    id: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    status_from_osc: bool,
    #[serde(flatten)]
    fields: MachineEdit,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MachineEdit {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    shell: Option<String>,
    name: Option<String>,
    status: Option<SessionStatus>,
    permissions: Option<BTreeMap<String, Permission>>,
    unread: Option<u64>,
    command: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Permission {
    Read,
    Operate,
    None,
}

#[derive(Serialize, Deserialize)]
struct Artifact {
    id: String,
    #[serde(flatten)]
    fields: NewArtifact,
    comments: Vec<Comment>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct NewArtifact {
    kind: ArtifactKind,
    title: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    content: String,
    #[serde(default)]
    body_id: Option<String>,
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ArtifactKind {
    File,
    Diff,
    Url,
}

#[derive(Serialize, Deserialize)]
struct Comment {
    id: String,
    #[serde(flatten)]
    fields: NewComment,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct NewComment {
    line: usize,
    #[serde(default)]
    end_line: Option<usize>,
    text: String,
    #[serde(default)]
    author: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Briefing {
    id: String,
    #[serde(flatten)]
    fields: NewBriefing,
    selected: Option<usize>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct NewBriefing {
    body_id: String,
    title: String,
    #[serde(default)]
    visuals: Vec<Value>,
    #[serde(default)]
    notes: Vec<String>,
    options: Vec<BriefingOption>,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum BriefingOption {
    WithDescription([String; 2]),
    Label(String),
    Named {
        label: String,
        description: Option<String>,
    },
}

impl BriefingOption {
    fn label(&self) -> &str {
        match self {
            Self::WithDescription([label, _]) | Self::Label(label) | Self::Named { label, .. } => {
                label
            }
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Library {
    skills: Vec<LibraryItem>,
    tools: Vec<LibraryItem>,
    machines: Vec<LibraryItem>,
}

#[derive(Serialize, Deserialize)]
struct LibraryItem {
    id: String,
    #[serde(flatten)]
    fields: LibraryEdit,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LibraryEdit {
    name: Option<String>,
    #[serde(alias = "summary")]
    description: Option<String>,
    when_to_use: Option<String>,
    #[serde(alias = "instructions")]
    body: Option<String>,
    command: Option<String>,
    category: Option<String>,
    #[serde(alias = "type")]
    kind: Option<String>,
    osc_rule: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Secretary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    shell: Option<String>,
    #[serde(default = "default_secretary_persona")]
    pub persona_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
    #[serde(default = "idle_status")]
    status: SessionStatus,
    notes: Vec<String>,
    chat: Vec<Message>,
}

fn idle_status() -> SessionStatus {
    SessionStatus::Idle
}

fn default_secretary_persona() -> String {
    SECRETARY_ID.into()
}

#[derive(Serialize, Deserialize)]
struct Message {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    human: bool,
    message: String,
    time: String,
}

impl Message {
    fn new(human: bool, message: String) -> Self {
        Self {
            id: None,
            human,
            message,
            time: Utc::now().to_rfc3339(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChatRequest {
    message: String,
}

impl ChatRequest {
    fn into_entry(self) -> Result<Message> {
        let message = nonempty(self.message.replace("\r\n", "\n"))?;
        if message.chars().any(|ch| ch.is_control() && ch != '\n') {
            return Err(invalid());
        }
        Ok(Message::new(true, message))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TeamEdit {
    #[serde(default)]
    shell: Option<String>,
    name: Option<String>,
    workdir: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewBody {
    #[serde(default)]
    shell: Option<String>,
    #[serde(alias = "agent_id")]
    persona_id: String,
    status: Option<SessionStatus>,
    #[serde(default, rename = "subagentRunning")]
    subagent_running: bool,
    #[serde(default, rename = "inlineShellRunning")]
    inline_shell_running: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BodyEdit {
    #[serde(default)]
    shell: Option<String>,
    name: Option<String>,
    status: Option<SessionStatus>,
    #[serde(rename = "subagentRunning")]
    subagent_running: Option<bool>,
    #[serde(rename = "inlineShellRunning")]
    inline_shell_running: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BriefingSelection {
    #[serde(alias = "option_index")]
    option: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SecretaryEdit {
    #[serde(default)]
    shell: Option<String>,
    persona_id: Option<String>,
    workdir: Option<String>,
}

pub(crate) fn workspace_status(project: &Path, data: Option<&Path>) -> Result<Value> {
    let settings = Settings {
        project: project.canonicalize()?,
        data: DataPaths::user_data_root(data)?,
    };
    let claimed_persona = std::env::var_os("GYUMU_PERSONA_ID");
    let individual = std::env::var_os("GYUMU_INDIVIDUAL_ID");
    let lease = std::env::var_os("GYUMU_LEASE_TOKEN");
    if claimed_persona.is_some() || individual.is_some() || lease.is_some() {
        let unauthorized = || GyumuError::Unauthorized("workspace read permission required".into());
        let store = settings.profiles()?;
        let persona = if lease.is_some() {
            let runtime = settings.open_runtime().map_err(|_| unauthorized())?;
            let caller = runtime
                .resolve_caller_from_env(true)
                .map_err(|_| unauthorized())?;
            runtime
                .store
                .get_individual(&caller.individual_id)?
                .ok_or_else(unauthorized)?
                .profile_id
        } else if let Some(individual) = individual {
            let id = IndividualId::parse(individual.into_string().map_err(|_| unauthorized())?)
                .map_err(|_| unauthorized())?;
            let mut workspace = settings.load_workspace()?;
            if id.as_str() == SECRETARY_ID {
                ProfileId::parse(workspace.secretary.persona_id).map_err(|_| unauthorized())?
            } else {
                workspace
                    .body_mut(id.as_str())
                    .ok_or_else(unauthorized)?
                    .persona_id
                    .clone()
            }
        } else {
            ProfileId::parse(
                claimed_persona
                    .clone()
                    .ok_or_else(unauthorized)?
                    .into_string()
                    .map_err(|_| unauthorized())?,
            )
            .map_err(|_| unauthorized())?
        };
        if claimed_persona.is_some_and(|claimed| claimed != persona.as_str())
            || !store
                .load(&persona)
                .map_err(|_| unauthorized())?
                .config
                .policy
                .allow_workspace_read
        {
            return Err(unauthorized());
        }
    }
    let mut status = settings.load_workspace()?.status_view();
    redact_strings(&mut status);
    Ok(status)
}

impl Settings {
    pub(super) fn load_workspace(&self) -> Result<Workspace> {
        let path = checked(&self.data, "ui-workspace.json")?;
        match fs::read(&path) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                let workspace = serde_json::from_str(SEED)?;
                self.save_workspace(&workspace)?;
                Ok(workspace)
            }
            Err(error) => Err(error.into()),
        }
    }

    fn save_workspace(&self, workspace: &Workspace) -> Result<()> {
        let path = checked(&self.data, "ui-workspace.json")?;
        atomic_write(&path, &serde_json::to_vec_pretty(workspace)?)
    }

    pub(super) fn workspace_body_chat(
        &self,
        team_id: Option<&str>,
        id: &str,
        body: Value,
        mut deliver: impl FnMut(&str, &str) -> bool,
    ) -> Result<Option<Value>> {
        let mut workspace = self.load_workspace()?;
        let Some(target) = workspace
            .teams
            .iter_mut()
            .filter(|team| team_id.is_none_or(|id| team.id == id))
            .flat_map(|team| &mut team.bodies)
            .find(|body| body.id == id)
        else {
            return Ok(None);
        };
        check_editable(&body)?;
        let request: ChatRequest = serde_json::from_value(body)?;
        let entry = request.into_entry()?;
        if target.status.stopped() || !deliver(id, &entry.message) {
            return Ok(Some(json!({ "delivered": false })));
        }
        let mut response = added(&mut target.chat, entry)?;
        self.save_workspace(&workspace)?;
        response["delivered"] = json!(true);
        Ok(Some(response))
    }

    pub(super) fn workspace_secretary_chat(
        &self,
        body: Value,
        mut deliver: impl FnMut(&str, &str) -> bool,
    ) -> Result<Value> {
        check_editable(&body)?;
        let request: ChatRequest = serde_json::from_value(body)?;
        if request.message.trim().is_empty()
            || request
                .message
                .chars()
                .any(|ch| ch.is_control() && ch != '\n')
        {
            return Err(invalid());
        }
        if !deliver(SECRETARY_ID, &request.message) {
            return Ok(json!({"delivered": false}));
        }
        let mut workspace = self.load_workspace()?;
        workspace
            .secretary
            .chat
            .push(Message::new(true, request.message));
        self.save_workspace(&workspace)?;
        let mut response = workspace.secretary_view(self);
        response["delivered"] = json!(true);
        redact_strings(&mut response);
        Ok(response)
    }

    pub(in crate::ui) fn record_osc7501(
        &self,
        target: &str,
        payload: String,
        status: Option<SessionStatus>,
        detail: Option<String>,
    ) -> Result<bool> {
        let mut workspace = self.load_workspace()?;
        if target == SECRETARY_ID
            || workspace.teams.iter().any(|team| {
                team.bodies.iter().any(|body| body.id == target)
                    || team.machines.iter().any(|machine| machine.id == target)
            })
        {
            let changed =
                status.is_some_and(|status| workspace.set_pty_status(target, status, true));
            workspace.notifications.push(Notification {
                target: target.into(),
                payload,
                detail,
                time: Utc::now().to_rfc3339(),
            });
            self.save_workspace(&workspace)?;
            return Ok(changed);
        }
        Ok(false)
    }

    pub(in crate::ui) fn pty_exited(&self, target: &str) -> Result<bool> {
        let mut workspace = self.load_workspace()?;
        let changed = workspace.set_pty_status(target, SessionStatus::Stopped, false);
        if changed {
            self.save_workspace(&workspace)?;
        }
        Ok(changed)
    }

    pub(in crate::ui) fn secretary_pty_started(&self) -> Result<bool> {
        let mut workspace = self.load_workspace()?;
        if workspace.secretary.status == SessionStatus::Idle {
            return Ok(false);
        }
        workspace.secretary.status = SessionStatus::Idle;
        self.save_workspace(&workspace)?;
        Ok(true)
    }

    pub(in crate::ui) fn record_osc7577_reply(
        &self,
        id: &str,
        message: String,
    ) -> Result<Option<Value>> {
        let mut workspace = self.load_workspace()?;
        let chat = if id == SECRETARY_ID {
            &mut workspace.secretary.chat
        } else if let Some(body) = workspace.body_mut(id) {
            &mut body.chat
        } else {
            return Ok(None);
        };
        let mut reply = Message::new(false, display_text(message));
        reply.id = Some(new_id("chat"));
        let entry = added(chat, reply)?;
        self.save_workspace(&workspace)?;
        Ok(Some(entry))
    }

    fn workdir_path(&self, workdir: Option<&str>) -> PathBuf {
        let project = strip_windows_verbatim(&self.project);
        workdir.map_or_else(|| project.clone(), |path| project.join(path))
    }

    fn resolve_workdir(&self, workdir: Option<&str>) -> Result<PathBuf> {
        let Some(workdir) = workdir else {
            return Ok(strip_windows_verbatim(&self.project));
        };
        self.workdir_path(Some(workdir))
            .canonicalize()
            .ok()
            .filter(|path| path.is_dir())
            .map(|path| strip_windows_verbatim(&path))
            .ok_or_else(|| GyumuError::InvalidArgument(super::super::INVALID_WORKDIR.into()))
    }

    fn validate_workdir(&self, workdir: Option<String>) -> Result<Option<String>> {
        let workdir = workdir.filter(|path| !path.is_empty());
        self.resolve_workdir(workdir.as_deref())?;
        Ok(workdir)
    }

    pub(in crate::ui) fn workbench_root(
        &self,
        team: Option<&str>,
        secretary: bool,
    ) -> Result<PathBuf> {
        if secretary {
            let workspace = self.load_workspace()?;
            return self.resolve_workdir(workspace.secretary.workdir.as_deref());
        }
        if let Some(team) = team {
            let workspace = self.load_workspace()?;
            let team = workspace
                .teams
                .iter()
                .find(|item| item.id == team)
                .ok_or_else(|| GyumuError::NotFound("Team".into()))?;
            return self.resolve_workdir(team.workdir.as_deref());
        }
        self.resolve_workdir(None)
    }

    pub(in crate::ui) fn context_budgets(&self) -> Result<Vec<super::super::usage::ContextBudget>> {
        let workspace = self.load_workspace()?;
        let profiles = self.profiles()?;
        let mut budgets = Vec::new();
        let secretary = ProfileId::parse(&workspace.secretary.persona_id)?;
        for (team, target, persona, generation) in
            std::iter::once((None, SECRETARY_ID, &secretary, 1)).chain(
                workspace.teams.iter().flat_map(|team| {
                    team.bodies.iter().map(|body| {
                        (
                            Some(team.id.as_str()),
                            body.id.as_str(),
                            &body.persona_id,
                            body.generation,
                        )
                    })
                }),
            )
        {
            if let Ok(profile) = profiles.load(persona) {
                let path = checked(
                    &self.data,
                    Path::new("ui-pty")
                        .join(target)
                        .join(generation.to_string())
                        .join("context.md"),
                )
                .ok();
                let limits = &profile.config.limits;
                budgets.push(super::super::usage::ContextBudget::new(
                    team,
                    target,
                    persona.as_str(),
                    generation,
                    path.as_deref(),
                    limits.context_pack_tokens_estimated,
                    limits.context_rebirth_ratio,
                ));
            }
        }
        Ok(budgets)
    }

    fn workdir_view(&self, view: &mut Value, workdir: Option<&str>) {
        view["workdir"] = json!(workdir);
        let path = self
            .resolve_workdir(workdir)
            .unwrap_or_else(|_| self.workdir_path(workdir));
        view["effective_workdir"] = json!(path);
    }

    pub(in crate::ui) fn pty_target_plan(&self, target: &str) -> Result<PtyTargetPlan> {
        let workspace = self.load_workspace()?;
        if target == SECRETARY_ID {
            return self.provider_pty_plan(
                &workspace,
                target,
                target,
                &ProfileId::parse(&workspace.secretary.persona_id)?,
                1,
                self.resolve_workdir(workspace.secretary.workdir.as_deref())?,
                BTreeMap::new(),
                workspace.secretary.shell.clone(),
            );
        }
        for team in &workspace.teams {
            if let Some(body) = team.bodies.iter().find(|item| item.id == target) {
                return if body.status.stopped() && !body.status_from_osc {
                    Ok(PtyTargetPlan::Stopped)
                } else {
                    let mut env = BTreeMap::new();
                    env.insert("GYUMU_TEAM_ID".into(), team.id.clone());
                    self.provider_pty_plan(
                        &workspace,
                        &body.id,
                        &team.id,
                        &body.persona_id,
                        body.generation,
                        self.resolve_workdir(team.workdir.as_deref())?,
                        env,
                        body.shell.clone().or_else(|| team.shell.clone()),
                    )
                };
            }
            if let Some(machine) = team.machines.iter().find(|item| item.id == target) {
                return if machine
                    .fields
                    .status
                    .unwrap_or(SessionStatus::Stopped)
                    .stopped()
                    && !machine.status_from_osc
                {
                    Ok(PtyTargetPlan::Stopped)
                } else {
                    let mut env = BTreeMap::new();
                    env.insert("GYUMU_TEAM_ID".into(), team.id.clone());
                    env.insert("GYUMU_MACHINE_ID".into(), machine.id.clone());
                    Ok(PtyTargetPlan::Active(PtyLaunchSpec {
                        workdir: self.resolve_workdir(team.workdir.as_deref())?,
                        command: PtyCommand::Shell(machine.fields.command.clone()),
                        shell: machine.fields.shell.clone().or_else(|| team.shell.clone()),
                        env,
                    }))
                };
            }
        }
        Ok(PtyTargetPlan::Unknown)
    }

    pub(in crate::ui) fn live_pty_targets(&self) -> Result<HashSet<String>> {
        let workspace = self.load_workspace()?;
        let mut live = HashSet::new();
        live.insert(SECRETARY_ID.to_owned());
        live.insert("editor:project".into());
        for team in &workspace.teams {
            live.insert(format!("editor:{}", team.id));
            for body in &team.bodies {
                if body.status_from_osc || !body.status.stopped() {
                    live.insert(body.id.clone());
                }
            }
            for machine in &team.machines {
                if machine.status_from_osc
                    || !machine
                        .fields
                        .status
                        .unwrap_or(SessionStatus::Stopped)
                        .stopped()
                {
                    live.insert(machine.id.clone());
                }
            }
        }
        Ok(live)
    }

    pub(super) fn workspace_route(&self, method: &str, path: &str, body: Value) -> Result<Value> {
        let mut workspace = self.load_workspace()?;
        let mut view = match (method, path) {
            ("GET", "/api/workspace") => {
                let observed = self.observed_bodies().unwrap_or_default();
                let observed_by_id: BTreeMap<_, _> = observed
                    .iter()
                    .map(|row| (row.id.to_string(), row))
                    .collect();
                for body in workspace.teams.iter_mut().flat_map(|team| &mut team.bodies) {
                    if let Some(row) = observed_by_id
                        .get(&body.id)
                        .filter(|row| row.generation == body.generation)
                    {
                        body.subagent_running = row.subagent_running;
                        body.inline_shell_running = row.inline_shell_running;
                        if !body.status_from_osc
                            && !body.status.stopped()
                            && row.effective_state == crate::core::model::RuntimeState::Running
                        {
                            body.status = SessionStatus::Working;
                        }
                    }
                }
                json!({
                    "versions": {"gyumu": super::super::GYUMU_VERSION, "ui": super::super::UI_VERSION},
                    "teams": workspace.teams.iter().map(|team| {
                        let mut view = json!(team);
                        self.workdir_view(&mut view, team.workdir.as_deref());
                        view
                    }).collect::<Vec<_>>(),
                    "library": workspace.library,
                    "personas": self.persona_summaries(true, &observed)?,
                    "secretary": workspace.secretary_view(self),
                    "unread_notifications": workspace.unread(),
                    "notification_details": workspace.notifications,
                })
            }
            ("POST", _)
                if path.starts_with("/api/bodies/") || path.starts_with("/api/machines/") =>
            {
                let parts: Vec<_> = path.split('/').collect();
                match parts.as_slice() {
                    ["", "api", kind, id, action @ ("stop" | "rebirth")] => {
                        let team = workspace
                            .teams
                            .iter_mut()
                            .find(|team| match *kind {
                                "bodies" => team.bodies.iter().any(|body| body.id == *id),
                                _ => team.machines.iter().any(|machine| machine.id == *id),
                            })
                            .ok_or_else(not_found)?;
                        let changed = match (*kind, *action) {
                            ("bodies", "rebirth") => {
                                team.change("POST", &["bodies", id, "generation"], body)?
                            }
                            (_, "stop") => {
                                team.change("PUT", &[kind, id], json!({"status": "stopped"}))?
                            }
                            _ => return Err(not_found()),
                        };
                        self.save_workspace(&workspace)?;
                        changed
                    }
                    _ => return Err(not_found()),
                }
            }
            ("GET", "/api/secretary") => workspace.secretary_view(self),
            ("PUT", "/api/secretary") => {
                check_editable(&body)?;
                let has_workdir = body.get("workdir").is_some();
                let has_shell = body.get("shell").is_some();
                let edit: SecretaryEdit = serde_json::from_value(body)?;
                if edit.persona_id.is_none() && !has_workdir && !has_shell {
                    return Err(invalid());
                }
                let mut persona_changed = false;
                if let Some(persona_id) = edit.persona_id {
                    let id = ProfileId::parse(&persona_id)?;
                    self.profiles()?.load(&id)?;
                    persona_changed = workspace.secretary.persona_id != id.as_str();
                    workspace.secretary.persona_id = id.to_string();
                }
                let mut workdir_changed = false;
                if has_workdir {
                    let workdir = self.validate_workdir(edit.workdir)?;
                    workdir_changed = workdir != workspace.secretary.workdir;
                    workspace.secretary.workdir = workdir;
                }
                let shell_changed =
                    update_shell(&mut workspace.secretary.shell, has_shell, edit.shell)?;
                if persona_changed || workdir_changed || shell_changed {
                    workspace.secretary.status = SessionStatus::Stopped;
                    self.save_workspace(&workspace)?;
                }
                let mut view = workspace.secretary_view(self);
                view["shell_changed"] = json!(shell_changed);
                view["persona_changed"] = json!(persona_changed);
                view["workdir_changed"] = json!(workdir_changed);
                view
            }
            ("POST", "/api/workspace/notifications/read") => {
                check_editable(&body)?;
                let target = body["target"].as_str().ok_or_else(invalid)?;
                workspace.notifications.retain(|item| item.target != target);
                if let Some(machine) = workspace
                    .teams
                    .iter_mut()
                    .flat_map(|team| &mut team.machines)
                    .find(|machine| machine.id == target)
                {
                    machine.fields.unread = Some(0);
                }
                self.save_workspace(&workspace)?;
                json!({})
            }
            _ => {
                check_editable(&body)?;
                let parts: Vec<_> = path.trim_start_matches('/').split('/').collect();
                let changed = workspace.change(self, method, &parts, body)?;
                if method == "DELETE" && path.starts_with("/api/teams/") {
                    let targets: HashSet<_> = workspace
                        .teams
                        .iter()
                        .flat_map(|team| {
                            team.bodies
                                .iter()
                                .map(|body| body.id.as_str())
                                .chain(team.machines.iter().map(|machine| machine.id.as_str()))
                        })
                        .collect();
                    workspace.notifications.retain(|item| {
                        item.target == SECRETARY_ID || targets.contains(item.target.as_str())
                    });
                }
                self.save_workspace(&workspace)?;
                changed
            }
        };
        redact_strings(&mut view);
        Ok(view)
    }
}

impl Workspace {
    fn set_pty_status(&mut self, target: &str, next: SessionStatus, from_osc: bool) -> bool {
        let update = |status: &mut SessionStatus, reported: &mut bool| {
            // A process can recover from an OSC error, but an operator stop retires the PTY.
            if status.stopped() && !*reported {
                return false;
            }
            let changed = *status != next || *reported != from_osc;
            *status = next;
            *reported = from_osc;
            changed
        };
        if target == SECRETARY_ID {
            let changed = self.secretary.status != next;
            self.secretary.status = next;
            changed
        } else if let Some(body) = self.body_mut(target) {
            update(&mut body.status, &mut body.status_from_osc)
        } else if let Some(machine) = self
            .teams
            .iter_mut()
            .flat_map(|team| &mut team.machines)
            .find(|machine| machine.id == target)
            && let Some(status) = &mut machine.fields.status
        {
            update(status, &mut machine.status_from_osc)
        } else {
            false
        }
    }

    fn body_mut(&mut self, id: &str) -> Option<&mut Body> {
        self.teams
            .iter_mut()
            .flat_map(|team| &mut team.bodies)
            .find(|body| body.id == id)
    }

    pub(super) fn equipment(
        &self,
        profile: &Profile,
    ) -> (Vec<PersonaEquipment<'_>>, Vec<PersonaEquipment<'_>>) {
        fn equipped<'a>(
            ids: &[String],
            entries: &'a [LibraryItem],
            command: bool,
        ) -> Vec<PersonaEquipment<'a>> {
            ids.iter()
                .filter_map(|id| entries.iter().find(|item| item.id == *id))
                .map(|item| {
                    let fields = &item.fields;
                    PersonaEquipment {
                        name: fields.name.as_deref().unwrap_or(&item.id),
                        when_to_use: fields.when_to_use.as_deref().unwrap_or_default(),
                        instructions: if command {
                            &fields.command
                        } else {
                            &fields.body
                        }
                        .as_deref()
                        .unwrap_or_default(),
                    }
                })
                .collect()
        }
        (
            equipped(
                &profile.config.equipped_skill_ids,
                &self.library.skills,
                false,
            ),
            equipped(&profile.config.equipped_tool_ids, &self.library.tools, true),
        )
    }

    pub(super) fn compose(&self, profile: &Profile) -> String {
        let (skills, tools) = self.equipment(profile);
        compose_persona_markdown(profile, &skills, &tools)
    }

    fn change(
        &mut self,
        settings: &Settings,
        method: &str,
        path: &[&str],
        body: Value,
    ) -> Result<Value> {
        let ["api", route @ ..] = path else {
            return Err(not_found());
        };
        match (method, route) {
            ("POST", ["teams"]) => {
                let edit: TeamEdit = serde_json::from_value(body)?;
                let name = nonempty(edit.name.ok_or_else(invalid)?)?;
                self.check_team_name(&name, None)?;
                let workdir = settings.validate_workdir(edit.workdir)?;
                let mut view = added(
                    &mut self.teams,
                    Team {
                        id: new_id("team"),
                        name,
                        workdir: workdir.clone(),
                        shell: validate_shell(edit.shell)?,
                        bodies: vec![],
                        machines: vec![],
                        artifacts: vec![],
                        briefings: vec![],
                    },
                )?;
                settings.workdir_view(&mut view, workdir.as_deref());
                Ok(view)
            }
            ("PUT", ["teams", id]) => {
                let index = position(&self.teams, id, |team| &team.id)?;
                let has_workdir = body.get("workdir").is_some();
                let has_shell = body.get("shell").is_some();
                let edit: TeamEdit = serde_json::from_value(body)?;
                if edit.name.is_none() && !has_workdir && !has_shell {
                    return Err(invalid());
                }
                if let Some(name) = edit.name {
                    let name = nonempty(name)?;
                    self.check_team_name(&name, Some(id))?;
                    self.teams[index].name = name;
                }
                let team = &mut self.teams[index];
                let mut workdir_changed = false;
                if has_workdir {
                    let workdir = settings.validate_workdir(edit.workdir)?;
                    workdir_changed = workdir != team.workdir;
                    team.workdir = workdir;
                }
                let shell_changed = update_shell(&mut team.shell, has_shell, edit.shell)?;
                let mut view = json!(team);
                view["shell_changed"] = json!(shell_changed);
                settings.workdir_view(&mut view, team.workdir.as_deref());
                view["workdir_changed"] = json!(workdir_changed);
                Ok(view)
            }
            ("DELETE", ["teams", id]) => {
                let index = position(&self.teams, id, |team| &team.id)?;
                if self.teams.len() == 1 {
                    return Err(invalid());
                }
                self.teams.remove(index);
                Ok(json!({}))
            }
            ("POST", ["teams", id, "bodies"]) => {
                let index = position(&self.teams, id, |team| &team.id)?;
                let request: NewBody = serde_json::from_value(body)?;
                let persona_id = ProfileId::parse(request.persona_id)?;
                settings.check_profile(&persona_id)?;
                let profile = settings.profiles()?.load(&persona_id)?;
                let names: HashSet<_> = self
                    .teams
                    .iter()
                    .flat_map(|team| team.bodies.iter().map(|body| body.name.as_str()))
                    .collect();
                let name = (1..)
                    .map(|index| format!("{}-{}", profile.config.name, suffix(index)))
                    .find(|name| !names.contains(name.as_str()))
                    .ok_or_else(invalid)?;
                added(
                    &mut self.teams[index].bodies,
                    Body {
                        id: new_id("body"),
                        persona_id,
                        shell: validate_shell(request.shell)?,
                        name,
                        status: request.status.unwrap_or(SessionStatus::Idle),
                        status_from_osc: false,
                        subagent_running: request.subagent_running,
                        inline_shell_running: request.inline_shell_running,
                        generation: 1,
                        chat: vec![],
                    },
                )
            }
            (_, ["teams", id, route @ ..]) => {
                let index = position(&self.teams, id, |team| &team.id)?;
                self.teams[index].change(method, route, body)
            }
            (_, ["library", kind, rest @ ..]) => self.library.change(method, kind, rest, body),
            _ => Err(not_found()),
        }
    }

    fn check_team_name(&self, name: &str, except: Option<&str>) -> Result<()> {
        if self
            .teams
            .iter()
            .any(|team| team.name == name && Some(team.id.as_str()) != except)
        {
            return Err(GyumuError::Conflict("team name already exists".into()));
        }
        Ok(())
    }

    fn unread(&self) -> u64 {
        self.teams
            .iter()
            .flat_map(|team| &team.machines)
            .fold(0u64, |count, machine| {
                count.saturating_add(machine.fields.unread.unwrap_or_default())
            })
    }

    fn secretary_view(&self, settings: &Settings) -> Value {
        let mut view = json!({
            "persona_id": self.secretary.persona_id,
            "status": self.secretary.status,
            "notes": self.secretary.notes,
            "chat": self.secretary.chat,
        });
        if let Some(shell) = &self.secretary.shell {
            view["shell"] = json!(shell);
        }
        settings.workdir_view(&mut view, self.secretary.workdir.as_deref());
        view
    }

    fn status_view(&self) -> Value {
        let stalled: Vec<_> = self
            .teams
            .iter()
            .filter(|team| !team.running())
            .map(|team| json!({"id": team.id, "name": team.name}))
            .collect();
        let blocked: Vec<_> = self.teams.iter().flat_map(|team| {
            team.bodies.iter().filter(|body| matches!(body.status, SessionStatus::Ask | SessionStatus::Blocked)).map(|body| {
                json!({"id": body.id, "name": body.name, "team_id": team.id, "team_name": team.name})
            })
        }).collect();
        json!({
            "teams": self.teams.iter().map(|team| json!({
                "id": team.id, "name": team.name, "running": team.running(),
                "bodies": team.bodies.iter().map(|body| json!({
                    "id": body.id, "name": body.name, "status": body.status,
                    "persona_id": body.persona_id,
                    "subagent_running": body.subagent_running, "inline_shell_running": body.inline_shell_running,
                })).collect::<Vec<_>>(),
                "machines": team.machines.iter().map(|machine| json!({
                    "id": machine.id, "name": machine.fields.name, "status": machine.fields.status,
                })).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
            "stalled_teams": stalled, "blocked_bodies": blocked,
            "unread_notifications": self.unread().saturating_add(self.notifications.len() as u64),
            "unread_notification_list": self.unread_notification_list(),
            "notification_details": self.notifications,
        })
    }

    fn unread_notification_list(&self) -> Vec<Value> {
        let mut counts = BTreeMap::new();
        for notification in &self.notifications {
            *counts.entry(notification.target.as_str()).or_insert(0u64) += 1;
        }
        let mut list = Vec::new();
        for team in &self.teams {
            let targets = team
                .bodies
                .iter()
                .map(|body| (body.id.as_str(), body.name.as_str(), 0))
                .chain(team.machines.iter().map(|machine| {
                    (
                        machine.id.as_str(),
                        machine.fields.name.as_deref().unwrap_or(&machine.id),
                        machine.fields.unread.unwrap_or_default(),
                    )
                }));
            for (target, name, saved_count) in targets {
                let unread =
                    saved_count.saturating_add(counts.get(target).copied().unwrap_or_default());
                if unread > 0 {
                    list.push(json!({"target": target, "team_id": team.id, "name": name, "unread": unread}));
                }
            }
        }
        if let Some(unread) = counts.get(SECRETARY_ID) {
            list.push(json!({"target": SECRETARY_ID, "name": "秘書LLM", "unread": unread}));
        }
        list
    }
}

impl Team {
    fn running(&self) -> bool {
        self.bodies.iter().any(|body| {
            !body.status.stopped()
                && (body.status.working() || body.subagent_running || body.inline_shell_running)
        }) || self
            .machines
            .iter()
            .any(|machine| machine.fields.status.is_some_and(SessionStatus::working))
    }

    fn change(&mut self, method: &str, path: &[&str], body: Value) -> Result<Value> {
        match (method, path) {
            ("PUT", ["bodies", id]) => {
                let target = find_mut(&mut self.bodies, id, |body| &body.id)?;
                let has_shell = body.get("shell").is_some();
                let edit: BodyEdit = serde_json::from_value(body)?;
                let shell_changed = update_shell(&mut target.shell, has_shell, edit.shell)?;
                if let Some(name) = edit.name {
                    target.name = nonempty(name)?;
                }
                if let Some(status) = edit.status {
                    target.status = status;
                    target.status_from_osc = false;
                    if status.stopped() {
                        target.subagent_running = false;
                        target.inline_shell_running = false;
                    }
                }
                if let Some(running) = edit.subagent_running {
                    target.subagent_running = running;
                }
                if let Some(running) = edit.inline_shell_running {
                    target.inline_shell_running = running;
                }
                let mut view = json!(target);
                view["shell_changed"] = json!(shell_changed);
                Ok(view)
            }
            ("POST", ["bodies", id, "generation"]) => {
                if !body.is_null() && !body.as_object().is_some_and(|fields| fields.is_empty()) {
                    return Err(invalid());
                }
                let target = find_mut(&mut self.bodies, id, |body| &body.id)?;
                target.generation = target.generation.checked_add(1).ok_or_else(invalid)?;
                target.status_from_osc = false;
                Ok(json!(target))
            }
            ("DELETE", ["bodies", id]) => {
                remove(&mut self.bodies, id, |body| &body.id)?;
                self.briefings
                    .retain(|briefing| briefing.fields.body_id != *id);
                Ok(json!({}))
            }
            ("POST", ["machines"]) => {
                let mut fields: MachineEdit = serde_json::from_value(body)?;
                fields.shell = validate_shell(fields.shell)?;
                fields.name = Some(nonempty(fields.name.take().ok_or_else(invalid)?)?);
                fields.status.get_or_insert(SessionStatus::Stopped);
                fields.permissions.get_or_insert_with(BTreeMap::new);
                fields.unread.get_or_insert(0);
                added(
                    &mut self.machines,
                    Machine {
                        id: new_id("machine"),
                        status_from_osc: false,
                        fields,
                    },
                )
            }
            ("PUT", ["machines", id]) => {
                let target = find_mut(&mut self.machines, id, |machine| &machine.id)?;
                let has_shell = body.get("shell").is_some();
                let edit: MachineEdit = serde_json::from_value(body)?;
                let shell_changed = update_shell(&mut target.fields.shell, has_shell, edit.shell)?;
                target.fields.name = edit
                    .name
                    .map(nonempty)
                    .transpose()?
                    .or(target.fields.name.take());
                if let Some(status) = edit.status {
                    target.fields.status = Some(status);
                    target.status_from_osc = false;
                }
                target.fields.permissions = edit.permissions.or(target.fields.permissions.take());
                target.fields.unread = edit.unread.or(target.fields.unread);
                target.fields.command = edit.command.or(target.fields.command.take());
                let mut view = json!(target);
                view["shell_changed"] = json!(shell_changed);
                Ok(view)
            }
            ("DELETE", ["machines", id]) => remove(&mut self.machines, id, |machine| &machine.id),
            ("POST", ["artifacts"]) => {
                let mut fields: NewArtifact = serde_json::from_value(body)?;
                fields.title = nonempty(fields.title)?;
                if let Some(id) = &fields.body_id {
                    position(&self.bodies, id, |body| &body.id)?;
                }
                added(
                    &mut self.artifacts,
                    Artifact {
                        id: new_id("artifact"),
                        fields,
                        comments: vec![],
                    },
                )
            }
            ("POST", ["artifacts", id, "comments"]) => {
                let artifact = find_mut(&mut self.artifacts, id, |artifact| &artifact.id)?;
                let mut fields: NewComment = serde_json::from_value(body)?;
                let line_count = artifact.fields.content.lines().count();
                if artifact.fields.kind != ArtifactKind::Diff
                    || fields.line == 0
                    || fields.line > line_count
                    || fields
                        .end_line
                        .is_some_and(|end| end < fields.line || end > line_count)
                {
                    return Err(invalid());
                }
                fields.text = nonempty(fields.text)?;
                added(
                    &mut artifact.comments,
                    Comment {
                        id: new_id("comment"),
                        fields,
                    },
                )
            }
            ("DELETE", ["artifacts", id, "comments", comment_id]) => {
                let artifact = find_mut(&mut self.artifacts, id, |artifact| &artifact.id)?;
                remove(&mut artifact.comments, comment_id, |comment| &comment.id)
            }
            ("POST", ["briefings"]) => {
                let mut fields: NewBriefing = serde_json::from_value(body)?;
                position(&self.bodies, &fields.body_id, |body| &body.id)?;
                fields.title = nonempty(fields.title)?;
                if fields.options.is_empty()
                    || fields
                        .options
                        .iter()
                        .any(|option| option.label().trim().is_empty())
                {
                    return Err(invalid());
                }
                added(
                    &mut self.briefings,
                    Briefing {
                        id: new_id("briefing"),
                        fields,
                        selected: None,
                    },
                )
            }
            ("POST", ["briefings", id, "select"]) => {
                let briefing = find_mut(&mut self.briefings, id, |briefing| &briefing.id)?;
                let selection: BriefingSelection = serde_json::from_value(body)?;
                let option = briefing
                    .fields
                    .options
                    .get(selection.option)
                    .ok_or_else(invalid)?;
                let target = find_mut(&mut self.bodies, &briefing.fields.body_id, |body| &body.id)?;
                if briefing.selected != Some(selection.option) {
                    target.chat.push(Message::new(
                        true,
                        format!("{} — {}", briefing.fields.title, option.label()),
                    ));
                    briefing.selected = Some(selection.option);
                }
                Ok(json!(briefing))
            }
            _ => Err(not_found()),
        }
    }
}

impl Library {
    fn change(&mut self, method: &str, kind: &str, path: &[&str], body: Value) -> Result<Value> {
        let entries = match kind {
            "skills" => &mut self.skills,
            "tools" => &mut self.tools,
            "machines" => &mut self.machines,
            _ => return Err(not_found()),
        };
        match (method, path) {
            ("POST", []) => {
                let mut body = body;
                let id = match body.as_object_mut().ok_or_else(invalid)?.remove("id") {
                    Some(value) => {
                        ProfileId::parse(value.as_str().ok_or_else(invalid)?)?.to_string()
                    }
                    None => new_id(match kind {
                        "skills" => "skill",
                        "tools" => "tool",
                        _ => "machine-template",
                    }),
                };
                if entries.iter().any(|entry| entry.id == id) {
                    return Err(GyumuError::Conflict("library item already exists".into()));
                }
                let mut fields: LibraryEdit = serde_json::from_value(body)?;
                fields.validate(kind)?;
                added(entries, LibraryItem { id, fields })
            }
            ("PUT", [id]) => {
                let item = find_mut(entries, id, |entry| &entry.id)?;
                let edit: LibraryEdit = serde_json::from_value(body)?;
                let fields = &mut item.fields;
                fields.name = edit.name.or(fields.name.take());
                fields.when_to_use = edit.when_to_use.or(fields.when_to_use.take());
                fields.description = edit.description.or(fields.description.take());
                fields.body = edit.body.or(fields.body.take());
                fields.command = edit.command.or(fields.command.take());
                fields.category = edit.category.or(fields.category.take());
                fields.kind = edit.kind.or(fields.kind.take());
                fields.osc_rule = edit.osc_rule.or(fields.osc_rule.take());
                fields.validate(kind)?;
                Ok(json!(item))
            }
            ("DELETE", [id]) => remove(entries, id, |entry| &entry.id),
            _ => Err(not_found()),
        }
    }
}

impl LibraryEdit {
    fn validate(&mut self, kind: &str) -> Result<()> {
        self.name = Some(nonempty(self.name.take().ok_or_else(invalid)?)?);
        for field in [
            &self.when_to_use,
            if kind == "skills" {
                &self.body
            } else {
                &self.command
            },
        ] {
            if field.as_deref().is_none_or(|value| value.trim().is_empty()) {
                return Err(invalid());
            }
        }
        Ok(())
    }
}

fn update_shell(
    current: &mut Option<String>,
    present: bool,
    shell: Option<String>,
) -> Result<bool> {
    if !present {
        return Ok(false);
    }
    let shell = validate_shell(shell)?;
    let changed = *current != shell;
    *current = shell;
    Ok(changed)
}

fn nonempty(value: String) -> Result<String> {
    let value = value.trim();
    if value.is_empty() {
        Err(invalid())
    } else {
        Ok(value.to_owned())
    }
}

fn new_id(prefix: &str) -> String {
    format!("{prefix}-{}", Uuid::new_v4().simple())
}

fn suffix(mut index: usize) -> String {
    let mut letters = Vec::new();
    while index > 0 {
        index -= 1;
        letters.push(char::from(b'A' + (index % 26) as u8));
        index /= 26;
    }
    letters.into_iter().rev().collect()
}

fn position<T>(items: &[T], id: &str, key: impl Fn(&T) -> &str) -> Result<usize> {
    items
        .iter()
        .position(|item| key(item) == id)
        .ok_or_else(not_found)
}

fn find_mut<'a, T>(items: &'a mut [T], id: &str, key: impl Fn(&T) -> &str) -> Result<&'a mut T> {
    items
        .iter_mut()
        .find(|item| key(item) == id)
        .ok_or_else(not_found)
}

fn added<T: Serialize>(items: &mut Vec<T>, item: T) -> Result<Value> {
    let view = serde_json::to_value(&item)?;
    items.push(item);
    Ok(view)
}

fn remove<T>(items: &mut Vec<T>, id: &str, key: impl Fn(&T) -> &str) -> Result<Value> {
    items.remove(position(items, id, key)?);
    Ok(json!({}))
}

const SEED: &str = r#"{
  "teams": [],
  "library": {"skills": [], "tools": [], "machines": []},
  "secretary": {"persona_id": "secretary", "notes": [], "chat": []}
}"#;
