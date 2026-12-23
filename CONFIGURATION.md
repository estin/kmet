# Kmet configuration

[Back to the README](README.md)

These examples use the `kmet` binary from [GitHub Releases](https://github.com/estin/kmet/releases). Put it on your `PATH` before running them.

- [Providers and authentication](#providers-and-authentication)
- [General settings](#general-settings)
- [Context](#context)
- [Skills](#skills) and [MCP](#mcp)
- [Retries](#retries) and [command summaries](#command-summaries)
- [Sessions](#sessions), [themes](#themes), and [keybindings](#keybindings)
- [Non-interactive mode](#non-interactive-mode) and [controls](#controls)

## Configuration files and overrides

Kmet loads defaults first, then `$XDG_CONFIG_HOME/kmet/config.toml` (or
`~/.config/kmet/config.toml`). Set `KMET_CONFIG_FILE` to load another file on
top of the default file. `KMET__*` environment variables override both files.

## Providers and authentication

Example config for a local OpenAI-compatible server such as CLIProxyAPI:

```toml
provider = "openai-compatible"
base_url = "http://127.0.0.1:8317/v1"
model = "a6api-free:gpt-6.2-sol"
```

Or use environment variables:

```sh
KMET__PROVIDER=openai-compatible \
KMET__BASE_URL=http://127.0.0.1:8317/v1 \
KMET__MODEL=a6api-free:gpt-6.2-sol \
kmet
```

Supported providers are `openai`, `anthropic`, `gemini`, and
`openai-compatible`. The provider key comes from `KMET__API_KEY` or the
provider environment variable: `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`,
`GEMINI_API_KEY`, or `LLM_API_KEY` for `openai-compatible`.

Named provider profiles let one configuration hold several providers and
accounts. `provider` selects a profile name or a built-in provider kind:

```toml
provider = "work"
model = "company-model"

[providers.work]
kind = "openai-compatible"
base_url = "https://llm.example.com/v1"
api_key_env = "COMPANY_LLM_KEY"
auth = "bearer"
```

A profile defines its protocol with `kind`, an optional endpoint with
`base_url`, and where its key comes from with `api_key_env`. The
`openai-compatible` kind needs `base_url` unless the legacy `base_url` or
`LLM_BASE_URL` value is set. The built-in kinds keep their official endpoint
unless the profile overrides `base_url`.

Authentication is per profile:
- `auth = "default"` keeps the provider behavior: built-in keys stay on
  `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `GEMINI_API_KEY`, or `LLM_API_KEY`,
  while `openai-compatible` can run without a key if `api_key_env` is unset
- `auth = "none"` sends no credential, for a trusted local server
- `auth = "bearer"` sends `Authorization: Bearer <key>`
- `auth = "header"` sends the key in `auth_header`, for example `x-api-key`

Kmet tries `api_key_env` first, then the shared `api_key` (including its
`KMET__API_KEY` override), then the provider-specific environment variable.
If you set `api_key_env` and no source provides a key, Kmet stops at startup
unless `auth = "none"`. Prefer environment variables over keys in TOML.
Use HTTPS for remote endpoints that receive credentials.

Use `--provider <name>` and `--model <id>` for a one-off provider or model
selection. They override the settings for this process only.

## General settings

Other settings include `effort`, `max_steps`, `context_limit`,
`context_usage_direction`, `output_mode`, `prompt_symbol`, `ascii_symbols`,
`herdr`, `bash_timeout`, `bash_output_bytes`, `transcript_limit_bytes`,
`system_prompt`, `skills`, `mcp`, and `retry`. Timeout and delay settings use
humantime strings such as `"30s"`, `"2m"`, or `"1500ms"`.
`context_limit` sets the fallback model context window used for the status
line percentage, defaulting to `1000000`. `context_usage_direction` sets the
status line percentage direction: `used` counts up from `0%` to `100%`, while
`remaining` counts down from `100%` to `0%`. Restored sessions initialize the
status line with an estimated context usage from the restored messages. At
startup Kmet also asks the current provider's `list_models` endpoint for the
model's context limit when available, and the models.dev catalog lookup can
fill in the limit by canonical model name.
Before each request, Kmet estimates the input size and limits `max_tokens`
when the estimate leaves enough room for a response. If the provider rejects
the request because the context is too large, Kmet gives the model one chance
to shorten `$FREEHAND_TRANSCRIPT` with Bash before retrying.
`output_mode` selects how the conversation shows thinking and tool calls:
`standard` (the default) shows each tool call with a short preview, `focus`
folds consecutive calls to the same tool into one line with the call count,
total time, and the currently running command, and `full` expands all thinking
and tool output. `Ctrl+O` toggles between `full` and the configured mode. When
`output_mode = "full"` is configured, `Ctrl+O` collapses to `standard`.
`prompt_symbol` sets the prompt shown before input and user messages, defaulting
to `❯`. It uses the active theme accent color.

Kmet uses [models.dev](https://models.dev/) to fill in model names, context
limits, available effort levels, and standard input and output prices in
`/model`. It uses
reported token counts and catalog prices to estimate cost in `[harness]` notes.
For a proxy model such as `opencodego-fx:deepseek-v4.1-flash`, Kmet looks up
prices from the named upstream provider. The proxy can charge a different rate.
If Kmet cannot match a model to its provider, it leaves cost unknown.

Kmet caches the catalog for three hours in
`$XDG_CACHE_HOME/kmet/models.dev/catalog.json` or
`~/.cache/kmet/models.dev/catalog.json`. If a refresh fails, Kmet uses the last
valid copy. The catalog request does not send API keys or conversation data.

When Kmet runs inside a Herdr pane (`HERDR_ENV=1`), it reports idle and
working state to Herdr and releases the pane on exit. This is enabled by
default; set `herdr = false` in the config or `KMET__HERDR=false` to disable it.

## Context

Kmet splits each model request into three zones:

1. Stable prefix: system prompt, global and project `AGENTS.md`, skills, tool definitions, and optional deterministic environment data. Built lazily on the first prompt of a session and marked for prompt caching (`cache_ttl`).
2. Editable context: older conversation history in `$FREEHAND_TRANSCRIPT`.
3. Recent context: latest messages and tool results kept outside `$FREEHAND_TRANSCRIPT` so edits to older history cannot drop them.

After each model response and any Bash calls, Kmet saves a separate `[harness]`
note in the conversation. The note reports the last context size, the model's
context limit when known, token totals, and elapsed time. It does not change
the stable prefix. The model can remove older notes from the editable transcript.
Kmet tracks totals and elapsed time from the start of the current process. They restart when you resume a session.

Configure each part under `[context]` (or with `KMET__CONTEXT__*` environment variables):

```toml
[context]
cache_ttl = "short" # short, long, or off
recent_messages = 2
offload_output_bytes = 8192 # save larger tool outputs to files in the session outputs directory; 0 disables
offload_preview_bytes = 1024 # total head and tail preview bytes in the offloaded output stub
show_prefix_summary = true # print constructed prefix info on first prompt in a new session

[context.system_prompt]
# text = "Custom inline system prompt"
# file = "~/.config/kmet/system.md"
# append = "Extra instructions"
# append_files = ["~/.config/kmet/extra.md"]

[context.global_agents]
enabled = true
# paths = ["~/.config/kmet/AGENTS.md", "~/.agents/AGENTS.md", "~/AGENTS.md"]

[context.project_agents]
enabled = true
# paths = ["AGENTS.md"]
filenames = ["AGENTS.md"]
walk_ancestors = true

[context.environment]
enabled = true # add OS, arch, shell, git root, Nix, flake.nix, CLI tools, and session time to the prefix

[context.tools]
include_bash = true
# bash_description = "Run a Bash command in the working directory."
# bash_schema = '{"type":"object","properties":{"command":{"type":"string"}},"required":["command"]}'
```

Tool results larger than `context.offload_output_bytes` are saved under the
session transcript directory in `outputs/` instead of entering the model
context directly. The tool result keeps a byte and line count, the absolute
file path, and a UTF-8-safe head and tail preview. Bash receives this directory
as `$FREEHAND_OUTPUTS`. Failed commands keep their exit code or timeout prefix
outside the stub, and a write failure falls back to the inline output.
`bash_output_bytes` defaults to 1 MiB (1048576) for Bash capture.

Kmet includes the Bash tool by default. Tool files and inline definitions may
override the Bash description or schema, but any other static tool name is
rejected. Opt-in local stdio MCP tools add separate `mcp__<server>__<tool>`
definitions; see [MCP](#mcp).

When `global_agents.paths` is empty, Kmet checks `$XDG_CONFIG_HOME/kmet/AGENTS.md` (or `~/.config/kmet/AGENTS.md`), `~/.agents/AGENTS.md`, and `~/AGENTS.md`. When `project_agents.paths` is empty, Kmet searches from the Git root down to the current directory for each name in `project_agents.filenames`.

## Skills

Kmet discovers skills at startup from `SKILL.md` files under skill roots.
Each immediate child directory of a root may contain a `SKILL.md` file. The
file starts with YAML frontmatter for `name` and `description`, followed by a
markdown body. Kmet does not walk into reference folders.

```toml
[skills]
enabled = true
paths = []
```

When `paths` is empty, Kmet scans these default roots from low to high
priority:

1. `~/.ante/skills`
2. `~/.agents/skills`
3. `~/.claude/skills`
4. `$XDG_CONFIG_HOME/kmet/skills`, or `~/.config/kmet/skills`
5. `.ante/skills`, `.claude/skills`, `.agents/skills`, `.kmet/skills` in
   each directory from the Git root down to the current directory

A later root replaces an earlier skill with the same name. A relative path in
`paths` resolves from the current directory, and a leading `~/` expands to
`$HOME`. Set `enabled = false` to disable skill discovery.

When skills are loaded, the stable prefix gets a short index with each
skill name, one-line description, and absolute `SKILL.md` path. The model can
read a path with Bash when it needs the full instructions. The skill body
does not go into the system prompt or stable prefix. It enters the transcript
only when you invoke the skill.

- `/skills`: list loaded skills in a read-only popup
- `/skill <name> [args]`: expand the selected skill body into a user message
- `/<name> [args]`: invoke a loaded skill directly

Built-in commands win when a skill has the same name. For example, `/model`
stays the built-in command when a skill is also named `model`, and
`/skill model` still invokes that skill.

## MCP

Kmet can connect to local stdio MCP servers and expose their tools to the model.
This feature is opt-in and disabled by default. When `[mcp] enabled` is false or
unset, Kmet does not read the MCP config file and does not spawn any server.

```toml
[mcp]
enabled = false              # set true to opt in
# config_path = "~/.config/kmet/mcp.json"
timeout = "30s"              # startup and one tool call timeout
max_output_bytes = 65536     # maximum bytes returned from one MCP tool call
```

The default config path is `$XDG_CONFIG_HOME/kmet/mcp.json` or
`~/.config/kmet/mcp.json`. It uses the familiar `mcpServers` shape:

```json
{
  "mcpServers": {
    "files": {
      "command": "my-mcp-server",
      "args": ["--stdio"],
      "env": {"LOG_LEVEL": "warn"}
    }
  }
}
```

Only local stdio servers are supported. Kmet does not read project `.mcp.json`
files. Configured server commands run with your local user privileges and are
trusted code.

When enabled, Kmet connects and discovers tools at session start and before
building the stable prefix, so MCP tools are in the model tool list from the
first request and stay stable for prompt caching. The first-prompt prefix notice
lists only base tools under `Tools` and adds `MCP: <server>, <server>` for
connected enabled servers. Presented tool names are collision-safe qualified
names such as `mcp__files__read`. Invalid or duplicate names are reported and
skipped without blocking Bash or other working servers. Per-server startup
failures are shown as notices; other servers and Bash continue.

Run `/mcp` to list configured enabled MCP servers. A green dot marks a server
that is enabled and connected now. Press Enter on a server to see its exposed
tools and the disconnect option; press `d`, `x`, or `Delete` to disconnect it.

Text results from MCP tools are converted to tool results. Unsupported result
content such as images or embedded resources returns a clear tool error. Calls
are bounded by `timeout` and `max_output_bytes`. Kmet never executes MCP
output as commands. Server processes are closed on session shutdown and
cancellation.

## Retries

Kmet retries transient LLM provider failures such as rate limits, overload,
server errors, timeouts, and broken streams. A retry waits for the provider's
`Retry-After` value when it is present, or uses exponential backoff from 1
second up to 60 seconds. Terminal failures such as bad credentials or invalid
requests are not retried.

```toml
[retry]
enabled = true
max_retries = 3
```

`max_retries` counts retries after the first request attempt. Set
`enabled = false` to fail on the first error.

## Command summaries

Kmet can add a short one-line summary to each Bash call and use the first
valid summary as a fallback session title. The feature is off by default.
Kmet also skips command summaries when `output_mode = "focus"`.
The release binary supports `local`, `daemon`, and `http` modes.

`local` and `daemon` modes also need a compatible ONNX Runtime native library
at runtime. Kmet uses the `ort` crate with dynamic loading, so the Kmet binary
does not embed ONNX Runtime, and `command-summary fetch` downloads only the
model, tokenizer, and model config. Install ONNX Runtime from a system package
or use the library shipped with a Python `onnxruntime` wheel. Kmet resolves the
library in this order:

1. `[command_summary].onnxruntime_lib`
2. `ORT_DYLIB_PATH`
3. `libonnxruntime.so` from the system dynamic loader, such as `LD_LIBRARY_PATH`
   or the system library path

Keep `libonnxruntime.so` and `libonnxruntime_providers_shared.so` from the same
ONNX Runtime installation together.

```toml
[command_summary]
enabled = false
mode = "disabled" # disabled, local, daemon, or http
# model_dir = "/path/to/model"
# prompt_template = "codet5" # codet5 for CodeT5 terminal describer, chatml for Qwen/SmolLM2, plain for Flan-T5
# base_url = "https://api.openai.com/v1"
# api_key = "sk-..."
# model = "gpt-4o-mini"
timeout = "2s"
max_input_tokens = 512
max_new_tokens = 24
# worker_threads = 4 # unset uses 1/3 of available CPU threads
# socket_path = "/run/user/1000/kmet/command-summary.sock"
# daemon_command = "kmet summaryd"
# onnxruntime_lib = "/path/to/libonnxruntime.so"
min_command_duration = "3s"
slow_inference = "1500ms"
pause_after_slow = "5m"
```

To download the default ONNX model
(`Mitchins/codet5-small-terminal-describer-ONNX`, int8 encoder and decoder
files plus its RoBERTa tokenizer files) into `~/.cache/kmet/command-summary-model`
(or `[command_summary].model_dir`), run:

```sh
kmet command-summary fetch
```

`local` and `daemon` modes default `model_dir` to
`$XDG_CACHE_HOME/kmet/command-summary-model` (or
`~/.cache/kmet/command-summary-model`) when unset. The default model is
`Mitchins/codet5-small-terminal-describer-ONNX` with the `codet5` prompt
template and `max_input_tokens = 512`. For decoder-only ONNX models the
directory needs the configured `model_file`, `tokenizer.json`, and `config.json`.
Encoder-decoder models are detected from `config.json` (`is_encoder_decoder` or
`model_type = "t5"`) and need `encoder_model.onnx`, `decoder_model.onnx`,
`tokenizer.json` (or `vocab.json` and `merges.txt`), `tokenizer_config.json`
for added tokens, and `config.json`; `model_file` is not required for them.
Set `prompt_template` to the template the model expects: `codet5` (default,
`describe: <command>`, for the CodeT5 terminal describer), `chatml` (for Qwen
and SmolLM2), or `plain` (instruction text without chat markers, for Flan-T5).
`local` mode loads one ONNX model and tokenizer per Kmet process. `daemon` mode sends OpenAI
`/v1/chat/completions` requests to a shared `kmet summaryd` process over a
Unix socket under `$XDG_RUNTIME_DIR/kmet/`, starts it on first use with
`kmet summaryd --socket ...`, and keeps one model and one shared cache for all
Kmet processes. Override the autostart command with
`[command_summary].daemon_command` (a command string or argument array) or the
`KMET_COMMAND_SUMMARYD` environment variable. You can also run
`kmet summaryd --socket <path> --config <json-file>` manually. `http` mode sends `/v1/chat/completions`
requests to an external OpenAI-compatible HTTP endpoint configured with
`base_url`, optional `api_key`, and optional `model`. `worker_threads` is optional: when unset, Kmet uses one third of the
available CPU threads (minimum one, so 12 CPUs gives 4 workers). The legacy
`max_chars` setting is accepted but ignored: summary length is not limited.
The compact tool view truncates long summaries, and expanding the tool with
`Ctrl+O` or a click shows the full summary text. Kmet summarizes only commands
that run at least `min_command_duration`. The summary request
starts asynchronously after that threshold while the command is still running,
does not wait for the command result, measures request duration on the Kmet
side, and logs load failures, request errors, and slow requests to the session
log under `[command_summary]`. If a request takes
longer than `slow_inference`, Kmet pauses new summary requests for
`pause_after_slow` (5 minutes by default) to reduce load. The raw Bash
command always stays in the transcript, and any failure falls back to the raw
command.

## Sessions

Kmet saves conversations as JSONL files under `~/.local/share/kmet/sessions`
(or `$XDG_DATA_HOME/kmet/sessions`), in UTC date directories. The live editable
transcript for each session lives under `sessions/transcripts/<session-id>/`
and survives restarts. Each step is persisted to the JSONL session as an append
or a full replacement after a model edit. Provider errors are recorded in the
session file, and resuming a session shows the last recorded error.

```toml
[sessions]
enabled = true
show_list_on_startup = true # show the session list on startup with "<new session>" first
# dir = "/custom/path/to/sessions"
# max_sessions = 200
```

Disable persistence with `sessions.enabled = false`, `--no-sessions`, or
`KMET__SESSIONS__ENABLED=false`. Start with another session using
`kmet --resume <id>` or resume the latest session for the current directory
with `kmet --continue`. The session list shows rough ages in one unit such as
`3h` or `2d`, and hovering a session shows its absolute created and last-turn
dates at the bottom. In the session list, `Ctrl+A` or `Delete` asks to confirm
archiving the selected session, then moves it into the `archive/` directory
under the sessions directory. By default, startup opens the session list with
`<new session>` as the first item; set `show_list_on_startup = false` to start
directly in a new session. Only one Kmet instance can hold a session active
for writing at a time. Other instances that open the same session get a
read-only copy: they can view and export it, but cannot send messages or change
its title or model.

## Themes

Themes use semantic color names. Pick a built-in preset and optionally override
colors with `#RRGGBB` values or terminal color names:

```toml
[theme]
preset = "dark" # dark, midnight, or light
# accent = "#d98236"
# cursor = "#d98236"
# prompt_background = "#38200d"
```

## Keybindings

Customize keys in `[keys]` using Helix notation (`C-` for Ctrl, `A-` for Alt, `S-` for Shift). Bind a key to a command name, a sequence of commands (a macro), `no_op` to unbind a default, or `:command` to run a slash command. Prefix a key with a context to scope it: `global:`, `shared:`, `composer:` (aliases `conversation:`, `main:`), `picker:`, `browser:`, `queue:`, `mcp:`, or `popup:`. Unqualified keys keep the existing main-conversation behavior.

Split key strokes with spaces to make a key chain, or use a nested table like Helix. For example both forms below bind `g` followed by `g` to line start and `g` followed by `e` to line end:

```toml
[keys]
"composer:g g" = "move_line_start"
"composer:g e" = "move_line_end"

[keys."composer:z"]
"z" = "clear_input"
"x" = "clear_input"
```

Context names can also be section tables, for example:

```toml
[keys.global]
"C-c C-c" = "no_op"
"C-c C-x" = "exit"

[keys.composer]
"A-x" = "exit"
```

Nested chain tables also work inside a context section:

```toml
[keys.global."C-c"]
"C-c" = "no_op"
"C-x" = "exit"
```

When the first stroke of a chain is pending, a popup in the bottom-right corner lists the remaining strokes and their commands. A stroke that does not match any continuation cancels the chain and is handled normally. A shorter binding may share its prefix with longer chains: the shorter binding runs on the first stroke and the chains remain available for the next stroke. Bind a chain to `no_op` to remove it.

```toml
[keys]
"C-t" = "no_op"                 # legacy unqualified main binding
"A-t" = "next_theme"
"picker:C-j" = "move_down"
"picker:C-k" = ["clear_query", "move_down"]
"browser:tab" = "toggle_search"
"browser:C-a" = "archive"
"queue:D" = "queue_remove_all"
"popup:g" = "home"
"composer:C-g" = "open_editor"
"global:C-q" = "show_queue"
"shared:C-r" = "page_down"
```

Every binding has a context. In a picker, browser, queue, MCP list, or popup, key resolution is deterministic and uses this order:

1. Active widget binding, for example `picker:C-j` or `queue:Del`
2. Shared navigation binding, for example arrows, `PageUp`/`PageDown`, `Home`/`End`, `Esc`, or `Ctrl+C`
3. Safe global binding, for example `Ctrl+T`, `Ctrl+O`, or effort shortcuts

An explicit `no_op` in a higher layer stops resolution instead of falling through. Printable text in a picker or browser edits the query unless the active widget context binds that key first. Plain-character global bindings do not fire inside widgets, and a binding for another context never runs in the active widget. Invalid context/action pairs, such as `picker:C-a = "archive"`, are rejected at startup with a `Keybindings configuration` error and the defaults remain active. Macros are accepted when every command is valid in the binding context. Destructive bindings still go through the existing confirmation flow.

The `/keybindings` (or `/keys`) popup lists the same context sections as the registry, with key, action, context, and description columns. `*` marks custom overrides; an unbound default is shown as `unbound *`. Chain bindings show all strokes separated by spaces, such as `g g`.

### Global

Actions available in the composer and, where safe, in widgets: `C-c` `interrupt`, `C-c C-c` `exit`, `C-o` `toggle_output`, `C-q` `show_queue`, `C-t` `next_theme`, `A-.` `increase_effort`, `A-,` `decrease_effort`.

The default exit gesture is the key chain `C-c C-c` (`"global:C-c C-c" = "exit"`). Change it to another chain such as `"global:C-c C-x" = "exit"`, or bind a single key such as `"global:C-x" = "exit"`. To remove the default chain, set `"global:C-c C-c" = "no_op"`. `quit` and `exit_kmet` are aliases for `exit`; `interrupt_or_quit` and `interrupt_or_exit` are aliases for `interrupt`.

### Composer

Main conversation and prompt editor defaults: `ret` `submit`, `S-ret`/`A-ret`/`C-j` `insert_newline`, `esc` `interrupt_or_clear`, `C-d` `quit_if_empty`, `C-g` `open_editor`, cursor and history movement, `backspace`/`del`, and page scrolling.

### Picker

Model and skill picker defaults: `ret` `accept`, `left`/`right` `move_left`/`move_right` for the effort slider, `C-u` `clear_query`, `backspace` `delete_query_char`, plus shared navigation. `Tab` is not bound in this context, and printable characters edit the filter.

### Browser

Session and model browser defaults: `ret` `accept`, `tab` `toggle_search`, `C-a`/`del` `archive`, `C-u` `clear_query`, `backspace` `delete_query_char`, plus shared navigation. `archive` uses the session archive confirmation.

### Queue

Queued-messages list defaults: `ret`/`v` `show_details`, `q` `cancel`, `d`/`del` `queue_remove`, `D`/`C-x`/`C-d` `queue_remove_all`, `j`/`k` `move_down`/`move_up`, plus shared navigation. Removing multiline or ambiguous messages and removing all still use the queue confirmation.

### MCP

MCP server list defaults: `ret`/`v` `show_details`, `d`/`x`/`del` `disconnect`, `q` `cancel`, plus shared navigation. Disconnect stops the selected server process and removes its tools from later calls.

### Popup

Read-only popup defaults: `ret`/`q` `cancel`, `j`/`k` `move_down`/`move_up`, `g`/`G` `home`/`end`, `C-u`/`C-d` `page_up`/`page_down`, `y` `copy_popup` (aliases `copy`, `copy_info`, `copy_popup_content`), plus shared navigation. `copy_popup` copies the popup rows as text, and formats two-column rows as `Field: value`.

## Bash

Kmet runs Bash directly without approval prompts. Bash runs with your account
access and environment, not in a sandbox.

## Non-interactive mode

Run one prompt without the TUI with `-p` or `--print`:

```sh
kmet -p "Explain the failing test"
cat src/lib.rs | kmet -p "Review this code"
kmet -p "Summarize the changes" --output-format json
```

The prompt can be positional or piped on `stdin`. When both are present, Kmet
joins the argument and piped text with a blank line. A prompt can start with
`/skill <name> [args]` or `/<skill> [args]` to expand a loaded skill. Use
`--resume <id>` or `--continue` to continue a saved session, and
`--no-sessions` to disable persistence. `-h` or `--help` prints the CLI help,
and `-V` or `--version` prints the version.

`--output-format text` (the default) streams assistant text to `stdout` and
writes tool activity, info notices, and errors to `stderr`.
`--output-format json` writes one JSON object to `stdout` with `session_id`,
`text`, `usage`,
`status`, and optional `error` or `reason`. Completed turns exit with code 0.
Failed or interrupted turns exit non-zero after writing the diagnostic to
`stderr`. `Ctrl+C` interrupts the turn, closes the `FreeHand` session, and
exits non-zero.

## Controls

- `Enter`: send the prompt
- `Shift+Enter` or `Alt+Enter`: insert a newline
- `Ctrl+G`: edit the draft prompt in `$VISUAL` or `$EDITOR`
- `Ctrl+O`: toggle full thinking and tool output, returning to the configured `output_mode`
- Paste large text into the composer: 5 or more lines or 300 or more characters collapse to a token such as `[Pasted text #1 +8 lines]`, and submit expands the original text
- `Ctrl+Q`: open the queued messages list while a turn runs
- `Esc`: interrupt a running turn or clear the draft
- `Ctrl+C`: interrupt a running turn. The default `Ctrl+C` then `Ctrl+C` chain exits (or use `/exit`). Configure the exit chain in `[keys]`
- `Ctrl+T`: cycle Dark, Midnight, and Light themes
- `y` in a read-only popup: copy its content to the clipboard
- `Alt+.` / `Alt+,`: increase or decrease model reasoning effort
- `PgUp` / `PgDn`: scroll the conversation
- `Drag in the conversation`: select text with the mouse and copy its Markdown source on release
- `/editor`: edit the draft prompt
- `/copy`: copy the last model output to the clipboard
- `/clear`: start a fresh conversation
- `/model` (or `/models`): choose a model interactively, adjust its effort
  slider with Left/Right, and press Enter to apply both; `/model <id>` sets the
  model directly
- `/session` (or `/sessions`): open the session browser to filter, search content, switch sessions, or archive a session with `Ctrl+A`/`Delete` after confirmation
- `/mcp`: list configured enabled MCP servers with a green dot for enabled and connected servers, open a server's tools, and disconnect it with `d`, `x`, or `Delete`
- `/queue` (or `/queued`): open the queued messages list, also available with `Ctrl+Q` or the `show_queue` keybinding command while a turn runs. Use `Up`/`Down` to move, `Enter` to view the full original text, `d`/`Delete` to remove the selected item, `Ctrl+X`/`Ctrl+D` or `Shift+D` to remove all, and `Esc` to close. Multiline, duplicate, long, or similar-prefix messages ask for confirmation before removal, and removing all always asks. Items are tracked by queue id, not by text, so duplicate text stays safe. A message already handed to the agent cannot be removed. The widget refreshes its count and closes when the queue becomes empty
- `/rename <name>` (or `/name <name>`): rename the current session. It runs immediately even while a turn or tool call is running
- `/resume [id]`: open the session browser without an id, or resume a saved session by id
- `/info`: show current session id, model, effort, context usage, project, branch, loaded skill count, connected MCP servers, session store, and command summary status. It opens immediately even while a turn or tool call is running. Press `y` in the popup to copy the info text
- `/logs` (or `/log`): show recent session log lines and the absolute path to the session log file (`session.log` in the session directory) in a full-width viewer. It opens immediately even while a turn or tool call is running. Press `y` to copy the log file path
- `/search <query>`: search session content
- `/delete <id>`: delete a saved session
- `/export [id] [md|json|jsonl] [path]`: export a session; defaults to the current session, and infers the format from the path extension when omitted
- `/skills`: list loaded skills in a read-only popup
- `/skill <name> [args]`: use a loaded skill in the conversation
- `/<name> [args]`: use a loaded skill directly
- `/keybindings` (or `/keys`): view keybindings grouped by context in a read-only popup
- `/help`: view all slash commands in a read-only popup
- `/exit` (or `/quit`): exit

Quitting removes the temporary transcript when sessions are disabled. With sessions enabled, the transcript stays in the session store.
