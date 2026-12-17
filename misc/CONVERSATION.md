# Project findings: Ante-style TUI with FreeHand context control

## Goal

Build one terminal agent that combines the Ante terminal interface with FreeHand's model-managed conversation. The user wants a single binary and a local model provider such as CLIProxyAPI.

The original Ante agent ships as a closed prebuilt binary. This repository does not include its TUI source. We can build a similar interface with the open crates, but we cannot reuse the original TUI implementation.

## What the code already provides

`examples/ante-freehand` now has two runtime modes behind one Ratatui interface:

- `--mode ante` is the default. It connects through `ante-sdk`. The Ante host calls the model, runs tools, applies permissions, and manages context.
- `--mode freehand` calls providers through `ante-llm`. A local loop runs Bash, owns the conversation, and reads model edits before the next request.

Both modes support streaming text and external editing of the unsent prompt. FreeHand mode uses `ante-exec` to run Bash with a timeout and bounded output. It asks for approval by default. The model's conversation is stored in a private temporary JSON file and removed when the process exits.

The FreeHand loop still uses `ante-sdk` types and its local `Client::from_parts` channel to send events to the shared TUI. It does not connect to an Ante host in FreeHand mode. The earlier SDK `GetContext` and `ReplaceContext` operations are protocol definitions only. Existing hosts do not implement them, and this local loop does not use them.

## Provider access

Ante mode reads the provider catalog and credentials through the Ante host. FreeHand mode builds `ante-llm` providers directly. It does not load Ante's catalog, OAuth state, or provider-specific settings.

FreeHand mode supports `openai`, `anthropic`, `gemini`, and a generic `openai-compatible` endpoint. The generic provider uses `LLM_BASE_URL` and optional `LLM_API_KEY`. For a local CLIProxyAPI, use its OpenAI-compatible API URL, token if required, and model ID. The app does not yet select the `cliproxyapi` catalog entry automatically.

## Context editing behavior

The local loop writes the completed conversation and current user prompt to a JSON file. The model can use Bash to edit that file. After Bash exits, the loop parses and validates the edit before it makes the next model request.

The loop rejects invalid JSON, system messages, unmatched tool results, and incomplete tool-call groups. It keeps the previous valid history if an edit fails. It appends the current model reply and tool results together after the edit. The transcript has a 16 MiB limit.

FreeHand mode has no automatic compaction yet. It also keeps the transcript only for the current process. A crash or exit deletes it. Bash runs with the user's account access and environment. It is not sandboxed. Approving a command grants that command access to inherited environment variables and local files.

## Reusable crates in this checkout

- `ante-llm` sends requests to Anthropic, OpenAI, Gemini, and OpenAI-compatible providers.
- `ante-exec` runs commands with timeouts, bounded output, and process cleanup.
- `ante-sdk` provides the Ante host protocol and a channel-based client.
- `ante-protocol-shape` defines the messages used by the SDK.

This checkout does not contain an `ante-mcp` crate. MCP support needs another implementation or a new crate. The current FreeHand mode only offers Bash.

## Recommended project direction

Keep `examples/ante-freehand` as the working prototype. Move it into a standalone binary project when it needs its own release, configuration, or compatibility promises. Keep the TUI separate from the model loop so both runtime modes can use the same interface.

Prioritize these changes before wider use:

1. Add a shared provider resolver so FreeHand mode can reuse local provider URLs, model names, and authentication without copying secrets into shell commands.
2. Add MCP tools through a maintained MCP client. Keep tool execution behind a common interface.
3. Persist sessions with an explicit resume and cleanup policy.
4. Add context limits and an explicit compaction flow. Preserve model tool-call metadata when editing or trimming history.
5. Define permissions and process isolation. Approval prompts alone do not sandbox commands.
6. Add tests for interruption, provider failures, tool batches, malformed edits, and transcript recovery.

## Current implementation status

The prototype includes both modes, one TUI, and direct provider setup. It supports external prompt editing and model-directed transcript edits. Tests cover valid and invalid transcript edits.

It does not yet reuse the Ante catalog or credentials. It has no MCP support, session persistence, context compaction, or sandbox.
