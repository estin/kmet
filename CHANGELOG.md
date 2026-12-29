# Changelog

All notable changes to Kmet are documented here.

## v0.9.0 (2026-12-29)

### Features

- Fix copying partial conversation selections
- Add aligned prompt completion popup
- Add SCLS prompt completion
- Improve prompt completion controls and overlay
- Refine prompt completion navigation and context window
- Add border to completion popup

### Bug Fixes

- Make shell mode safe during active turns

### Testing

- Replace Python MCP fixtures with Bash

### Maintenance

- **nix:** Pin kmet v0.8.3 release

## v0.8.3 (2026-12-25)

### Maintenance

- **nix:** Pin kmet v0.8.2 release

## v0.8.2 (2026-12-24)

### Bug Fixes

- **kmet:** Keep focus mode layout stable during tool calls
- **kmet:** Keep focus total timer stable while tool runs
- Pull before release and recover stale publish tags
- Repair stale release tag after rebase
- Force-fetch tags during release

### Maintenance

- **nix:** Pin kmet v0.8.0 release
- **nix:** Pin kmet v0.8.1 release

## v0.8.0 (2026-12-23)

### Features

- **nix:** Add reusable Kmet Home Manager module
- **kmet:** State tool output limit in stable prefix
- **nix:** Add declarative Kmet settings option

### Bug Fixes

- **kmet:** Align MCP output slicing and TUI folding

### Refactoring

- **kmet:** Remove command summary feature

## v0.7.0 (2026-12-23)

### Features

- **kmet:** Make export arguments optional
- **kmet:** Make sessions read-only when active elsewhere
- **kmet:** Open session list on startup with new session first
- **kmet:** Add focus output mode

### Bug Fixes

- **kmet:** Improve info popup details

## v0.6.0 (2026-12-23)

### Features

- **kmet:** Offload large tool outputs to session files
- Flash clipboard copy notices
- Add named provider profiles

### Bug Fixes

- **kmet:** Dim inactive prompt symbol
- **kmet:** Show slash suggestions while busy
- **kmet:** Ignore stale session errors on resume
- **kmet:** Restore session model and effort on resume
- **kmet:** Align inline slash hint cursor

### Documentation

- Split the README and configuration guide

## v0.5.0 (2026-12-22)

### Features

- **kmet:** Improve model context limit resolution
- **kmet:** Estimate restored context usage and add direction option
- **kmet:** Default command summaries to CodeT5 ONNX
- **kmet:** Humanize MCP tool names and use humantime durations
- **kmet:** Enable command summaries in release binary

### Bug Fixes

- **kmet:** Address review findings
- **kmet:** Use rustls for model fetch in release builds

## v0.4.0 (2026-12-22)

### Features

- **kmet:** Add optional Bash command summaries with local, daemon, and HTTP modes
- **kmet:** Update TUI status line when git branch changes
- **kmet:** Add command-summary model fetch command

## v0.3.0 (2026-12-21)

### Features

- **kmet:** Allow /rename while busy and add /name alias
- **kmet:** Add session logging and /logs viewer
- **kmet:** Move keystroke hint popup to bottom-right in secondary color

### Bug Fixes

- **kmet:** Align composer input rows with first-row text padding

## v0.2.0 (2026-12-21)

### Features

- Add opt-in MCP stdio tools
- Add MCP server browser and concise prefix notice
- Add large paste placeholder mode
- **kmet:** Configure exit keybindings with double Ctrl+C default
- **kmet:** Add configurable key chains and exit chord
- **kmet:** Add popup content copy binding

### Bug Fixes

- Finish persistent transcript bindings
- **kmet:** Allow /info while a turn is running

## v0.1.3 (2026-12-21)

### Features

- Add environment data to the stable context prefix
- Add fuzzy ranking to widget filters
- Add queued message management widget
- Add widget-scoped keybindings

### Bug Fixes

- Recover context overflow with model transcript edits

## v0.1.2 (2026-12-20)

### Features

- Guard model context window and fix CI path assertion
- Cache conversation layout and render visible entries
- Order sessions by last turn and refine resume suggestions
- Add Alt+. and Alt+, effort level shortcuts
- Add /info session details command
- Remove harness compaction and transcript notice
- Add MIT license

## v0.1.1 (2026-12-19)

### Features

- Copy Markdown source from mouse selections
- Build release binaries with cargo-zigbuild on glibc
- Fix persistence, retry, streaming, and session issues
- Add envrc

## v0.1.0 (2026-12-19)

### Features

- Add Kmet terminal interface mockup
- Implement freehand agent
- Refine terminal UI and editor support
- Refine terminal UI and freehand agent
- Use plain secondary style for status line
- Streamline collapsed tool output and drop status footer
- Add optional Herdr state reporting
- Add persistent session store and resume flow
- Update context usage from response tokens
- Add /model command and interactive picker widget
- Add blinking action indicator above composer
- Use theme cursor color for prompt cursor
- Add /session browser command with generalized full-pane widget
- Add /rename, context stable prefix, and Helix-style keybindings
- Add /copy, slash command autosuggest, and read-only /help popup
- Add user prompt history with reset draft recall
- Add lazy context prefix summary and bar cursor at end of prompt
- Add collapsible inline indicator for model context edits
- Add mouse scroll, 120 default max_steps, and per-tool collapse
- Add model-facing usage meter notes
- Add cached models.dev catalog pricing
- Add skill loading and slash commands
- Restore tree-style Bash tool output preview
- Steer queued prompts after tool calls
- Add LLM request retries with sane defaults
- Add effort picker controls and session error history
- Format session times and add hover details
- Improve prompt editing and live output UI
- Scroll multiline prompt with wrapped rows
- Refine session list ages, columns, and hover footer
- Render Markdown in assistant output
- Archive sessions from the session list with confirmation
- Add non-interactive one-shot mode

### Bug Fixes

- Flake setup

### Documentation

- Document Kmet motivation and link FreeHand and Ante in README

### Build and CI

- Honor rust-toolchain.toml in flake.nix and trim dev shell packages
- Add kmet package output to flake.nix
- Configure static optimized builds and CI artifact

### Maintenance

- Remove misc directory
