default:
    @just --list

# The full gate: formatting, then lints and tests.
[doc("Format check, clippy and tests")]
ci:
    #!/usr/bin/env bash
    set -euo pipefail
    cargo fmt --all -- --check
    cargo clippy --workspace --all-targets --locked -- -D warnings
    cargo nextest run --workspace --locked
    # nextest does not run doctests.
    cargo test --workspace --doc --locked
