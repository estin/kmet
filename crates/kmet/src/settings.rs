//! Kmet settings, loaded in layers by `bonfig`: defaults, the user config
//! file, then `KMET__*` environment variables.

use std::path::PathBuf;

use ante_protocol_shape::Effort;
use anyhow::{Result, bail};
use bonfig::{Loader, Secret};

/// The prefix the settings' environment variables share.
pub const ENV_PREFIX: &str = "KMET";

/// The default prompt symbol shown before user input.
pub const DEFAULT_PROMPT_SYMBOL: &str = "❯";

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
    #[builder(default = 30)]
    pub max_steps: usize,
    /// Model context window size in tokens, used for the context percentage.
    #[builder(default = 200_000)]
    pub context_limit: u32,
    /// Bash timeout in seconds.
    #[builder(default = 120)]
    pub bash_timeout_secs: u64,
    /// Maximum bytes of Bash output kept.
    #[builder(default = 32768)]
    pub bash_output_bytes: usize,
    /// Maximum transcript JSON size in bytes.
    #[builder(default = 16 * 1024 * 1024)]
    pub transcript_limit_bytes: u64,
    /// Shared API key. Unset uses the provider's own environment variable.
    pub api_key: Option<Secret<String>>,
    /// Base URL for the `openai-compatible` provider.
    pub base_url: Option<String>,
    /// System prompt sent to the model.
    #[builder(default = DEFAULT_SYSTEM_PROMPT)]
    pub system_prompt: String,
    /// Use ASCII symbols instead of Unicode symbols.
    pub ascii_symbols: Option<bool>,
    /// Report agent state to Herdr when running inside a Herdr pane.
    #[builder(default = true)]
    pub herdr: bool,
    /// Persistent session storage settings.
    #[builder(default)]
    pub sessions: SessionsSettings,
    /// Theme preset and optional custom color overrides.
    #[builder(default)]
    pub theme: ThemeSettings,
}

/// Persistent session store settings.
#[bonfig::settings]
#[derive(Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct SessionsSettings {
    /// Persist conversations to the session store.
    #[builder(default = true)]
    pub enabled: bool,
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
        assert_eq!(settings.bash_timeout_secs, 120);
        assert_eq!(settings.context_limit, 200_000);
        Ok(())
    }

    #[test]
    fn prompt_symbol_defaults_to_chevron() {
        let settings = Settings::default();
        assert_eq!(settings.prompt_symbol, "❯");
    }

    #[test]
    fn herdr_is_enabled_by_default_and_can_be_disabled() -> bonfig::Result<()> {
        assert!(Settings::default().herdr);
        let settings = Settings::from_toml("model = \"m\"\nherdr = false")?;
        assert!(!settings.herdr);
        Ok(())
    }

    #[test]
    fn sessions_defaults_and_toml_overrides() -> bonfig::Result<()> {
        let defaults = Settings::default();
        assert!(defaults.sessions.enabled);
        assert!(defaults.sessions.dir.is_none());
        assert!(defaults.sessions.max_sessions.is_none());

        let settings = Settings::from_toml(
            "model = \"m\"\n[sessions]\nenabled = false\ndir = \"/tmp/kmet-sessions\"\nmax_sessions = 25",
        )?;
        assert!(!settings.sessions.enabled);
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
    fn missing_model_is_rejected() {
        let settings = Settings::default();
        assert!(settings.model_id().is_err());
    }
}
