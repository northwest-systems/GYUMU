use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

use crate::context_manager::ContextManagerSettings;
use crate::core::error::{GyumuError, Result};
use crate::core::model::ProviderKind;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserConfig {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub provider: ProviderSection,
    #[serde(default)]
    pub terminal: TerminalSection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_manager: Option<ContextManagerSettings>,
    #[serde(default, rename = "work", skip_serializing)]
    legacy_context_manager: Option<ContextManagerSettings>,
}

impl Default for UserConfig {
    fn default() -> Self {
        Self {
            schema_version: 1,
            provider: ProviderSection::default(),
            terminal: TerminalSection::default(),
            context_manager: None,
            legacy_context_manager: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectConfig {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub project: ProjectSection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_manager: Option<ContextManagerSettings>,
    #[serde(default, rename = "work", skip_serializing)]
    legacy_context_manager: Option<ContextManagerSettings>,
    #[serde(default)]
    pub terminal: TerminalSection,
    #[serde(default)]
    pub provider: ProviderSection,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectSection {
    pub name: String,
    #[serde(default)]
    pub id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TerminalSection {
    #[serde(default = "default_terminal_backend")]
    pub backend: String,
}

impl Default for TerminalSection {
    fn default() -> Self {
        Self {
            backend: default_terminal_backend(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderSection {
    #[serde(default = "default_provider_name")]
    pub default: String,
}

impl Default for ProviderSection {
    fn default() -> Self {
        Self {
            default: default_provider_name(),
        }
    }
}

fn default_schema_version() -> u32 {
    1
}
fn default_terminal_backend() -> String {
    "tmux".to_string()
}
fn default_provider_name() -> String {
    "codex".to_string()
}

#[derive(Debug, Clone)]
pub struct DataPaths {
    pub user_data_root: PathBuf,
    pub project_root: PathBuf,
    pub project_id: String,
    pub project_data_dir: PathBuf,
    pub runtime_db_path: PathBuf,
    /// Proposal 10: Profile memory index separated in user-data scope (not per-project DB).
    pub memory_db_path: PathBuf,
    pub profiles_dir: PathBuf,
    pub individuals_dir: PathBuf,
    pub verifications_dir: PathBuf,
    pub logs_dir: PathBuf,
    pub tmux_socket: String,
}

impl DataPaths {
    pub(crate) fn user_data_root(explicit_data_root: Option<&Path>) -> Result<PathBuf> {
        Ok(if let Some(dir) = explicit_data_root {
            dir.to_path_buf()
        } else if let Ok(env_dir) = std::env::var("GYUMU_DATA_DIR") {
            PathBuf::from(env_dir)
        } else {
            dirs::data_local_dir()
                .ok_or_else(|| {
                    GyumuError::Io(std::io::Error::other("cannot resolve OS user data dir"))
                })?
                .join("gyumu")
        })
    }

    pub fn resolve(project_root: &Path, explicit_data_root: Option<&Path>) -> Result<Self> {
        let project_root =
            fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());
        let user_data_root = Self::user_data_root(explicit_data_root)?;

        let project_cfg_path = project_root.join(".gyumu").join("project.toml");
        let explicit_project_id = if project_cfg_path.is_file() {
            let content = fs::read_to_string(&project_cfg_path)?;
            toml::from_str::<ProjectConfig>(&content)?.project.id
        } else {
            None
        };

        let project_id = explicit_project_id.unwrap_or_else(|| compute_project_id(&project_root));
        crate::core::ids::validate_path_element(&project_id, "project.id")?;
        let socket_hash = crate::store::sha256_hex(&project_id);
        let tmux_socket = format!("gyumu-{}", &socket_hash[..32]);

        let project_data_dir = user_data_root.join("projects").join(&project_id);
        Ok(Self {
            runtime_db_path: project_data_dir.join("runtime.sqlite3"),
            memory_db_path: user_data_root.join("memory.sqlite3"),
            profiles_dir: user_data_root.join("profiles"),
            individuals_dir: project_data_dir.join("individuals"),
            verifications_dir: project_data_dir.join("verifications"),
            logs_dir: project_data_dir.join("logs"),
            user_data_root,
            project_root,
            project_id,
            project_data_dir,
            tmux_socket,
        })
    }

    pub fn ensure_dirs(&self) -> Result<()> {
        fs::create_dir_all(&self.user_data_root)?;
        fs::create_dir_all(&self.profiles_dir)?;
        fs::create_dir_all(&self.project_data_dir)?;
        fs::create_dir_all(&self.individuals_dir)?;
        fs::create_dir_all(&self.verifications_dir)?;
        fs::create_dir_all(&self.logs_dir)?;
        Ok(())
    }

    pub fn generation_dir(&self, individual_id: &str, generation: u32) -> PathBuf {
        self.individuals_dir
            .join(individual_id)
            .join("generations")
            .join(generation.to_string())
    }
}

pub fn compute_project_id(project_root: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(project_root.to_string_lossy().as_bytes());
    let digest = hex::encode(hasher.finalize());
    let base = project_root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("project")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(12)
        .collect::<String>()
        .to_ascii_lowercase();
    let prefix = if base.is_empty() { "proj" } else { &base };
    format!("{prefix}-{}", &digest[..8])
}

#[derive(Debug, Clone)]
pub struct EffectiveConfig {
    pub project_name: String,
    pub context_manager: ContextManagerSettings,
    pub terminal_backend: String,
    pub default_provider: ProviderKind,
    pub paths: DataPaths,
}

impl EffectiveConfig {
    pub fn load(project_root: &Path, explicit_data_root: Option<&Path>) -> Result<Self> {
        let paths = DataPaths::resolve(project_root, explicit_data_root)?;
        let user_cfg_path = paths.user_data_root.join("config.toml");
        let user_cfg = if user_cfg_path.is_file() {
            toml::from_str::<UserConfig>(&fs::read_to_string(&user_cfg_path)?)?
        } else {
            UserConfig::default()
        };

        let project_cfg_path = paths.project_root.join(".gyumu").join("project.toml");
        let project_cfg = if project_cfg_path.is_file() {
            Some(toml::from_str::<ProjectConfig>(&fs::read_to_string(
                &project_cfg_path,
            )?)?)
        } else {
            None
        };

        let project_name = project_cfg
            .as_ref()
            .map(|c| c.project.name.clone())
            .unwrap_or_else(|| {
                paths
                    .project_root
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("project")
                    .to_string()
            });

        let context_manager = project_cfg
            .as_ref()
            .and_then(|cfg| {
                cfg.context_manager
                    .clone()
                    .or_else(|| cfg.legacy_context_manager.clone())
            })
            .unwrap_or_default()
            .merge(
                user_cfg
                    .context_manager
                    .or(user_cfg.legacy_context_manager)
                    .unwrap_or_default(),
            );
        let terminal_backend = project_cfg
            .as_ref()
            .map(|c| c.terminal.backend.clone())
            .unwrap_or(user_cfg.terminal.backend);
        let provider_raw = project_cfg
            .as_ref()
            .map(|c| c.provider.default.clone())
            .unwrap_or(user_cfg.provider.default);
        let default_provider = ProviderKind::parse(&provider_raw)?;

        Ok(Self {
            project_name,
            context_manager,
            terminal_backend,
            default_provider,
            paths,
        })
    }

    pub fn init_project(
        project_root: &Path,
        explicit_data_root: Option<&Path>,
        backend: Option<&str>,
    ) -> Result<Self> {
        let mut settings = ContextManagerSettings::default();
        settings.backend = backend.map(str::to_owned);
        crate::context_manager::validate_backend(settings.backend())?;
        settings.backend = Some(settings.backend().to_owned());

        let paths = DataPaths::resolve(project_root, explicit_data_root)?;
        paths.ensure_dirs()?;

        let gyumu_dir = paths.project_root.join(".gyumu");
        fs::create_dir_all(&gyumu_dir)?;
        let project_toml = gyumu_dir.join("project.toml");
        if !project_toml.exists() {
            let name = paths
                .project_root
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("project")
                .to_string();
            let cfg = ProjectConfig {
                schema_version: 1,
                project: ProjectSection {
                    name,
                    id: Some(paths.project_id.clone()),
                },
                context_manager: Some(settings),
                legacy_context_manager: None,
                terminal: TerminalSection::default(),
                provider: ProviderSection::default(),
            };
            fs::write(&project_toml, toml::to_string_pretty(&cfg)?)?;
        }

        let user_cfg_path = paths.user_data_root.join("config.toml");
        if !user_cfg_path.exists() {
            fs::write(
                &user_cfg_path,
                toml::to_string_pretty(&UserConfig {
                    context_manager: Some(ContextManagerSettings::default().with_default_backend()),
                    ..UserConfig::default()
                })?,
            )?;
        }

        Self::load(project_root, explicit_data_root)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_project_id_before_resolving_paths_and_hashes_socket_names() {
        let project = tempfile::tempdir().unwrap();
        let config_dir = project.path().join(".gyumu");
        fs::create_dir(&config_dir).unwrap();
        let config = config_dir.join("project.toml");
        let set_id = |id: &str| {
            fs::write(&config, format!("[project]\nname = 'test'\nid = {id:?}\n")).unwrap();
        };
        for invalid in [
            "../outside",
            "nested/name",
            "nested\\name",
            "NUL",
            "..",
            &"x".repeat(65),
        ] {
            set_id(invalid);
            assert!(DataPaths::resolve(project.path(), Some(project.path())).is_err());
        }
        set_id("same-prefix-part-project-one");
        let first = DataPaths::resolve(project.path(), Some(project.path())).unwrap();
        set_id("same-prefix-part-project-two");
        let second = DataPaths::resolve(project.path(), Some(project.path())).unwrap();
        assert_ne!(first.tmux_socket, second.tmux_socket);
        let hash = first.tmux_socket.strip_prefix("gyumu-").unwrap();
        assert_eq!(hash.len(), 32);
        assert!(hash.bytes().all(|byte| byte.is_ascii_hexdigit()));
    }
}
