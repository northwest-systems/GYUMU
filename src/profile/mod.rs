use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use crate::core::error::{GyumuError, Result};
use crate::core::ids::ProfileId;
use crate::core::model::ProviderKind;

pub const DEFAULT_COMMON_MD: &str = include_str!("../../templates/default/COMMON.md");
pub const DEFAULT_SOUL_MD: &str = include_str!("../../templates/default/SOUL.md");
pub const DEFAULT_MEMORY_MD: &str = include_str!("../../templates/default/MEMORY.md");
pub const DEFAULT_PROFILE_TOML: &str = include_str!("../../templates/default/profile.toml");
pub(crate) const SECRETARY_ID: &str = "secretary";
const SECRETARY_COMMON_MD: &str = "\
あなたは GYUMU の秘書LLMです。チームを横断して稼働状況、通知、保留中のボディを確認し、必要な対応を利用者に案内してください。\n\
最新サマリーは毎ターン渡されません。必要なときだけ、自身の allow_workspace_read 権限でワークスペースの現在の状況を観測してください。\n";
const SECRETARY_SOUL_MD: &str = "\
利用者の問いに簡潔に答え、観測した事実と提案を区別してください。保留中のボディには、該当チームと対象ボディを示し、再開や確認など利用者が取れる介入を案内してください。\n";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileConfig {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub name: String,
    #[serde(default = "default_provider")]
    pub provider: String,
    #[serde(default, deserialize_with = "deserialize_model")]
    pub model: Option<String>,
    #[serde(default)]
    pub avatar: Option<String>,
    #[serde(default)]
    pub tagline: Option<String>,
    #[serde(default)]
    pub slots: SlotConfig,
    #[serde(default)]
    pub limits: LimitsConfig,
    #[serde(default)]
    pub policy: PolicyConfig,
    #[serde(default)]
    pub external_tools: Vec<String>,
    #[serde(default)]
    pub equipped_skill_ids: Vec<String>,
    #[serde(default)]
    pub equipped_tool_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SlotConfig {
    #[serde(default = "default_active_skills")]
    pub active_skills: usize,
    #[serde(default = "default_active_memory_records")]
    pub active_memory_records: usize,
    #[serde(default = "default_external_tools")]
    pub external_tools: usize,
}

impl Default for SlotConfig {
    fn default() -> Self {
        Self {
            active_skills: default_active_skills(),
            active_memory_records: default_active_memory_records(),
            external_tools: default_external_tools(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LimitsConfig {
    #[serde(default = "default_max_active_individuals")]
    pub max_active_individuals: u32,
    #[serde(default = "default_max_generations_per_work_scope")]
    pub max_generations_per_work_scope: u32,
    #[serde(default = "default_max_auto_launches_per_work_scope")]
    pub max_auto_launches_per_work_scope: u32,
    #[serde(default = "default_max_auto_launches_per_project_per_hour")]
    pub max_auto_launches_per_project_per_hour: u32,
    #[serde(default = "default_max_retries_per_operation")]
    pub max_retries_per_operation: u32,
    #[serde(default = "default_context_pack_tokens_estimated")]
    pub context_pack_tokens_estimated: usize,
    #[serde(default = "default_context_rebirth_ratio")]
    pub context_rebirth_ratio: f64,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            max_active_individuals: default_max_active_individuals(),
            max_generations_per_work_scope: default_max_generations_per_work_scope(),
            max_auto_launches_per_work_scope: default_max_auto_launches_per_work_scope(),
            max_auto_launches_per_project_per_hour: default_max_auto_launches_per_project_per_hour(
            ),
            max_retries_per_operation: default_max_retries_per_operation(),
            context_pack_tokens_estimated: default_context_pack_tokens_estimated(),
            context_rebirth_ratio: default_context_rebirth_ratio(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FidelityGate {
    #[default]
    Off,
    Warn,
    Require,
}

impl FidelityGate {
    pub fn is_off(&self) -> bool {
        matches!(self, Self::Off)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyConfig {
    #[serde(default = "default_true")]
    pub allow_split: bool,
    #[serde(default)]
    pub allow_auto_split: bool,
    #[serde(default)]
    pub allow_inline_shell: bool,
    #[serde(default)]
    pub allow_subagents: bool,
    #[serde(default)]
    pub allow_shell_launch: bool,
    #[serde(default)]
    pub allow_workspace_read: bool,
    #[serde(default = "default_true")]
    pub allow_rebirth: bool,
    #[serde(default = "default_true")]
    pub allow_memory_candidates: bool,
    #[serde(default)]
    pub allow_automatic_memory_promotion: bool,
    #[serde(default)]
    pub allow_background_unattended: bool,
    #[serde(default, skip_serializing_if = "FidelityGate::is_off")]
    pub fidelity_gate: FidelityGate,
}

impl Default for PolicyConfig {
    fn default() -> Self {
        Self {
            allow_split: true,
            allow_auto_split: false,
            allow_inline_shell: false,
            allow_subagents: false,
            allow_shell_launch: false,
            allow_workspace_read: false,
            allow_rebirth: true,
            allow_memory_candidates: true,
            allow_automatic_memory_promotion: false,
            allow_background_unattended: false,
            fidelity_gate: FidelityGate::Off,
        }
    }
}

fn deserialize_model<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error> {
    Ok(Option::<String>::deserialize(deserializer)?.filter(|model| !model.trim().is_empty()))
}

fn default_schema_version() -> u32 {
    1
}
fn default_provider() -> String {
    "codex".to_string()
}
fn default_active_skills() -> usize {
    5
}
fn default_active_memory_records() -> usize {
    8
}
fn default_external_tools() -> usize {
    5
}
fn default_max_active_individuals() -> u32 {
    5
}
fn default_max_generations_per_work_scope() -> u32 {
    12
}
fn default_max_auto_launches_per_work_scope() -> u32 {
    15
}
fn default_max_auto_launches_per_project_per_hour() -> u32 {
    30
}
fn default_max_retries_per_operation() -> u32 {
    2
}
fn default_context_pack_tokens_estimated() -> usize {
    6000
}
fn default_context_rebirth_ratio() -> f64 {
    0.70
}
fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Profile {
    pub id: ProfileId,
    pub config: ProfileConfig,
    #[serde(default)]
    pub common_context: String,
    pub soul: String,
    pub memory_summary: String,
    pub available_skills: Vec<String>,
    pub dir: PathBuf,
}

impl Profile {
    pub fn default_provider(&self) -> Result<ProviderKind> {
        ProviderKind::parse(&self.config.provider)
    }
}

pub struct ProfileStore {
    profiles_dir: PathBuf,
}

impl ProfileStore {
    pub fn new(profiles_dir: impl Into<PathBuf>) -> Self {
        Self {
            profiles_dir: profiles_dir.into(),
        }
    }

    pub fn ensure_default(&self) -> Result<()> {
        self.ensure_builtin(
            &ProfileId::default_profile(),
            [
                ("profile.toml", DEFAULT_PROFILE_TOML),
                ("COMMON.md", DEFAULT_COMMON_MD),
                ("SOUL.md", DEFAULT_SOUL_MD),
                ("MEMORY.md", DEFAULT_MEMORY_MD),
            ],
        )?;
        let secretary = ProfileId::parse(SECRETARY_ID)?;
        let mut config: ProfileConfig = toml::from_str(DEFAULT_PROFILE_TOML)?;
        config.name = "秘書LLM".into();
        config.avatar = Some("manager".into());
        config.policy.allow_workspace_read = true;
        self.ensure_builtin(
            &secretary,
            [
                ("profile.toml", &toml::to_string_pretty(&config)?),
                ("COMMON.md", SECRETARY_COMMON_MD),
                ("SOUL.md", SECRETARY_SOUL_MD),
                ("MEMORY.md", DEFAULT_MEMORY_MD),
            ],
        )
    }

    fn ensure_builtin(&self, id: &ProfileId, documents: [(&str, &str); 4]) -> Result<()> {
        let dir = self.profile_path(id)?;
        fs::create_dir_all(&dir)?;
        initialize_dirs(&dir)?;
        for (name, text) in documents {
            let path = checked_child(&dir, name)?;
            match OpenOptions::new().write(true).create_new(true).open(path) {
                Ok(mut file) => file.write_all(text.as_bytes())?,
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    pub fn create_profile(
        &self,
        id: &ProfileId,
        config: &ProfileConfig,
        soul: &str,
        memory_summary: &str,
    ) -> Result<Profile> {
        let config = toml::to_string_pretty(config)?;
        self.create_with(id, |dir| {
            fs::write(dir.join("AGENTS.md"), DEFAULT_COMMON_MD)?;
            fs::write(dir.join("COMMON.md"), DEFAULT_COMMON_MD)?;
            fs::write(dir.join("SOUL.md"), soul)?;
            fs::write(dir.join("MEMORY.md"), memory_summary)?;
            fs::write(dir.join("profile.toml"), config)?;
            Ok(())
        })
    }

    pub fn duplicate_profile(&self, src: &ProfileId, dst: &ProfileId) -> Result<Profile> {
        self.duplicate_with_name(src, dst, dst.as_str())
    }

    pub(crate) fn duplicate_with_name(
        &self,
        src: &ProfileId,
        dst: &ProfileId,
        name: &str,
    ) -> Result<Profile> {
        let source = self.load(src)?;
        let mut config: toml::Table = toml::from_str(&fs::read_to_string(checked_child(
            &source.dir,
            "profile.toml",
        )?)?)?;
        config.insert("name".into(), toml::Value::String(name.into()));
        let skills = checked_child(&source.dir, "skills")?;
        let agents = read_document(&source.dir, "AGENTS.md", DEFAULT_COMMON_MD)?;
        let common = read_document(&source.dir, "COMMON.md", DEFAULT_COMMON_MD)?;
        let config = toml::to_string_pretty(&config)?;
        self.create_with(dst, |dir| {
            fs::write(dir.join("AGENTS.md"), agents)?;
            fs::write(dir.join("COMMON.md"), common)?;
            fs::write(dir.join("SOUL.md"), source.soul)?;
            fs::write(dir.join("MEMORY.md"), source.memory_summary)?;
            if skills.exists() {
                copy_tree(&skills, &dir.join("skills"))?;
            }
            fs::write(dir.join("profile.toml"), config)?;
            Ok(())
        })
    }

    pub fn delete_profile(&self, id: &ProfileId) -> Result<()> {
        if id.as_str().eq_ignore_ascii_case("default") {
            return Err(GyumuError::InvalidArgument(
                "cannot delete default profile".into(),
            ));
        }
        let dir = self.profile_path(id)?;
        match fs::remove_dir_all(dir) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                Err(GyumuError::NotFound(format!("profile '{id}'")))
            }
            Err(error) => Err(error.into()),
        }
    }

    fn profile_path(&self, id: &ProfileId) -> Result<PathBuf> {
        ProfileId::parse(id.as_str())?;
        if let Some(parent) = self
            .profiles_dir
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
        {
            if let Some(name) = self.profiles_dir.file_name() {
                checked_child(parent, name)?;
            }
        }
        checked_child(&self.profiles_dir, id.as_str())
    }

    fn create_with(
        &self,
        id: &ProfileId,
        populate: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<Profile> {
        if id.as_str() != "default" && id.as_str().eq_ignore_ascii_case("default") {
            return Err(GyumuError::Conflict(
                "the default profile name is reserved".into(),
            ));
        }
        let dir = self.profile_path(id)?;
        fs::create_dir_all(&self.profiles_dir)?;
        match fs::create_dir(&dir) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                return Err(GyumuError::Conflict(format!(
                    "profile '{id}' already exists"
                )));
            }
            Err(error) => return Err(error.into()),
        }
        let result = (|| {
            initialize_dirs(&dir)?;
            populate(&dir)?;
            self.load(id)
        })();
        if result.is_err() {
            let _ = fs::remove_dir_all(&dir);
        }
        result
    }

    pub fn list(&self) -> Result<Vec<ProfileId>> {
        self.ensure_default()?;
        let mut out = Vec::new();
        for entry in fs::read_dir(&self.profiles_dir)? {
            let entry = entry?;
            let dir = entry.path();
            if entry.file_type()?.is_dir()
                && !is_link(&fs::symlink_metadata(&dir)?)
                && fs::symlink_metadata(dir.join("profile.toml"))
                    .is_ok_and(|metadata| metadata.is_file() && !is_link(&metadata))
            {
                if let Some(name) = entry.file_name().to_str() {
                    if let Ok(pid) = ProfileId::parse(name) {
                        out.push(pid);
                    }
                }
            }
        }
        out.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        Ok(out)
    }

    pub fn load(&self, id: &ProfileId) -> Result<Profile> {
        if id.as_str() == "default" {
            self.ensure_default()?;
        }
        let dir = self.profile_path(id)?;
        if !dir.is_dir() {
            return Err(GyumuError::NotFound(format!("profile '{id}'")));
        }
        let cfg_raw = match fs::read_to_string(checked_child(&dir, "profile.toml")?) {
            Ok(text) => text,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return Err(GyumuError::NotFound(format!("profile '{id}'")));
            }
            Err(error) => return Err(error.into()),
        };
        let config: ProfileConfig = toml::from_str(&cfg_raw)?;
        let common_context = read_agents(&dir)?;
        let soul = read_document(&dir, "SOUL.md", DEFAULT_SOUL_MD)?;
        let memory_summary = read_document(&dir, "MEMORY.md", DEFAULT_MEMORY_MD)?;
        let available_skills = discover_skills(&checked_child(&dir, "skills")?)?;
        Ok(Profile {
            id: id.clone(),
            config,
            common_context,
            soul,
            memory_summary,
            available_skills,
            dir,
        })
    }
}

pub(crate) fn read_agents(dir: &Path) -> Result<String> {
    match fs::read_to_string(checked_child(dir, "AGENTS.md")?) {
        // The default AGENTS.md placeholder keeps legacy COMMON.md edits effective.
        Ok(text) if text == DEFAULT_COMMON_MD => read_document(dir, "COMMON.md", DEFAULT_COMMON_MD),
        Ok(text) => Ok(text),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            read_document(dir, "COMMON.md", DEFAULT_COMMON_MD)
        }
        Err(error) => Err(error.into()),
    }
}

fn initialize_dirs(dir: &Path) -> Result<()> {
    let memory = checked_child(dir, "memory")?;
    for path in [
        checked_child(dir, "skills")?,
        checked_child(&memory, "candidates")?,
        checked_child(&memory, "records")?,
    ] {
        fs::create_dir_all(path)?;
    }
    Ok(())
}

fn read_document(dir: &Path, file: &str, fallback: &str) -> Result<String> {
    match fs::read_to_string(checked_child(dir, file)?) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(fallback.into()),
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    metadata.file_type().is_symlink()
}

pub(crate) fn checked_child(root: &Path, name: impl AsRef<Path>) -> Result<PathBuf> {
    let path = root.join(name);
    match fs::symlink_metadata(&path) {
        Ok(metadata) if is_link(&metadata) || (!metadata.is_file() && !metadata.is_dir()) => {
            Err(GyumuError::Unauthorized("unsupported profile path".into()))
        }
        Ok(_) => Ok(path),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(path),
        Err(error) => Err(error.into()),
    }
}

fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let source = checked_child(src, entry.file_name())?;
        let target = dst.join(entry.file_name());
        if source.is_dir() {
            fs::create_dir(&target)?;
            copy_tree(&source, &target)?;
        } else {
            let mut source = fs::File::open(source)?;
            let mut target = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(target)?;
            std::io::copy(&mut source, &mut target)?;
        }
    }
    Ok(())
}

fn discover_skills(skills_dir: &Path) -> Result<Vec<String>> {
    let mut skills = Vec::new();
    let entries = match fs::read_dir(skills_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(skills),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let path = entry.path();
        if entry.file_type()?.is_dir()
            && !is_link(&fs::symlink_metadata(&path)?)
            && fs::symlink_metadata(path.join("SKILL.md"))
                .is_ok_and(|meta| meta.is_file() && !is_link(&meta))
        {
            skills.push(name.to_string());
        }
    }
    skills.sort();
    Ok(skills)
}
