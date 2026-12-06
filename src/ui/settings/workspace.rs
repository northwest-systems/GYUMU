use std::collections::{BTreeMap, HashSet};

use chrono::Utc;
use serde::Serialize;

use super::*;
use crate::context::{PersonaEquipment, compose_persona_markdown};
use crate::ui::pty_hub::{PtyLaunchSpec, PtyTargetPlan};

#[derive(Serialize, Deserialize)]
pub(super) struct Workspace {
    teams: Vec<Team>,
    library: Library,
    secretary: Secretary,
}

#[derive(Serialize, Deserialize)]
struct Team {
    id: String,
    name: String,
    bodies: Vec<Body>,
    machines: Vec<Machine>,
    artifacts: Vec<Artifact>,
    briefings: Vec<Briefing>,
}

#[derive(Serialize, Deserialize)]
struct Body {
    id: String,
    persona_id: ProfileId,
    name: String,
    status: BodyStatus,
    #[serde(default, rename = "subagentRunning")]
    subagent_running: bool,
    #[serde(default, rename = "inlineShellRunning")]
    inline_shell_running: bool,
    generation: u32,
    chat: Vec<Message>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum BodyStatus {
    Todo,
    Running,
    Waiting,
    Ask,
    Blocked,
    Done,
    Cancelled,
}

impl BodyStatus {
    fn stopped(self) -> bool {
        matches!(self, Self::Blocked | Self::Done | Self::Cancelled)
    }
}

#[derive(Serialize, Deserialize)]
struct Machine {
    id: String,
    #[serde(flatten)]
    fields: MachineEdit,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MachineEdit {
    name: Option<String>,
    status: Option<MachineStatus>,
    permissions: Option<BTreeMap<String, Permission>>,
    unread: Option<u64>,
    command: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum MachineStatus {
    Running,
    Waiting,
    Stopped,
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
    notes: Vec<String>,
    chat: Vec<Message>,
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
struct Name {
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewBody {
    #[serde(alias = "agent_id")]
    persona_id: String,
    status: Option<BodyStatus>,
    #[serde(default, rename = "subagentRunning")]
    subagent_running: bool,
    #[serde(default, rename = "inlineShellRunning")]
    inline_shell_running: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BodyEdit {
    name: Option<String>,
    status: Option<BodyStatus>,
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
struct SecretaryRequest {
    message: String,
    query: Option<SecretaryQuery>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum SecretaryQuery {
    Blocked,
    Stalled,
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
        deliver: impl Fn(&str, &str) -> bool,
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

    pub(in crate::ui) fn record_osc7577_reply(
        &self,
        id: &str,
        message: String,
    ) -> Result<Option<Value>> {
        let mut workspace = self.load_workspace()?;
        let Some(target) = workspace.body_mut(id) else {
            return Ok(None);
        };
        let mut reply = Message::new(false, display_text(message));
        reply.id = Some(new_id("chat"));
        let entry = added(&mut target.chat, reply)?;
        self.save_workspace(&workspace)?;
        Ok(Some(entry))
    }

    pub(in crate::ui) fn pty_target_plan(&self, target: &str) -> Result<PtyTargetPlan> {
        let workspace = self.load_workspace()?;
        for team in &workspace.teams {
            if let Some(body) = team.bodies.iter().find(|item| item.id == target) {
                return match body.status {
                    BodyStatus::Blocked | BodyStatus::Done | BodyStatus::Cancelled => {
                        Ok(PtyTargetPlan::Stopped)
                    }
                    BodyStatus::Todo
                    | BodyStatus::Running
                    | BodyStatus::Waiting
                    | BodyStatus::Ask => {
                        let mut env = BTreeMap::new();
                        env.insert("GYUMU_TEAM_ID".into(), team.id.clone());
                        env.insert("GYUMU_BODY_ID".into(), body.id.clone());
                        env.insert("GYUMU_PERSONA_ID".into(), body.persona_id.as_str().into());
                        env.insert("GYUMU_GENERATION".into(), body.generation.to_string());
                        Ok(PtyTargetPlan::Active(PtyLaunchSpec {
                            workdir: self.project.clone(),
                            command: None,
                            env,
                        }))
                    }
                };
            }
            if let Some(machine) = team.machines.iter().find(|item| item.id == target) {
                let status = machine.fields.status.unwrap_or(MachineStatus::Stopped);
                return match status {
                    MachineStatus::Stopped => Ok(PtyTargetPlan::Stopped),
                    MachineStatus::Running | MachineStatus::Waiting => {
                        let mut env = BTreeMap::new();
                        env.insert("GYUMU_TEAM_ID".into(), team.id.clone());
                        env.insert("GYUMU_MACHINE_ID".into(), machine.id.clone());
                        Ok(PtyTargetPlan::Active(PtyLaunchSpec {
                            workdir: self.project.clone(),
                            command: machine.fields.command.clone(),
                            env,
                        }))
                    }
                };
            }
        }
        Ok(PtyTargetPlan::Unknown)
    }

    pub(in crate::ui) fn live_pty_targets(&self) -> Result<HashSet<String>> {
        let workspace = self.load_workspace()?;
        let mut live = HashSet::new();
        for team in &workspace.teams {
            for body in &team.bodies {
                if !body.status.stopped() {
                    live.insert(body.id.clone());
                }
            }
            for machine in &team.machines {
                if matches!(
                    machine.fields.status.unwrap_or(MachineStatus::Stopped),
                    MachineStatus::Running | MachineStatus::Waiting
                ) {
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
                        if !body.status.stopped()
                            && row.effective_state == crate::core::model::RuntimeState::Running
                        {
                            body.status = BodyStatus::Running;
                        }
                    }
                }
                json!({
                    "versions": {"gyumu": super::super::GYUMU_VERSION, "ui": super::super::UI_VERSION},
                    "teams": workspace.teams,
                    "library": workspace.library,
                    "personas": self.persona_summaries(true, &observed)?,
                    "secretary": workspace.secretary_view(),
                    "unread_notifications": workspace.unread(),
                })
            }
            ("GET", "/api/secretary") => workspace.secretary_view(),
            _ => {
                check_editable(&body)?;
                let parts: Vec<_> = path.trim_start_matches('/').split('/').collect();
                let changed = workspace.change(self, method, &parts, body)?;
                self.save_workspace(&workspace)?;
                changed
            }
        };
        redact_strings(&mut view);
        Ok(view)
    }
}

impl Workspace {
    fn body_mut(&mut self, id: &str) -> Option<&mut Body> {
        self.teams
            .iter_mut()
            .flat_map(|team| &mut team.bodies)
            .find(|body| body.id == id)
    }

    pub(super) fn compose(&self, profile: &Profile) -> String {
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
        compose_persona_markdown(
            profile,
            &equipped(
                &profile.config.equipped_skill_ids,
                &self.library.skills,
                false,
            ),
            &equipped(&profile.config.equipped_tool_ids, &self.library.tools, true),
        )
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
                let name = name_from(body)?;
                self.check_team_name(&name, None)?;
                added(
                    &mut self.teams,
                    Team {
                        id: new_id("team"),
                        name,
                        bodies: vec![],
                        machines: vec![],
                        artifacts: vec![],
                        briefings: vec![],
                    },
                )
            }
            ("PUT", ["teams", id]) => {
                let index = position(&self.teams, id, |team| &team.id)?;
                let name = name_from(body)?;
                self.check_team_name(&name, Some(id))?;
                self.teams[index].name = name;
                Ok(json!(self.teams[index]))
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
                        name,
                        status: request.status.unwrap_or(BodyStatus::Todo),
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
            ("POST", ["secretary", "chat"]) => self.secretary_chat(body),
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

    fn secretary_view(&self) -> Value {
        let stalled: Vec<_> = self
            .teams
            .iter()
            .filter(|team| !team.running())
            .map(|team| json!({"id": team.id, "name": team.name}))
            .collect();
        let blocked: Vec<_> = self.teams.iter().flat_map(|team| {
            team.bodies.iter().filter(|body| body.status == BodyStatus::Blocked).map(|body| {
                json!({"id": body.id, "name": body.name, "team_id": team.id, "team_name": team.name})
            })
        }).collect();
        json!({
            "notes": self.secretary.notes, "chat": self.secretary.chat,
            "stalled_teams": stalled, "blocked_bodies": blocked,
            "unread_notifications": self.unread(),
        })
    }

    fn secretary_chat(&mut self, body: Value) -> Result<Value> {
        let request: SecretaryRequest = serde_json::from_value(body)?;
        let message = nonempty(request.message)?;
        let reply = match request.query {
            Some(SecretaryQuery::Blocked) => {
                let names: Vec<_> = self
                    .teams
                    .iter()
                    .flat_map(|team| {
                        team.bodies
                            .iter()
                            .filter(|body| body.status == BodyStatus::Blocked)
                            .map(|body| format!("{} / {}", team.name, body.name))
                    })
                    .collect();
                if names.is_empty() {
                    "保留中のボディはいません。".into()
                } else {
                    format!("保留中のボディ\n{}", names.join("\n"))
                }
            }
            Some(SecretaryQuery::Stalled) => {
                let names: Vec<_> = self
                    .teams
                    .iter()
                    .filter(|team| !team.running())
                    .map(|team| team.name.as_str())
                    .collect();
                if names.is_empty() {
                    "全チームに稼働中のボディか機械があります。".into()
                } else {
                    format!("稼働中のボディ・機械がないチーム\n{}", names.join("\n"))
                }
            }
            None => format!(
                "チーム {} 件、未読通知 {} 件。",
                self.teams.len(),
                self.unread()
            ),
        };
        self.secretary
            .chat
            .extend([Message::new(true, message), Message::new(false, reply)]);
        Ok(self.secretary_view())
    }
}

impl Team {
    fn running(&self) -> bool {
        self.bodies.iter().any(|body| {
            !body.status.stopped()
                && (body.status == BodyStatus::Running
                    || body.subagent_running
                    || body.inline_shell_running)
        }) || self
            .machines
            .iter()
            .any(|machine| machine.fields.status == Some(MachineStatus::Running))
    }

    fn change(&mut self, method: &str, path: &[&str], body: Value) -> Result<Value> {
        match (method, path) {
            ("PUT", ["bodies", id]) => {
                let target = find_mut(&mut self.bodies, id, |body| &body.id)?;
                let edit: BodyEdit = serde_json::from_value(body)?;
                if let Some(name) = edit.name {
                    target.name = nonempty(name)?;
                }
                if let Some(status) = edit.status {
                    target.status = status;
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
                Ok(json!(target))
            }
            ("POST", ["bodies", id, "generation"]) => {
                if !body.is_null() && !body.as_object().is_some_and(|fields| fields.is_empty()) {
                    return Err(invalid());
                }
                let target = find_mut(&mut self.bodies, id, |body| &body.id)?;
                target.generation = target.generation.checked_add(1).ok_or_else(invalid)?;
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
                fields.name = Some(nonempty(fields.name.take().ok_or_else(invalid)?)?);
                fields.status.get_or_insert(MachineStatus::Stopped);
                fields.permissions.get_or_insert_with(BTreeMap::new);
                fields.unread.get_or_insert(0);
                added(
                    &mut self.machines,
                    Machine {
                        id: new_id("machine"),
                        fields,
                    },
                )
            }
            ("PUT", ["machines", id]) => {
                let target = find_mut(&mut self.machines, id, |machine| &machine.id)?;
                let edit: MachineEdit = serde_json::from_value(body)?;
                target.fields.name = edit
                    .name
                    .map(nonempty)
                    .transpose()?
                    .or(target.fields.name.take());
                target.fields.status = edit.status.or(target.fields.status);
                target.fields.permissions = edit.permissions.or(target.fields.permissions.take());
                target.fields.unread = edit.unread.or(target.fields.unread);
                target.fields.command = edit.command.or(target.fields.command.take());
                Ok(json!(target))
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

fn name_from(body: Value) -> Result<String> {
    nonempty(serde_json::from_value::<Name>(body)?.name)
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

const SEED: &str = r##"{
  "teams": [{
    "id": "team-default", "name": "サンプルチーム",
    "bodies": [{
      "id": "body-default", "persona_id": "default", "name": "サンプルボディ-A",
      "status": "todo", "generation": 1, "chat": []
    }],
    "machines": [{
      "id": "machine-default", "name": "テスト機", "status": "stopped",
      "permissions": {"default": "read"}, "unread": 0, "command": "cargo test"
    }],
    "artifacts": [{
      "id": "artifact-default", "kind": "diff", "title": "PTY自動切断とレイアウト調整の差分例", "path": "src/ui/pty_hub.rs",
      "content": "@@ -184,7 +184,11 @@ impl PtyBridge for PortablePtyHub {\n     fn detach(&self, client: Uuid, target: &str) {\n-        let mut sessions = self.sessions.lock().unwrap();\n-        sessions.remove(target);\n+        let sessions = self.sessions.lock().unwrap();\n+        if let Some(session) = sessions.get(target) {\n+            session.subscribers.lock().unwrap().remove(&client);\n+        }\n     }\n \n@@ -212,6 +216,10 @@ impl PtyBridge for PortablePtyHub {\n     fn reconcile_live(&self, live_ids: &HashSet<String>) {\n         let mut sessions = self.sessions.lock().unwrap();\n-        // TODO: stop blocked sessions\n+        for id in sessions.keys().filter(|k| !live_ids.contains(*k)).cloned().collect::<Vec<_>>() {\n+            if let Some(mut session) = sessions.remove(&id) {\n+                session.terminate();\n+            }\n+        }\n     }", "body_id": "body-default",
      "comments": [
        {"id": "comment-default-1", "line": 3, "end_line": 8, "author": "LLM 解説", "text": "画面を離れたときの detach では購読者だけを外し、裏側のプロセス自体は止めないように変更しました。"},
        {"id": "comment-default-2", "line": 12, "end_line": 18, "author": "LLM 解説", "text": "TTJステータスが保留・完了・中止になった対象だけバックエンドセッションを確実に終了してリソースを解放します。"}
      ]
    }],
    "briefings": [{
      "id": "briefing-default", "body_id": "body-default", "title": "変更の確認方法",
      "visuals": [{"title": "確認の流れ", "nodes": [["差分", "変更を確認"], ["テスト", "動作を確認"]]}],
      "notes": [], "options": [["差分を読む", "先に変更内容を確認する"], ["テストを確認する", "先に実行結果を確認する"]],
      "selected": null
    }]
  }],
  "library": {
    "skills": [{
      "id": "skill-review", "name": "差分点検", "when_to_use": "修正後に変更範囲を確認するとき。",
      "body": "差分を読み、依頼と一致するか確認する。"
    }],
    "tools": [{
      "id": "tool-git-diff", "name": "Git Diff", "when_to_use": "作業ツリーの差分を確認するとき。",
      "command": "git diff"
    }],
    "machines": [{
      "id": "machine-template-test", "name": "テスト機", "when_to_use": "Rust のテストを実行するとき。",
      "command": "cargo test"
    }]
  },
  "secretary": {"notes": ["チームの稼働状況と保留中のボディをここで確認できます。"], "chat": []}
}"##;
