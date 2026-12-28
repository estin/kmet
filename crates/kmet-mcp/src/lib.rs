//! Local stdio MCP client for Kmet.
//!
//! This crate owns MCP config parsing, stdio server connections, tool discovery,
//! call timeouts, output limits, and shutdown cleanup. It exposes tool metadata
//! and a dispatch map for Kmet; it does not contain provider or TUI logic.

use std::{
    collections::{BTreeMap, HashMap},
    env, fs,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use rmcp::{
    RoleClient, ServiceExt,
    model::{CallToolRequestParams, CallToolResult, ContentBlock},
    service::RunningService,
    transport::TokioChildProcess,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

const QUALIFIED_PREFIX: &str = "mcp__";
const MAX_QUALIFIED_NAME_CHARS: usize = 64;
const TRUNCATION_MARKER: &str = "\n[output truncated]";

/// User MCP configuration file shape.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct McpConfig {
    /// Familiar `mcpServers` map of local stdio server commands.
    #[serde(rename = "mcpServers", default)]
    pub servers: BTreeMap<String, McpServerConfig>,
}

impl<'de> Deserialize<'de> for McpConfig {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error as _;

        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct RawConfig {
            #[serde(rename = "mcpServers", default)]
            servers: BTreeMap<String, RawServerConfig>,
        }

        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct RawServerConfig {
            #[serde(rename = "type", default)]
            transport: Option<String>,
            #[serde(default)]
            command: Option<String>,
            #[serde(default)]
            args: Vec<String>,
            #[serde(default)]
            env: BTreeMap<String, String>,
            #[serde(default)]
            disabled: bool,
            #[serde(default)]
            url: Option<String>,
        }

        let raw = RawConfig::deserialize(deserializer)?;
        let mut servers = BTreeMap::new();
        for (name, server) in raw.servers {
            if let Some(url) = server.url.filter(|url| !url.trim().is_empty()) {
                return Err(D::Error::custom(format!(
                    "MCP server '{name}' uses remote url '{url}'; only local stdio servers are supported"
                )));
            }
            if let Some(transport) = server.transport.as_deref()
                && !transport.trim().is_empty()
                && !transport.trim().eq_ignore_ascii_case("stdio")
            {
                return Err(D::Error::custom(format!(
                    "MCP server '{name}' uses unsupported transport '{transport}'; only stdio is supported"
                )));
            }
            if server.disabled {
                continue;
            }
            let command = server
                .command
                .filter(|command| !command.trim().is_empty())
                .ok_or_else(|| {
                    D::Error::custom(format!("MCP server '{name}' requires a non-empty command"))
                })?;
            servers.insert(
                name,
                McpServerConfig {
                    command,
                    args: server.args,
                    env: server.env,
                },
            );
        }
        Ok(Self { servers })
    }
}

/// One local stdio MCP server entry from `mcp.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServerConfig {
    /// Program to execute. It runs with local user privileges and is trusted code.
    pub command: String,
    /// Program arguments.
    #[serde(default)]
    pub args: Vec<String>,
    /// Extra environment variables for the server process.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

impl McpConfig {
    /// Parse and validate an MCP config JSON document.
    pub fn from_json(text: &str) -> Result<Self> {
        let config: Self = serde_json::from_str(text).context("parse MCP config JSON")?;
        config.validate()?;
        Ok(config)
    }

    /// Load and validate an MCP config file.
    pub fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("read MCP config {}", path.display()))?;
        Self::from_json(&text).with_context(|| format!("load MCP config {}", path.display()))
    }

    fn validate(&self) -> Result<()> {
        for (name, server) in &self.servers {
            ensure!(!name.trim().is_empty(), "MCP server name must not be empty");
            ensure!(
                !server.command.trim().is_empty(),
                "MCP server '{name}' requires a non-empty command"
            );
        }
        Ok(())
    }
}

/// Default opt-in user config path: `$XDG_CONFIG_HOME/kmet/mcp.json` or `~/.config/kmet/mcp.json`.
#[must_use]
pub fn default_config_path() -> Option<PathBuf> {
    if let Some(dir) = env::var_os("XDG_CONFIG_HOME").filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(dir).join("kmet").join("mcp.json"));
    }
    let home = env::var_os("HOME").filter(|value| !value.is_empty())?;
    Some(PathBuf::from(home).join(".config/kmet/mcp.json"))
}

/// Runtime limits for MCP connections and calls.
#[derive(Debug, Clone)]
pub struct McpOptions {
    pub call_timeout: Duration,
    pub startup_timeout: Duration,
    pub shutdown_timeout: Duration,
    pub max_output_bytes: usize,
}

impl Default for McpOptions {
    fn default() -> Self {
        Self {
            call_timeout: Duration::from_secs(30),
            startup_timeout: Duration::from_secs(30),
            shutdown_timeout: Duration::from_secs(1),
            max_output_bytes: 64 * 1024,
        }
    }
}

/// A discovered MCP tool normalized for model providers.
#[derive(Debug, Clone, PartialEq)]
pub struct McpToolSpec {
    /// Presented model tool name, for example `mcp__server__tool`.
    pub name: String,
    /// Configured server name.
    pub server: String,
    /// Original MCP tool name.
    pub original_name: String,
    /// Human-friendly name for TUI display.
    pub display_name: String,
    pub description: Option<String>,
    /// Provider-neutral input schema normalized with `ante_llm::types::normalize_tool_schema`.
    pub input_schema: Value,
}

/// Per-server connection report for host metadata and diagnostics.
#[derive(Debug, Clone, PartialEq)]
pub struct McpServerReport {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub connected: bool,
    pub tools: Vec<McpToolSpec>,
    pub error: Option<String>,
}

struct ServerConnection {
    client: RunningService<RoleClient, ()>,
}

#[derive(Debug, Clone)]
struct ToolRoute {
    server: String,
    original_name: String,
}

/// Connected MCP servers, discovered tools, and per-server notices.
pub struct McpManager {
    options: McpOptions,
    servers: HashMap<String, ServerConnection>,
    routes: HashMap<String, ToolRoute>,
    tools: Vec<McpToolSpec>,
    reports: Vec<McpServerReport>,
    notices: Vec<String>,
}

impl McpManager {
    /// Connect configured servers from a config file. Missing files yield an empty manager.
    pub async fn connect_path(path: &Path, options: McpOptions) -> Self {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Self::empty(options, Vec::new(), Vec::new());
            }
            Err(error) => {
                let notice = format!("MCP config {} could not be read: {error}", path.display());
                return Self::empty(options, Vec::new(), vec![notice]);
            }
        };
        let config = match McpConfig::from_json(&text)
            .with_context(|| format!("load MCP config {}", path.display()))
        {
            Ok(config) => config,
            Err(error) => {
                let notice = format!(
                    "MCP config {} could not be loaded: {error:#}",
                    path.display()
                );
                return Self::empty(options, Vec::new(), vec![notice]);
            }
        };
        Self::connect_config(&config, options).await
    }

    /// Connect an explicitly configured path, reporting a missing file as a notice.
    pub async fn connect_explicit_path(path: &Path, options: McpOptions) -> Self {
        if !path.is_file() {
            let notice = format!("MCP config {} not found", path.display());
            return Self::empty(options, Vec::new(), vec![notice]);
        }
        Self::connect_path(path, options).await
    }

    /// Connect configured servers concurrently, isolating startup failures per server.
    #[allow(clippy::too_many_lines)]
    pub async fn connect_config(config: &McpConfig, options: McpOptions) -> Self {
        enum StartOutcome {
            Invalid(anyhow::Error),
            Finished(Result<(RunningService<RoleClient, ()>, Vec<rmcp::model::Tool>)>),
        }

        let entries: Vec<(String, McpServerConfig)> = config
            .servers
            .iter()
            .map(|(name, server)| (name.clone(), server.clone()))
            .collect();
        let outcomes = futures_util::future::join_all(entries.iter().map(|(name, server)| {
            let name = name.clone();
            let server = server.clone();
            let options = options.clone();
            async move {
                if let Err(error) = validate_name_part(&name, "server", &name) {
                    return StartOutcome::Invalid(error);
                }
                StartOutcome::Finished(start_server(&name, &server, &options).await)
            }
        }))
        .await;

        let mut manager = Self::empty(options.clone(), Vec::new(), Vec::new());
        for ((name, server), outcome) in entries.into_iter().zip(outcomes) {
            match outcome {
                StartOutcome::Invalid(error) => {
                    let notice = format!("MCP server '{name}' skipped: {error}");
                    manager.notices.push(notice);
                    manager.reports.push(McpServerReport {
                        name,
                        command: server.command,
                        args: server.args,
                        connected: false,
                        tools: Vec::new(),
                        error: Some(error.to_string()),
                    });
                }
                StartOutcome::Finished(Err(error)) => {
                    let notice = format!("MCP server '{name}' failed to start: {error:#}");
                    manager.notices.push(notice);
                    manager.reports.push(McpServerReport {
                        name,
                        command: server.command,
                        args: server.args,
                        connected: false,
                        tools: Vec::new(),
                        error: Some(error.to_string()),
                    });
                }
                StartOutcome::Finished(Ok((client, tools))) => {
                    let mut server_tools = Vec::new();
                    for tool in tools {
                        let original_name = tool.name.to_string();
                        let qualified_name = format!("{QUALIFIED_PREFIX}{name}__{original_name}");
                        if let Err(error) =
                            validate_tool_name(&name, &original_name, &qualified_name)
                        {
                            manager
                                .notices
                                .push(format!("MCP server '{name}' tool skipped: {error}"));
                            continue;
                        }
                        if let Some(existing) = manager.routes.get(&qualified_name) {
                            manager.notices.push(format!(
                                "MCP tool '{qualified_name}' from server '{name}' skipped: duplicate name already provided by server '{}'",
                                existing.server
                            ));
                            continue;
                        }
                        let schema = Value::Object((*tool.input_schema).clone());
                        let input_schema = ante_llm::types::normalize_tool_schema(&schema);
                        let description = tool
                            .description
                            .as_deref()
                            .map(str::trim)
                            .filter(|description| !description.is_empty())
                            .map(ToOwned::to_owned);
                        let title = tool.title.as_deref().or_else(|| {
                            tool.annotations
                                .as_ref()
                                .and_then(|annotations| annotations.title.as_deref())
                        });
                        let display_name = pretty_tool_name(title, &original_name);
                        let spec = McpToolSpec {
                            name: qualified_name.clone(),
                            server: name.clone(),
                            original_name: original_name.clone(),
                            display_name,
                            description,
                            input_schema,
                        };
                        manager.routes.insert(
                            qualified_name,
                            ToolRoute {
                                server: name.clone(),
                                original_name,
                            },
                        );
                        manager.tools.push(spec.clone());
                        server_tools.push(spec);
                    }
                    manager.reports.push(McpServerReport {
                        name: name.clone(),
                        command: server.command,
                        args: server.args,
                        connected: true,
                        tools: server_tools,
                        error: None,
                    });
                    manager.servers.insert(name, ServerConnection { client });
                }
            }
        }
        manager
    }

    fn empty(options: McpOptions, reports: Vec<McpServerReport>, notices: Vec<String>) -> Self {
        Self {
            options,
            servers: HashMap::new(),
            routes: HashMap::new(),
            tools: Vec::new(),
            reports,
            notices,
        }
    }

    /// Discovered MCP tools in stable server order.
    #[must_use]
    pub fn tools(&self) -> &[McpToolSpec] {
        &self.tools
    }

    /// Startup failures and invalid/colliding name notices.
    #[must_use]
    pub fn notices(&self) -> &[String] {
        &self.notices
    }

    /// Metadata for every configured server, including failed servers.
    #[must_use]
    pub fn reports(&self) -> &[McpServerReport] {
        &self.reports
    }

    /// Call a discovered tool by its presented qualified name.
    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<String> {
        let Some(route) = self.routes.get(name) else {
            let available = if self.tools.is_empty() {
                "Bash".to_string()
            } else {
                let mut names = vec!["Bash".to_string()];
                names.extend(self.tools.iter().map(|tool| tool.name.clone()));
                names.join(", ")
            };
            bail!("Unknown tool '{name}'. Available tools: {available}");
        };
        let Some(server) = self.servers.get(&route.server) else {
            bail!("MCP server '{}' is not connected", route.server);
        };
        let arguments = match arguments {
            Value::Null => Map::new(),
            Value::Object(map) => map,
            _ => bail!("MCP tool '{name}' arguments must be a JSON object"),
        };
        let params =
            CallToolRequestParams::new(route.original_name.clone()).with_arguments(arguments);
        let call = server.client.call_tool(params);
        let result = tokio::time::timeout(self.options.call_timeout, call)
            .await
            .map_err(|_| {
                anyhow!(
                    "MCP tool '{name}' timed out after {:.3}s",
                    self.options.call_timeout.as_secs_f64()
                )
            })?
            .map_err(|error| anyhow!("MCP tool '{name}' failed: {error}"))?;
        convert_call_result(name, result, self.options.max_output_bytes)
    }

    /// Disconnect one connected server, stop its process, and remove its tools.
    pub async fn disconnect(&mut self, name: &str) -> Result<()> {
        let Some(mut server) = self.servers.remove(name) else {
            bail!("MCP server '{name}' is not connected");
        };
        let _ = server
            .client
            .close_with_timeout(self.options.shutdown_timeout)
            .await;
        self.routes.retain(|_, route| route.server != name);
        self.tools.retain(|tool| tool.server != name);
        if let Some(report) = self.reports.iter_mut().find(|report| report.name == name) {
            report.connected = false;
            report.tools.clear();
            report.error = Some("disconnected".into());
        }
        Ok(())
    }

    /// Close all server processes and wait briefly for each running service.
    pub async fn shutdown(mut self) {
        for server in self.servers.values_mut() {
            let _ = server
                .client
                .close_with_timeout(self.options.shutdown_timeout)
                .await;
        }
        self.servers.clear();
    }
}

async fn start_server(
    name: &str,
    config: &McpServerConfig,
    options: &McpOptions,
) -> Result<(RunningService<RoleClient, ()>, Vec<rmcp::model::Tool>)> {
    let mut command = tokio::process::Command::new(&config.command);
    command.args(&config.args);
    command.envs(&config.env);
    let (transport, _stderr) = TokioChildProcess::builder(command)
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("spawn command '{}'", config.command))?;
    let deadline = tokio::time::Instant::now() + options.startup_timeout;
    let client = match tokio::time::timeout_at(deadline, ().serve(transport)).await {
        Ok(Ok(client)) => client,
        Ok(Err(error)) => bail!("connect failed: {error}"),
        Err(_) => bail!(
            "connect timed out after {:.3}s",
            options.startup_timeout.as_secs_f64()
        ),
    };
    let mut client = client;
    match tokio::time::timeout_at(deadline, client.list_all_tools()).await {
        Ok(Ok(tools)) => Ok((client, tools)),
        Ok(Err(error)) => {
            let _ = client.close_with_timeout(options.shutdown_timeout).await;
            bail!("tool discovery failed for MCP server '{name}': {error}")
        }
        Err(_) => {
            let _ = client.close_with_timeout(options.shutdown_timeout).await;
            bail!(
                "tool discovery timed out after {:.3}s",
                options.startup_timeout.as_secs_f64()
            )
        }
    }
}

fn validate_name_part(part: &str, kind: &str, server: &str) -> Result<()> {
    ensure!(
        !part.is_empty(),
        "{kind} name for MCP server '{server}' must not be empty"
    );
    ensure!(
        part.chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'),
        "{kind} name '{part}' for MCP server '{server}' contains invalid characters"
    );
    Ok(())
}

/// Convert an MCP tool name or title into a short TUI label.
///
/// MCP `title` wins when present. Otherwise underscores and hyphens become
/// spaces and the first letter is capitalized, so `search_graph` becomes
/// `Search graph`.
#[must_use]
pub fn pretty_tool_name(title: Option<&str>, original_name: &str) -> String {
    if let Some(title) = title.map(str::trim).filter(|title| !title.is_empty()) {
        return title.to_owned();
    }
    humanize_name(original_name)
}

/// Humanize an MCP tool name for TUI display.
#[must_use]
pub fn humanize_name(name: &str) -> String {
    let words: Vec<&str> = name
        .split(|ch: char| ch == '_' || ch == '-' || ch.is_whitespace())
        .filter(|word| !word.is_empty())
        .collect();
    if words.is_empty() {
        return name.trim().to_owned();
    }
    let mut label = words.join(" ");
    let mut chars = label.chars();
    if let Some(first) = chars.next() {
        let mut capitalized = first.to_uppercase().collect::<String>();
        capitalized.push_str(chars.as_str());
        label = capitalized;
    }
    label
}

/// Derive a TUI label from a model-facing MCP tool name.
#[must_use]
pub fn display_tool_name(qualified_name: &str) -> String {
    if let Some(rest) = qualified_name.strip_prefix("mcp__")
        && let Some((_server, tool)) = rest.split_once("__")
    {
        return humanize_name(tool);
    }
    humanize_name(qualified_name)
}

fn validate_tool_name(server: &str, original_name: &str, qualified: &str) -> Result<()> {
    validate_name_part(original_name, "tool", server)?;
    let chars = qualified.chars().count();
    ensure!(
        chars <= MAX_QUALIFIED_NAME_CHARS,
        "qualified tool name '{qualified}' is too long ({chars} characters, maximum {MAX_QUALIFIED_NAME_CHARS})"
    );
    Ok(())
}

fn convert_call_result(
    name: &str,
    result: CallToolResult,
    max_output_bytes: usize,
) -> Result<String> {
    let mut text_parts = Vec::new();
    for block in result.content {
        match block {
            ContentBlock::Text(text) => text_parts.push(text.text),
            ContentBlock::Image(_) => {
                bail!("MCP tool '{name}' returned unsupported image content")
            }
            ContentBlock::Audio(_) => {
                bail!("MCP tool '{name}' returned unsupported audio content")
            }
            ContentBlock::Resource(_) => {
                bail!("MCP tool '{name}' returned an unsupported embedded resource")
            }
            ContentBlock::ResourceLink(_) => {
                bail!("MCP tool '{name}' returned an unsupported resource link")
            }
            _ => bail!("MCP tool '{name}' returned unsupported result content"),
        }
    }
    let text = if text_parts.is_empty() {
        result.structured_content.map_or_else(String::new, |value| {
            serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string())
        })
    } else {
        text_parts.join("\n")
    };
    let text = truncate_output(&text, max_output_bytes);
    if result.is_error.unwrap_or(false) {
        if text.is_empty() {
            bail!("MCP tool '{name}' returned an error");
        }
        bail!("MCP tool '{name}' returned an error: {text}");
    }
    Ok(text)
}

fn truncate_output(text: &str, max_bytes: usize) -> String {
    if max_bytes == 0 {
        return String::new();
    }
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let remaining = max_bytes.saturating_sub(TRUNCATION_MARKER.len());
    if remaining < 2 {
        let budget = if max_bytes > TRUNCATION_MARKER.len() {
            remaining
        } else {
            max_bytes
        };
        let mut end = budget.min(text.len());
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        let mut output = text[..end].to_string();
        if output.len() + TRUNCATION_MARKER.len() <= max_bytes {
            output.push_str(TRUNCATION_MARKER);
        }
        return output;
    }
    let head_budget = remaining / 2;
    let tail_budget = remaining - head_budget;
    let mut head_end = head_budget;
    while head_end > 0 && !text.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = text.len().saturating_sub(tail_budget);
    while tail_start < text.len() && !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    let tail_start = tail_start.max(head_end);
    format!(
        "{}{}{}",
        &text[..head_end],
        TRUNCATION_MARKER,
        &text[tail_start..]
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    const FAKE_SERVER: &str = r#"set -u
if [[ -n "${FAKE_PID_FILE:-}" ]]; then printf '%s' "$$" > "$FAKE_PID_FILE"; fi
if [[ "${FAKE_MODE:-normal}" == "hang_init" ]]; then sleep 30; exit 0; fi
if [[ -n "${FAKE_INIT_DELAY_MS:-}" && "${FAKE_INIT_DELAY_MS}" != "0" ]]; then
  sleep "$(printf '0.%03d' "$FAKE_INIT_DELAY_MS")"
fi
IFS=',' read -r -a tool_names <<< "${FAKE_TOOLS:-echo,error,image,big,structured,slow}"
tools=""
for name in "${tool_names[@]}"; do
  [[ -z "$name" ]] && continue
  title="Fake ${name^}"
  item="{\"name\":\"$name\",\"title\":\"$title\",\"description\":\"Fake $name\",\"inputSchema\":{\"type\":\"object\",\"properties\":{\"text\":{\"type\":\"string\",\"description\":\"Text to echo\"}},\"required\":[\"text\"]}}"
  tools="${tools:+$tools,}$item"
done
list_delay="${FAKE_LIST_DELAY_MS:-0}"
while IFS= read -r line || [[ -n "$line" ]]; do
  [[ -z "${line//[[:space:]]/}" ]] && continue
  id=""
  if [[ $line =~ \"id\"[[:space:]]*:[[:space:]]*([0-9]+) ]]; then id="${BASH_REMATCH[1]}"; fi
  method=""
  if [[ $line =~ \"method\"[[:space:]]*:[[:space:]]*\"([^\"]+)\" ]]; then method="${BASH_REMATCH[1]}"; fi
  case "$method" in
    initialize)
      protocol="2025-06-18"
      if [[ $line =~ \"protocolVersion\"[[:space:]]*:[[:space:]]*\"([^\"]+)\" ]]; then protocol="${BASH_REMATCH[1]}"; fi
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"%s","capabilities":{"tools":{}},"serverInfo":{"name":"fake","version":"1"}}}\n' "$id" "$protocol"
      ;;
    notifications/initialized) ;;
    tools/list)
      if [[ "$list_delay" != "0" ]]; then sleep "$(printf '0.%03d' "$list_delay")"; fi
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[%s]}}\n' "$id" "$tools"
      ;;
    tools/call)
      name=""
      if [[ $line =~ .*\"name\"[[:space:]]*:[[:space:]]*\"([^\"]+)\" ]]; then name="${BASH_REMATCH[1]}"; fi
      arg=""
      if [[ $line =~ \"text\"[[:space:]]*:[[:space:]]*\"([^\"]*)\" ]]; then arg="${BASH_REMATCH[1]}"; fi
      case "$name" in
        slow) sleep 30; printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"late"}],"isError":false}}\n' "$id" ;;
        error) printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"boom"}],"isError":true}}\n' "$id" ;;
        image) printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"image","data":"YWJj","mimeType":"image/png"}],"isError":false}}\n' "$id" ;;
        structured) printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[],"structuredContent":{"ok":true}}}\n' "$id" ;;
        big)
          spaces="$(printf '%500s' '')"
          printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"%s"}],"isError":false}}\n' "$id" "${spaces// /x}"
          ;;
        *) printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"echo:%s"}],"isError":false}}\n' "$id" "$arg" ;;
      esac
      ;;
    *)
      if [[ -n "$id" ]]; then printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"; fi
      ;;
  esac
done
"#;

    fn write_fake_server(temp: &TempDir) -> Result<PathBuf> {
        let path = temp.path().join("fake_mcp.py");
        fs::write(&path, FAKE_SERVER)?;
        Ok(path)
    }

    fn fake_config(
        temp: &TempDir,
        server_name: &str,
        mode: &str,
        tools: Option<&str>,
        pid_file: Option<&Path>,
    ) -> Result<McpConfig> {
        let script = write_fake_server(temp)?;
        let mut env = BTreeMap::new();
        env.insert("FAKE_MODE".into(), mode.into());
        if let Some(tools) = tools {
            env.insert("FAKE_TOOLS".into(), tools.into());
        }
        if let Some(pid_file) = pid_file {
            env.insert("FAKE_PID_FILE".into(), pid_file.display().to_string());
        }
        let mut servers = BTreeMap::new();
        servers.insert(
            server_name.into(),
            McpServerConfig {
                command: "bash".into(),
                args: vec![script.display().to_string()],
                env,
            },
        );
        Ok(McpConfig { servers })
    }

    fn test_options() -> McpOptions {
        McpOptions {
            call_timeout: Duration::from_secs(2),
            startup_timeout: Duration::from_secs(2),
            shutdown_timeout: Duration::from_millis(500),
            max_output_bytes: 64 * 1024,
        }
    }

    fn process_alive(pid: &str) -> bool {
        Path::new("/proc").join(pid).exists()
    }

    async fn wait_for_process_exit(pid: &str) -> bool {
        for _ in 0..100 {
            if !process_alive(pid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        !process_alive(pid)
    }

    #[test]
    fn parses_familiar_config_and_rejects_invalid_shapes() -> Result<()> {
        let config = McpConfig::from_json(
            r#"{
                "mcpServers": {
                    "tools": {
                        "command": "python3",
                        "args": ["server.py", "--flag"],
                        "env": {"TOKEN": "secret"}
                    }
                }
            }"#,
        )?;
        let server = config
            .servers
            .get("tools")
            .ok_or_else(|| anyhow!("missing server"))?;
        assert_eq!(server.command, "python3");
        assert_eq!(server.args, vec!["server.py", "--flag"]);
        assert_eq!(server.env.get("TOKEN").map(String::as_str), Some("secret"));

        assert!(McpConfig::from_json(r#"{"mcpServers":{"x":{"args":[]}}}"#).is_err());
        assert!(McpConfig::from_json(r#"{"mcpServers":{"x":{"command":" "}}}"#).is_err());
        let url_error = McpConfig::from_json(
            r#"{"mcpServers":{"x":{"command":"python3","url":"http://example"}}}"#,
        )
        .err()
        .map_or_else(String::new, |error| format!("{error:#}"));
        assert!(url_error.contains("remote url"));
        let transport_error =
            McpConfig::from_json(r#"{"mcpServers":{"x":{"type":"http","command":"python3"}}}"#)
                .err()
                .map_or_else(String::new, |error| format!("{error:#}"));
        assert!(transport_error.contains("unsupported transport"));

        let compatible = McpConfig::from_json(
            r#"{
                "mcpServers": {
                    "local": {"type": "stdio", "command": "python3", "disabled": false},
                    "off": {"command": "python3", "disabled": true}
                }
            }"#,
        )?;
        assert!(compatible.servers.contains_key("local"));
        assert!(!compatible.servers.contains_key("off"));
        Ok(())
    }

    #[tokio::test]
    async fn discovers_qualified_tools_and_calls_them() -> Result<()> {
        let temp = TempDir::new()?;
        let pid_file = temp.path().join("server.pid");
        let config = fake_config(&temp, "fake", "normal", None, Some(&pid_file))?;
        let manager = McpManager::connect_config(&config, test_options()).await;
        assert!(manager.notices().is_empty(), "{:?}", manager.notices());
        assert_eq!(manager.reports().len(), 1);
        assert!(manager.reports()[0].connected);
        let names: Vec<&str> = manager
            .tools()
            .iter()
            .map(|tool| tool.name.as_str())
            .collect();
        assert!(names.contains(&"mcp__fake__echo"));
        assert!(names.contains(&"mcp__fake__error"));
        let echo = manager
            .tools()
            .iter()
            .find(|tool| tool.original_name == "echo")
            .ok_or_else(|| anyhow!("missing echo tool"))?;
        assert_eq!(echo.description.as_deref(), Some("Fake echo"));
        assert_eq!(echo.display_name, "Fake Echo");
        assert_eq!(echo.input_schema["type"], "object");
        assert!(echo.input_schema["properties"]["text"].is_object());
        assert!(echo.input_schema.get("$schema").is_none());

        let output = manager
            .call_tool("mcp__fake__echo", json!({"text": "hello"}))
            .await?;
        assert_eq!(output, "echo:hello");
        let error = manager
            .call_tool("mcp__fake__error", json!({}))
            .await
            .err()
            .map_or_else(String::new, |error| error.to_string());
        assert!(error.contains("returned an error"));
        assert!(error.contains("boom"));
        let image = manager
            .call_tool("mcp__fake__image", json!({}))
            .await
            .err()
            .map_or_else(String::new, |error| error.to_string());
        assert!(image.contains("unsupported image"));
        let structured = manager
            .call_tool("mcp__fake__structured", json!({}))
            .await?;
        assert!(structured.contains("\"ok\": true"));
        let unknown = manager
            .call_tool("missing", json!({}))
            .await
            .err()
            .map_or_else(String::new, |error| error.to_string());
        assert!(unknown.contains("Unknown tool"));
        let bad_args = manager
            .call_tool("mcp__fake__echo", json!("not-an-object"))
            .await
            .err()
            .map_or_else(String::new, |error| error.to_string());
        assert!(bad_args.contains("JSON object"));

        let pid = fs::read_to_string(&pid_file)?;
        assert!(process_alive(&pid));
        manager.shutdown().await;
        assert!(
            wait_for_process_exit(&pid).await,
            "process {pid} still alive"
        );
        Ok(())
    }

    #[tokio::test]
    async fn disconnect_stops_server_and_removes_tools() -> Result<()> {
        let temp = TempDir::new()?;
        let pid_file = temp.path().join("disconnect.pid");
        let config = fake_config(&temp, "fake", "normal", Some("echo"), Some(&pid_file))?;
        let mut manager = McpManager::connect_config(&config, test_options()).await;
        assert_eq!(manager.tools().len(), 1);
        assert_eq!(
            manager
                .call_tool("mcp__fake__echo", json!({"text": "hi"}))
                .await?,
            "echo:hi"
        );
        let pid = fs::read_to_string(&pid_file)?;
        assert!(process_alive(&pid));
        manager.disconnect("fake").await?;
        assert_eq!(manager.tools().len(), 0);
        assert_eq!(manager.reports().len(), 1);
        assert!(!manager.reports()[0].connected);
        assert_eq!(manager.reports()[0].tools.len(), 0);
        assert_eq!(manager.reports()[0].error.as_deref(), Some("disconnected"));
        let error = manager
            .call_tool("mcp__fake__echo", json!({"text": "hi"}))
            .await
            .err()
            .map_or_else(String::new, |error| error.to_string());
        assert!(error.contains("Unknown tool"));
        assert!(wait_for_process_exit(&pid).await);
        assert!(manager.disconnect("fake").await.is_err());
        manager.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn call_timeout_output_limit_and_startup_timeout() -> Result<()> {
        let temp = TempDir::new()?;
        let config = fake_config(&temp, "fake", "normal", None, None)?;
        let mut options = test_options();
        options.call_timeout = Duration::from_millis(100);
        options.max_output_bytes = 64;
        let manager = McpManager::connect_config(&config, options.clone()).await;
        assert_eq!(manager.notices().len(), 0);
        let big = manager.call_tool("mcp__fake__big", json!({})).await?;
        assert!(big.len() <= 64);
        assert!(big.contains("[output truncated]"));
        let timeout = manager
            .call_tool("mcp__fake__slow", json!({}))
            .await
            .err()
            .map_or_else(String::new, |error| error.to_string());
        assert!(timeout.contains("timed out"));
        manager.shutdown().await;

        let pid_file = temp.path().join("hang.pid");
        let hang = fake_config(&temp, "hang", "hang_init", None, Some(&pid_file))?;
        let mut hang_options = test_options();
        hang_options.startup_timeout = Duration::from_millis(100);
        let manager = McpManager::connect_config(&hang, hang_options).await;
        assert_eq!(manager.tools().len(), 0);
        assert!(
            manager
                .notices()
                .iter()
                .any(|notice| notice.contains("hang") && notice.contains("timed out"))
        );
        assert!(wait_for_process_exit(&fs::read_to_string(&pid_file)?).await);
        manager.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn isolates_startup_failures_and_name_collisions() -> Result<()> {
        let temp = TempDir::new()?;
        let script = write_fake_server(&temp)?;
        let mut servers = BTreeMap::new();
        servers.insert(
            "bad".into(),
            McpServerConfig {
                command: "/definitely/not/a/real/mcp-server".into(),
                args: Vec::new(),
                env: BTreeMap::new(),
            },
        );
        servers.insert(
            "bad name".into(),
            McpServerConfig {
                command: "bash".into(),
                args: vec![script.display().to_string()],
                env: BTreeMap::new(),
            },
        );
        let mut first_env = BTreeMap::new();
        first_env.insert("FAKE_TOOLS".into(), "b__echo,keep".into());
        servers.insert(
            "a".into(),
            McpServerConfig {
                command: "bash".into(),
                args: vec![script.display().to_string()],
                env: first_env,
            },
        );
        let mut second_env = BTreeMap::new();
        second_env.insert("FAKE_TOOLS".into(), "echo".into());
        servers.insert(
            "a__b".into(),
            McpServerConfig {
                command: "bash".into(),
                args: vec![script.display().to_string()],
                env: second_env,
            },
        );
        let mut bad_env = BTreeMap::new();
        bad_env.insert("FAKE_TOOLS".into(), "bad name,good".into());
        servers.insert(
            "valid".into(),
            McpServerConfig {
                command: "bash".into(),
                args: vec![script.display().to_string()],
                env: bad_env,
            },
        );
        let manager = McpManager::connect_config(&McpConfig { servers }, test_options()).await;
        let names: Vec<&str> = manager
            .tools()
            .iter()
            .map(|tool| tool.name.as_str())
            .collect();
        assert!(names.contains(&"mcp__a__keep"));
        assert!(names.contains(&"mcp__a__b__echo"));
        assert!(names.contains(&"mcp__valid__good"));
        assert!(!names.contains(&"mcp__valid__bad name"));
        assert_eq!(
            names
                .iter()
                .filter(|name| **name == "mcp__a__b__echo")
                .count(),
            1
        );
        let notices = manager.notices().join("\n");
        assert!(notices.contains("bad") && notices.contains("failed to start"));
        assert!(notices.contains("bad name") && notices.contains("skipped"));
        assert!(notices.contains("duplicate"));
        assert!(notices.contains("tool name 'bad name'"));
        let reports = manager.reports();
        assert!(
            reports
                .iter()
                .any(|report| report.name == "bad" && !report.connected && report.error.is_some())
        );
        assert!(
            reports
                .iter()
                .any(|report| report.name == "valid" && report.connected)
        );
        manager.shutdown().await;
        Ok(())
    }

    #[test]
    fn truncate_output_keeps_prefix_for_small_limits() {
        let text = "abcdefghijklmnopqrstuvwxyz";
        assert_eq!(truncate_output(text, 0), "");
        assert_eq!(truncate_output(text, 10), "abcdefghij");
        assert_eq!(truncate_output(text, 19), "abcdefghijklmnopqrs");
        let marked = truncate_output(text, 20);
        assert_eq!(marked.len(), 20);
        assert!(marked.ends_with("[output truncated]"));
        assert_eq!(truncate_output("short", 10), "short");
        let long = format!("start-{}-end", "x".repeat(200));
        let sliced = truncate_output(&long, 64);
        assert!(sliced.len() <= 64);
        assert!(sliced.starts_with("start-"));
        assert!(sliced.ends_with("-end"));
        assert!(sliced.contains("[output truncated]"));
    }

    #[tokio::test]
    async fn startup_deadline_is_shared_and_servers_start_concurrently() -> Result<()> {
        let temp = TempDir::new()?;
        let script = write_fake_server(&temp)?;
        let mut servers = BTreeMap::new();
        for name in ["one", "two"] {
            let mut env = BTreeMap::new();
            env.insert("FAKE_INIT_DELAY_MS".into(), "60".into());
            env.insert("FAKE_LIST_DELAY_MS".into(), "60".into());
            servers.insert(
                name.into(),
                McpServerConfig {
                    command: "bash".into(),
                    args: vec![script.display().to_string()],
                    env,
                },
            );
        }
        let mut options = test_options();
        options.startup_timeout = Duration::from_millis(100);
        let manager = McpManager::connect_config(&McpConfig { servers }, options.clone()).await;
        assert_eq!(manager.tools().len(), 0);
        assert_eq!(manager.notices().len(), 2);
        assert!(
            manager
                .notices()
                .iter()
                .all(|notice| notice.contains("timed out"))
        );

        let mut servers = BTreeMap::new();
        for name in ["hang-one", "hang-two"] {
            let mut env = BTreeMap::new();
            env.insert("FAKE_MODE".into(), "hang_init".into());
            servers.insert(
                name.into(),
                McpServerConfig {
                    command: "bash".into(),
                    args: vec![script.display().to_string()],
                    env,
                },
            );
        }
        let mut options = test_options();
        options.startup_timeout = Duration::from_millis(250);
        let started = std::time::Instant::now();
        let manager = McpManager::connect_config(&McpConfig { servers }, options).await;
        let elapsed = started.elapsed();
        assert_eq!(manager.notices().len(), 2);
        assert!(
            elapsed < Duration::from_millis(450),
            "concurrent startup took {elapsed:?}"
        );
        manager.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn missing_invalid_and_valid_config_paths_are_handled() -> Result<()> {
        let temp = TempDir::new()?;
        let missing = temp.path().join("missing.json");
        let manager = McpManager::connect_path(&missing, test_options()).await;
        assert_eq!(manager.tools().len(), 0);
        assert_eq!(manager.notices().len(), 0);
        manager.shutdown().await;

        let manager = McpManager::connect_explicit_path(&missing, test_options()).await;
        assert_eq!(manager.tools().len(), 0);
        assert!(
            manager
                .notices()
                .iter()
                .any(|notice| notice.contains("not found"))
        );
        manager.shutdown().await;

        let invalid = temp.path().join("invalid.json");
        fs::write(&invalid, "{not json")?;
        let manager = McpManager::connect_path(&invalid, test_options()).await;
        assert_eq!(manager.tools().len(), 0);
        assert!(
            manager
                .notices()
                .iter()
                .any(|notice| notice.contains("MCP config"))
        );
        manager.shutdown().await;

        let script = write_fake_server(&temp)?;
        let valid = temp.path().join("mcp.json");
        let config = json!({
            "mcpServers": {
                "file": {
                    "command": "bash",
                    "args": [script.display().to_string()],
                    "env": {"FAKE_TOOLS": "echo"}
                }
            }
        });
        fs::write(&valid, serde_json::to_string(&config)?)?;
        let manager = McpManager::connect_path(&valid, test_options()).await;
        assert!(
            manager
                .tools()
                .iter()
                .any(|tool| tool.name == "mcp__file__echo")
        );
        manager.shutdown().await;
        Ok(())
    }
}
