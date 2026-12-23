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

Kmet itself runs Bash with your account permissions and does not provide
approval prompts. The reusable Home Manager module can wrap Kmet in an optional
systemd sandbox.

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

## Home Manager

The flake exports a reusable Home Manager module at
`inputs.kmet.homeManagerModules.default` (also available as
`inputs.kmet.homeManagerModules.kmet`). The default package is the pinned
GitHub release binary. Set `buildFromSource = true` to build the source tree
instead. The release version and binary archive hash are stored together in
`nix/release-pin.json`. After GitHub publishes a release, the release workflow
updates that pin on the default branch from the generated `SHA256SUMS` asset.
You can also run `just update-nix-release-pin` to refresh it manually.

```nix
imports = [ inputs.kmet.homeManagerModules.default ];

programs.kmet = {
  enable = true;
  sandbox = {
    enable = true;
    readOnlyPaths = [ "~/ai-notes" ];
    readWritePaths = [ "~/prj" ];
    inaccessiblePaths = [ "~/secrets" ];
  };
};
```

The sandbox always allows writes to the current working directory and Kmet's
XDG config, data, and cache directories. Extra paths accept absolute paths or
`~/` paths. The three extra path lists default to empty. Kmet's required config, data,
and cache directories and the working directory remain writable. Set
`sandbox.enable = false` to install Kmet without the systemd wrapper.

## Credits and license

Kmet draws on [Ante](https://github.com/AntigmaLabs/ante) for its terminal
experience and reuses Ante libraries for provider requests and command execution.
The name comes from a historical Slavic term for a member of the warrior or
noble-retainer class.

[MIT License](LICENSE)
