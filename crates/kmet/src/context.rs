//! Three-zone context assembly for `FreeHand`:
//! - `[Stable prefix]`: system prompt, global and project `AGENTS.md`, and tool definitions
//!   (built once per session for prompt caching).
//! - `[Editable context]`: conversation history stored in `$FREEHAND_TRANSCRIPT`.
//! - `[Recent context]`: latest messages and tool results kept outside the editable file.

use std::{
    collections::HashSet,
    env,
    ffi::OsStr,
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use chrono::{DateTime, Utc};

use ante_llm::types::{
    CacheTtl, ChatRequest, ContentPart, Message, ModelSpec, Role, ToolDefinition,
    normalize_tool_schema,
};
use anyhow::{Context as _, Result, bail, ensure};
use serde_json::json;

use crate::settings::{
    ContextSettings, DEFAULT_BASH_DESCRIPTION, DEFAULT_SYSTEM_PROMPT, GlobalAgentsSettings,
    ProjectAgentsSettings, SystemPromptSettings, ToolDefinitionSettings, ToolsSettings,
};
use crate::skills::SkillCatalog;

/// Default built-in Bash tool name.
pub const BASH_TOOL_NAME: &str = "Bash";

/// Source metadata for one text block included in the stable prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefixSource {
    /// File path or inline/default source label.
    pub source: String,
    /// Whitespace-separated word count of this block.
    pub words: usize,
}

/// Structured summary of how a [`StablePrefix`] was constructed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefixSummary {
    pub cwd: PathBuf,
    pub system_prompt: Vec<PrefixSource>,
    pub global_agents: Vec<PrefixSource>,
    pub project_agents: Vec<PrefixSource>,
    pub skills: usize,
    pub tools: Vec<String>,
    pub mcp_servers: Vec<String>,
    pub environment: Option<EnvironmentInfo>,
}

impl PrefixSummary {
    /// Format a readable multi-line summary for display when a new session starts.
    #[must_use]
    pub fn format_message(&self) -> String {
        let mut out = String::from("Context prefix");
        let _ = write!(
            out,
            "
  Directory: {}",
            self.cwd.display()
        );

        format_source_section(&mut out, "System prompt", &self.system_prompt);
        format_source_section(&mut out, "Global AGENTS.md", &self.global_agents);
        format_source_section(&mut out, "Project AGENTS.md", &self.project_agents);
        if self.skills > 0 {
            let _ = write!(out, "\n  Skills: {}", self.skills);
        }

        let tools: Vec<&str> = self
            .tools
            .iter()
            .map(String::as_str)
            .filter(|name| !name.starts_with("mcp__"))
            .collect();
        if tools.is_empty() {
            out.push_str(
                "
  Tools: none",
            );
        } else {
            let _ = write!(
                out,
                "
  Tools: {}",
                tools.join(", ")
            );
        }
        if !self.mcp_servers.is_empty() {
            let _ = write!(
                out,
                "
  MCP: {}",
                self.mcp_servers.join(", ")
            );
        }
        if let Some(environment) = &self.environment {
            environment.format_summary(&mut out);
        }
        out
    }
}

/// Deterministic environment information captured for the stable prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvironmentInfo {
    pub os: String,
    pub arch: String,
    pub shell: Option<String>,
    pub cwd: PathBuf,
    pub git_root: Option<PathBuf>,
    pub nix_available: bool,
    pub in_nix_shell: bool,
    pub flake_nix: Option<PathBuf>,
    pub session_time: String,
    pub transcript_path: PathBuf,
    pub outputs_path: PathBuf,
    pub offload_enabled: bool,
    pub skills: usize,
    pub tools: Vec<String>,
}

const CLI_TOOLS: &[&str] = &[
    "rg", "fd", "ast-grep", "sg", "rtk", "jq", "jaq", "sd", "git", "just",
];

impl EnvironmentInfo {
    fn system_block(&self) -> String {
        let mut out = String::from("# Environment\n");
        let _ = write!(out, "\n- OS: {}\n- Architecture: {}", self.os, self.arch);
        let _ = write!(
            out,
            "\n- Shell: {}",
            self.shell.as_deref().unwrap_or("none")
        );
        let _ = write!(out, "\n- Working directory: {}", self.cwd.display());
        let _ = write!(
            out,
            "\n- Git root: {}",
            self.git_root
                .as_ref()
                .map_or_else(|| "none".to_string(), |path| path.display().to_string())
        );
        let _ = write!(
            out,
            "\n- Nix: {}",
            if self.nix_available {
                "available"
            } else {
                "not found"
            }
        );
        let _ = write!(
            out,
            "\n- Nix shell: {}",
            if self.in_nix_shell { "yes" } else { "no" }
        );
        let _ = write!(
            out,
            "\n- flake.nix: {}",
            self.flake_nix
                .as_ref()
                .map_or_else(|| "none".to_string(), |path| path.display().to_string())
        );
        let _ = write!(out, "\n- Session time: {}", self.session_time);
        let _ = write!(
            out,
            "\n- Editable transcript: {} ($FREEHAND_TRANSCRIPT)",
            self.transcript_path.display()
        );
        if self.offload_enabled {
            let _ = write!(
                out,
                "\n- Tool outputs: {} ($FREEHAND_OUTPUTS)",
                self.outputs_path.display()
            );
        }
        let _ = write!(out, "\n- Loaded skills: {}", self.skills);
        if self.tools.is_empty() {
            out.push_str("\n- Available CLI tools: none\n");
        } else {
            out.push_str("\n- Available CLI tools:");
            for tool in &self.tools {
                let hint = tool_hint(tool);
                if let Some(hint) = hint {
                    let _ = write!(out, "\n  - `{tool}`: {hint}");
                } else {
                    let _ = write!(out, "\n  - `{tool}`");
                }
            }
            out.push('\n');
        }
        out
    }

    fn format_summary(&self, out: &mut String) {
        let _ = write!(out, "\n  Environment:\n    OS: {} ({})", self.os, self.arch);
        let _ = write!(
            out,
            "\n    Shell: {}",
            self.shell.as_deref().unwrap_or("none")
        );
        let _ = write!(
            out,
            "\n    Git root: {}",
            self.git_root
                .as_ref()
                .map_or_else(|| "none".to_string(), |path| path.display().to_string())
        );
        let nix = match (self.nix_available, self.in_nix_shell) {
            (true, true) => "available (in dev shell)",
            (true, false) => "available",
            (false, true) => "not found (in dev shell)",
            (false, false) => "not found",
        };
        let _ = write!(out, "\n    Nix: {nix}");
        let _ = write!(
            out,
            "\n    flake.nix: {}",
            self.flake_nix
                .as_ref()
                .map_or_else(|| "none".to_string(), |path| path.display().to_string())
        );
        let _ = write!(out, "\n    Session time: {}", self.session_time);
        let _ = write!(
            out,
            "\n    Editable transcript: {}",
            self.transcript_path.display()
        );
        if self.offload_enabled {
            let _ = write!(out, "\n    Tool outputs: {}", self.outputs_path.display());
        }
        let _ = write!(out, "\n    Loaded skills: {}", self.skills);
        let tools = if self.tools.is_empty() {
            "none".to_string()
        } else {
            self.tools.join(", ")
        };
        let _ = write!(out, "\n    CLI tools: {tools}");
    }
}

fn tool_hint(name: &str) -> Option<&'static str> {
    match name {
        "rg" => Some("fast text search"),
        "fd" => Some("fast file discovery"),
        "ast-grep" | "sg" => Some("structural code search and edit"),
        "rtk" => Some("trim long command output"),
        "jq" | "jaq" => Some("JSON processing"),
        "sd" => Some("simple text replacement"),
        "git" => Some("version control"),
        "just" => Some("task runner"),
        _ => None,
    }
}

struct EnvironmentGatherInputs<'a> {
    cwd: &'a Path,
    transcript_path: &'a Path,
    offload_enabled: bool,
    skills: usize,
    shell: Option<&'a str>,
    path: Option<&'a OsStr>,
    in_nix_shell: bool,
    now: DateTime<Utc>,
}

fn gather_environment(inputs: &EnvironmentGatherInputs<'_>) -> EnvironmentInfo {
    let git_root = git_root(inputs.cwd);
    let flake_nix = if inputs.cwd.join("flake.nix").is_file() {
        Some(inputs.cwd.join("flake.nix"))
    } else {
        git_root
            .as_ref()
            .map(|root| root.join("flake.nix"))
            .filter(|path| path.is_file())
    };
    let tools = CLI_TOOLS
        .iter()
        .copied()
        .filter(|name| find_on_path(name, inputs.path))
        .map(ToOwned::to_owned)
        .collect();
    EnvironmentInfo {
        os: env::consts::OS.to_string(),
        arch: env::consts::ARCH.to_string(),
        shell: inputs
            .shell
            .map(str::trim)
            .filter(|shell| !shell.is_empty())
            .map(ToOwned::to_owned),
        cwd: inputs.cwd.to_path_buf(),
        git_root,
        nix_available: find_on_path("nix", inputs.path),
        in_nix_shell: inputs.in_nix_shell,
        flake_nix,
        session_time: inputs.now.format("%Y-%m-%d %H:%M:%S UTC").to_string(),
        transcript_path: inputs.transcript_path.to_path_buf(),
        outputs_path: outputs_dir_for_transcript(inputs.transcript_path),
        offload_enabled: inputs.offload_enabled,
        skills: inputs.skills,
        tools,
    }
}

fn outputs_dir_for_transcript(transcript_path: &Path) -> PathBuf {
    transcript_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("outputs")
}

fn find_on_path(name: &str, path: Option<&OsStr>) -> bool {
    let Some(path) = path else {
        return false;
    };
    env::split_paths(path).any(|dir| {
        is_executable(&dir.join(name))
            || (cfg!(windows) && is_executable(&dir.join(format!("{name}.exe"))))
    })
}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn git_root(cwd: &Path) -> Option<PathBuf> {
    let mut current = Some(cwd);
    while let Some(dir) = current {
        if dir.join(".git").exists() {
            return Some(dir.to_path_buf());
        }
        current = dir.parent();
    }
    None
}

/// Immutable session prefix shared across every model call in a session.
#[derive(Debug, Clone)]
pub struct StablePrefix {
    /// Ordered system prompt blocks (system prompt, global and project `AGENTS.md`).
    pub system_blocks: Vec<Arc<str>>,
    /// Deterministic tool definitions offered to the model.
    pub tools: Vec<ToolDefinition>,
    /// Prompt-cache lifetime applied to the stable prefix.
    pub cache_ttl: Option<CacheTtl>,
    /// Summary of sources and tools used to construct this prefix.
    pub summary: PrefixSummary,
}

/// Inputs used to assemble a [`StablePrefix`].
pub struct PrefixInputs<'a> {
    pub cwd: &'a Path,
    pub transcript_path: &'a Path,
    pub fallback_system_prompt: &'a str,
    pub context: &'a ContextSettings,
    pub skills: &'a SkillCatalog,
}

impl StablePrefix {
    /// Build a deterministic stable prefix from configuration and workspace files.
    pub fn build(inputs: &PrefixInputs<'_>) -> Result<Self> {
        Self::build_with_extra_tools(inputs, &[])
    }

    /// Build a stable prefix with extra tools such as discovered MCP tools.
    pub fn build_with_extra_tools(
        inputs: &PrefixInputs<'_>,
        extra_tools: &[ToolDefinition],
    ) -> Result<Self> {
        Self::build_with_mcp_tools(inputs, extra_tools, &[])
    }

    /// Build a stable prefix with extra tools and the enabled MCP server names for the summary.
    pub fn build_with_mcp_tools(
        inputs: &PrefixInputs<'_>,
        extra_tools: &[ToolDefinition],
        mcp_servers: &[String],
    ) -> Result<Self> {
        let cache_ttl = parse_cache_ttl(&inputs.context.cache_ttl)?;
        let mut tools = build_tools(&inputs.context.tools, inputs.cwd)?;
        for tool in extra_tools {
            let mut tool = tool.clone();
            ensure!(!tool.name.trim().is_empty(), "tool name must not be empty");
            ensure!(
                !tools.iter().any(|existing| existing.name == tool.name),
                "Duplicate tool definition '{}'",
                tool.name
            );
            tool.input_schema = normalize_tool_schema(&tool.input_schema);
            tools.push(tool);
        }

        let mut system_blocks = Vec::new();
        let (system_prompt, system_prompt_sources) = build_system_prompt(
            &inputs.context.system_prompt,
            inputs.fallback_system_prompt,
            inputs.cwd,
            inputs.transcript_path,
            inputs.context.recent_messages,
            inputs.context.offload_output_bytes,
        )?;
        if !system_prompt.is_empty() {
            system_blocks.push(Arc::from(system_prompt));
        }

        let mut seen_files = HashSet::new();
        let mut global_agents = Vec::new();
        for (path, content) in load_global_agents(&inputs.context.global_agents, &mut seen_files)? {
            global_agents.push(PrefixSource {
                source: path.display().to_string(),
                words: count_words(&content),
            });
            system_blocks.push(Arc::from(format!(
                "# Global AGENTS.md ({})\n\n{content}",
                path.display()
            )));
        }

        let mut project_agents = Vec::new();
        for (path, content) in
            load_project_agents(&inputs.context.project_agents, inputs.cwd, &mut seen_files)?
        {
            project_agents.push(PrefixSource {
                source: path.display().to_string(),
                words: count_words(&content),
            });
            let label = display_relative(inputs.cwd, &path);
            system_blocks.push(Arc::from(format!(
                "# Project AGENTS.md ({label})\n\n{content}"
            )));
        }

        if !inputs.skills.is_empty() {
            let mut block = String::from(
                "# Skills\n\nRead a skill's SKILL.md with Bash when you need its full instructions.",
            );
            for skill in inputs.skills.skills() {
                let _ = write!(
                    block,
                    "\n- `{}`: {} (file: {})",
                    skill.name,
                    skill.description,
                    skill.path.display()
                );
            }
            system_blocks.push(Arc::from(block));
        }

        let environment = if inputs.context.environment.enabled {
            let shell = env::var("SHELL").ok().filter(|value| !value.is_empty());
            let path = env::var_os("PATH");
            let in_nix_shell = env::var_os("IN_NIX_SHELL").is_some_and(|value| !value.is_empty());
            let environment = gather_environment(&EnvironmentGatherInputs {
                cwd: inputs.cwd,
                transcript_path: inputs.transcript_path,
                offload_enabled: inputs.context.offload_output_bytes > 0,
                skills: inputs.skills.len(),
                shell: shell.as_deref(),
                path: path.as_deref(),
                in_nix_shell,
                now: Utc::now(),
            });
            system_blocks.push(Arc::from(environment.system_block()));
            Some(environment)
        } else {
            None
        };

        let summary = PrefixSummary {
            cwd: inputs.cwd.to_path_buf(),
            system_prompt: system_prompt_sources,
            global_agents,
            project_agents,
            skills: inputs.skills.len(),
            tools: tools.iter().map(|tool| tool.name.clone()).collect(),
            mcp_servers: mcp_servers.to_vec(),
            environment,
        };

        Ok(Self {
            system_blocks,
            tools,
            cache_ttl,
            summary,
        })
    }

    /// Build a base [`ChatRequest`] containing the stable prefix for `model`.
    #[must_use]
    pub fn base_request(&self, model: &ModelSpec) -> ChatRequest {
        let mut request = ChatRequest::for_model(model).with_tools(self.tools.clone());
        for block in &self.system_blocks {
            request = request.with_system(Arc::clone(block));
        }
        request.cache_ttl = self.cache_ttl;
        request
    }
}

/// Split `messages` into `[Editable context]` and `[Recent context]`.
///
/// Meter notes do not count toward the recent message limit.
/// The boundary never separates a tool-call message from its following tool-result message.
#[must_use]
pub fn split_editable_and_recent(
    messages: &[Message],
    recent_messages: usize,
) -> (&[Message], &[Message]) {
    if recent_messages == 0 || messages.is_empty() {
        return (messages, &[]);
    }
    let mut split = messages
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, message)| message.role != Role::System)
        .nth(recent_messages - 1)
        .map_or(0, |(index, _)| index);
    while split > 0 && has_tool_result(&messages[split]) {
        split -= 1;
    }
    messages.split_at(split)
}

/// Assemble a full request from `[Stable prefix]`, `[Editable context]`, and `[Recent context]`.
#[must_use]
pub fn assemble_request(
    prefix: &StablePrefix,
    model: &ModelSpec,
    editable: &[Message],
    recent: &[Message],
) -> ChatRequest {
    editable
        .iter()
        .chain(recent.iter())
        .cloned()
        .fold(prefix.base_request(model), ChatRequest::with_message)
}

fn has_tool_result(message: &Message) -> bool {
    message
        .content
        .parts()
        .iter()
        .any(|part| matches!(part, ContentPart::ToolResult(_)))
}

/// Parse `context.cache_ttl` into an `ante_llm` cache lifetime.
pub fn parse_cache_ttl(raw: &str) -> Result<Option<CacheTtl>> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "short" => Ok(Some(CacheTtl::Short)),
        "long" => Ok(Some(CacheTtl::Long)),
        "off" | "none" | "" => Ok(None),
        other => bail!("invalid context.cache_ttl '{other}': choose short, long, or off"),
    }
}

fn build_system_prompt(
    config: &SystemPromptSettings,
    fallback: &str,
    cwd: &Path,
    transcript_path: &Path,
    recent_messages: usize,
    offload_output_bytes: usize,
) -> Result<(String, Vec<PrefixSource>)> {
    let (base, base_source) = if let Some(path) = &config.file {
        let resolved = resolve_path(cwd, path);
        let content = read_required_text(&resolved, "system prompt file")?;
        (content, resolved.display().to_string())
    } else if let Some(text) = &config.text {
        (
            text.trim().to_string(),
            "inline (context.system_prompt.text)".to_string(),
        )
    } else {
        let trimmed = fallback.trim().to_string();
        let label = if trimmed == DEFAULT_SYSTEM_PROMPT.trim() {
            "default (built-in)".to_string()
        } else {
            "inline (system_prompt)".to_string()
        };
        (trimmed, label)
    };

    let mut sections = Vec::new();
    let mut sources = Vec::new();
    if !base.is_empty() {
        sources.push(PrefixSource {
            source: base_source,
            words: count_words(&base),
        });
        sections.push(base);
    }
    if let Some(extra) = config
        .append
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        sources.push(PrefixSource {
            source: "inline (context.system_prompt.append)".to_string(),
            words: count_words(extra),
        });
        sections.push(extra.to_string());
    }
    for path in &config.append_files {
        let resolved = resolve_path(cwd, path);
        let content = read_required_text(&resolved, "system prompt append file")?;
        if !content.is_empty() {
            sources.push(PrefixSource {
                source: resolved.display().to_string(),
                words: count_words(&content),
            });
            sections.push(content);
        }
    }
    sections.push(transcript_contract(
        transcript_path,
        recent_messages,
        offload_output_bytes,
    ));
    sections.push("After each model turn, I add a separate [harness] note. It reports provider-measured context for the last request and an approximate estimate for the next request. The estimate can be wrong. If it warns that context is near the limit, decide whether to shorten the editable transcript before the next request. I do not shorten it automatically.".to_string());
    Ok((sections.join("\n\n"), sources))
}

fn transcript_contract(
    transcript_path: &Path,
    recent_messages: usize,
    offload_output_bytes: usize,
) -> String {
    let outputs = outputs_dir_for_transcript(transcript_path);
    let outputs_note = if offload_output_bytes > 0 {
        format!(
            " Tool output over {offload_output_bytes} bytes is saved under {} (Bash exposes this directory as $FREEHAND_OUTPUTS); each offloaded result gives the exact file path and a short preview. Use standard Bash tools such as rg, sed, head, or tail to read slices of the file.",
            outputs.display()
        )
    } else {
        String::new()
    };
    if recent_messages == 0 {
        format!(
            "Your editable conversation is a JSON array in {}. Bash exposes its path as $FREEHAND_TRANSCRIPT. You are responsible for keeping the conversation within the model context window. After each model response I add a [harness] note with context usage and the model limit. If the harness warns that context is near the limit, decide whether to use Bash to replace the file with a shorter valid JSON array before the next request. Keep needed work and tool calls paired with their results. After Bash finishes, I reload the file and append this step before the next model call.{outputs_note}",
            transcript_path.display()
        )
    } else {
        format!(
            "Your editable conversation history is a JSON array in {}. Bash exposes its path as $FREEHAND_TRANSCRIPT. The latest {recent_messages} messages and their tool results stay in recent context outside the file so they are never lost during edits. You are responsible for keeping the conversation within the model context window. After each model response I add a [harness] note with context usage and the model limit. If the harness warns that context is near the limit, decide whether to use Bash to replace the file with a shorter valid JSON array before the next request. Keep needed work, the latest messages, and tool calls paired with their results. After Bash finishes, I reload the editable file and append recent context and this step before the next model call.{outputs_note}",
            transcript_path.display()
        )
    }
}

fn load_global_agents(
    config: &GlobalAgentsSettings,
    seen: &mut HashSet<PathBuf>,
) -> Result<Vec<(PathBuf, String)>> {
    if !config.enabled {
        return Ok(Vec::new());
    }
    let mut loaded = Vec::new();
    if config.paths.is_empty() {
        for candidate in default_global_agents_paths() {
            if let Some(entry) = read_optional_unique(&candidate, seen)? {
                loaded.push(entry);
            }
        }
    } else {
        for raw in &config.paths {
            let resolved = expand_tilde(raw);
            let content = read_required_text(&resolved, "global AGENTS.md")?;
            let canonical = canonical_or_self(&resolved);
            if seen.insert(canonical) && !content.is_empty() {
                loaded.push((resolved, content));
            }
        }
    }
    Ok(loaded)
}

fn default_global_agents_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(xdg) = env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        paths.push(PathBuf::from(xdg).join("kmet").join("AGENTS.md"));
    } else if let Some(home) = home_dir() {
        paths.push(home.join(".config").join("kmet").join("AGENTS.md"));
    }
    if let Some(home) = home_dir() {
        paths.push(home.join(".agents").join("AGENTS.md"));
        paths.push(home.join("AGENTS.md"));
    }
    paths
}

fn load_project_agents(
    config: &ProjectAgentsSettings,
    cwd: &Path,
    seen: &mut HashSet<PathBuf>,
) -> Result<Vec<(PathBuf, String)>> {
    if !config.enabled {
        return Ok(Vec::new());
    }
    let mut loaded = Vec::new();
    if !config.paths.is_empty() {
        for raw in &config.paths {
            let resolved = resolve_path(cwd, raw);
            let content = read_required_text(&resolved, "project AGENTS.md")?;
            let canonical = canonical_or_self(&resolved);
            if seen.insert(canonical) && !content.is_empty() {
                loaded.push((resolved, content));
            }
        }
        return Ok(loaded);
    }

    let dirs = if config.walk_ancestors {
        project_search_dirs(cwd)
    } else {
        vec![cwd.to_path_buf()]
    };
    for dir in dirs {
        for name in &config.filenames {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                continue;
            }
            let candidate = dir.join(trimmed);
            if let Some(entry) = read_optional_unique(&candidate, seen)? {
                loaded.push(entry);
            }
        }
    }
    Ok(loaded)
}

pub(crate) fn project_search_dirs(cwd: &Path) -> Vec<PathBuf> {
    let Some(root) = git_root(cwd) else {
        return vec![cwd.to_path_buf()];
    };
    let mut chain = Vec::new();
    let mut current = Some(cwd);
    while let Some(dir) = current {
        chain.push(dir.to_path_buf());
        if dir == root {
            break;
        }
        current = dir.parent();
    }
    chain.reverse();
    chain
}

fn count_words(text: &str) -> usize {
    text.split_whitespace().count()
}

fn format_words(words: usize) -> String {
    if words == 1 {
        "1 word".to_string()
    } else {
        format!("{words} words")
    }
}

fn format_source_section(out: &mut String, title: &str, items: &[PrefixSource]) {
    match items {
        [] => {
            let _ = write!(out, "\n  {title}: none");
        }
        [single] => {
            let _ = write!(
                out,
                "\n  {title}: {} ({})",
                single.source,
                format_words(single.words)
            );
        }
        many => {
            let _ = write!(out, "\n  {title}:");
            for item in many {
                let _ = write!(
                    out,
                    "\n    - {} ({})",
                    item.source,
                    format_words(item.words)
                );
            }
        }
    }
}

fn build_tools(config: &ToolsSettings, cwd: &Path) -> Result<Vec<ToolDefinition>> {
    let mut tools = Vec::new();
    if config.include_bash {
        let description = config
            .bash_description
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_BASH_DESCRIPTION)
            .to_string();
        let schema_value = match config.bash_schema.as_deref().map(str::trim) {
            Some(raw) if !raw.is_empty() => {
                serde_json::from_str(raw).context("parse context.tools.bash_schema as JSON")?
            }
            _ => json!({
                "type": "object",
                "properties": { "command": { "type": "string" } },
                "required": ["command"]
            }),
        };
        upsert_tool(
            &mut tools,
            ToolDefinition {
                name: BASH_TOOL_NAME.to_string(),
                description: Some(description),
                input_schema: normalize_tool_schema(&schema_value),
            },
        )?;
    }

    for raw in &config.files {
        let resolved = resolve_path(cwd, raw);
        let text = read_required_text(&resolved, "tool definitions file")?;
        let parsed = parse_tool_file(&text, &resolved)?;
        for mut tool in parsed {
            tool.input_schema = normalize_tool_schema(&tool.input_schema);
            upsert_tool(&mut tools, tool)?;
        }
    }

    for entry in &config.definitions {
        let tool = parse_inline_tool(entry)?;
        upsert_tool(&mut tools, tool)?;
    }

    Ok(tools)
}

fn parse_tool_file(text: &str, path: &Path) -> Result<Vec<ToolDefinition>> {
    let value: serde_json::Value = serde_json::from_str(text)
        .with_context(|| format!("parse tool definitions file {}", path.display()))?;
    if value.is_array() {
        serde_json::from_value(value)
            .with_context(|| format!("decode tool definitions array from {}", path.display()))
    } else {
        let single: ToolDefinition = serde_json::from_value(value)
            .with_context(|| format!("decode tool definition from {}", path.display()))?;
        Ok(vec![single])
    }
}

fn parse_inline_tool(entry: &ToolDefinitionSettings) -> Result<ToolDefinition> {
    let name = entry.name.trim();
    ensure!(
        !name.is_empty(),
        "context.tools.definitions entry requires a non-empty name"
    );
    let schema: serde_json::Value = serde_json::from_str(&entry.input_schema)
        .with_context(|| format!("parse input_schema for tool '{name}'"))?;
    Ok(ToolDefinition {
        name: name.to_string(),
        description: entry
            .description
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
        input_schema: normalize_tool_schema(&schema),
    })
}

fn upsert_tool(tools: &mut Vec<ToolDefinition>, tool: ToolDefinition) -> Result<()> {
    ensure!(!tool.name.trim().is_empty(), "tool name must not be empty");
    ensure!(
        tool.name == BASH_TOOL_NAME,
        "Unsupported tool definition '{}': Kmet supports only the Bash tool",
        tool.name
    );
    if let Some(existing) = tools.iter_mut().find(|item| item.name == tool.name) {
        *existing = tool;
    } else {
        tools.push(tool);
    }
    Ok(())
}

fn read_optional_unique(
    path: &Path,
    seen: &mut HashSet<PathBuf>,
) -> Result<Option<(PathBuf, String)>> {
    if !path.is_file() {
        return Ok(None);
    }
    let canonical = canonical_or_self(path);
    if !seen.insert(canonical) {
        return Ok(None);
    }
    let raw = fs::read_to_string(path)
        .with_context(|| format!("read instruction file {}", path.display()))?;
    let trimmed = raw.trim().to_string();
    if trimmed.is_empty() {
        return Ok(None);
    }
    Ok(Some((path.to_path_buf(), trimmed)))
}

fn read_required_text(path: &Path, label: &str) -> Result<String> {
    let raw =
        fs::read_to_string(path).with_context(|| format!("read {label} at {}", path.display()))?;
    Ok(raw.trim().to_string())
}

fn canonical_or_self(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

pub(crate) fn resolve_path(cwd: &Path, path: &Path) -> PathBuf {
    let expanded = expand_tilde(path);
    if expanded.is_absolute() {
        expanded
    } else {
        cwd.join(expanded)
    }
}

fn expand_tilde(path: &Path) -> PathBuf {
    let Some(raw) = path.to_str() else {
        return path.to_path_buf();
    };
    if raw == "~" {
        return home_dir().unwrap_or_else(|| path.to_path_buf());
    }
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = home_dir()
    {
        return home.join(rest);
    }
    path.to_path_buf()
}

fn home_dir() -> Option<PathBuf> {
    env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn display_relative(cwd: &Path, path: &Path) -> String {
    path.strip_prefix(cwd).map_or_else(
        |_| path.display().to_string(),
        |rel| rel.display().to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ante_llm::types::{Content, Role, ToolResult, ToolUse};
    use tempfile::TempDir;

    use crate::settings::EnvironmentSettings;
    use crate::skills::Skill;

    #[test]
    fn stable_prefix_orders_system_agents_and_tools() -> Result<()> {
        let dir = TempDir::new()?;
        let root = dir.path();
        fs::create_dir(root.join(".git"))?;
        let sub = root.join("sub");
        fs::create_dir(&sub)?;
        let global_file = root.join("global-agents.md");
        fs::write(&global_file, "Global rule")?;
        fs::write(root.join("AGENTS.md"), "Root project rule")?;
        fs::write(sub.join("AGENTS.md"), "Subdir project rule")?;
        let tool_file = root.join("tools.json");
        fs::write(
            &tool_file,
            r#"[{"name":"Bash","description":"File Bash","input_schema":{"type":"object"}}]"#,
        )?;

        let context = ContextSettings::builder()
            .cache_ttl("long")
            .global_agents(
                GlobalAgentsSettings::builder()
                    .paths(vec![global_file])
                    .build(),
            )
            .tools(
                ToolsSettings::builder()
                    .bash_description("Custom Bash")
                    .files(vec![tool_file])
                    .definitions(vec![
                        ToolDefinitionSettings::builder()
                            .name("Bash")
                            .description("Inline Bash")
                            .input_schema(
                                r#"{"type":"object","properties":{"path":{"type":"string"}}}"#,
                            )
                            .build(),
                    ])
                    .build(),
            )
            .build();

        let prefix = StablePrefix::build(&PrefixInputs {
            cwd: &sub,
            transcript_path: Path::new("/tmp/transcript.json"),
            fallback_system_prompt: "Base system prompt",
            context: &context,
            skills: &SkillCatalog::default(),
        })?;

        assert_eq!(prefix.cache_ttl, Some(CacheTtl::Long));
        assert_eq!(prefix.system_blocks.len(), 5);
        assert!(prefix.system_blocks[0].contains("Base system prompt"));
        assert!(prefix.system_blocks[0].contains("$FREEHAND_TRANSCRIPT"));
        assert!(prefix.system_blocks[1].contains("# Global AGENTS.md"));
        assert!(prefix.system_blocks[1].contains("Global rule"));
        assert!(prefix.system_blocks[2].contains("# Project AGENTS.md"));
        assert!(prefix.system_blocks[2].contains("Root project rule"));
        assert!(prefix.system_blocks[3].contains("Subdir project rule"));
        assert!(prefix.system_blocks[4].starts_with("# Environment"));

        let tool_names: Vec<&str> = prefix.tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(tool_names, vec!["Bash"]);
        assert_eq!(prefix.tools[0].description.as_deref(), Some("Inline Bash"));
        Ok(())
    }

    #[test]
    fn rejects_non_bash_tool_definitions() -> Result<()> {
        let dir = TempDir::new()?;
        let root = dir.path();
        let tool_file = root.join("tools.json");
        fs::write(
            &tool_file,
            r#"[{"name":"Read","description":"Read file","input_schema":{"type":"object"}}]"#,
        )?;
        let context = ContextSettings::builder()
            .global_agents(GlobalAgentsSettings::builder().enabled(false).build())
            .project_agents(ProjectAgentsSettings::builder().enabled(false).build())
            .tools(ToolsSettings::builder().files(vec![tool_file]).build())
            .build();
        let error = StablePrefix::build(&PrefixInputs {
            cwd: root,
            transcript_path: Path::new("/tmp/transcript.json"),
            fallback_system_prompt: "Base",
            context: &context,
            skills: &SkillCatalog::default(),
        })
        .err()
        .context("unsupported tool file should fail")?;
        assert!(
            error
                .to_string()
                .contains("Unsupported tool definition 'Read'")
        );

        let context = ContextSettings::builder()
            .global_agents(GlobalAgentsSettings::builder().enabled(false).build())
            .project_agents(ProjectAgentsSettings::builder().enabled(false).build())
            .tools(
                ToolsSettings::builder()
                    .definitions(vec![
                        ToolDefinitionSettings::builder().name("Write").build(),
                    ])
                    .build(),
            )
            .build();
        let error = StablePrefix::build(&PrefixInputs {
            cwd: root,
            transcript_path: Path::new("/tmp/transcript.json"),
            fallback_system_prompt: "Base",
            context: &context,
            skills: &SkillCatalog::default(),
        })
        .err()
        .context("unsupported inline tool should fail")?;
        assert!(
            error
                .to_string()
                .contains("Unsupported tool definition 'Write'")
        );
        Ok(())
    }

    #[test]
    fn stable_prefix_includes_extra_tools_with_normalized_schema() -> Result<()> {
        let context = ContextSettings::builder()
            .global_agents(GlobalAgentsSettings::builder().enabled(false).build())
            .project_agents(ProjectAgentsSettings::builder().enabled(false).build())
            .build();
        let extra = ToolDefinition {
            name: "mcp__fake__echo".into(),
            description: Some("Echo text".into()),
            input_schema: json!({
                "type": "object",
                "properties": {"text": {"type": "string"}},
                "required": ["text"]
            }),
        };
        let prefix = StablePrefix::build_with_mcp_tools(
            &PrefixInputs {
                cwd: Path::new("."),
                transcript_path: Path::new("/tmp/transcript.json"),
                fallback_system_prompt: "Base",
                context: &context,
                skills: &SkillCatalog::default(),
            },
            std::slice::from_ref(&extra),
            &["fake".into()],
        )?;
        let names: Vec<&str> = prefix.tools.iter().map(|tool| tool.name.as_str()).collect();
        assert_eq!(names, vec!["Bash", "mcp__fake__echo"]);
        assert_eq!(prefix.summary.tools, names);
        assert_eq!(prefix.summary.mcp_servers, vec!["fake"]);
        assert_eq!(
            prefix.tools[1].input_schema["properties"]["text"]["type"],
            "string"
        );
        let summary = prefix.summary.format_message();
        assert!(summary.contains("Tools: Bash\n  MCP: fake"));
        assert!(!summary.contains("mcp__fake__echo"));
        Ok(())
    }

    #[test]
    fn system_prompt_file_and_appends_override_fallback() -> Result<()> {
        let dir = TempDir::new()?;
        let base_file = dir.path().join("sys.md");
        let extra_file = dir.path().join("extra.md");
        fs::write(&base_file, "From file")?;
        fs::write(&extra_file, "Appended from file")?;

        let mut context = ContextSettings::default();
        context.global_agents.enabled = false;
        context.project_agents.enabled = false;
        context.system_prompt.file = Some(base_file);
        context.system_prompt.append = Some("Appended inline".into());
        context.system_prompt.append_files = vec![extra_file];

        let prefix = StablePrefix::build(&PrefixInputs {
            cwd: dir.path(),
            transcript_path: Path::new("/tmp/t.json"),
            fallback_system_prompt: "Fallback",
            context: &context,
            skills: &SkillCatalog::default(),
        })?;

        assert_eq!(prefix.system_blocks.len(), 2);
        let text = prefix.system_blocks[0].as_ref();
        assert!(text.contains("From file"));
        assert!(text.contains("Appended inline"));
        assert!(text.contains("Appended from file"));
        assert!(!text.contains("Fallback"));
        Ok(())
    }

    #[test]
    fn split_editable_and_recent_never_breaks_tool_pairs() {
        let messages = vec![
            Message::user_text("task".into()),
            Message::new(
                Role::Model,
                Content::Parts(vec![ContentPart::ToolUse(ToolUse::new(
                    "c1",
                    "Bash",
                    json!({"command": "echo hi"}),
                ))]),
            ),
            Message::user(Content::Parts(vec![ContentPart::ToolResult(
                ToolResult::ok("c1".into(), Content::text("hi".into())),
            )])),
            Message::system("[harness] meter".into()),
        ];

        // Requesting 1 recent message pulls the paired tool_use into recent too.
        let (editable, recent) = split_editable_and_recent(&messages, 1);
        assert_eq!(editable.len(), 1);
        assert_eq!(recent.len(), 3);
        assert_eq!(editable[0].content.as_text(), "task");

        // Zero recent keeps all messages editable.
        let (editable_all, recent_none) = split_editable_and_recent(&messages, 0);
        assert_eq!(editable_all.len(), 4);
        assert!(recent_none.is_empty());
    }

    #[test]
    fn parse_cache_ttl_supports_short_long_and_off() -> Result<()> {
        assert_eq!(parse_cache_ttl("short")?, Some(CacheTtl::Short));
        assert_eq!(parse_cache_ttl("long")?, Some(CacheTtl::Long));
        assert_eq!(parse_cache_ttl("off")?, None);
        assert_eq!(parse_cache_ttl("none")?, None);
        assert!(parse_cache_ttl("forever").is_err());
        Ok(())
    }

    #[test]
    fn skills_block_lists_index_without_body_and_summary_counts_skills() -> Result<()> {
        let dir = TempDir::new()?;
        let context = ContextSettings::builder()
            .global_agents(GlobalAgentsSettings::builder().enabled(false).build())
            .project_agents(ProjectAgentsSettings::builder().enabled(false).build())
            .build();
        let catalog = SkillCatalog::new(vec![
            Skill {
                name: "alpha".into(),
                description: "First skill".into(),
                path: PathBuf::from("/skills/alpha/SKILL.md"),
                body: "SECRET BODY TEXT".into(),
            },
            Skill {
                name: "beta".into(),
                description: String::new(),
                path: PathBuf::from("/skills/beta/SKILL.md"),
                body: "Other body".into(),
            },
        ]);

        let prefix = StablePrefix::build(&PrefixInputs {
            cwd: dir.path(),
            transcript_path: Path::new("/tmp/t.json"),
            fallback_system_prompt: "Base",
            context: &context,
            skills: &catalog,
        })?;

        assert_eq!(prefix.system_blocks.len(), 3);
        let block = prefix.system_blocks[1].as_ref();
        assert!(block.starts_with("# Skills"));
        assert!(block.contains("- `alpha`: First skill (file: /skills/alpha/SKILL.md)"));
        assert!(block.contains("- `beta`:  (file: /skills/beta/SKILL.md)"));
        assert!(!block.contains("SECRET BODY TEXT"));
        assert_eq!(prefix.summary.skills, 2);
        let rendered = prefix.summary.format_message();
        assert!(rendered.contains("Skills: 2"));
        Ok(())
    }

    #[test]
    fn empty_skill_catalog_adds_no_block_and_no_summary_line() -> Result<()> {
        let dir = TempDir::new()?;
        let context = ContextSettings::builder()
            .global_agents(GlobalAgentsSettings::builder().enabled(false).build())
            .project_agents(ProjectAgentsSettings::builder().enabled(false).build())
            .build();
        let prefix = StablePrefix::build(&PrefixInputs {
            cwd: dir.path(),
            transcript_path: Path::new("/tmp/t.json"),
            fallback_system_prompt: "Base",
            context: &context,
            skills: &SkillCatalog::default(),
        })?;

        assert_eq!(prefix.system_blocks.len(), 2);
        assert_eq!(prefix.summary.skills, 0);
        assert!(!prefix.summary.format_message().contains("Skills:"));
        Ok(())
    }

    fn write_executable(path: &Path) -> Result<()> {
        fs::write(path, "")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
        }
        Ok(())
    }

    #[test]
    fn environment_block_and_summary_are_included_by_default() -> Result<()> {
        let dir = TempDir::new()?;
        fs::create_dir(dir.path().join(".git"))?;
        let context = ContextSettings::builder()
            .global_agents(GlobalAgentsSettings::builder().enabled(false).build())
            .project_agents(ProjectAgentsSettings::builder().enabled(false).build())
            .build();
        let transcript = dir.path().join("transcript.json");
        let prefix = StablePrefix::build(&PrefixInputs {
            cwd: dir.path(),
            transcript_path: &transcript,
            fallback_system_prompt: "Base",
            context: &context,
            skills: &SkillCatalog::default(),
        })?;

        let environment = prefix
            .summary
            .environment
            .as_ref()
            .context("environment info")?;
        assert_eq!(environment.cwd, dir.path());
        assert_eq!(environment.git_root.as_deref(), Some(dir.path()));
        assert_eq!(environment.transcript_path, transcript);
        let block = prefix.system_blocks.last().context("environment block")?;
        assert!(block.starts_with("# Environment"));
        assert!(block.contains(&format!("- OS: {}", env::consts::OS)));
        assert!(block.contains(&format!("- Architecture: {}", env::consts::ARCH)));
        assert!(block.contains(&format!("- Working directory: {}", dir.path().display())));
        assert!(block.contains(&format!("- Git root: {}", dir.path().display())));
        assert!(block.contains(&format!("- Editable transcript: {}", transcript.display())));
        assert!(block.contains("$FREEHAND_TRANSCRIPT"));
        assert!(block.contains(&format!(
            "- Tool outputs: {} ($FREEHAND_OUTPUTS)",
            dir.path().join("outputs").display()
        )));
        assert!(prefix.system_blocks[0].contains("$FREEHAND_OUTPUTS"));
        assert!(prefix.system_blocks[0].contains(&format!(
            "Tool output over {} bytes is saved",
            context.offload_output_bytes
        )));
        assert_eq!(
            prefix
                .system_blocks
                .iter()
                .filter(|block| block.contains("Use standard Bash tools"))
                .count(),
            1
        );
        assert!(block.contains("- Session time:"));
        assert!(block.contains("- Loaded skills: 0"));
        assert!(block.contains("- Available CLI tools:"));

        let rendered = prefix.summary.format_message();
        assert!(rendered.contains("Environment:"));
        assert!(rendered.contains(&format!("OS: {} ({})", env::consts::OS, env::consts::ARCH)));
        assert!(rendered.contains("Nix:"));
        assert!(rendered.contains("flake.nix:"));
        assert!(rendered.contains(&format!("Editable transcript: {}", transcript.display())));
        assert!(rendered.contains("CLI tools:"));
        Ok(())
    }

    #[test]
    fn prompt_omits_output_offload_note_when_disabled() -> Result<()> {
        let context = ContextSettings::builder()
            .offload_output_bytes(0)
            .offload_preview_bytes(0)
            .global_agents(GlobalAgentsSettings::builder().enabled(false).build())
            .project_agents(ProjectAgentsSettings::builder().enabled(false).build())
            .build();
        let prefix = StablePrefix::build(&PrefixInputs {
            cwd: Path::new("."),
            transcript_path: Path::new("/tmp/transcript.json"),
            fallback_system_prompt: "Base",
            context: &context,
            skills: &SkillCatalog::default(),
        })?;
        assert!(
            !prefix
                .system_blocks
                .iter()
                .any(|block| block.contains("$FREEHAND_OUTPUTS"))
        );
        assert!(
            !prefix
                .system_blocks
                .iter()
                .any(|block| block.contains("Use standard Bash tools"))
        );
        assert!(!prefix.summary.format_message().contains("Tool outputs:"));
        let environment = prefix
            .summary
            .environment
            .as_ref()
            .context("environment info")?;
        assert!(!environment.offload_enabled);
        Ok(())
    }

    #[test]
    fn environment_can_be_disabled_in_settings_and_prefix() -> Result<()> {
        let dir = TempDir::new()?;
        let context = ContextSettings::builder()
            .global_agents(GlobalAgentsSettings::builder().enabled(false).build())
            .project_agents(ProjectAgentsSettings::builder().enabled(false).build())
            .environment(EnvironmentSettings::builder().enabled(false).build())
            .build();
        let prefix = StablePrefix::build(&PrefixInputs {
            cwd: dir.path(),
            transcript_path: Path::new("/tmp/transcript.json"),
            fallback_system_prompt: "Base",
            context: &context,
            skills: &SkillCatalog::default(),
        })?;
        assert_eq!(prefix.system_blocks.len(), 1);
        assert!(prefix.summary.environment.is_none());
        assert!(
            !prefix
                .system_blocks
                .iter()
                .any(|block| block.starts_with("# Environment"))
        );
        assert!(!prefix.summary.format_message().contains("Environment:"));
        Ok(())
    }

    #[test]
    fn environment_gather_detects_nix_flake_and_cli_tools_deterministically() -> Result<()> {
        let dir = TempDir::new()?;
        let root = dir.path();
        fs::create_dir(root.join(".git"))?;
        fs::write(root.join("flake.nix"), "")?;
        let sub = root.join("sub");
        fs::create_dir(&sub)?;
        let bin = root.join("secret-bin-path");
        fs::create_dir(&bin)?;
        for tool in ["rg", "ast-grep", "rtk", "jq", "nix"] {
            write_executable(&bin.join(tool))?;
        }
        fs::write(bin.join("fd"), "")?;
        let path_env = env::join_paths(std::iter::once(&bin))?;
        let now = DateTime::parse_from_rfc3339("2026-12-20T12:34:56Z")?.with_timezone(&Utc);
        let transcript = sub.join("transcript.json");
        let inputs = EnvironmentGatherInputs {
            cwd: &sub,
            transcript_path: &transcript,
            offload_enabled: true,
            skills: 3,
            shell: Some("/bin/zsh"),
            path: Some(path_env.as_os_str()),
            in_nix_shell: true,
            now,
        };
        let environment = gather_environment(&inputs);
        assert_eq!(environment.os, env::consts::OS);
        assert_eq!(environment.arch, env::consts::ARCH);
        assert_eq!(environment.shell.as_deref(), Some("/bin/zsh"));
        assert_eq!(environment.cwd, sub);
        assert_eq!(environment.git_root.as_deref(), Some(root));
        assert!(environment.nix_available);
        assert!(environment.in_nix_shell);
        assert_eq!(
            environment.flake_nix.as_deref(),
            Some(root.join("flake.nix").as_path())
        );
        assert_eq!(environment.session_time, "2026-12-20 12:34:56 UTC");
        assert_eq!(environment.transcript_path, transcript);
        assert_eq!(environment.outputs_path, sub.join("outputs"));
        assert_eq!(environment.skills, 3);
        assert_eq!(environment.tools, vec!["rg", "ast-grep", "rtk", "jq"]);

        let block = environment.system_block();
        assert!(block.contains("`rg`: fast text search"));
        assert!(block.contains("`ast-grep`: structural code search and edit"));
        assert!(block.contains("`rtk`: trim long command output"));
        assert!(block.contains("- Nix: available"));
        assert!(block.contains("- Nix shell: yes"));
        assert!(block.contains(&format!(
            "- flake.nix: {}",
            root.join("flake.nix").display()
        )));
        assert!(!block.contains(&bin.display().to_string()));
        let mut summary = String::new();
        environment.format_summary(&mut summary);
        assert!(summary.contains("Nix: available (in dev shell)"));
        assert!(summary.contains("CLI tools: rg, ast-grep, rtk, jq"));

        let again = gather_environment(&inputs);
        assert_eq!(environment, again);
        assert_eq!(block, again.system_block());
        Ok(())
    }

    #[test]
    fn environment_gather_handles_absent_git_flake_and_tools() -> Result<()> {
        let dir = TempDir::new()?;
        let now = DateTime::parse_from_rfc3339("2026-12-20T12:34:56Z")?.with_timezone(&Utc);
        let inputs = EnvironmentGatherInputs {
            cwd: dir.path(),
            transcript_path: Path::new("/tmp/transcript.json"),
            offload_enabled: true,
            skills: 0,
            shell: None,
            path: None,
            in_nix_shell: false,
            now,
        };
        let environment = gather_environment(&inputs);
        assert!(environment.git_root.is_none());
        assert!(environment.flake_nix.is_none());
        assert!(!environment.nix_available);
        assert_eq!(environment.tools.len(), 0);
        let block = environment.system_block();
        assert!(block.contains("- Git root: none"));
        assert!(block.contains("- flake.nix: none"));
        assert!(block.contains("- Nix: not found"));
        assert!(block.contains("- Nix shell: no"));
        assert!(block.contains("- Available CLI tools: none"));

        fs::write(dir.path().join("flake.nix"), "")?;
        let with_flake = gather_environment(&inputs);
        assert_eq!(
            with_flake.flake_nix.as_deref(),
            Some(dir.path().join("flake.nix").as_path())
        );
        Ok(())
    }

    #[test]
    fn prefix_summary_records_sources_word_counts_tools_and_cwd() -> Result<()> {
        let dir = TempDir::new()?;
        fs::create_dir(dir.path().join(".git"))?;
        let prompt_file = dir.path().join("system.md");
        let global_agents = dir.path().join("global-AGENTS.md");
        let project_agents = dir.path().join("AGENTS.md");

        fs::write(&prompt_file, "You are a concise coding assistant.")?;
        fs::write(&global_agents, "Global rules here.")?;
        fs::write(&project_agents, "Always run just ci before finishing.")?;

        let context = ContextSettings::builder()
            .system_prompt(
                SystemPromptSettings::builder()
                    .file(prompt_file.clone())
                    .build(),
            )
            .global_agents(
                GlobalAgentsSettings::builder()
                    .paths(vec![global_agents.clone()])
                    .build(),
            )
            .build();

        let prefix = StablePrefix::build(&PrefixInputs {
            cwd: dir.path(),
            transcript_path: &dir.path().join("transcript.json"),
            fallback_system_prompt: "unused",
            context: &context,
            skills: &SkillCatalog::default(),
        })?;

        assert_eq!(prefix.summary.cwd, dir.path());
        assert_eq!(
            prefix.summary.system_prompt,
            vec![PrefixSource {
                source: prompt_file.display().to_string(),
                words: 6,
            }]
        );
        assert_eq!(
            prefix.summary.global_agents,
            vec![PrefixSource {
                source: global_agents.display().to_string(),
                words: 3,
            }]
        );
        assert_eq!(
            prefix.summary.project_agents,
            vec![PrefixSource {
                source: project_agents.display().to_string(),
                words: 6,
            }]
        );
        assert_eq!(prefix.summary.tools, vec!["Bash"]);

        let rendered = prefix.summary.format_message();
        assert!(rendered.contains(&format!("Directory: {}", dir.path().display())));
        assert!(rendered.contains(&format!(
            "System prompt: {} (6 words)",
            prompt_file.display()
        )));
        assert!(rendered.contains(&format!(
            "Global AGENTS.md: {} (3 words)",
            global_agents.display()
        )));
        assert!(rendered.contains(&format!(
            "Project AGENTS.md: {} (6 words)",
            project_agents.display()
        )));
        assert!(rendered.contains("Tools: Bash"));
        Ok(())
    }
}
