use std::collections::HashMap;

use super::workspace::Workspace;
use super::*;
use crate::context::{ContextBuildRequest, ContextBuilder};
use crate::context_manager::{MemoryProvider, ProfileMemorySummaryProvider, SlotBundle, SlotItem};
use crate::core::ids::{IndividualId, WorkScopeId};
use crate::provider::{build_adapter, preview_cli_command};
use crate::runtime::SessionStatusRow;
use crate::ui::pty_hub::{PtyCommand, PtyLaunchSpec, PtyTargetPlan, strip_windows_verbatim};

impl Settings {
    pub(super) fn provider_pty_plan(
        &self,
        workspace: &Workspace,
        target: &str,
        scope: &str,
        persona: &ProfileId,
        generation: u32,
        workdir: PathBuf,
        mut env: std::collections::BTreeMap<String, String>,
        shell: Option<String>,
    ) -> Result<PtyTargetPlan> {
        let profile = self.profiles()?.load(persona)?;
        let individual_id = IndividualId::parse(target)?;
        let work_scope = WorkScopeId::parse(scope)?;
        let workdir = workdir.to_string_lossy().into_owned();
        let data_dir = strip_windows_verbatim(&self.data);
        let context_dir = checked(
            &data_dir,
            Path::new("ui-pty")
                .join(target)
                .join(generation.to_string()),
        )?;
        let slots = SlotBundle {
            soul: SlotItem {
                reference: format!("profile:{persona}/SOUL.md"),
                content: profile.soul.clone(),
            },
            memory: ProfileMemorySummaryProvider.select_for_context(
                &profile,
                &[],
                profile.config.slots.active_memory_records,
            )?,
            context: None,
        };
        let (skills, tools) = workspace.equipment(&profile);
        let context = ContextBuilder::build_with_equipment(
            ContextBuildRequest {
                individual_id: &individual_id,
                generation,
                work_scope: &work_scope,
                profile: &profile,
                slots: &slots,
                extra_context_refs: &[],
                initial_prompt: None,
                workdir: &workdir,
                generation_dir: &context_dir,
            },
            &skills,
            &tools,
        )?;
        env.extend([
            (
                "GYUMU_PROJECT_ROOT".into(),
                strip_windows_verbatim(&self.project)
                    .to_string_lossy()
                    .into_owned(),
            ),
            (
                "GYUMU_DATA_DIR".into(),
                data_dir.to_string_lossy().into_owned(),
            ),
            ("GYUMU_BODY_ID".into(), target.into()),
            ("GYUMU_INDIVIDUAL_ID".into(), target.into()),
            ("GYUMU_PERSONA_ID".into(), persona.to_string()),
            ("GYUMU_PROFILE".into(), persona.to_string()),
            ("GYUMU_GENERATION".into(), generation.to_string()),
        ]);
        if let Some(bin_dir) = std::env::current_exe()?.parent() {
            let inherited_path = std::env::var_os("PATH").unwrap_or_default();
            let path = std::env::join_paths(
                std::iter::once(bin_dir.to_path_buf())
                    .chain(std::env::split_paths(&inherited_path)),
            )
            .map_err(|error| GyumuError::InvalidArgument(error.to_string()))?;
            env.insert("PATH".into(), path.to_string_lossy().into_owned());
        }
        let provider = profile.default_provider()?;
        env.insert("GYUMU_PROVIDER".into(), provider.as_str().into());
        let mut launch = build_adapter(provider)?
            .prepare(&context, &workdir, env)?
            .spec;
        if cfg!(windows) && shell.as_deref() == Some("wsl") {
            if provider == crate::core::model::ProviderKind::Mock {
                launch.program = "/bin/sh".into();
                launch.args = crate::provider::mock::posix_args();
            } else {
                // Resolve the provider against the Linux login shell's PATH.
                launch.program = provider.as_str().into();
            }
        }
        Ok(PtyTargetPlan::Active(PtyLaunchSpec {
            workdir: launch.workdir.into(),
            command: PtyCommand::Program {
                program: launch.program,
                args: launch.args,
            },
            env: launch.env,
            shell,
        }))
    }

    pub(super) fn personas(&self, method: &str, body: Value) -> Result<Value> {
        match method {
            "GET" => self.persona_summaries(false, &self.observed_bodies().unwrap_or_default()),
            "POST" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct NewPersona {
                    id: String,
                    name: Option<String>,
                    provider: Option<String>,
                    model: Option<String>,
                    avatar: Option<String>,
                    tagline: Option<String>,
                }
                check_editable(&body)?;
                let request: NewPersona = serde_json::from_value(body)?;
                let id = ProfileId::parse(request.id)?;
                let mut config: ProfileConfig = toml::from_str(DEFAULT_PROFILE_TOML)?;
                config.name = request.name.unwrap_or_else(|| id.to_string());
                if let Some(provider) = request.provider {
                    config.provider = provider;
                }
                config.model = request.model.filter(|model| !model.trim().is_empty());
                config.avatar = request.avatar;
                config.tagline = request.tagline;
                validate_config(&config)?;
                persona_view(self.save_new_profile(&id, &config)?)
            }
            _ => Err(not_found()),
        }
    }

    pub(super) fn persona_summaries(
        &self,
        include_equipment: bool,
        observed: &[SessionStatusRow],
    ) -> Result<Value> {
        self.check_profile(&ProfileId::default_profile())?;
        let store = self.profiles()?;
        let mut active = HashMap::new();
        for row in observed.iter().filter(|row| row.runtime_state.is_active()) {
            *active.entry(&row.profile).or_insert(0usize) += 1;
        }
        let mut summaries = Vec::new();
        for id in store.list()? {
            if sensitive(id.as_str()) {
                continue;
            }
            self.check_profile(&id)?;
            let profile = store.load(&id)?;
            let config = &profile.config;
            let mut summary = json!({
                "id": id,
                "name": config.name,
                "avatar": config.avatar,
                "tagline": config.tagline,
                "provider": config.provider,
                "model": config.model,
                "cli_preview": cli_preview(config),
                "skills": profile.available_skills,
                "external_tools": config.external_tools,
                "slots": config.slots,
                "limits": config.limits,
                "policy": config.policy,
                "soul_chars": profile.soul.chars().count(),
                "memory_chars": profile.memory_summary.chars().count(),
                "common_chars": profile.common_context.chars().count(),
                "active_bodies": active.get(&id).copied().unwrap_or(0),
            });
            if include_equipment {
                summary["equipped_skill_ids"] = json!(config.equipped_skill_ids);
                summary["equipped_tool_ids"] = json!(config.equipped_tool_ids);
            }
            redact_strings(&mut summary);
            summaries.push(summary);
        }
        Ok(json!(summaries))
    }

    pub(super) fn persona(&self, method: &str, path: &str, body: Value) -> Result<Value> {
        let (name, resource) = path.split_once('/').unwrap_or((path, ""));
        let id = ProfileId::parse(editable_text(name.into())?)?;
        let dir = self.check_profile(&id)?;
        if !dir.join("profile.toml").is_file() {
            return Err(not_found());
        }
        let store = self.profiles()?;
        match (method, resource) {
            ("GET", "") => persona_view(store.load(&id)?),
            ("GET", "composed") => {
                let profile = store.load(&id)?;
                let markdown = self.load_workspace()?.compose(&profile);
                Ok(json!({ "text": display_text(markdown) }))
            }
            ("PUT", "") => {
                update_persona(&dir, body)?;
                persona_view(store.load(&id)?)
            }
            ("DELETE", "") => {
                store.delete_profile(&id)?;
                Ok(json!({}))
            }
            ("POST", "duplicate") => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Duplicate {
                    new_id: String,
                    name: Option<String>,
                }
                check_editable(&body)?;
                let request: Duplicate = serde_json::from_value(body)?;
                let dst = ProfileId::parse(request.new_id)?;
                let name = request.name.as_deref().unwrap_or(dst.as_str());
                if name.trim().is_empty() {
                    return Err(invalid());
                }
                self.check_profile(&dst)?;
                persona_view(store.duplicate_with_name(&id, &dst, name)?)
            }
            ("GET" | "PUT", "common") => {
                edit_text(method, &dir.join("COMMON.md"), DEFAULT_COMMON_MD, body)
            }
            ("GET" | "PUT", "soul") => {
                edit_text(method, &dir.join("SOUL.md"), DEFAULT_SOUL_MD, body)
            }
            ("GET" | "PUT", "memory") => {
                edit_text(method, &dir.join("MEMORY.md"), DEFAULT_MEMORY_MD, body)
            }
            ("GET", "skills") => skill_details(&store.load(&id)?),
            ("POST", "skills") => create_skill(&dir, body),
            ("PUT" | "DELETE", _) if resource.starts_with("skills/") => {
                let skill = &resource["skills/".len()..];
                let path = skill_path(&dir, skill)?;
                if !path.is_file() {
                    return Err(not_found());
                }
                if method == "PUT" {
                    edit_text(method, &path, "", body)
                } else {
                    let skill_dir = path.parent().ok_or_else(invalid)?;
                    fs::remove_dir_all(skill_dir)?;
                    Ok(json!({}))
                }
            }
            _ => Err(not_found()),
        }
    }
}

fn cli_preview(config: &ProfileConfig) -> String {
    preview_cli_command(&config.provider, config.model.as_deref())
}

fn validate_config(config: &ProfileConfig) -> Result<()> {
    if config.name.trim().is_empty()
        || config
            .model
            .as_deref()
            .is_some_and(|model| model.chars().any(char::is_control))
        || ProviderKind::parse(&config.provider)? == ProviderKind::Shell
    {
        return Err(invalid());
    }
    Ok(())
}

fn persona_view(profile: Profile) -> Result<Value> {
    let mut view = json!({
        "id": profile.id,
        "config": profile.config,
        "common": profile.common_context,
        "soul": profile.soul,
        "memory": profile.memory_summary,
        "skills": skill_details(&profile)?,
        "cli_preview": cli_preview(&profile.config),
    });
    redact_strings(&mut view);
    Ok(view)
}

fn update_persona(dir: &Path, body: Value) -> Result<()> {
    check_editable(&body)?;
    let mut edit = body.as_object().cloned().ok_or_else(invalid)?;
    let mut documents = Vec::new();
    for (key, file) in [
        ("common", "COMMON.md"),
        ("soul", "SOUL.md"),
        ("memory", "MEMORY.md"),
    ] {
        if let Some(value) = edit.remove(key) {
            let text = value.as_str().ok_or_else(invalid)?.to_owned();
            documents.push((dir.join(file), text));
        }
    }
    let config_edit = match edit.remove("config") {
        Some(config) if edit.is_empty() => config,
        Some(_) => return Err(invalid()),
        None => Value::Object(edit),
    };
    let path = dir.join("profile.toml");
    let mut table = read_table(&path, None)?;
    let current: ProfileConfig = toml::Value::Table(table.clone()).try_into()?;
    merge_edit(&mut table, &serde_json::to_value(current)?, &config_edit)?;
    if table
        .get("model")
        .and_then(toml::Value::as_str)
        .is_some_and(|model| model.trim().is_empty())
    {
        table.remove("model");
    }
    let config: ProfileConfig = toml::Value::Table(table.clone()).try_into()?;
    validate_config(&config)?;
    check_editable(&serde_json::to_value(config)?)?;
    if config_edit
        .as_object()
        .is_some_and(|object| !object.is_empty())
    {
        atomic_write(&path, toml::to_string_pretty(&table)?.as_bytes())?;
    }
    for (path, text) in documents {
        atomic_write(&path, text.as_bytes())?;
    }
    Ok(())
}

fn skill_path(dir: &Path, skill: &str) -> Result<PathBuf> {
    check_component(skill)?;
    checked(dir, Path::new("skills").join(skill).join("SKILL.md"))
}

fn skill_details(profile: &Profile) -> Result<Value> {
    let mut skills = Vec::new();
    for name in &profile.available_skills {
        let path = skill_path(&profile.dir, name)?;
        skills.push(json!({
            "id": display_text(name.clone()),
            "text": display_text(fs::read_to_string(path)?),
        }));
    }
    Ok(json!(skills))
}

fn create_skill(dir: &Path, body: Value) -> Result<Value> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct NewSkill {
        #[serde(alias = "name")]
        id: String,
        text: String,
    }
    check_editable(&body)?;
    let request: NewSkill = serde_json::from_value(body)?;
    ProfileId::parse(&request.id)?;
    let path = skill_path(dir, &request.id)?;
    let skill_dir = path.parent().ok_or_else(invalid)?;
    fs::create_dir_all(checked(dir, "skills")?)?;
    match fs::create_dir(skill_dir) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            return Err(GyumuError::Conflict("skill already exists".into()));
        }
        Err(error) => return Err(error.into()),
    }
    if let Err(error) = atomic_write(&path, request.text.as_bytes()) {
        let _ = fs::remove_dir(skill_dir);
        return Err(error);
    }
    Ok(json!({ "id": request.id, "text": request.text }))
}

pub(super) fn tool_catalog() -> Value {
    let entries = [
        ("shell", "Shell", "local", "Run local commands."),
        ("filesystem", "Filesystem", "local", "Read and edit files."),
        (
            "git",
            "Git",
            "development",
            "Inspect and manage repository changes.",
        ),
        (
            "web-search",
            "Web Search",
            "web",
            "Search for public information.",
        ),
        (
            "ttjcore",
            "TTJ Core",
            "context",
            "Access TTJ-backed work context.",
        ),
        (
            "github",
            "GitHub",
            "development",
            "Access repositories, issues, and pull requests.",
        ),
        (
            "browser",
            "Browser",
            "web",
            "Open and interact with web pages.",
        ),
        (
            "test-runner",
            "Test Runner",
            "development",
            "Run automated tests.",
        ),
        ("docker", "Docker", "development", "Work with containers."),
        (
            "database",
            "Database",
            "data",
            "Query a configured database.",
        ),
    ];
    json!(entries.map(|(id, label, category, description)| json!({
        "id": id, "label": label, "category": category, "description": description,
    })))
}
