# Kmet (Кмет)

Kmet is named for a historical Slavic term for a member of the warrior or
noble-retainer class. Its meaning varied by region and period. This project
uses the name for a loyal worker who executes difficult assignments.

While a turn runs, submitted messages queue in order. Kmet sends queued
messages into the turn after the current tool call, or as the next turn when
no tool call follows. The composer stays available for the next message.

Kmet runs a local [FreeHand](https://github.com/microsoft/FreeHand) coding agent in a terminal interface. The model has
one tool, Bash, and manages its own conversation context. The conversation is
stored in a temporary JSON transcript. The model can edit it through Bash to
shorten, reorder, or remove past messages before the next request. The system
prompt and the Bash tool definition stay outside the transcript.

## Why Kmet

Kmet was developed to test a minimal coding agent built around two ideas:

- **[FreeHand](https://github.com/microsoft/FreeHand) harness logic**: Most coding agents hide context management inside the harness (the host program that runs the agent loop) and expose many specialized tools. Kmet gives the model one tool, Bash, and exposes the older conversation history as a JSON file (`$FREEHAND_TRANSCRIPT`). The model controls its own context by editing, shortening, or compacting that file directly through Bash, while the harness protects the stable prefix and recent messages
- **[Ante](https://github.com/AntigmaLabs/ante) as inspiration**: Kmet is inspired by Ante's minimal terminal experience and agent architecture, and reuses its core building blocks (`ante-llm`, `ante-exec`, and `ante-protocol-shape`) to keep the codebase small and focused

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
`--no-sessions` to disable persistence. `-h` or `--help` prints the CLI help.

`--output-format text` (the default) streams assistant text to `stdout` and
writes tool activity, info notices, and errors to `stderr`.
`--output-format json` writes one JSON object to `stdout` with `session_id`,
`text`, `usage`,
`status`, and optional `error` or `reason`. Completed turns exit with code 0.
Failed or interrupted turns exit non-zero after writing the diagnostic to
`stderr`. `Ctrl+C` interrupts the turn, closes the `FreeHand` session, and
exits non-zero.

## Static binary

Linux builds can produce a statically linked, release-optimized binary with
the musl target:

```sh
just static
```

The recipe builds `target/x86_64-unknown-linux-musl/release/kmet`, verifies
with `file` and `ldd` that it is static, and runs `--help` to confirm it starts.
The release profile enables LTO, one codegen unit, symbol stripping, and abort
on panic. GitHub CI builds this artifact and uploads it as
`kmet-x86_64-unknown-linux-musl`.

## Settings

Settings use the `bonfig` layers: defaults, the kmet config file, then `KMET__*`
environment variables. The config file is
`$XDG_CONFIG_HOME/kmet/config.toml` or `~/.config/kmet/config.toml`. Set
`KMET_CONFIG_FILE` to use another path.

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
cargo run
```

Supported providers are `openai`, `anthropic`, `gemini`, and
`openai-compatible`. The provider key comes from `KMET__API_KEY` or the
provider environment variable: `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`,
`GEMINI_API_KEY`, or `LLM_API_KEY` for `openai-compatible`.

Other settings include `effort`, `max_steps`, `context_limit`,
`prompt_symbol`, `ascii_symbols`, `herdr`, `bash_timeout_secs`,
`bash_output_bytes`, `transcript_limit_bytes`, `system_prompt`, `skills`,
and `retry`.
`context_limit` sets the fallback model context window used for the status
line percentage, defaulting to `200000`. At startup Kmet also asks the current
provider's `list_models` endpoint for the model's context limit when available. `prompt_symbol` sets the prompt
shown before input and user messages, defaulting to `❯`. It uses the active
theme accent color.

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

1. Stable prefix: system prompt, global and project `AGENTS.md`, and tool definitions. Built lazily on the first prompt of a session and marked for prompt caching (`cache_ttl`).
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

[context.tools]
include_bash = true
# bash_description = "Run a Bash command in the working directory."
# bash_schema = '{"type":"object","properties":{"command":{"type":"string"}},"required":["command"]}'
# files = ["tools.json"]

# [[context.tools.definitions]]
# name = "CustomTool"
# description = "Tool description"
# input_schema = '{"type":"object","properties":{}}'
```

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

When skills are loaded, the stable prefix gets a compact index with each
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

## Sessions

Kmet saves conversations as JSONL files under `~/.local/share/kmet/sessions`
(or `$XDG_DATA_HOME/kmet/sessions`), in UTC date directories. FreeHand keeps
its editable temporary transcript, and each step is persisted as an append or
a full replacement after a model edit. Provider errors are recorded in the
session file, and resuming a session shows the last recorded error.

```toml
[sessions]
enabled = true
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
under the sessions directory.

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

Customize keys in `[keys]` using Helix notation (`C-` for Ctrl, `A-` for Alt, `S-` for Shift). Bind a key to a command name, a sequence of commands, `no_op` to unbind a default, or `:command` to run a slash command:

```toml
[keys]
"C-t" = "no_op"
"A-t" = "next_theme"
"C-p" = ":model"
"C-s" = ":sessions"
"C-k" = ["clear_input", ":clear"]
```

Run `/keybindings` (or `/keys`) in Kmet to inspect all active keybindings in a read-only popup.

## Bash

Kmet runs Bash directly without approval prompts. Bash runs with your account
access and environment, not in a sandbox.

## Controls

- `Enter`: send the prompt
- `Shift+Enter` or `Alt+Enter`: insert a newline
- `Ctrl+G`: edit the draft prompt in `$VISUAL` or `$EDITOR`
- `Ctrl+O`: expand or collapse thinking summaries and tool output
- `Esc`: interrupt a running turn or clear the draft
- `Ctrl+C`: interrupt a running turn, or exit when idle
- `Ctrl+T`: cycle Dark, Midnight, and Light themes
- `PgUp` / `PgDn`: scroll the conversation
- `Drag in the conversation`: select text with the mouse and copy it on release
- `/editor`: edit the draft prompt
- `/copy`: copy the last model output to the clipboard
- `/clear`: start a fresh conversation
- `/model` (or `/models`): choose a model interactively, adjust its effort
  slider with Left/Right, and press Enter to apply both; `/model <id>` sets the
  model directly
- `/session` (or `/sessions`): open the session browser to filter, search content, switch sessions, or archive a session with `Ctrl+A`/`Delete` after confirmation
- `/rename <name>`: rename the current session
- `/resume <id>`: resume a saved session
- `/search <query>`: search session content
- `/delete <id>`: delete a saved session
- `/export <id> <md|json|jsonl> [path]`: export a session
- `/skills`: list loaded skills in a read-only popup
- `/skill <name> [args]`: use a loaded skill in the conversation
- `/<name> [args]`: use a loaded skill directly
- `/keybindings` (or `/keys`): view all active keybindings in a read-only popup
- `/help`: view all slash commands in a read-only popup
- `/quit`: exit

Quitting removes the temporary transcript.
