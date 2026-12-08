use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::{fmt::Write, fs};

use crate::context_manager::SlotBundle;
use crate::core::error::{GyumuError, Result};
use crate::core::ids::{IndividualId, WorkScopeId};
use crate::profile::Profile;
use crate::store::sha256_hex;

pub struct PersonaEquipment<'a> {
    pub name: &'a str,
    pub when_to_use: &'a str,
    pub instructions: &'a str,
}

/// Render a persona's saved documents and the resolved equipment in slot order.
pub fn compose_persona_markdown(
    profile: &Profile,
    skills: &[PersonaEquipment<'_>],
    tools: &[PersonaEquipment<'_>],
) -> String {
    let mut markdown = String::new();
    for (name, content) in [
        ("AGENTS.md", &profile.common_context),
        ("SOUL.md", &profile.soul),
        ("MEMORY.md", &profile.memory_summary),
    ] {
        let _ = writeln!(markdown, "## {name}\n\n{}\n", content.trim_end());
    }
    markdown.push_str("## 実行権限（原則禁止ポリシー）\n\n");
    write_execution_policy(&mut markdown, profile);
    markdown.push('\n');
    for (section, label, items) in [("スキル", "手順", skills), ("ツール", "コマンド", tools)]
    {
        if items.is_empty() {
            continue;
        }
        markdown.push_str(&render_equipment(section, label, items));
    }
    markdown
}

fn render_equipment(section: &str, label: &str, items: &[PersonaEquipment<'_>]) -> String {
    let mut markdown = format!("## 装備中の{section}\n\n");
    for item in items {
        let _ = writeln!(
            markdown,
            "### {}\n\nいつ使うか\n\n{}\n\n{label}\n\n{}\n",
            item.name, item.when_to_use, item.instructions
        );
    }
    markdown
}

fn write_execution_policy(markdown: &mut String, profile: &Profile) {
    let policy = &profile.config.policy;
    for (operation, allowed) in [
        ("インラインシェル", policy.allow_inline_shell),
        ("プロバイダー純正サブエージェント", policy.allow_subagents),
        (
            "チーム状況・通知・保留ボディの横断参照",
            policy.allow_workspace_read,
        ),
        (
            "独立 Shell セッションの起動 (`gyumu shell start`)",
            policy.allow_shell_launch,
        ),
        (
            "独立 LLM セッションへの自動分岐 (`gyumu split`)",
            policy.allow_split && policy.allow_auto_split,
        ),
    ] {
        let rule = if allowed {
            "許可されています"
        } else {
            "原則禁止です"
        };
        let _ = writeln!(markdown, "- {operation}は{rule}。");
    }
    if policy.allow_workspace_read {
        markdown.push_str("- 必要なときは `gyumu status --workspace --json` でチーム状況・通知・保留ボディを確認できます。\n");
    }
}

const GYUMU_RULES_BRIEF: &str = "\
- チャット返信は `gyumu reply --message \"返信本文\"` で OSC 7577 として送る。通常の端末出力はチャットに表示されない。
- 自身の状態確認: `gyumu self --json` / `gyumu slots context inspect --json`
- 作業コンテキスト設定: `gyumu slots context set --file <work.json>`
- 進捗保存: `gyumu slots context retain --file <checkpoint.json>`
- 会話の整理と世代交代: `gyumu slots context discard --reason \"...\"` / `gyumu rebirth --spec <rebirth.json>`
- チケット範囲の結果収束: `gyumu slots context collect --scope <scope> --json`
- 独立 Shell セッションの操作: `gyumu shell peek <id>` / `gyumu shell send <id> \"...\"` / `gyumu shell wait <id>`
- 他セッション観測・会話: `gyumu ps --json` / `gyumu peek <id>` / `gyumu msg send --to <id> --body \"...\"` / `gyumu msg list --json`
- 完了・停止: `gyumu slots context finish --evidence <evidence.json>` / `gyumu slots context block --reason-file <reason.md>`";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextManifest {
    pub individual_id: IndividualId,
    pub generation: u32,
    pub profile_id: String,
    pub work_scope: WorkScopeId,
    pub work_reference: Option<String>,
    /// Unified 2-layer model: repository AGENTS.md/CLAUDE.md/GEMINI.md are always left to native CLI discovery.
    pub repo_rules_mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soul_reference: Option<String>,
    pub memory_source: String,
    pub memory_record_ids: Vec<String>,
    pub selected_skills: Vec<String>,
    pub selected_tools: Vec<String>,
    pub memory_included: bool,
    pub context_refs: Vec<String>,
    pub estimated_tokens: usize,
    pub token_budget: usize,
    pub measurement_mode: String, // "estimated"
    pub sha256: String,
    pub built_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct ContextPack {
    pub individual_id: IndividualId,
    pub generation: u32,
    pub profile_id: String,
    pub model: Option<String>,
    /// Rendered GYUMU dynamic context layer.
    /// Injected uniformly across Codex / Claude / agy without blocking or overwriting repo AGENTS.md.
    pub rendered_markdown: String,
    pub context_file: PathBuf,
    pub manifest_file: PathBuf,
    pub manifest: ContextManifest,
}

pub struct ContextBuildRequest<'a> {
    pub individual_id: &'a IndividualId,
    pub generation: u32,
    pub work_scope: &'a WorkScopeId,
    pub profile: &'a Profile,
    pub slots: &'a SlotBundle,
    pub extra_context_refs: &'a [String],
    pub initial_prompt: Option<&'a str>,
    pub workdir: &'a str,
    pub generation_dir: &'a Path,
}

pub struct ContextBuilder;

impl ContextBuilder {
    /// Deterministic token estimate (~3 chars per token for mixed Japanese/English text).
    pub fn estimate_tokens(text: &str) -> usize {
        let chars = text.chars().count();
        chars.div_ceil(3)
    }

    /// Build unified 2-layer Context Pack (GYUMU dynamic layer only; repo AGENTS.md stays native)
    /// and write `context.md` + `manifest.json`.
    /// T30: Never silently truncate mandatory SOUL, objective, criteria, or constraints.
    pub fn build(req: ContextBuildRequest<'_>) -> Result<ContextPack> {
        Self::build_with_equipment(req, &[], &[])
    }

    pub(crate) fn build_with_equipment(
        req: ContextBuildRequest<'_>,
        skills: &[PersonaEquipment<'_>],
        tools: &[PersonaEquipment<'_>],
    ) -> Result<ContextPack> {
        let budget = req.profile.config.limits.context_pack_tokens_estimated;

        // Layer 1 (Mandatory): Core Policy (SOUL + GYUMU rules) + Work Objective/Criteria/Constraints/Checkpoint
        let mut mandatory = String::new();
        mandatory.push_str(&format!(
            "# GYUMU Session Context\n\n- Individual: `{}`\n- Generation: `{}`\n- Profile: `{}`\n- Work Scope: `{}`\n- Workdir: `{}`\n\n",
            req.individual_id, req.generation, req.profile.id, req.work_scope, req.workdir
        ));
        mandatory.push_str("## COMMON\n\n");
        mandatory.push_str(req.profile.common_context.trim());
        mandatory.push_str("\n\n## SOUL\n\n");
        mandatory.push_str(req.slots.soul.content.trim());
        mandatory.push_str("\n\n## GYUMU Operation Rules\n\n");
        mandatory.push_str(GYUMU_RULES_BRIEF);
        mandatory.push('\n');
        write_execution_policy(&mut mandatory, req.profile);

        if let Some(prompt) = req
            .initial_prompt
            .filter(|prompt| !prompt.trim().is_empty())
        {
            mandatory.push_str("\n## Initial Prompt\n\n");
            mandatory.push_str(prompt);
            mandatory.push('\n');
        }

        let mut all_refs: Vec<String> = req.extra_context_refs.to_vec();
        if let Some(wc) = req.slots.context.as_ref() {
            mandatory.push_str("\n## Current Work Objective\n\n");
            mandatory.push_str(&wc.objective);
            mandatory.push('\n');

            if !wc.criteria.is_empty() {
                mandatory.push_str("\n## Completion Criteria (Mandatory)\n\n");
                for c in &wc.criteria {
                    mandatory.push_str(&format!("- {c}\n"));
                }
            }
            if !wc.constraints.is_empty() {
                mandatory.push_str("\n## Constraints (Mandatory)\n\n");
                for c in &wc.constraints {
                    mandatory.push_str(&format!("- {c}\n"));
                }
            }
            if !wc.paths.is_empty() {
                mandatory.push_str("\n## Target Scope Paths\n\n");
                for p in &wc.paths {
                    mandatory.push_str(&format!("- `{p}`\n"));
                }
            }
            if !wc.exclusions.is_empty() {
                let extra_exclusions: Vec<&String> = wc
                    .exclusions
                    .iter()
                    .filter(|e| !wc.constraints.contains(*e))
                    .collect();
                if !extra_exclusions.is_empty() {
                    mandatory.push_str("\n## Exclusions (Do Not Modify)\n\n");
                    for e in extra_exclusions {
                        mandatory.push_str(&format!("- {e}\n"));
                    }
                }
            }
            if let Some(instr) = wc.instructions.as_deref().filter(|s| !s.trim().is_empty()) {
                mandatory.push_str("\n## Work Instructions\n\n");
                mandatory.push_str(instr.trim());
                mandatory.push('\n');
            }
            if let Some(cp) = &wc.checkpoint {
                mandatory.push_str("\n## Checkpoint\n\n");
                mandatory.push_str(&format!("- Summary: {}\n", cp.summary));
                if let Some(next) = &cp.next_step {
                    mandatory.push_str(&format!("- Next Step: {next}\n"));
                }
            }
            for r in wc.artifact_refs.iter().chain(&wc.knowledge_refs) {
                if !all_refs.contains(r) {
                    all_refs.push(r.clone());
                }
            }
        }

        if !all_refs.is_empty() {
            mandatory.push_str("\n## Artifact & Context References\n\n");
            for r in &all_refs {
                mandatory.push_str(&format!("- `{r}`\n"));
            }
        }

        for (section, label, items) in [("スキル", "手順", skills), ("ツール", "コマンド", tools)]
        {
            if !items.is_empty() {
                mandatory.push('\n');
                mandatory.push_str(&render_equipment(section, label, items));
            }
        }
        let mandatory_tokens = Self::estimate_tokens(&mandatory);
        if mandatory_tokens > budget {
            return Err(GyumuError::LimitExceeded(format!(
                "context pack mandatory content ({mandatory_tokens} estimated tokens) exceeds budget ({budget}); mandatory criteria/constraints will not be truncated - split or narrow the work scope"
            )));
        }

        // Layer 2 (Slot-bounded optional): Verified Memory via MemoryProvider + Skills + External Tools
        let mem_selection = &req.slots.memory;
        let selected_skills: Vec<String> = req
            .profile
            .available_skills
            .iter()
            .take(req.profile.config.slots.active_skills)
            .cloned()
            .collect();
        let selected_tools: Vec<String> = req
            .profile
            .config
            .external_tools
            .iter()
            .take(req.profile.config.slots.external_tools)
            .cloned()
            .collect();

        let mut rendered = mandatory;
        let mut included_mem_ids = Vec::new();
        if !mem_selection.records.is_empty() {
            let mut mem_block = String::from("\n## Verified Memory\n\n");
            for rec in &mem_selection.records {
                let entry = format!("### {}\n{}\n\n", rec.reference, rec.content.trim());
                if Self::estimate_tokens(&rendered)
                    + Self::estimate_tokens(&mem_block)
                    + Self::estimate_tokens(&entry)
                    <= budget
                {
                    mem_block.push_str(&entry);
                    included_mem_ids.push(rec.reference.clone());
                }
            }
            if !included_mem_ids.is_empty() {
                rendered.push_str(mem_block.trim_end());
                rendered.push('\n');
            }
        }

        let mut final_skills = Vec::new();
        if !selected_skills.is_empty() {
            let mut skills_block = String::from("\n## Active Skills Index\n\n");
            for s in &selected_skills {
                let line = format!("- `{s}`\n");
                if Self::estimate_tokens(&rendered)
                    + Self::estimate_tokens(&skills_block)
                    + Self::estimate_tokens(&line)
                    <= budget
                {
                    skills_block.push_str(&line);
                    final_skills.push(s.clone());
                }
            }
            if !final_skills.is_empty() {
                rendered.push_str(&skills_block);
            }
        }

        if !selected_tools.is_empty() {
            let tools_block = format!(
                "\n## Allowed External Tools\n\n{}\n",
                selected_tools
                    .iter()
                    .map(|t| format!("- `{t}`"))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
            if Self::estimate_tokens(&rendered) + Self::estimate_tokens(&tools_block) <= budget {
                rendered.push_str(&tools_block);
            }
        }

        let estimated_tokens = Self::estimate_tokens(&rendered);
        let hash = sha256_hex(&rendered);
        let manifest = ContextManifest {
            individual_id: req.individual_id.clone(),
            generation: req.generation,
            profile_id: req.profile.id.as_str().to_string(),
            work_scope: req.work_scope.clone(),
            work_reference: req
                .slots
                .context
                .as_ref()
                .map(|w| w.reference.reference.clone()),
            repo_rules_mode: "native_passthrough".to_string(),
            soul_reference: Some(req.slots.soul.reference.clone()),
            memory_source: mem_selection.source.clone(),
            memory_record_ids: included_mem_ids.clone(),
            selected_skills: final_skills,
            selected_tools,
            memory_included: !included_mem_ids.is_empty(),
            context_refs: all_refs,
            estimated_tokens,
            token_budget: budget,
            measurement_mode: "estimated".to_string(),
            sha256: hash,
            built_at: Utc::now(),
        };

        fs::create_dir_all(req.generation_dir)?;
        let context_file = req.generation_dir.join("context.md");
        let manifest_file = req.generation_dir.join("manifest.json");
        fs::write(&context_file, &rendered)?;
        fs::write(&manifest_file, serde_json::to_string_pretty(&manifest)?)?;

        Ok(ContextPack {
            individual_id: req.individual_id.clone(),
            generation: req.generation,
            profile_id: req.profile.id.as_str().to_string(),
            model: req
                .profile
                .config
                .model
                .clone()
                .filter(|model| !model.trim().is_empty()),
            rendered_markdown: rendered,
            context_file,
            manifest_file,
            manifest,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::context_manager::{MemorySelection, SlotItem, soul};
    use crate::core::ids::ProfileId;
    use crate::core::model::ProviderKind;
    use crate::profile::{DEFAULT_PROFILE_TOML, ProfileConfig, ProfileStore};
    use crate::provider::{build_adapter, preview_cli_command};

    #[test]
    fn profile_context_and_model_reach_provider_launches() {
        let temp = tempfile::tempdir().unwrap();
        let store = ProfileStore::new(temp.path().join("profiles"));
        let id = ProfileId::parse("test-profile").unwrap();
        let mut config: ProfileConfig = toml::from_str(DEFAULT_PROFILE_TOML).unwrap();
        assert_eq!(config.model, None);
        assert_eq!(config.avatar, None);
        assert_eq!(config.tagline, None);
        let empty: ProfileConfig = toml::from_str("name = \"empty-model\"\nmodel = \"\"").unwrap();
        assert_eq!(empty.model, None);
        assert!(!empty.policy.allow_inline_shell);
        assert!(!empty.policy.allow_subagents);
        assert!(!empty.policy.allow_shell_launch);
        config.policy.allow_shell_launch = true;
        config.policy.allow_auto_split = false;
        config.model = Some("test-model".into());
        config.external_tools = vec!["git".into()];
        let profile = store
            .create_profile(&id, &config, "Persona instructions.", "Memory.")
            .unwrap();
        fs::remove_file(profile.dir.join("COMMON.md")).unwrap();
        assert_eq!(
            store.load(&id).unwrap().common_context,
            crate::profile::DEFAULT_COMMON_MD
        );
        fs::write(profile.dir.join("COMMON.md"), "Shared instructions.").unwrap();
        let skill = profile.dir.join("skills/review");
        fs::create_dir(&skill).unwrap();
        fs::write(skill.join("SKILL.md"), "Review.").unwrap();
        let profile = store.load(&id).unwrap();
        let slots = SlotBundle {
            soul: soul(&profile),
            context: None,
            memory: MemorySelection {
                source: "fixture".into(),
                records: vec![SlotItem {
                    reference: "memory-fixture".into(),
                    content: "Verified memory.".into(),
                }],
            },
        };
        let generation = temp.path().join("generation");
        let mut pack = ContextBuilder::build(ContextBuildRequest {
            individual_id: &IndividualId::parse("gym-fixture").unwrap(),
            generation: 1,
            work_scope: &WorkScopeId::generate(),
            profile: &profile,
            slots: &slots,
            extra_context_refs: &[],
            initial_prompt: Some("Start the review."),
            workdir: ".",
            generation_dir: &generation,
        })
        .unwrap();
        assert_eq!(pack.model.as_deref(), Some("test-model"));
        for text in [
            "Shared instructions.",
            "Persona instructions.",
            "Verified memory.",
            "Start the review.",
            "`review`",
            "`git`",
            "インラインシェルは原則禁止です。",
            "プロバイダー純正サブエージェントは原則禁止です。",
            "(`gyumu shell start`)は許可されています。",
            "(`gyumu split`)は原則禁止です。",
        ] {
            assert!(pack.rendered_markdown.contains(text), "{text}");
        }
        assert_eq!(
            fs::read_to_string(pack.context_file.clone()).unwrap(),
            pack.rendered_markdown
        );
        for (kind, first_existing_arg) in [
            (ProviderKind::Codex, "-C"),
            (ProviderKind::Claude, "--session-id"),
            (ProviderKind::Agy, "--prompt-interactive"),
        ] {
            let adapter = build_adapter(kind).unwrap();
            match adapter.prepare(&pack, ".", BTreeMap::new()) {
                Ok(launch) => assert_eq!(
                    launch.spec.args[..3],
                    ["--model", "test-model", first_existing_arg]
                ),
                Err(crate::core::error::GyumuError::Unsupported(msg))
                    if msg.contains("WSL resolved Windows-mounted binary") => {}
                Err(err) => panic!("unexpected prepare error for {kind:?}: {err}"),
            }
        }
        let mock = build_adapter(ProviderKind::Mock).unwrap();
        let launch = mock.prepare(&pack, ".", BTreeMap::new()).unwrap();
        assert_eq!(
            launch.spec.env.get("GYUMU_MODEL").map(String::as_str),
            Some("test-model")
        );
        pack.model = None;
        match build_adapter(ProviderKind::Codex)
            .unwrap()
            .prepare(&pack, ".", BTreeMap::new())
        {
            Ok(launch) => assert_eq!(launch.spec.args[0], "-C"),
            Err(crate::core::error::GyumuError::Unsupported(msg))
                if msg.contains("WSL resolved Windows-mounted binary") => {}
            Err(err) => panic!("unexpected codex prepare error: {err}"),
        }
        assert_eq!(
            preview_cli_command("codex", Some("test-model")),
            "codex --model test-model"
        );
        assert_eq!(preview_cli_command("claude-code", Some("")), "claude");
    }
}
