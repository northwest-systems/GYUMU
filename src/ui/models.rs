use std::env;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{Value, json};

const FILE_LIMIT: u64 = 2 * 1024 * 1024;

#[derive(Default, Serialize)]
struct Catalog {
    default_model: Option<String>,
    models: Vec<Model>,
}

#[derive(Serialize)]
struct Model {
    id: String,
    label: String,
}

impl Catalog {
    fn include_default(&mut self) {
        if let Some(id) = &self.default_model {
            if !self.models.iter().any(|model| &model.id == id) {
                self.models.insert(0, Model::named(id));
            }
        }
    }
}

impl Model {
    fn named(id: &str) -> Self {
        Self {
            id: id.into(),
            label: id.into(),
        }
    }
}

pub(super) fn discover() -> Value {
    let home = dirs::home_dir();
    let codex_home = env_path("GYUMU_CODEX_HOME")
        .or_else(|| env_path("CODEX_HOME"))
        .or_else(|| home.as_ref().map(|path| path.join(".codex")));
    let gemini_home =
        env_path("GYUMU_GEMINI_HOME").or_else(|| home.as_ref().map(|path| path.join(".gemini")));
    let claude_home =
        env_path("GYUMU_CLAUDE_HOME").or_else(|| home.as_ref().map(|path| path.join(".claude")));

    json!({
        "providers": {
            "codex": codex_home.as_deref().map(codex).unwrap_or_default(),
            "agy": gemini_home.as_deref().map(agy).unwrap_or_default(),
            "claude": claude(claude_home.as_deref()),
        }
    })
}

fn env_path(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn read_local(path: &Path) -> Option<String> {
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > FILE_LIMIT {
        return None;
    }
    let file = File::open(path).ok()?;
    let mut text = String::new();
    (&file).take(FILE_LIMIT).read_to_string(&mut text).ok()?;
    (file.metadata().ok()?.len() <= FILE_LIMIT).then_some(text)
}

fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_str(&read_local(path)?).ok()
}

fn nonempty(text: &str) -> bool {
    !text.trim().is_empty()
}

fn json_string(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| nonempty(text))
}

fn codex(home: &Path) -> Catalog {
    let default_model = read_local(&home.join("config.toml"))
        .and_then(|text| toml::from_str::<toml::Table>(&text).ok())
        .and_then(|config| {
            config
                .get("model")?
                .as_str()
                .filter(|text| nonempty(text))
                .map(str::to_owned)
        });
    let cache = read_json(&home.join("models_cache.json"));
    let entries = cache
        .as_ref()
        .and_then(|cache| cache["models"].as_array())
        .map(Vec::as_slice)
        .unwrap_or_default();
    let has_visibility = entries
        .iter()
        .any(|entry| entry.get("visibility").is_some());
    let mut candidates: Vec<_> = entries
        .iter()
        .filter(|entry| !has_visibility || entry["visibility"] == "list")
        .filter_map(|entry| {
            let slug = json_string(&entry["slug"])?;
            let label = json_string(&entry["display_name"]).unwrap_or(slug);
            let priority = entry["priority"].as_i64().unwrap_or(i64::MAX);
            Some((priority, slug, label))
        })
        .collect();
    candidates.sort_by_key(|&(priority, slug, _)| (priority, slug));
    let mut catalog = Catalog {
        default_model,
        models: candidates
            .into_iter()
            .map(|(_, id, label)| Model {
                id: id.into(),
                label: label.into(),
            })
            .collect(),
    };
    catalog.include_default();
    catalog
}

fn agy(home: &Path) -> Catalog {
    let default_model = ["antigravity-cli/settings.json", "settings.json"]
        .iter()
        .find_map(|path| {
            let settings = read_json(&home.join(path))?;
            let model = &settings["model"];
            json_string(model)
                .or_else(|| json_string(&model["name"]))
                .map(str::to_owned)
        });
    let mut catalog = Catalog {
        default_model,
        ..Catalog::default()
    };
    catalog.include_default();
    catalog
}

fn claude(home: Option<&Path>) -> Catalog {
    let default_model = home
        .and_then(|home| read_json(&home.join("settings.json")))
        .and_then(|settings| json_string(&settings["model"]).map(str::to_owned));
    let mut catalog = Catalog {
        default_model,
        models: ["sonnet", "opus", "haiku"]
            .into_iter()
            .map(Model::named)
            .collect(),
    };
    catalog.include_default();
    catalog
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_filters_visibility_and_sorts_by_priority_then_slug() {
        let home = tempfile::tempdir().unwrap();
        fs::write(
            home.path().join("config.toml"),
            "model = 'custom-codex'\n[profiles.local]\nmodel = 'ignored'",
        )
        .unwrap();
        fs::write(
            home.path().join("models_cache.json"),
            r#"{ "models": [
                {"slug":"beta","visibility":"list","priority":2},
                {"slug":"alpha","visibility":"list","priority":2,"display_name":"Alpha"},
                {"slug":"first","visibility":"list","priority":1},
                {"slug":"hidden","visibility":"hide","priority":0},
                {"slug":"unmarked","priority":0},
                {"slug":"","visibility":"list","priority":0}
            ] }"#,
        )
        .unwrap();
        assert_eq!(
            json!(codex(home.path())),
            json!({
                "default_model": "custom-codex",
                "models": [
                    {"id":"custom-codex","label":"custom-codex"},
                    {"id":"first","label":"first"},
                    {"id":"alpha","label":"Alpha"},
                    {"id":"beta","label":"beta"}
                ]
            })
        );
    }

    #[test]
    fn codex_uses_unmarked_cache_and_keeps_listed_default_in_order() {
        let home = tempfile::tempdir().unwrap();
        fs::write(home.path().join("config.toml"), "model = 'second'").unwrap();
        fs::write(
            home.path().join("models_cache.json"),
            r#"{ "models": [{"slug":"second","display_name":"Second"}, {"slug":"first","priority":1}, {}] }"#,
        )
        .unwrap();
        assert_eq!(
            json!(codex(home.path())),
            json!({
                "default_model": "second",
                "models": [{"id":"first","label":"first"}, {"id":"second","label":"Second"}]
            })
        );
    }

    #[test]
    fn agy_prefers_cli_settings_and_uses_fallback_if_malformed() {
        let home = tempfile::tempdir().unwrap();
        fs::create_dir(home.path().join("antigravity-cli")).unwrap();
        let cli_settings = home.path().join("antigravity-cli/settings.json");
        fs::write(
            &cli_settings,
            r#"{"model":{"name":"Gemini 4 Neon (High)"}}"#,
        )
        .unwrap();
        fs::write(home.path().join("settings.json"), r#"{"model":"fallback"}"#).unwrap();
        assert_eq!(
            json!(agy(home.path())),
            json!({
                "default_model": "Gemini 4 Neon (High)",
                "models": [{"id":"Gemini 4 Neon (High)","label":"Gemini 4 Neon (High)"}]
            })
        );
        fs::write(cli_settings, "{ malformed").unwrap();
        assert_eq!(
            json!(agy(home.path())),
            json!({"default_model":"fallback","models":[{"id":"fallback","label":"fallback"}]})
        );
    }

    #[test]
    fn claude_includes_default_and_deduplicates_aliases() {
        let home = tempfile::tempdir().unwrap();
        let settings = home.path().join("settings.json");
        fs::write(&settings, r#"{"model":"opus"}"#).unwrap();
        assert_eq!(
            json!(claude(Some(home.path()))),
            json!({
                "default_model": "opus",
                "models": [{"id":"sonnet","label":"sonnet"}, {"id":"opus","label":"opus"}, {"id":"haiku","label":"haiku"}]
            })
        );
        fs::write(settings, r#"{"model":"custom-claude"}"#).unwrap();
        assert_eq!(claude(Some(home.path())).models[0].id, "custom-claude");
    }

    #[test]
    fn missing_malformed_and_oversized_files_are_ignored() {
        let home = tempfile::tempdir().unwrap();
        fs::write(home.path().join("config.toml"), "model = [").unwrap();
        let cache = home.path().join("models_cache.json");
        fs::write(&cache, r#"{"models":[{"slug":"oversized"}]}"#).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(cache)
            .unwrap()
            .set_len(FILE_LIMIT + 1)
            .unwrap();
        let empty = json!({"default_model":null,"models":[]});
        assert_eq!(json!(codex(home.path())), empty);
        assert_eq!(json!(agy(home.path())), empty);
    }
}
