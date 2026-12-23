//! Kmet settings, loaded in layers by `bonfig`: defaults, the user config
//! file, then `KMET__*` environment variables.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use ante_protocol_shape::Effort;
use anyhow::{Context as _, Result, bail};
use bonfig::{Loader, Secret};
use serde::{Deserialize, Serialize};

/// The prefix the settings' environment variables share.
pub const ENV_PREFIX: &str = "KMET";

/// The default prompt symbol shown before user input.
pub const DEFAULT_PROMPT_SYMBOL: &str = "❯";

/// The default description for the built-in Bash tool.
pub const DEFAULT_BASH_DESCRIPTION: &str = "Run a Bash command in the working directory.";

/// The default system prompt for the `FreeHand` agent.
pub const DEFAULT_SYSTEM_PROMPT: &str = "\
You are a coding agent working in the user's current directory. \
You have one tool: Bash. Use it to inspect files, search code, edit files, \
run builds and tests, and check git status. Prefer small, focused commands. \
Verify your changes before finishing and keep answers concise.";

/// Settings loaded from defaults, the kmet config file, and `KMET__*` vars.
#[bonfig::settings]
#[derive(Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Provider: `openai`, `anthropic`, `gemini`, or `openai-compatible`.
    #[builder(default = "openai")]
    pub provider: String,
    /// Model id. Required.
    #[builder(default = "")]
    pub model: String,
    /// Reasoning effort: `min`, `low`, `medium`, `high`, `xhigh`, or `max`.
    pub effort: Option<String>,
    /// Prompt symbol shown before input and user messages.
    #[builder(default = DEFAULT_PROMPT_SYMBOL)]
    pub prompt_symbol: String,
    /// Maximum model calls in one turn.
    #[builder(default = 120)]
    pub max_steps: usize,
    /// Fallback model context window size in tokens, used when the provider and catalog do not report one.
    #[builder(default = 1_000_000)]
    pub context_limit: u32,
    /// Context usage direction in the TUI: `used` counts up from 0% to 100%, `remaining` counts down from 100% to 0%.
    #[builder(default = "used")]
    pub context_usage_direction: String,
    /// Conversation output mode in the TUI: `standard`, `focus`, or `full`.
    #[builder(default = "standard")]
    pub output_mode: String,
    /// Bash timeout, using a humantime duration such as `"2m"` or `"120s"`.
    #[builder(default = Duration::from_secs(120))]
    #[serde(with = "humantime_serde")]
    pub bash_timeout: Duration,
    /// Maximum bytes of Bash output kept.
    #[builder(default = 1_048_576)]
    pub bash_output_bytes: usize,
    /// Maximum transcript JSON size in bytes.
    #[builder(default = 16 * 1024 * 1024)]
    pub transcript_limit_bytes: u64,
    /// Shared API key. Unset uses the provider's own environment variable.
    pub api_key: Option<Secret<String>>,
    /// Base URL for the `openai-compatible` provider.
    pub base_url: Option<String>,
    /// Named provider profiles. `provider` selects a profile name or a built-in kind.
    #[builder(default)]
    pub providers: BTreeMap<String, ProviderProfileSettings>,
    /// System prompt sent to the model.
    #[builder(default = DEFAULT_SYSTEM_PROMPT)]
    pub system_prompt: String,
    /// Use ASCII symbols instead of Unicode symbols.
    pub ascii_symbols: Option<bool>,
    /// Report agent state to Herdr when running inside a Herdr pane.
    #[builder(default = true)]
    pub herdr: bool,
    /// Context layout, stable prefix sources, and recent-window settings.
    #[builder(default)]
    pub context: ContextSettings,
    /// Persistent session storage settings.
    #[builder(default)]
    pub sessions: SessionsSettings,
    /// Theme preset and optional custom color overrides.
    #[builder(default)]
    pub theme: ThemeSettings,
    /// Local stdio MCP server opt-in settings.
    #[builder(default)]
    pub mcp: McpSettings,
    /// Helix-style keybinding overrides mapping key notation to command(s).
    /// Keys can be context-qualified, for example `"picker:C-j"` or `"browser:C-a"`.
    #[builder(default)]
    pub keys: BTreeMap<String, KeyActionSpec>,
    /// Skill discovery roots and enable switch.
    #[builder(default)]
    pub skills: SkillsSettings,
    /// Retry policy for LLM provider requests.
    #[builder(default)]
    pub retry: RetrySettings,
    /// Local Bash command summaries and automatic session titles.
    #[builder(default)]
    pub command_summary: CommandSummarySettings,
}

/// One named provider profile. Secrets are read from environment variables, not stored here.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderProfileSettings {
    /// Provider protocol: `openai`, `anthropic`, `gemini`, or `openai-compatible`.
    #[serde(default)]
    pub kind: String,
    /// Optional endpoint override. Required for `openai-compatible` profiles.
    pub base_url: Option<String>,
    /// Environment variable that contains this profile's key.
    pub api_key_env: Option<String>,
    /// Authentication mode: `default`, `none`, `bearer`, or `header`.
    #[serde(default = "default_provider_auth")]
    pub auth: String,
    /// Header name used when `auth = "header"`.
    pub auth_header: Option<String>,
}

fn default_provider_auth() -> String {
    "default".to_owned()
}

/// Validated provider settings with credentials deliberately left out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedProvider {
    pub(crate) name: String,
    pub(crate) kind: String,
    pub(crate) base_url: Option<String>,
    pub(crate) api_key_env: Option<String>,
    pub(crate) auth: String,
    pub(crate) auth_header: Option<String>,
}

/// A command line or argument list from settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CommandSpec {
    Line(String),
    Args(Vec<String>),
}

/// One keybinding target in `[keys]`: a command, a command list, or a nested key chain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum KeyActionSpec {
    One(String),
    Many(Vec<String>),
    Chain(BTreeMap<String, KeyActionSpec>),
}

/// Context stable prefix and recent-window settings.
#[bonfig::settings]
#[derive(Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct ContextSettings {
    /// Prompt cache lifetime for the stable prefix: `short`, `long`, or `off`.
    #[builder(default = "short")]
    pub cache_ttl: String,
    /// Number of latest messages kept in recent context outside `$FREEHAND_TRANSCRIPT`.
    #[builder(default = 2)]
    pub recent_messages: usize,
    /// Tool output larger than this many bytes is saved to a session file instead of the context; 0 disables offloading.
    #[builder(default = 8192)]
    pub offload_output_bytes: usize,
    /// Total head and tail preview bytes included in an offloaded output stub.
    #[builder(default = 1024)]
    pub offload_preview_bytes: usize,
    /// Print a summary of the constructed stable prefix when a new session starts.
    #[builder(default = true)]
    pub show_prefix_summary: bool,
    /// System prompt population options for the stable prefix.
    #[builder(default)]
    pub system_prompt: SystemPromptSettings,
    /// Global `AGENTS.md` options for the stable prefix.
    #[builder(default)]
    pub global_agents: GlobalAgentsSettings,
    /// Project-level `AGENTS.md` options for the stable prefix.
    #[builder(default)]
    pub project_agents: ProjectAgentsSettings,
    /// Tool definition options for the stable prefix.
    #[builder(default)]
    pub tools: ToolsSettings,
    /// Environment details included in the stable prefix.
    #[builder(default)]
    pub environment: EnvironmentSettings,
}

/// Environment context gathering options.
#[bonfig::settings]
#[derive(Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct EnvironmentSettings {
    /// Include gathered environment details in the stable prefix.
    #[builder(default = true)]
    pub enabled: bool,
}

/// System prompt population options.
#[bonfig::settings]
#[derive(Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct SystemPromptSettings {
    /// Override inline base system prompt text (wins over top-level `system_prompt`).
    pub text: Option<String>,
    /// Load base system prompt text from a file (wins over inline text).
    pub file: Option<PathBuf>,
    /// Append inline text after the base system prompt.
    pub append: Option<String>,
    /// Append text from files after the base system prompt.
    #[builder(default)]
    pub append_files: Vec<PathBuf>,
}

/// Global `AGENTS.md` discovery and override options.
#[bonfig::settings]
#[derive(Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct GlobalAgentsSettings {
    /// Include global `AGENTS.md` instructions in the stable prefix.
    #[builder(default = true)]
    pub enabled: bool,
    /// Explicit global instruction file paths. Empty uses default locations.
    #[builder(default)]
    pub paths: Vec<PathBuf>,
}

/// Project-level `AGENTS.md` discovery and override options.
#[bonfig::settings]
#[derive(Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct ProjectAgentsSettings {
    /// Include project-level `AGENTS.md` instructions in the stable prefix.
    #[builder(default = true)]
    pub enabled: bool,
    /// Explicit project instruction file paths. When non-empty, skips filename discovery.
    #[builder(default)]
    pub paths: Vec<PathBuf>,
    /// Filenames to discover when `paths` is empty.
    #[builder(default = vec!["AGENTS.md".to_owned()])]
    pub filenames: Vec<String>,
    /// Discover files from the git root (or cwd) down to cwd in parent-first order.
    #[builder(default = true)]
    pub walk_ancestors: bool,
}

/// Tool definition options for the stable prefix.
#[bonfig::settings]
#[derive(Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct ToolsSettings {
    /// Include the built-in `Bash` tool definition.
    #[builder(default = true)]
    pub include_bash: bool,
    /// Override the built-in `Bash` tool description.
    pub bash_description: Option<String>,
    /// Optional JSON schema override for the built-in `Bash` tool (as a JSON string).
    pub bash_schema: Option<String>,
    /// Extra tool definitions loaded from JSON files (single object or array of objects).
    #[builder(default)]
    pub files: Vec<PathBuf>,
    /// Inline extra tool definitions.
    #[builder(default)]
    pub definitions: Vec<ToolDefinitionSettings>,
}

/// One inline tool definition in config.
#[bonfig::settings]
#[derive(Debug, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ToolDefinitionSettings {
    /// Tool name exposed to the model.
    #[builder(default = "")]
    pub name: String,
    /// Optional tool description.
    pub description: Option<String>,
    /// JSON Schema for tool arguments, serialized as a JSON string.
    #[builder(default = "{\"type\":\"object\"}")]
    pub input_schema: String,
}

/// Local stdio MCP server settings.
#[bonfig::settings]
#[derive(Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct McpSettings {
    /// Enable local stdio MCP servers from `mcp.json`. Disabled by default: when false, Kmet does not read the config or spawn servers.
    #[builder(default = false)]
    pub enabled: bool,
    /// Optional `mcp.json` path override. Default: `$XDG_CONFIG_HOME/kmet/mcp.json` or `~/.config/kmet/mcp.json`.
    pub config_path: Option<PathBuf>,
    /// Timeout for MCP server startup and one tool call, using a humantime duration such as `"30s"`.
    #[builder(default = Duration::from_secs(30))]
    #[serde(with = "humantime_serde")]
    pub timeout: Duration,
    /// Maximum bytes returned from one MCP tool call.
    #[builder(default = 65536)]
    pub max_output_bytes: usize,
}

/// Retry policy for LLM provider requests.
#[bonfig::settings]
#[derive(Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct RetrySettings {
    /// Retry transient model request failures.
    #[builder(default = true)]
    pub enabled: bool,
    /// Maximum retries after the first model request attempt.
    #[builder(default = 3)]
    pub max_retries: u32,
}

/// Bash command summary settings. Disabled by default.
#[bonfig::settings]
#[derive(Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct CommandSummarySettings {
    /// Enable command summaries.
    #[builder(default = false)]
    pub enabled: bool,
    /// Summary mode: `disabled`, `local`, `daemon`, or `http`.
    #[builder(default = "disabled")]
    pub mode: String,
    /// Local directory with the ONNX model and `tokenizer.json`.
    pub model_dir: Option<PathBuf>,
    /// Prompt template required by the model: `codet5` (default), `chatml`, or `plain`.
    #[builder(default = "codet5")]
    pub prompt_template: String,
    /// Base URL for an external OpenAI-compatible HTTP endpoint (`mode = "http"`).
    pub base_url: Option<String>,
    /// Optional API key sent as `Authorization: Bearer <key>` for `mode = "http"`.
    pub api_key: Option<Secret<String>>,
    /// Optional model name sent in `/v1/chat/completions` requests.
    pub model: Option<String>,
    /// Total request deadline, using a humantime duration such as `"2s"` or `"500ms"`.
    #[builder(default = Duration::from_secs(2))]
    #[serde(with = "humantime_serde")]
    pub timeout: Duration,
    /// Maximum tokenizer input length.
    #[builder(default = 512)]
    pub max_input_tokens: usize,
    /// Maximum generated summary tokens.
    #[builder(default = 24)]
    pub max_new_tokens: usize,
    /// Legacy summary length limit accepted for configuration compatibility; no longer enforced.
    #[builder(default = 60)]
    pub max_chars: usize,
    /// Optional ONNX Runtime worker threads. Unset uses one third of available CPUs.
    pub worker_threads: Option<usize>,
    /// Explicit daemon Unix socket path.
    pub socket_path: Option<PathBuf>,
    /// Only summarize commands that ran at least this long.
    #[builder(default = Duration::from_secs(3))]
    #[serde(with = "humantime_serde")]
    pub min_command_duration: Duration,
    /// Pause summarization when a request takes longer than this.
    #[builder(default = Duration::from_millis(1500))]
    #[serde(with = "humantime_serde")]
    pub slow_inference: Duration,
    /// How long to pause summarization after a slow request.
    #[builder(default = Duration::from_secs(300))]
    #[serde(with = "humantime_serde")]
    pub pause_after_slow: Duration,
    /// Optional daemon command override, for example `"kmet summaryd"` or `["/path/kmet", "summaryd"]`.
    pub daemon_command: Option<CommandSpec>,
    /// Optional path to the ONNX Runtime dynamic library (`libonnxruntime.so`).
    pub onnxruntime_lib: Option<PathBuf>,
}

impl CommandSummarySettings {
    /// True when summaries are enabled and the mode is not `disabled` or empty.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.enabled && !matches!(self.mode.trim(), "" | "disabled")
    }
}

/// Skill discovery settings.
#[bonfig::settings]
#[derive(Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct SkillsSettings {
    /// Discover skills and add the skill index to the stable prefix.
    #[builder(default = true)]
    pub enabled: bool,
    /// Explicit skill roots in low to high priority order. Empty uses default roots.
    #[builder(default)]
    pub paths: Vec<PathBuf>,
}

/// Persistent session store settings.
#[bonfig::settings]
#[derive(Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct SessionsSettings {
    /// Persist conversations to the session store.
    #[builder(default = true)]
    pub enabled: bool,
    /// Show the session list on startup.
    #[serde(alias = "startup_list", alias = "list_on_startup")]
    #[builder(default = true)]
    pub show_list_on_startup: bool,
    /// Override the session storage directory.
    pub dir: Option<PathBuf>,
    /// Optional maximum number of session files to keep.
    pub max_sessions: Option<usize>,
}

/// Theme selection and optional custom semantic colors.
#[bonfig::settings]
#[derive(Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct ThemeSettings {
    /// Built-in preset: `dark`, `midnight`, or `light`.
    #[builder(default = "dark")]
    pub preset: String,
    /// Custom semantic color overrides in `#RRGGBB` or terminal color names.
    pub background: Option<String>,
    pub text: Option<String>,
    pub secondary: Option<String>,
    pub muted: Option<String>,
    pub accent: Option<String>,
    pub cursor: Option<String>,
    pub prompt_background: Option<String>,
    pub success: Option<String>,
    pub warning: Option<String>,
    pub error: Option<String>,
    pub info: Option<String>,
    pub border: Option<String>,
}

impl Settings {
    pub(crate) fn compatible_base_url(&self) -> Option<String> {
        self.resolved_provider(&self.provider)
            .ok()
            .and_then(|provider| provider.base_url)
    }

    pub(crate) fn resolved_provider(&self, name: &str) -> Result<ResolvedProvider> {
        let profile = self.providers.get(name);
        let kind = profile.map_or(name, |profile| profile.kind.as_str());
        if !matches!(
            kind,
            "openai" | "anthropic" | "gemini" | "openai-compatible"
        ) {
            if profile.is_some() && kind.is_empty() {
                bail!("Provider profile '{name}' must set kind.");
            }
            bail!(
                "Unknown provider kind '{kind}' for '{name}'. Choose openai, anthropic, gemini, or openai-compatible."
            );
        }

        let base_url = profile
            .and_then(|profile| profile.base_url.as_deref())
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                (kind == "openai-compatible")
                    .then(|| self.legacy_compatible_base_url())
                    .flatten()
            });
        if kind == "openai-compatible" && base_url.is_none() {
            bail!(
                "Set KMET__BASE_URL, LLM_BASE_URL, or providers.{name}.base_url for provider '{name}'."
            );
        }
        if let Some(url) = &base_url {
            let parsed = reqwest::Url::parse(url)
                .with_context(|| format!("Provider '{name}' has an invalid base_url."))?;
            if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
                bail!("Provider '{name}' base_url must be an http:// or https:// URL with a host.");
            }
            if !parsed.username().is_empty() || parsed.password().is_some() {
                bail!("Provider '{name}' base_url must not contain credentials.");
            }
        }

        let auth = profile.map_or("default", |profile| profile.auth.as_str());
        if !matches!(auth, "default" | "none" | "bearer" | "header") {
            bail!("Provider '{name}' auth must be 'default', 'none', 'bearer', or 'header'.");
        }
        let mut auth_header = profile
            .and_then(|profile| profile.auth_header.as_deref())
            .map(str::trim)
            .filter(|header| !header.is_empty())
            .map(str::to_owned);
        if auth == "header" {
            let header = auth_header.as_deref().ok_or_else(|| {
                anyhow::anyhow!("Provider '{name}' auth = 'header' needs auth_header.")
            })?;
            let parsed =
                reqwest::header::HeaderName::from_bytes(header.as_bytes()).map_err(|_| {
                    anyhow::anyhow!("Provider '{name}' has an invalid auth_header name.")
                })?;
            auth_header = Some(parsed.as_str().to_owned());
        } else if auth_header.is_some() {
            bail!("Provider '{name}' auth_header requires auth = 'header'.");
        }

        Ok(ResolvedProvider {
            name: name.to_owned(),
            kind: kind.to_owned(),
            base_url,
            api_key_env: profile.and_then(|profile| {
                profile
                    .api_key_env
                    .as_deref()
                    .map(str::trim)
                    .filter(|env| !env.is_empty())
                    .map(str::to_owned)
            }),
            auth: auth.to_owned(),
            auth_header,
        })
    }

    fn legacy_compatible_base_url(&self) -> Option<String> {
        self.base_url
            .clone()
            .filter(|url| !url.trim().is_empty())
            .or_else(|| {
                std::env::var("LLM_BASE_URL")
                    .ok()
                    .filter(|url| !url.trim().is_empty())
            })
    }

    pub(crate) fn provider_api_key(&self, provider: &ResolvedProvider) -> Result<Option<String>> {
        self.provider_api_key_with(provider, nonempty_env)
    }

    fn provider_api_key_with(
        &self,
        provider: &ResolvedProvider,
        mut env_value: impl FnMut(&str) -> Option<String>,
    ) -> Result<Option<String>> {
        if provider.auth == "none" {
            return Ok(None);
        }
        if let Some(env_name) = provider.api_key_env.as_deref()
            && let Some(key) = env_value(env_name)
        {
            return Ok(Some(key));
        }
        if let Some(key) = self
            .api_key
            .as_ref()
            .map(Secret::expose)
            .filter(|key| !key.is_empty())
        {
            return Ok(Some(key.clone()));
        }
        let legacy_env = provider_default_key_env(&provider.kind);
        if let Some(env_name) = legacy_env
            && Some(env_name) != provider.api_key_env.as_deref()
            && let Some(key) = env_value(env_name)
        {
            return Ok(Some(key));
        }
        if provider.kind == "openai-compatible"
            && provider.auth == "default"
            && provider.api_key_env.is_none()
        {
            return Ok(None);
        }
        let source = provider
            .api_key_env
            .as_deref()
            .or(legacy_env)
            .unwrap_or("KMET__API_KEY");
        bail!(
            "Set {source} or KMET__API_KEY for provider {}.",
            provider.name
        )
    }

    /// Load settings from defaults, the kmet config file, and `KMET__*` vars.
    pub fn load() -> bonfig::Result<Self> {
        Loader::builder()
            .env_prefix(ENV_PREFIX)
            .files(bonfig::xdg_config_file("kmet"))
            .build()
            .load()
    }

    /// Return the required model id.
    pub fn model_id(&self) -> Result<String> {
        let model = self.model.trim();
        if model.is_empty() {
            bail!("Set KMET__MODEL or add model = \"...\" to the kmet config file.");
        }
        Ok(model.to_string())
    }

    /// Parse the optional reasoning effort setting.
    pub fn effort_level(&self) -> Result<Option<Effort>> {
        let Some(raw) = self
            .effort
            .as_deref()
            .map(str::trim)
            .filter(|raw| !raw.is_empty())
        else {
            return Ok(None);
        };
        raw.parse::<Effort>()
            .map(Some)
            .map_err(|err| anyhow::anyhow!("invalid KMET__EFFORT: {err}"))
    }
}

fn nonempty_env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

fn provider_default_key_env(kind: &str) -> Option<&'static str> {
    match kind {
        "openai" => Some("OPENAI_API_KEY"),
        "anthropic" => Some("ANTHROPIC_API_KEY"),
        "gemini" => Some("GEMINI_API_KEY"),
        "openai-compatible" => Some("LLM_API_KEY"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bonfig::FromSource as _;

    #[test]
    fn toml_overrides_defaults() -> bonfig::Result<()> {
        let settings = Settings::from_toml(
            "provider = \"anthropic\"\nmodel = \"claude\"\nmax_steps = 5\nprompt_symbol = \"λ\"",
        )?;
        assert_eq!(settings.provider, "anthropic");
        assert_eq!(settings.model, "claude");
        assert_eq!(settings.max_steps, 5);
        assert_eq!(settings.prompt_symbol, "λ");
        assert_eq!(settings.bash_timeout, Duration::from_secs(120));
        assert_eq!(settings.context_limit, 1_000_000);
        assert_eq!(settings.context_usage_direction, "used");

        let remaining =
            Settings::from_toml("model = \"m\"\ncontext_usage_direction = \"remaining\"")?;
        assert_eq!(remaining.context_usage_direction, "remaining");
        Ok(())
    }

    #[test]
    fn named_provider_profile_resolves_endpoint_and_auth() -> Result<()> {
        let settings = Settings::from_toml(
            r#"
provider = "work"
model = "company-model"
[providers.work]
kind = "openai-compatible"
base_url = "https://llm.example.test/v1"
api_key_env = "WORK_LLM_KEY"
auth = "header"
auth_header = "X-API-KEY"
"#,
        )?;
        let provider = settings.resolved_provider("work")?;
        assert_eq!(provider.name, "work");
        assert_eq!(provider.kind, "openai-compatible");
        assert_eq!(
            provider.base_url.as_deref(),
            Some("https://llm.example.test/v1")
        );
        assert_eq!(provider.api_key_env.as_deref(), Some("WORK_LLM_KEY"));
        assert_eq!(provider.auth, "header");
        assert_eq!(provider.auth_header.as_deref(), Some("x-api-key"));
        Ok(())
    }

    #[test]
    fn legacy_provider_settings_still_resolve() -> Result<()> {
        let settings = Settings::from_toml(
            r#"
provider = "openai-compatible"
model = "local-model"
base_url = "http://127.0.0.1:8317/v1"
api_key = "legacy-secret"
"#,
        )?;
        let provider = settings.resolved_provider("openai-compatible")?;
        assert_eq!(provider.kind, "openai-compatible");
        assert_eq!(
            provider.base_url.as_deref(),
            Some("http://127.0.0.1:8317/v1")
        );
        assert_eq!(
            settings.provider_api_key(&provider)?.as_deref(),
            Some("legacy-secret")
        );
        let debug = format!("{settings:?}");
        assert!(!debug.contains("legacy-secret"));
        assert!(debug.contains("***"));
        Ok(())
    }

    #[test]
    fn configured_profile_key_env_is_required_when_no_key_fallback_exists() -> Result<()> {
        let settings = Settings::from_toml(
            r#"
model = "m"
[providers.work]
kind = "openai-compatible"
base_url = "https://llm.example.test/v1"
api_key_env = "WORK_LLM_KEY"
"#,
        )?;
        let provider = settings.resolved_provider("work")?;
        let error = settings
            .provider_api_key_with(&provider, |_| None)
            .err()
            .map(|error| error.to_string());
        assert!(error.is_some_and(|message| message.contains("WORK_LLM_KEY")));
        Ok(())
    }

    #[test]
    fn named_compatible_profile_keeps_legacy_endpoint_fallback() -> Result<()> {
        let settings = Settings::from_toml(
            r#"
provider = "local"
model = "local-model"
base_url = "http://127.0.0.1:8317/v1"
[providers.local]
kind = "openai-compatible"
auth = "none"
"#,
        )?;
        let provider = settings.resolved_provider("local")?;
        assert_eq!(
            provider.base_url.as_deref(),
            Some("http://127.0.0.1:8317/v1")
        );
        Ok(())
    }

    #[test]
    fn provider_profile_rejects_bad_endpoint_and_auth() -> Result<()> {
        let bad_url = Settings::from_toml(
            r#"
model = "m"
[providers.local]
kind = "openai-compatible"
base_url = "file:///tmp/llm"
"#,
        )?;
        assert!(bad_url.resolved_provider("local").is_err());

        let bad_auth = Settings::from_toml(
            r#"
model = "m"
[providers.local]
kind = "openai-compatible"
base_url = "http://127.0.0.1:8317/v1"
auth = "header"
"#,
        )?;
        assert!(bad_auth.resolved_provider("local").is_err());
        Ok(())
    }

    #[test]
    fn provider_key_precedence_and_anonymous_mode() -> Result<()> {
        let settings = Settings::from_toml(
            r#"
model = "m"
api_key = "global-key"
[providers.work]
kind = "openai-compatible"
base_url = "http://127.0.0.1:8317/v1"
api_key_env = "WORK_KEY"
"#,
        )?;
        let provider = settings.resolved_provider("work")?;
        let key = settings.provider_api_key_with(&provider, |name| {
            (name == "WORK_KEY").then(|| "profile-key".into())
        })?;
        assert_eq!(key.as_deref(), Some("profile-key"));

        let anonymous = Settings::from_toml(
            r#"
model = "m"
[providers.local]
kind = "openai-compatible"
base_url = "http://127.0.0.1:8317/v1"
auth = "none"
"#,
        )?;
        let provider = anonymous.resolved_provider("local")?;
        assert!(matches!(
            anonymous.provider_api_key_with(&provider, |_| Some("ignored".into())),
            Ok(None)
        ));
        Ok(())
    }

    #[test]
    fn prompt_symbol_defaults_to_chevron() {
        let settings = Settings::default();
        assert_eq!(settings.prompt_symbol, "❯");
    }

    #[test]
    fn max_steps_defaults_to_120() {
        let settings = Settings::default();
        assert_eq!(settings.max_steps, 120);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn command_summary_defaults_and_overrides() -> bonfig::Result<()> {
        let defaults = Settings::default();
        assert!(!defaults.command_summary.enabled);
        assert_eq!(defaults.command_summary.mode, "disabled");
        assert_eq!(defaults.command_summary.prompt_template, "codet5");
        assert_eq!(defaults.command_summary.timeout, Duration::from_secs(2));
        assert_eq!(defaults.command_summary.max_input_tokens, 512);
        assert_eq!(defaults.command_summary.max_new_tokens, 24);
        assert_eq!(defaults.command_summary.max_chars, 60);
        assert_eq!(defaults.command_summary.worker_threads, None);
        assert_eq!(
            defaults.command_summary.min_command_duration,
            Duration::from_secs(3)
        );
        assert_eq!(
            defaults.command_summary.slow_inference,
            Duration::from_millis(1500)
        );
        assert_eq!(
            defaults.command_summary.pause_after_slow,
            Duration::from_secs(300)
        );
        assert_eq!(defaults.command_summary.daemon_command, None);
        assert_eq!(defaults.command_summary.onnxruntime_lib, None);
        assert!(!defaults.command_summary.is_active());

        let settings = Settings::from_toml(
            r#"
model = "m"

[command_summary]
enabled = true
mode = "daemon"
model_dir = "/models/smollm2"
prompt_template = "plain"
timeout = "500ms"
max_input_tokens = 128
max_new_tokens = 16
max_chars = 40
worker_threads = 2
socket_path = "/run/user/1000/kmet/command-summary.sock"
min_command_duration = "4s"
slow_inference = "900ms"
pause_after_slow = "2m"
daemon_command = "/opt/kmet summaryd"
onnxruntime_lib = "/opt/onnxruntime/lib/libonnxruntime.so"
"#,
        )?;
        let summary = &settings.command_summary;
        assert!(summary.is_active());
        assert_eq!(summary.mode, "daemon");
        assert_eq!(
            summary.model_dir.as_deref(),
            Some(std::path::Path::new("/models/smollm2"))
        );
        assert_eq!(summary.prompt_template, "plain");
        assert_eq!(summary.timeout, Duration::from_millis(500));
        assert_eq!(summary.max_input_tokens, 128);
        assert_eq!(summary.max_new_tokens, 16);
        assert_eq!(summary.max_chars, 40);
        assert_eq!(summary.worker_threads, Some(2));
        assert!(summary.socket_path.is_some());
        assert_eq!(summary.min_command_duration, Duration::from_secs(4));
        assert_eq!(summary.slow_inference, Duration::from_millis(900));
        assert_eq!(
            summary.daemon_command,
            Some(CommandSpec::Line("/opt/kmet summaryd".into()))
        );
        assert_eq!(
            summary.onnxruntime_lib.as_deref(),
            Some(std::path::Path::new(
                "/opt/onnxruntime/lib/libonnxruntime.so"
            ))
        );

        let array_command = Settings::from_toml(
            "model = \"m\"\n[command_summary]\ndaemon_command = [\"/opt/kmet\", \"summaryd\"]",
        )?;
        assert_eq!(
            array_command.command_summary.daemon_command,
            Some(CommandSpec::Args(vec![
                "/opt/kmet".into(),
                "summaryd".into()
            ]))
        );

        let http_toml = r#"
model = "m"

[command_summary]
enabled = true
mode = "http"
base_url = "https://api.example.com/v1"
api_key = "sk-summary-test"
model = "gpt-4o-mini"
"#;
        let http_settings = Settings::from_toml(http_toml)?;
        assert_eq!(http_settings.command_summary.mode, "http");
        assert_eq!(
            http_settings.command_summary.base_url.as_deref(),
            Some("https://api.example.com/v1")
        );
        assert_eq!(
            http_settings
                .command_summary
                .api_key
                .as_ref()
                .map(|secret| secret.expose().as_str()),
            Some("sk-summary-test")
        );
        assert_eq!(
            http_settings.command_summary.model.as_deref(),
            Some("gpt-4o-mini")
        );
        assert_eq!(summary.pause_after_slow, Duration::from_secs(120));
        Ok(())
    }

    #[test]
    fn herdr_is_enabled_by_default_and_can_be_disabled() -> bonfig::Result<()> {
        assert!(Settings::default().herdr);
        let settings = Settings::from_toml("model = \"m\"\nherdr = false")?;
        assert!(!settings.herdr);
        Ok(())
    }

    #[test]
    fn context_defaults_and_toml_overrides() -> bonfig::Result<()> {
        let defaults = Settings::default();
        assert_eq!(defaults.bash_output_bytes, 1_048_576);
        assert_eq!(defaults.context.cache_ttl, "short");
        assert_eq!(defaults.context.recent_messages, 2);
        assert_eq!(defaults.context.offload_output_bytes, 8192);
        assert_eq!(defaults.context.offload_preview_bytes, 1024);
        assert!(defaults.context.show_prefix_summary);
        assert!(defaults.context.global_agents.enabled);
        assert!(defaults.context.project_agents.enabled);
        assert_eq!(defaults.context.project_agents.filenames, vec!["AGENTS.md"]);
        assert!(defaults.context.project_agents.walk_ancestors);
        assert!(defaults.context.tools.include_bash);
        assert!(defaults.context.environment.enabled);

        let settings = Settings::from_toml(
            r#"
model = "m"

[context]
cache_ttl = "long"
recent_messages = 4
offload_output_bytes = 4096
offload_preview_bytes = 512
show_prefix_summary = false

[context.system_prompt]
file = "~/.config/kmet/system.md"
append = "Be concise."

[context.global_agents]
enabled = true
paths = ["~/.config/kmet/AGENTS.md"]

[context.project_agents]
enabled = true
filenames = ["AGENTS.md", "CLAUDE.md"]
walk_ancestors = false

[context.environment]
enabled = false

[context.tools]
include_bash = true
bash_description = "Run shell commands."
files = ["tools.json"]

[[context.tools.definitions]]
name = "Read"
description = "Read a file."
input_schema = '{"type":"object","properties":{"path":{"type":"string"}}}'
"#,
        )?;
        assert_eq!(settings.context.cache_ttl, "long");
        assert_eq!(settings.context.recent_messages, 4);
        assert_eq!(settings.context.offload_output_bytes, 4096);
        assert_eq!(settings.context.offload_preview_bytes, 512);
        assert!(!settings.context.show_prefix_summary);
        assert_eq!(
            settings.context.system_prompt.file.as_deref(),
            Some(std::path::Path::new("~/.config/kmet/system.md"))
        );
        assert_eq!(
            settings.context.system_prompt.append.as_deref(),
            Some("Be concise.")
        );
        assert_eq!(
            settings.context.global_agents.paths,
            vec![PathBuf::from("~/.config/kmet/AGENTS.md")]
        );
        assert_eq!(
            settings.context.project_agents.filenames,
            vec!["AGENTS.md", "CLAUDE.md"]
        );
        assert!(!settings.context.project_agents.walk_ancestors);
        assert_eq!(
            settings.context.tools.bash_description.as_deref(),
            Some("Run shell commands.")
        );
        assert_eq!(settings.context.tools.definitions.len(), 1);
        assert_eq!(settings.context.tools.definitions[0].name, "Read");
        assert!(!settings.context.environment.enabled);
        Ok(())
    }

    #[test]
    fn output_mode_defaults_and_override() -> bonfig::Result<()> {
        let defaults = Settings::default();
        assert_eq!(defaults.output_mode, "standard");

        let settings = Settings::from_toml("model = \"m\"\noutput_mode = \"focus\"")?;
        assert_eq!(settings.output_mode, "focus");
        Ok(())
    }

    #[test]
    fn sessions_defaults_and_toml_overrides() -> bonfig::Result<()> {
        let defaults = Settings::default();
        assert!(defaults.sessions.enabled);
        assert!(defaults.sessions.show_list_on_startup);
        assert!(defaults.sessions.dir.is_none());
        assert!(defaults.sessions.max_sessions.is_none());

        let settings = Settings::from_toml(
            "model = \"m\"\n[sessions]\nenabled = false\nshow_list_on_startup = false\ndir = \"/tmp/kmet-sessions\"\nmax_sessions = 25",
        )?;
        assert!(!settings.sessions.enabled);
        assert!(!settings.sessions.show_list_on_startup);
        assert_eq!(
            settings.sessions.dir.as_deref(),
            Some(std::path::Path::new("/tmp/kmet-sessions"))
        );
        assert_eq!(settings.sessions.max_sessions, Some(25));
        Ok(())
    }

    #[test]
    fn theme_overrides_are_loaded_from_nested_config() -> bonfig::Result<()> {
        let settings = Settings::from_toml(
            "model = \"m\"\n[theme]\npreset = \"light\"\naccent = \"#112233\"\ncursor = \"#445566\"",
        )?;
        assert_eq!(settings.theme.preset, "light");
        assert_eq!(settings.theme.accent.as_deref(), Some("#112233"));
        assert_eq!(settings.theme.cursor.as_deref(), Some("#445566"));
        Ok(())
    }

    #[test]
    fn helix_style_keybindings_load_single_and_sequence_entries() -> bonfig::Result<()> {
        let settings = Settings::from_toml(
            r#"
model = "m"

[keys]
"C-t" = "no_op"
"A-t" = "next_theme"
"C-p" = ":model"
"C-k" = ["clear_input", ":clear"]
"#,
        )?;
        assert_eq!(
            settings.keys.get("C-t"),
            Some(&KeyActionSpec::One("no_op".into()))
        );
        assert_eq!(
            settings.keys.get("A-t"),
            Some(&KeyActionSpec::One("next_theme".into()))
        );
        assert_eq!(
            settings.keys.get("C-p"),
            Some(&KeyActionSpec::One(":model".into()))
        );
        assert_eq!(
            settings.keys.get("C-k"),
            Some(&KeyActionSpec::Many(vec![
                "clear_input".into(),
                ":clear".into()
            ]))
        );
        Ok(())
    }

    #[test]
    fn key_binding_chains_load_from_toml() -> bonfig::Result<()> {
        let settings = Settings::from_toml(
            r#"
model = "m"

[keys]
"composer:g g" = "move_line_start"

[keys."composer:z"]
a = "history_prev"
b = ["clear_input", ":clear"]
"#,
        )?;
        assert_eq!(
            settings.keys.get("composer:g g"),
            Some(&KeyActionSpec::One("move_line_start".into()))
        );
        assert!(matches!(
            settings.keys.get("composer:z"),
            Some(KeyActionSpec::Chain(_))
        ));
        if let Some(KeyActionSpec::Chain(children)) = settings.keys.get("composer:z") {
            assert_eq!(
                children.get("a"),
                Some(&KeyActionSpec::One("history_prev".into()))
            );
            assert_eq!(
                children.get("b"),
                Some(&KeyActionSpec::Many(vec![
                    "clear_input".into(),
                    ":clear".into()
                ]))
            );
        }
        Ok(())
    }

    #[test]
    fn key_binding_context_sections_load_from_toml() -> bonfig::Result<()> {
        let settings = Settings::from_toml(
            r#"
model = "m"

[keys.global]
"C-c C-c" = "no_op"
"C-c C-x" = "exit"

[keys.composer]
"A-x" = "exit"
"#,
        )?;
        assert!(matches!(
            settings.keys.get("global"),
            Some(KeyActionSpec::Chain(_))
        ));
        if let Some(KeyActionSpec::Chain(global)) = settings.keys.get("global") {
            assert_eq!(
                global.get("C-c C-c"),
                Some(&KeyActionSpec::One("no_op".into()))
            );
            assert_eq!(
                global.get("C-c C-x"),
                Some(&KeyActionSpec::One("exit".into()))
            );
        }
        assert!(matches!(
            settings.keys.get("composer"),
            Some(KeyActionSpec::Chain(_))
        ));
        if let Some(KeyActionSpec::Chain(composer)) = settings.keys.get("composer") {
            assert_eq!(
                composer.get("A-x"),
                Some(&KeyActionSpec::One("exit".into()))
            );
        }
        Ok(())
    }

    #[test]
    fn skills_defaults_and_toml_overrides() -> bonfig::Result<()> {
        let defaults = Settings::default();
        assert!(defaults.skills.enabled);
        assert_eq!(defaults.skills.paths.len(), 0);

        let disabled = Settings::from_toml("model = \"m\"\n[skills]\nenabled = false")?;
        assert!(!disabled.skills.enabled);
        assert_eq!(disabled.skills.paths.len(), 0);

        let explicit = Settings::from_toml(
            "model = \"m\"\n[skills]\npaths = [\"~/shared-skills\", \"skills\"]",
        )?;
        assert!(explicit.skills.enabled);
        assert_eq!(
            explicit.skills.paths,
            vec![PathBuf::from("~/shared-skills"), PathBuf::from("skills")]
        );
        Ok(())
    }

    #[test]
    fn relative_skill_root_is_kept_relative_in_settings() -> bonfig::Result<()> {
        let settings =
            Settings::from_toml("model = \"m\"\n[skills]\npaths = [\"./local-skills\"]")?;
        assert_eq!(settings.skills.paths, vec![PathBuf::from("./local-skills")]);
        Ok(())
    }

    #[test]
    fn retry_defaults_and_toml_overrides() -> bonfig::Result<()> {
        let defaults = Settings::default();
        assert!(defaults.retry.enabled);
        assert_eq!(defaults.retry.max_retries, 3);

        let disabled = Settings::from_toml("model = \"m\"\n[retry]\nenabled = false")?;
        assert!(!disabled.retry.enabled);
        assert_eq!(disabled.retry.max_retries, 3);

        let custom =
            Settings::from_toml("model = \"m\"\n[retry]\nenabled = true\nmax_retries = 5")?;
        assert!(custom.retry.enabled);
        assert_eq!(custom.retry.max_retries, 5);
        Ok(())
    }

    #[test]
    fn mcp_defaults_and_toml_overrides() -> bonfig::Result<()> {
        let defaults = Settings::default();
        assert!(!defaults.mcp.enabled);
        assert!(defaults.mcp.config_path.is_none());
        assert_eq!(defaults.mcp.timeout, Duration::from_secs(30));
        assert_eq!(defaults.mcp.max_output_bytes, 65536);

        let disabled = Settings::from_toml("model = \"m\"\n[mcp]\nenabled = false")?;
        assert!(!disabled.mcp.enabled);

        let custom = Settings::from_toml(
            "model = \"m\"\n[mcp]\nenabled = true\nconfig_path = \"/tmp/mcp.json\"\ntimeout = \"5s\"\nmax_output_bytes = 1024",
        )?;
        assert!(custom.mcp.enabled);
        assert_eq!(
            custom.mcp.config_path.as_deref(),
            Some(std::path::Path::new("/tmp/mcp.json"))
        );
        assert_eq!(custom.mcp.timeout, Duration::from_secs(5));
        assert_eq!(custom.mcp.max_output_bytes, 1024);
        Ok(())
    }

    #[test]
    fn humantime_durations_parse_all_fields() -> bonfig::Result<()> {
        let settings = Settings::from_toml(
            r#"
model = "m"
bash_timeout = "2m"

[mcp]
timeout = "1s 500ms"

[command_summary]
timeout = "250ms"
min_command_duration = "5s"
slow_inference = "1s 500ms"
pause_after_slow = "10m"
"#,
        )?;
        assert_eq!(settings.bash_timeout, Duration::from_secs(120));
        assert_eq!(settings.mcp.timeout, Duration::from_millis(1500));
        assert_eq!(settings.command_summary.timeout, Duration::from_millis(250));
        assert_eq!(
            settings.command_summary.min_command_duration,
            Duration::from_secs(5)
        );
        assert_eq!(
            settings.command_summary.slow_inference,
            Duration::from_millis(1500)
        );
        assert_eq!(
            settings.command_summary.pause_after_slow,
            Duration::from_secs(600)
        );
        assert!(Settings::from_toml("model = \"m\"\nbash_timeout = \"banana\"").is_err());
        Ok(())
    }

    #[test]
    fn missing_model_is_rejected() {
        let settings = Settings::default();
        assert!(settings.model_id().is_err());
    }
}
