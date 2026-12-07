mod bodies;
mod personas;
mod workspace;
pub(super) use workspace::SessionStatus;
pub(crate) use workspace::workspace_status;

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;
use serde_json::{Value, json};
use toml::Table;
use uuid::Uuid;

use crate::context_manager::{self, ContextManagerSettings};
use crate::core::config::{DataPaths, ProjectConfig, ProviderSection, TerminalSection, UserConfig};
use crate::core::error::{GyumuError, Result};
use crate::core::ids::ProfileId;
use crate::core::model::ProviderKind;
use crate::memory::{MemoryRecord, MemoryStatus, MemoryStore};
use crate::profile::{
    DEFAULT_COMMON_MD, DEFAULT_MEMORY_MD, DEFAULT_PROFILE_TOML, DEFAULT_SOUL_MD, Profile,
    ProfileConfig, ProfileStore, is_link,
};
use crate::runtime::GyumuRuntime;
use crate::store::contains_lease_token;

pub(super) struct Settings {
    pub(super) project: PathBuf,
    pub(super) data: PathBuf,
}

impl Settings {
    pub(super) fn new(project: &Path, data: Option<&Path>) -> Result<Self> {
        let data = DataPaths::user_data_root(data)?;
        fs::create_dir_all(&data)?;
        let settings = Self {
            project: project.canonicalize()?,
            data: data.canonicalize()?,
        };
        settings.check_profile(&ProfileId::default_profile())?;
        settings.profiles()?.ensure_default()?;
        settings.load_workspace()?;
        Ok(settings)
    }

    pub(super) fn route(
        &self,
        method: &str,
        path: &str,
        body: Value,
        mut deliver: impl FnMut(&str, &str) -> bool,
    ) -> Result<Value> {
        if method == "POST" {
            let parts: Vec<_> = path.split('/').collect();
            match parts.as_slice() {
                ["", "api", "secretary", "chat"] => {
                    return self.workspace_secretary_chat(body, deliver);
                }
                ["", "api", "bodies", id, "chat"] => {
                    if let Some(entry) =
                        self.workspace_body_chat(None, id, body.clone(), &mut deliver)?
                    {
                        return Ok(entry);
                    }
                }
                ["", "api", "teams", team, "bodies", id, "chat"] => {
                    return self
                        .workspace_body_chat(Some(team), id, body, &mut deliver)?
                        .ok_or_else(not_found);
                }
                _ => {}
            }
        }
        if method == "POST"
            && (path.ends_with("/stop") || path.ends_with("/rebirth"))
            && (path.starts_with("/api/bodies/") || path.starts_with("/api/machines/"))
        {
            match self.workspace_route(method, path, body.clone()) {
                Err(GyumuError::NotFound(_)) if path.starts_with("/api/bodies/") => {}
                result => return result,
            }
        }
        match (method, path) {
            ("GET" | "PUT", "/api/project") => {
                let path = checked(&self.project, ".gyumu/project.toml")?;
                let table = match read_table(&path, None) {
                    Ok(table) => table,
                    Err(GyumuError::NotFound(_)) => self.new_project()?,
                    Err(error) => return Err(error),
                };
                edit_document(method, body, &path, table, project_view)
            }
            ("GET" | "PUT", "/api/user") => {
                let path = checked(&self.data, "config.toml")?;
                edit_document(
                    method,
                    body,
                    &path,
                    read_table(&path, Some(Table::new()))?,
                    user_view,
                )
            }
            ("GET", "/api/profiles") => {
                self.check_profile(&ProfileId::default_profile())?;
                let names = self.profiles()?.list()?;
                Ok(json!(
                    names
                        .into_iter()
                        .filter(|name| !sensitive(name.as_str()))
                        .collect::<Vec<_>>()
                ))
            }
            ("POST", "/api/profiles") => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct NewProfile {
                    name: String,
                }
                let entry: NewProfile = serde_json::from_value(body)?;
                let profile = ProfileId::parse(editable_text(entry.name)?)?;
                self.create_profile(&profile)?;
                Ok(json!({ "name": profile }))
            }
            ("GET", "/api/status") => self.status(),
            ("GET", "/api/tools/catalog") => Ok(personas::tool_catalog()),
            (
                _,
                "/api/workspace"
                | "/api/teams"
                | "/api/secretary"
                | "/api/workspace/notifications/read",
            ) => self.workspace_route(method, path, body),
            _ if path.starts_with("/api/teams/") || path.starts_with("/api/library/") => {
                self.workspace_route(method, path, body)
            }
            (_, "/api/personas") => self.personas(method, body),
            (_, "/api/bodies") | ("POST", "/api/bodies/spawn") => self.bodies(method, path, body),
            _ if path.starts_with("/api/personas/") => {
                self.persona(method, &path["/api/personas/".len()..], body)
            }
            _ if path.starts_with("/api/bodies/") => {
                let path = &path["/api/bodies/".len()..];
                self.body(method, path, body)
            }
            _ => {
                let Some(profile_path) = path.strip_prefix("/api/profiles/") else {
                    return Err(not_found());
                };
                let (name, resource) = profile_path.split_once('/').unwrap_or((profile_path, ""));
                let profile = ProfileId::parse(name)?;
                let dir = self.check_profile(&profile)?;
                if !dir.join("profile.toml").is_file() {
                    return Err(not_found());
                }
                match (method, resource) {
                    ("GET" | "PUT", "") => {
                        let path = dir.join("profile.toml");
                        edit_document(method, body, &path, read_table(&path, None)?, profile_view)
                    }
                    ("GET" | "PUT", "common") => {
                        edit_text(method, &dir.join("COMMON.md"), DEFAULT_COMMON_MD, body)
                    }
                    ("GET" | "PUT", "soul") => {
                        edit_text(method, &dir.join("SOUL.md"), DEFAULT_SOUL_MD, body)
                    }
                    ("GET", "memory") => self.memory_view(&profile, &dir),
                    ("POST", "memory") => self.update_memory(&profile, &dir, body),
                    _ => Err(not_found()),
                }
            }
        }
    }

    fn profiles(&self) -> Result<ProfileStore> {
        Ok(ProfileStore::new(checked(&self.data, "profiles")?))
    }

    fn new_project(&self) -> Result<Table> {
        let table = read_table(&checked(&self.data, "config.toml")?, Some(Table::new()))?;
        let user: UserConfig = toml::Value::Table(table).try_into()?;
        let name = self
            .project
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("project");
        Ok([
            (
                "project".to_owned(),
                toml::Value::Table(
                    [("name".to_owned(), toml::Value::String(name.to_owned()))]
                        .into_iter()
                        .collect(),
                ),
            ),
            ("terminal".to_owned(), toml::Value::try_from(user.terminal)?),
            ("provider".to_owned(), toml::Value::try_from(user.provider)?),
        ]
        .into_iter()
        .collect())
    }

    fn check_profile(&self, profile: &ProfileId) -> Result<PathBuf> {
        let dir = checked(&self.data, Path::new("profiles").join(profile.as_str()))?;
        for (child, directory) in [
            ("profile.toml", false),
            ("COMMON.md", false),
            ("SOUL.md", false),
            ("MEMORY.md", false),
            ("skills", true),
            ("memory/candidates", true),
            ("memory/records", true),
        ] {
            let path = checked(&dir, child)?;
            if path.exists() && path.is_dir() != directory {
                return Err(GyumuError::Unauthorized("unsupported profile path".into()));
            }
        }
        Ok(dir)
    }

    fn create_profile(&self, profile: &ProfileId) -> Result<()> {
        let mut config: ProfileConfig = toml::from_str(DEFAULT_PROFILE_TOML)?;
        config.name = profile.to_string();
        self.save_new_profile(profile, &config)?;
        Ok(())
    }

    fn save_new_profile(&self, profile: &ProfileId, config: &ProfileConfig) -> Result<Profile> {
        self.check_profile(profile)?;
        self.profiles()?
            .create_profile(profile, config, DEFAULT_SOUL_MD, DEFAULT_MEMORY_MD)
    }

    fn memory_view(&self, profile: &ProfileId, dir: &Path) -> Result<Value> {
        let index = display_text(read_text(&dir.join("MEMORY.md"), DEFAULT_MEMORY_MD)?);
        let db = checked(&self.data, "memory.sqlite3")?;
        let scope = format!("profile:{profile}");
        let records = if db.is_file() {
            let store = self.memory_store()?;
            store
                .list(Some(&scope), None)?
                .into_iter()
                .filter(|record| {
                    matches!(
                        record.status,
                        MemoryStatus::Candidate | MemoryStatus::Approved
                    )
                })
                .map(|record| {
                    json!({
                        "id": display_text(record.id),
                        "kind": display_text(record.kind),
                        "content": display_text(record.content),
                        "status": record.status,
                        "basis": record.basis.into_iter().map(display_text).collect::<Vec<_>>(),
                        "verification": record.verification.map(|item| display_text(item.result)),
                        "supersedes": record.supersedes.map(display_text),
                    })
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        Ok(json!({ "index": index, "records": records }))
    }

    fn memory_store(&self) -> Result<MemoryStore> {
        for child in [
            "memory.sqlite3-wal",
            "memory.sqlite3-shm",
            "memory.sqlite3-journal",
        ] {
            checked(&self.data, child)?;
        }
        MemoryStore::open(
            &checked(&self.data, "memory.sqlite3")?,
            &checked(&self.data, "profiles")?,
        )
    }

    fn update_memory(&self, profile: &ProfileId, dir: &Path, body: Value) -> Result<Value> {
        #[derive(Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum Action {
            Approve,
            Reject,
            Revoke,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Change {
            id: String,
            action: Action,
            approver: Option<String>,
            reason: Option<String>,
        }
        let change: Change = serde_json::from_value(body)?;
        if !checked(&self.data, "memory.sqlite3")?.is_file() {
            return Err(not_found());
        }
        let store = self.memory_store()?;
        let scope = format!("profile:{profile}");
        let record = store
            .get(&change.id)?
            .filter(|record| record.scope == scope)
            .ok_or_else(not_found)?;
        check_memory_paths(dir, &record)?;
        let updated = match change.action {
            Action::Approve => {
                let approver = change
                    .approver
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty() && !sensitive(value))
                    .ok_or_else(invalid)?;
                if let Some(old_id) = &record.supersedes {
                    let old = store.get(old_id)?.ok_or_else(not_found)?;
                    if let Some(name) = old.scope.strip_prefix("profile:") {
                        let old_dir = self.check_profile(&ProfileId::parse(name)?)?;
                        check_memory_paths(&old_dir, &old)?;
                    }
                }
                store.approve(&record.id, approver, None)?
            }
            Action::Reject => store.reject(&record.id, change.reason.as_deref())?,
            Action::Revoke => store.revoke(&record.id, change.reason.as_deref().unwrap_or(""))?,
        };
        Ok(json!({ "status": updated.status }))
    }

    fn open_runtime(&self) -> Result<GyumuRuntime> {
        let project_file = checked(&self.project, ".gyumu/project.toml")?;
        if project_file.is_file() {
            let config: ProjectConfig =
                toml::Value::Table(read_table(&project_file, None)?).try_into()?;
            if let Some(id) = &config.project.id {
                check_component(id)?;
            }
        }
        checked(&self.data, "config.toml")?;
        self.check_profile(&ProfileId::default_profile())?;
        let paths = DataPaths::resolve(&self.project, Some(&self.data))?;
        let project_data = checked(&self.data, Path::new("projects").join(&paths.project_id))?;
        for item in [
            "individuals",
            "logs",
            "runtime.sqlite3",
            "runtime.sqlite3-wal",
            "runtime.sqlite3-shm",
            "runtime.sqlite3-journal",
        ] {
            checked(&project_data, item)?;
        }
        for item in [
            "memory.sqlite3",
            "memory.sqlite3-wal",
            "memory.sqlite3-shm",
            "memory.sqlite3-journal",
        ] {
            checked(&self.data, item)?;
        }
        GyumuRuntime::open(&self.project, Some(&self.data))
    }

    fn status(&self) -> Result<Value> {
        let runtime = self.open_runtime()?;
        let doctor = runtime.doctor().and_then(|mut report| {
            report.terminal.version = report.terminal.version.and_then(version_text);
            for provider in &mut report.providers {
                provider.version = provider.version.take().and_then(version_text);
            }
            Ok(serde_json::to_value(report)?)
        });
        let slots = runtime.slots_doctor().map(|report| {
            // Tool stderr and stored warnings may contain arbitrary external data.
            json!({
                "backend": report.backend,
                "available": report.available,
                "version": report.version.and_then(version_text),
                "compatible": report.compatible,
                "supports_successor": report.supports_successor,
                "pending": report.pending,
                "warning_count": report.warnings.len(),
                "diagnostic_error": report.error.is_some(),
            })
        });
        let sessions = runtime.observe_sessions().and_then(|rows| {
            Ok(serde_json::to_value(
                rows.into_iter()
                    .filter(|row| row.runtime_state.is_active())
                    .map(|mut row| {
                        row.label = None;
                        row
                    })
                    .collect::<Vec<_>>(),
            )?)
        });
        Ok(json!({
            "doctor": report_value(doctor),
            "slots_doctor": report_value(slots),
            "sessions": report_value(sessions),
        }))
    }
}

fn report_value(report: Result<Value>) -> Value {
    let mut value =
        report.unwrap_or_else(|_| json!({ "error": "Could not collect diagnostic results." }));
    redact_strings(&mut value);
    value
}

fn version_text(version: String) -> Option<String> {
    if sensitive(&version) {
        return None;
    }
    version
        .split_ascii_whitespace()
        .map(|word| word.trim_matches(['(', ')']))
        .find(|word| {
            let number = word.strip_prefix('v').unwrap_or(word);
            let Some((major, minor)) = number.split_once('.') else {
                return false;
            };
            !major.is_empty()
                && major.bytes().all(|byte| byte.is_ascii_digit())
                && minor.starts_with(|ch: char| ch.is_ascii_digit())
                && word.len() <= 40
                && word
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b".+-_".contains(&byte))
        })
        .map(str::to_owned)
}

fn project_view(table: &Table) -> Result<Value> {
    let config: ProjectConfig = toml::Value::Table(table.clone()).try_into()?;
    let mut view = config_view(table, config.terminal, config.provider)?;
    view["project"] = json!({ "name": config.project.name });
    Ok(view)
}

fn user_view(table: &Table) -> Result<Value> {
    let config: UserConfig = toml::Value::Table(table.clone()).try_into()?;
    config_view(table, config.terminal, config.provider)
}

fn config_view(
    table: &Table,
    terminal: TerminalSection,
    provider: ProviderSection,
) -> Result<Value> {
    let settings = table
        .get("context_manager")
        .or_else(|| table.get("work"))
        .cloned()
        .map(toml::Value::try_into::<ContextManagerSettings>)
        .transpose()?
        .unwrap_or_default()
        .merge(ContextManagerSettings::default());
    Ok(json!({
        "context_manager": {
            "backend": settings.backend,
            "project": settings.project,
            "home": settings.home,
            "profile": settings.profile,
        },
        "terminal": { "backend": terminal.backend },
        "provider": { "default": provider.default },
    }))
}

fn profile_view(table: &Table) -> Result<Value> {
    let config: ProfileConfig = toml::Value::Table(table.clone()).try_into()?;
    Ok(json!({
        "provider": config.provider,
        "slots": config.slots,
        "limits": config.limits,
        "policy": config.policy,
        "external_tools": config.external_tools,
    }))
}

fn edit_document(
    method: &str,
    body: Value,
    path: &Path,
    mut table: Table,
    view: fn(&Table) -> Result<Value>,
) -> Result<Value> {
    let fields = view(&table)?;
    if method == "GET" {
        check_editable(&fields)?;
        return Ok(fields);
    }
    check_editable(&body)?;
    if body.get("context_manager").is_some() {
        // Keep the effective values when an older [work] or nested configuration is edited.
        let settings = table
            .entry("context_manager".to_owned())
            .or_insert_with(|| toml::Value::Table(Table::new()))
            .as_table_mut()
            .ok_or_else(invalid)?;
        for (key, value) in fields["context_manager"].as_object().ok_or_else(invalid)? {
            if let Some(value) = value.as_str() {
                settings
                    .entry(key.clone())
                    .or_insert_with(|| toml::Value::String(value.into()));
            }
            ContextManagerSettings::remove_legacy_field(settings, key);
        }
    }
    merge_edit(&mut table, &fields, &body)?;
    let updated = view(&table)?;
    if let Some(backend) = updated
        .pointer("/context_manager/backend")
        .and_then(Value::as_str)
    {
        context_manager::validate_backend(backend)?;
    }
    if let Some(provider) = updated["provider"]
        .as_str()
        .or_else(|| updated.pointer("/provider/default").and_then(Value::as_str))
    {
        ProviderKind::parse(provider)?;
    }
    if updated
        .pointer("/terminal/backend")
        .and_then(Value::as_str)
        .is_some_and(|value| value.trim().is_empty())
        || updated
            .pointer("/project/name")
            .and_then(Value::as_str)
            .is_some_and(|value| value.trim().is_empty())
    {
        return Err(invalid());
    }
    check_editable(&updated)?;
    atomic_write(path, toml::to_string_pretty(&table)?.as_bytes())?;
    Ok(updated)
}

fn merge_edit(target: &mut Table, fields: &Value, edit: &Value) -> Result<()> {
    for (key, value) in edit.as_object().ok_or_else(invalid)? {
        let field = fields.get(key).ok_or_else(invalid)?;
        if field.is_object() {
            let section = target
                .entry(key.clone())
                .or_insert_with(|| toml::Value::Table(Table::new()));
            merge_edit(section.as_table_mut().ok_or_else(invalid)?, field, value)?;
        } else if value.is_null() && (field.is_null() || field.is_string()) {
            target.remove(key);
        } else if std::mem::discriminant(field) == std::mem::discriminant(value)
            || (field.is_null() && value.is_string())
        {
            target.insert(
                key.clone(),
                toml::Value::try_from(value).map_err(|_| invalid())?,
            );
        } else {
            return Err(invalid());
        }
    }
    Ok(())
}

fn read_table(path: &Path, default: Option<Table>) -> Result<Table> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(toml::from_str(&text)?),
        Err(error) if error.kind() == ErrorKind::NotFound => default.ok_or_else(not_found),
        Err(error) => Err(error.into()),
    }
}

fn read_text(path: &Path, default: &str) -> Result<String> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(default.to_owned()),
        Err(error) => Err(error.into()),
    }
}

fn check_memory_paths(dir: &Path, record: &MemoryRecord) -> Result<()> {
    check_component(&record.id)?;
    let name = format!("{}.json", record.id);
    for location in ["memory/candidates", "memory/records"] {
        checked(dir, Path::new(location).join(&name))?;
    }
    Ok(())
}

fn check_component(name: &str) -> Result<()> {
    let mut components = Path::new(name).components();
    if !matches!(components.next(), Some(Component::Normal(part)) if part == name)
        || components.next().is_some()
        || name.contains(['/', '\\', ':', '\0'])
        || name.ends_with(['.', ' '])
    {
        return Err(GyumuError::Unauthorized("unsafe file name".into()));
    }
    Ok(())
}

fn checked(root: &Path, relative: impl AsRef<Path>) -> Result<PathBuf> {
    let mut path = root.to_path_buf();
    for item in relative.as_ref().components() {
        let Component::Normal(part) = item else {
            return Err(invalid());
        };
        check_component(part.to_str().ok_or_else(invalid)?)?;
        path.push(part);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if is_link(&metadata) || (!metadata.is_file() && !metadata.is_dir()) => {
                return Err(GyumuError::Unauthorized("unsupported settings path".into()));
            }
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(path)
}

fn edit_text(method: &str, path: &Path, default: &str, body: Value) -> Result<Value> {
    if method == "GET" {
        return Ok(json!({ "text": editable_text(read_text(path, default)?)? }));
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct TextEdit {
        text: String,
    }
    let edit: TextEdit = serde_json::from_value(body)?;
    atomic_write(path, editable_text(edit.text)?.as_bytes())?;
    Ok(json!({}))
}

pub(super) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().ok_or_else(invalid)?;
    fs::create_dir_all(parent)?;
    let temporary = parent.join(format!(".gyumu-ui-{}.tmp", Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    let result = (|| -> std::io::Result<()> {
        if let Ok(existing) = fs::metadata(path) {
            file.set_permissions(existing.permissions())?;
        }
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    Ok(result?)
}

fn sensitive(text: &str) -> bool {
    if std::env::var("GYUMU_LEASE_TOKEN")
        .is_ok_and(|token| !token.is_empty() && text.contains(&token))
        || contains_lease_token(text)
        || MemoryStore::check_secrets(text).is_err()
    {
        return true;
    }
    text.match_indices(['=', ':']).any(|(index, _)| {
        let key = text[..index]
            .trim_end()
            .trim_end_matches(['"', '\''])
            .rsplit(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_' && ch != '-')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase()
            .replace('-', "_");
        matches!(
            key.as_str(),
            "token" | "password" | "secret" | "authorization" | "api_key" | "credentials"
        ) || key.ends_with("_token")
            || key.ends_with("_password")
            || key.ends_with("_api_key")
            || key.ends_with("_secret")
    })
}

pub(super) fn display_text(text: String) -> String {
    if sensitive(&text) {
        "[hidden credential-like value]".into()
    } else {
        text
    }
}

fn editable_text(text: String) -> Result<String> {
    if sensitive(&text) {
        return Err(GyumuError::Unauthorized("credential-like value".into()));
    }
    Ok(text)
}

fn check_editable(value: &Value) -> Result<()> {
    let mut checked = value.clone();
    redact_strings(&mut checked);
    if &checked != value {
        return Err(GyumuError::Unauthorized("credential-like value".into()));
    }
    Ok(())
}

fn redact_strings(value: &mut Value) {
    match value {
        Value::String(text) if sensitive(text) => *text = "[hidden credential-like value]".into(),
        Value::Array(values) => values.iter_mut().for_each(redact_strings),
        Value::Object(values) => values.values_mut().for_each(redact_strings),
        _ => {}
    }
}

fn invalid() -> GyumuError {
    GyumuError::InvalidArgument("invalid settings".into())
}

fn not_found() -> GyumuError {
    GyumuError::NotFound("settings resource".into())
}
