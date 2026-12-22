# Kmet (Кмет)

Kmet is a terminal coding agent with one agent loop, one built-in tool, and
no subagents. It runs on your machine and connects to the model provider you
choose.

## How it works

Kmet follows [FreeHand](https://github.com/microsoft/FreeHand). The harness,
the program that runs the agent loop, gives the model Bash and an editable
JSON file for older messages (`$FREEHAND_TRANSCRIPT`). The model decides what
to keep or shorten. Kmet keeps the system prompt, tool definitions, and recent
messages outside that file so edits cannot remove them.

There is no built-in delegation or subagent manager. Bash is the only built-in
model tool. If you need more tools, you can connect local servers through the
[Model Context Protocol (MCP)](CONFIGURATION.md#mcp). MCP is off by default.

Bash runs with your account permissions, without a sandbox or approval prompts.

## Key features

- Terminal interface with streaming responses, a prompt queue, and keyboard-first controls
- Saved sessions you can resume, search, or export
- One-shot execution with text or JSON output for scripts
- Built-in support for OpenAI, Anthropic, Gemini, and OpenAI-compatible servers, with named provider profiles
- Optional skills, local MCP tools, and short Bash command summaries

## Get started

Download the Linux binary from [GitHub Releases](https://github.com/estin/kmet/releases).
If you already exported `OPENAI_API_KEY`, try:

```sh
kmet --provider openai --model gpt-4.1
kmet --provider openai --model gpt-4.1 -p "Explain the failing test"
```

In the terminal interface, run `/help` for commands or `/model` to pick a model.
See [CONFIGURATION.md](CONFIGURATION.md) for other providers, API keys, local
servers, and settings. It also covers [keybindings](CONFIGURATION.md#keybindings).

## Credits and license

Kmet draws on [Ante](https://github.com/AntigmaLabs/ante) for its terminal
experience and reuses Ante libraries for provider requests and command execution.
The name comes from a historical Slavic term for a member of the warrior or
noble-retainer class.

[MIT License](LICENSE)
