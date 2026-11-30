//! Skills: discoverable instruction packs.
//!
//! A skill is a directory containing `SKILL.md` with YAML-ish front matter and a
//! markdown body. Skills are *not* injected wholesale into every prompt — that
//! would burn the context window. Instead the index advertises names and
//! descriptions, and the model loads a skill's body on demand through the
//! `load_skill` tool.
//!
//! Search order, later entries overriding earlier ones by name:
//! 1. `<workspace>/.drakon/skills/`
//! 2. `<config dir>/skills/`

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

/// A discovered skill.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// Absolute path to `SKILL.md`.
    pub path: PathBuf,
    /// Markdown body, loaded lazily.
    pub body: String,
}

impl Skill {
    /// One-line advertisement for the system prompt.
    pub fn advertisement(&self) -> String {
        format!("{}: {}", self.name, self.description)
    }
}

/// An index of available skills.
#[derive(Debug, Default)]
pub struct SkillIndex {
    skills: BTreeMap<String, Skill>,
    /// Directories scanned, for diagnostics.
    searched: Vec<PathBuf>,
}

impl SkillIndex {
    /// Discover skills in the standard locations.
    pub fn discover(workspace: &Path, config_dir: Option<&Path>) -> Self {
        let mut index = Self::default();

        let mut roots = Vec::new();
        if let Some(config_dir) = config_dir {
            roots.push(config_dir.join("skills"));
        }
        roots.push(workspace.join(".drakon").join("skills"));

        for root in roots {
            index.searched.push(root.clone());
            index.scan(&root);
        }

        index
    }

    fn scan(&mut self, root: &Path) {
        let Ok(entries) = std::fs::read_dir(root) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let manifest = path.join("SKILL.md");
            if let Some(skill) = load_skill(&manifest) {
                self.skills.insert(skill.name.clone(), skill);
            }
        }
    }

    pub fn get(&self, name: &str) -> Option<&Skill> {
        self.skills.get(name)
    }

    pub fn names(&self) -> Vec<&str> {
        self.skills.keys().map(String::as_str).collect()
    }

    pub fn len(&self) -> usize {
        self.skills.len()
    }

    pub fn is_empty(&self) -> bool {
        self.skills.is_empty()
    }

    pub fn searched(&self) -> &[PathBuf] {
        &self.searched
    }

    /// Advertisements for the system prompt.
    pub fn advertisements(&self) -> Vec<String> {
        self.skills.values().map(Skill::advertisement).collect()
    }
}

/// Load and parse a single `SKILL.md`.
pub fn load_skill(path: &Path) -> Option<Skill> {
    let contents = std::fs::read_to_string(path).ok()?;
    let (name, description, body) = parse_skill(&contents)?;

    // Fall back to the directory name when front matter omits a name.
    let name = if name.is_empty() {
        path.parent()
            .and_then(Path::file_name)
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "unnamed".to_string())
    } else {
        name
    };

    Some(Skill {
        name,
        description,
        path: path.to_path_buf(),
        body,
    })
}

/// Parse front matter (`---` delimited key: value lines) and body.
fn parse_skill(contents: &str) -> Option<(String, String, String)> {
    let mut name = String::new();
    let mut description = String::new();

    let body = if let Some(rest) = contents.strip_prefix("---") {
        if let Some(end) = rest.find("\n---") {
            let front = &rest[..end];
            for line in front.lines() {
                let line = line.trim();
                if let Some((key, value)) = line.split_once(':') {
                    let value = value.trim().trim_matches(|c| c == '"' || c == '\'');
                    match key.trim().to_ascii_lowercase().as_str() {
                        "name" => name = value.to_string(),
                        "description" => description = value.to_string(),
                        _ => {}
                    }
                }
            }
            rest[end + 4..].trim().to_string()
        } else {
            contents.trim().to_string()
        }
    } else {
        contents.trim().to_string()
    };

    if description.is_empty() {
        // Use the first non-heading line as a description.
        for line in body.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            description = line.chars().take(200).collect();
            break;
        }
    }

    Some((name, description, body))
}

/// The tool that loads a skill body into the conversation.
pub fn load_skill_tool(
    index: std::sync::Arc<SkillIndex>,
) -> std::sync::Arc<dyn crate::tools::Tool> {
    std::sync::Arc::new(LoadSkill { index })
}

#[derive(Debug)]
struct LoadSkill {
    index: std::sync::Arc<SkillIndex>,
}

#[async_trait::async_trait]
impl crate::tools::Tool for LoadSkill {
    fn name(&self) -> &'static str {
        "load_skill"
    }

    fn description(&self) -> &'static str {
        "Load the full instructions of a named skill. Use this when a skill's description \
         matches the current task, before doing the work."
    }

    fn schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "Skill name as listed in the prompt."}
            },
            "required": ["name"],
            "additionalProperties": false
        })
    }

    async fn execute(
        &self,
        _ctx: &crate::tools::context::ToolContext,
        args: serde_json::Value,
    ) -> Result<crate::tools::output::ToolOutput, crate::error::ToolError> {
        let name = crate::tools::required_str(&args, self.name(), "name")?;
        match self.index.get(&name) {
            Some(skill) => Ok(crate::tools::output::ToolOutput::text(format!(
                "# Skill: {}\n\n{}\n\n---\n\n{}",
                skill.name, skill.description, skill.body
            ))),
            None => Err(crate::tools::invalid(
                self.name(),
                format!(
                    "unknown skill `{name}`. Available: {}",
                    self.index.names().join(", ")
                ),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_skill(dir: &Path, name: &str, contents: &str) {
        let skill_dir = dir.join(name);
        std::fs::create_dir_all(&skill_dir).expect("mkdir");
        std::fs::write(skill_dir.join("SKILL.md"), contents).expect("write");
    }

    #[test]
    fn parses_front_matter() {
        let contents =
            "---\nname: testing\ndescription: How to run tests\n---\n\nRun cargo test.\n";
        let (name, description, body) = parse_skill(contents).expect("parse");
        assert_eq!(name, "testing");
        assert_eq!(description, "How to run tests");
        assert!(body.contains("Run cargo test."));
    }

    #[test]
    fn falls_back_to_first_line_for_description() {
        let contents = "# Testing\n\nAlways run the full suite before committing.\n";
        let (name, description, _body) = parse_skill(contents).expect("parse");
        assert!(name.is_empty());
        assert_eq!(description, "Always run the full suite before committing.");
    }

    #[test]
    fn discovers_skills_from_workspace() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonical");
        let skills_root = root.join(".drakon").join("skills");
        write_skill(
            &skills_root,
            "rust-checks",
            "---\nname: rust-checks\ndescription: Run Rust checks\n---\n\ncargo fmt --check\ncargo test\n",
        );

        let index = SkillIndex::discover(&root, None);
        assert_eq!(index.len(), 1);
        let skill = index.get("rust-checks").expect("skill");
        assert!(skill.body.contains("cargo test"));
        assert!(skill.advertisement().contains("Run Rust checks"));
    }

    #[test]
    fn workspace_overrides_global_by_name() {
        let global = tempfile::tempdir().expect("tempdir");
        let workspace = tempfile::tempdir().expect("tempdir");
        let g = global.path().canonicalize().expect("canonical");
        let w = workspace.path().canonicalize().expect("canonical");

        write_skill(
            &g.join("skills"),
            "shared",
            "---\nname: shared\ndescription: global version\n---\nglobal body",
        );
        write_skill(
            &w.join(".drakon").join("skills"),
            "shared",
            "---\nname: shared\ndescription: local version\n---\nlocal body",
        );

        let index = SkillIndex::discover(&w, Some(&g));
        assert_eq!(index.len(), 1);
        assert_eq!(index.get("shared").expect("skill").body, "local body");
    }

    #[test]
    fn missing_directories_are_not_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonical");
        let index = SkillIndex::discover(&root, None);
        assert!(index.is_empty());
        assert!(!index.searched().is_empty());
    }

    #[test]
    fn name_falls_back_to_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let skills = dir.path().join("skills");
        write_skill(&skills, "no-front-matter", "# Title\n\nSome guidance.\n");

        let skill = load_skill(&skills.join("no-front-matter").join("SKILL.md")).expect("skill");
        assert_eq!(skill.name, "no-front-matter");
        assert_eq!(skill.description, "Some guidance.");
    }
}
