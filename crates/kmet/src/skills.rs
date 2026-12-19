//! Skill discovery from the filesystem, loaded once at startup.

use std::{
    collections::{BTreeMap, HashSet},
    env, fs,
    path::{Path, PathBuf},
};

use serde::Deserialize;

use crate::context::{project_search_dirs, resolve_path};
use crate::settings::SkillsSettings;

/// Maximum allowed skill name length.
const MAX_NAME_LEN: usize = 64;

/// One loaded skill read from a `SKILL.md` file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skill {
    /// Lowercase skill name used for lookup and slash commands.
    pub name: String,
    /// One-line description with collapsed whitespace.
    pub description: String,
    /// Absolute path to the `SKILL.md` file.
    pub path: PathBuf,
    /// Markdown body after the frontmatter, trimmed.
    pub body: String,
}

/// Sorted collection of loaded skills and startup warnings.
#[derive(Clone, Debug, Default)]
pub struct SkillCatalog {
    skills: Vec<Skill>,
    warnings: Vec<String>,
}

impl SkillCatalog {
    /// Build a catalog from explicit skills, sorted by name.
    #[cfg(test)]
    #[must_use]
    pub fn new(mut skills: Vec<Skill>) -> Self {
        skills.sort_by(|left, right| left.name.cmp(&right.name));
        Self {
            skills,
            warnings: Vec::new(),
        }
    }

    /// Discover skills from the configured roots and the current directory.
    #[must_use]
    pub fn load(settings: &SkillsSettings, cwd: &Path) -> Self {
        if !settings.enabled {
            return Self::default();
        }
        let roots = if settings.paths.is_empty() {
            default_roots(cwd)
        } else {
            settings
                .paths
                .iter()
                .map(|path| resolve_path(cwd, path))
                .collect()
        };
        let mut by_name = BTreeMap::new();
        let mut warnings = Vec::new();
        let mut seen_paths = HashSet::new();

        for root in roots {
            let Ok(entries) = fs::read_dir(&root) else {
                continue;
            };
            for entry in entries.flatten() {
                let child = entry.path();
                if !child.is_dir() {
                    continue;
                }
                let candidate = child.join("SKILL.md");
                if !candidate.is_file() {
                    continue;
                }
                let canonical = canonical_or_self(&candidate);
                if !seen_paths.insert(canonical.clone()) {
                    continue;
                }
                let bytes = match fs::read(&canonical) {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        warnings.push(format!(
                            "Skill {}: failed to read: {error}",
                            canonical.display()
                        ));
                        continue;
                    }
                };
                let Ok(text) = String::from_utf8(bytes) else {
                    warnings.push(format!(
                        "Skill {}: file is not valid UTF-8",
                        canonical.display()
                    ));
                    continue;
                };
                let dir_name = child
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase();
                match parse_skill(&text, &canonical, &dir_name) {
                    Ok(skill) => {
                        by_name.insert(skill.name.clone(), skill);
                    }
                    Err(warning) => warnings.push(warning),
                }
            }
        }

        Self {
            skills: by_name.into_values().collect(),
            warnings,
        }
    }

    /// Look up a skill by name using ASCII case-insensitive matching.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&Skill> {
        let lower = name.trim().to_ascii_lowercase();
        self.skills.iter().find(|skill| skill.name == lower)
    }

    /// Iterate skills in stable name order.
    #[must_use]
    pub fn skills(&self) -> &[Skill] {
        &self.skills
    }

    /// Return startup warnings collected while loading skills.
    #[must_use]
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Return true when no skills were loaded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.skills.is_empty()
    }

    /// Return the number of loaded skills.
    #[must_use]
    pub fn len(&self) -> usize {
        self.skills.len()
    }
}

/// Format the user prompt that invokes a loaded skill.
#[must_use]
pub(crate) fn skill_prompt(skill: &Skill, args: &str) -> String {
    let directory = skill
        .path
        .parent()
        .map_or_else(String::new, |parent| parent.display().to_string());
    let arguments = if args.trim().is_empty() {
        "(none)"
    } else {
        args.trim()
    };
    format!(
        "Use the following skill.\n\nSkill: {}\nFile: {}\nDirectory: {}\n\n<skill>\n{}\n</skill>\n\nUser arguments:\n{}",
        skill.name,
        skill.path.display(),
        directory,
        skill.body,
        arguments
    )
}

/// Expand a leading `/skill <name> [args]` or `/<skill> [args]` prompt.
///
/// Returns `Ok(None)` when the prompt is not a loaded skill invocation.
pub(crate) fn expand_skill_invocation(
    catalog: &SkillCatalog,
    prompt: &str,
) -> Result<Option<String>, String> {
    let trimmed = prompt.trim();
    let Some(slash) = trimmed.strip_prefix('/') else {
        return Ok(None);
    };
    let (command, rest) = slash
        .split_once(char::is_whitespace)
        .map_or((slash, ""), |(command, rest)| (command, rest.trim()));
    if command == "skill" {
        if rest.is_empty() {
            return Err("Usage: /skill <name> [arguments]".into());
        }
        let (name, args) = rest
            .split_once(char::is_whitespace)
            .map_or((rest, ""), |(name, args)| (name, args.trim()));
        let Some(skill) = catalog.get(name) else {
            return Err(format!(
                "Unknown skill: {name}. Use /skills to list loaded skills."
            ));
        };
        return Ok(Some(skill_prompt(skill, args)));
    }
    let Some(skill) = catalog.get(command) else {
        return Ok(None);
    };
    Ok(Some(skill_prompt(skill, rest)))
}

#[derive(Debug, Default, Deserialize)]
struct SkillFrontmatter {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
}

fn parse_skill(text: &str, path: &Path, dir_name: &str) -> Result<Skill, String> {
    let content = text.strip_prefix('\u{feff}').unwrap_or(text);
    let first_end = content.find('\n').map_or(content.len(), |index| index + 1);
    let first_line = content[..first_end].trim();

    if first_line != "---" {
        return build_skill("", "", content, path, dir_name);
    }

    let mut offset = first_end;
    let mut closing = None;
    for segment in content[first_end..].split_inclusive('\n') {
        let line_start = offset;
        offset += segment.len();
        if segment.trim() == "---" {
            closing = Some((line_start, offset));
            break;
        }
    }
    let Some((closing_start, closing_end)) = closing else {
        return Err(format!(
            "Skill {}: missing closing frontmatter delimiter",
            path.display()
        ));
    };
    let yaml = &content[first_end..closing_start];
    let frontmatter = match serde_yaml_ng::from_str::<Option<SkillFrontmatter>>(yaml) {
        Ok(parsed) => parsed.unwrap_or_default(),
        Err(error) => {
            return Err(format!(
                "Skill {}: invalid frontmatter: {error}",
                path.display()
            ));
        }
    };
    let body = &content[closing_end..];
    let name = frontmatter.name.as_deref().unwrap_or_default();
    let description = frontmatter.description.as_deref().unwrap_or_default();
    build_skill(name, description, body, path, dir_name)
}

fn build_skill(
    raw_name: &str,
    raw_description: &str,
    body: &str,
    path: &Path,
    dir_name: &str,
) -> Result<Skill, String> {
    let trimmed_name = raw_name.trim();
    let name = if trimmed_name.is_empty() {
        dir_name.trim().to_ascii_lowercase()
    } else {
        trimmed_name.to_ascii_lowercase()
    };
    if !valid_name(&name) {
        return Err(format!(
            "Skill {}: invalid skill name '{name}' (use 1-64 ASCII letters, digits, '-' or '_')",
            path.display()
        ));
    }
    let body = body.trim();
    if body.is_empty() {
        return Err(format!("Skill {}: empty skill body", path.display()));
    }
    let description = raw_description
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    Ok(Skill {
        name,
        description,
        path: path.to_path_buf(),
        body: body.to_string(),
    })
}

fn valid_name(name: &str) -> bool {
    (1..=MAX_NAME_LEN).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn canonical_or_self(path: &Path) -> PathBuf {
    fs::canonicalize(path)
        .unwrap_or_else(|_| std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()))
}

fn default_roots(cwd: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(home) = home_dir() {
        roots.push(home.join(".ante").join("skills"));
        roots.push(home.join(".agents").join("skills"));
        roots.push(home.join(".claude").join("skills"));
    }
    if let Some(xdg) = env::var_os("XDG_CONFIG_HOME").filter(|value| !value.is_empty()) {
        roots.push(PathBuf::from(xdg).join("kmet").join("skills"));
    } else if let Some(home) = home_dir() {
        roots.push(home.join(".config").join("kmet").join("skills"));
    }
    for dir in project_search_dirs(cwd) {
        for name in [".ante", ".claude", ".agents", ".kmet"] {
            roots.push(dir.join(name).join("skills"));
        }
    }
    roots
}

fn home_dir() -> Option<PathBuf> {
    env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Result, anyhow};
    use tempfile::TempDir;

    fn write_skill(root: &Path, dir: &str, content: &str) -> Result<PathBuf> {
        let dir = root.join(dir);
        fs::create_dir_all(&dir)?;
        let path = dir.join("SKILL.md");
        fs::write(&path, content)?;
        Ok(path)
    }

    fn settings_for(roots: Vec<PathBuf>) -> SkillsSettings {
        SkillsSettings::builder().paths(roots).build()
    }

    #[test]
    fn parses_multiline_description_and_body() -> Result<()> {
        let temp = TempDir::new()?;
        let root = temp.path().join("root");
        let path = write_skill(
            &root,
            "my-skill",
            "---\nname: My-Skill\ndescription: |\n  First line\n  second   line\n---\n\n# Body\n\nDo the work.\n",
        )?;

        let catalog = SkillCatalog::load(&settings_for(vec![root]), temp.path());
        assert_eq!(catalog.warnings().len(), 0);
        let skill = catalog
            .get("MY-SKILL")
            .ok_or_else(|| anyhow!("missing skill"))?;
        assert_eq!(skill.name, "my-skill");
        assert_eq!(skill.description, "First line second line");
        assert_eq!(skill.path, fs::canonicalize(path)?);
        assert_eq!(skill.body, "# Body\n\nDo the work.");
        Ok(())
    }

    #[test]
    fn missing_frontmatter_uses_directory_name_and_whole_body() -> Result<()> {
        let temp = TempDir::new()?;
        let root = temp.path().join("root");
        write_skill(&root, "plain-skill", "  Just instructions.\n")?;

        let catalog = SkillCatalog::load(&settings_for(vec![root]), temp.path());
        assert_eq!(catalog.warnings().len(), 0);
        let skill = catalog
            .get("plain-skill")
            .ok_or_else(|| anyhow!("missing skill"))?;
        assert_eq!(skill.name, "plain-skill");
        assert_eq!(skill.description, "");
        assert_eq!(skill.body, "Just instructions.");
        Ok(())
    }

    #[test]
    fn invalid_yaml_is_skipped_with_warning() -> Result<()> {
        let temp = TempDir::new()?;
        let root = temp.path().join("root");
        write_skill(&root, "broken", "---\nname: [unclosed\n---\nBody")?;
        write_skill(&root, "good", "---\nname: good\n---\nBody")?;

        let catalog = SkillCatalog::load(&settings_for(vec![root]), temp.path());
        assert_eq!(catalog.len(), 1);
        assert!(catalog.get("good").is_some());
        assert!(catalog.get("broken").is_none());
        assert_eq!(catalog.warnings().len(), 1);
        assert!(catalog.warnings()[0].contains("invalid frontmatter"));
        Ok(())
    }

    #[test]
    fn later_root_wins_duplicate_name() -> Result<()> {
        let temp = TempDir::new()?;
        let low = temp.path().join("low");
        let high = temp.path().join("high");
        write_skill(
            &low,
            "a",
            "---\nname: shared\ndescription: low\n---\nLow body",
        )?;
        write_skill(
            &high,
            "b",
            "---\nname: Shared\ndescription: high\n---\nHigh body",
        )?;

        let catalog = SkillCatalog::load(&settings_for(vec![low, high]), temp.path());
        assert_eq!(catalog.len(), 1);
        let skill = catalog
            .get("shared")
            .ok_or_else(|| anyhow!("missing skill"))?;
        assert_eq!(skill.description, "high");
        assert_eq!(skill.body, "High body");
        Ok(())
    }

    #[test]
    fn duplicate_canonical_path_is_skipped() -> Result<()> {
        let temp = TempDir::new()?;
        let root = temp.path().join("root");
        write_skill(&root, "empty", "---\nname: empty\n---\n")?;

        let catalog = SkillCatalog::load(&settings_for(vec![root.clone(), root]), temp.path());
        assert!(catalog.is_empty());
        assert_eq!(catalog.warnings().len(), 1);
        assert!(catalog.warnings()[0].contains("empty skill body"));
        Ok(())
    }

    #[test]
    fn missing_roots_are_ignored() -> Result<()> {
        let temp = TempDir::new()?;
        let missing = temp.path().join("does-not-exist");
        let catalog = SkillCatalog::load(&settings_for(vec![missing]), temp.path());
        assert!(catalog.is_empty());
        assert_eq!(catalog.warnings().len(), 0);
        Ok(())
    }

    #[test]
    fn invalid_names_are_skipped_with_warning() -> Result<()> {
        let temp = TempDir::new()?;
        let root = temp.path().join("root");
        write_skill(&root, "bad name", "---\nname: bad name!\n---\nBody")?;
        let long_name = "a".repeat(65);
        write_skill(
            &root,
            "too-long",
            &format!("---\nname: {long_name}\n---\nBody"),
        )?;
        write_skill(&root, "ok_dir", "---\nname: Good_Name-1\n---\nBody")?;

        let catalog = SkillCatalog::load(&settings_for(vec![root]), temp.path());
        assert_eq!(catalog.len(), 1);
        assert!(catalog.get("good_name-1").is_some());
        assert_eq!(catalog.warnings().len(), 2);
        assert!(
            catalog
                .warnings()
                .iter()
                .all(|warning| warning.contains("invalid skill name"))
        );
        Ok(())
    }

    #[test]
    fn body_extraction_trims_surrounding_whitespace() -> Result<()> {
        let temp = TempDir::new()?;
        let root = temp.path().join("root");
        write_skill(
            &root,
            "body-skill",
            "---\nname: body-skill\ndescription: desc\n---\n\n  Line one\n\n  Line two  \n\n",
        )?;

        let catalog = SkillCatalog::load(&settings_for(vec![root]), temp.path());
        let skill = catalog
            .get("body-skill")
            .ok_or_else(|| anyhow!("missing skill"))?;
        assert_eq!(skill.body, "Line one\n\n  Line two");
        Ok(())
    }

    #[test]
    fn disabled_skills_do_not_scan_roots() -> Result<()> {
        let temp = TempDir::new()?;
        let root = temp.path().join("root");
        write_skill(&root, "demo", "---\nname: demo\n---\nBody")?;

        let settings = SkillsSettings::builder()
            .enabled(false)
            .paths(vec![root])
            .build();
        let catalog = SkillCatalog::load(&settings, temp.path());
        assert!(catalog.is_empty());
        assert_eq!(catalog.warnings().len(), 0);
        Ok(())
    }

    #[test]
    fn relative_root_resolves_from_cwd() -> Result<()> {
        let temp = TempDir::new()?;
        write_skill(
            &temp.path().join("skills"),
            "local",
            "---\nname: local\n---\nBody",
        )?;

        let catalog = SkillCatalog::load(&settings_for(vec![PathBuf::from("skills")]), temp.path());
        let skill = catalog
            .get("local")
            .ok_or_else(|| anyhow!("missing skill"))?;
        assert!(skill.path.is_absolute());
        Ok(())
    }

    #[test]
    fn non_utf8_file_is_skipped_with_warning() -> Result<()> {
        let temp = TempDir::new()?;
        let root = temp.path().to_path_buf();
        let dir = root.join("binary");
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("SKILL.md"), [0xff, 0xfe])?;

        let catalog = SkillCatalog::load(&settings_for(vec![root]), temp.path());
        assert!(catalog.is_empty());
        assert_eq!(catalog.warnings().len(), 1);
        assert!(catalog.warnings()[0].contains("UTF-8"));
        Ok(())
    }
}
