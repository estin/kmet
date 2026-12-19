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

# Build and verify the static optimized Linux binary.
[doc("Build and verify the static optimized Linux binary")]
static target="x86_64-unknown-linux-musl":
    #!/usr/bin/env bash
    set -euo pipefail
    target="{{target}}"
    cargo build --release --locked --target "$target" -p kmet
    binary="target/$target/release/kmet"
    file_output="$(file "$binary")"
    printf '%s\n' "$file_output"
    if ! printf '%s\n' "$file_output" | grep -qE 'statically linked|static-pie linked'; then
      echo "error: $binary is not statically linked" >&2
      exit 1
    fi
    if command -v ldd >/dev/null 2>&1; then
      ldd_output="$(ldd "$binary" 2>&1 || true)"
      printf '%s\n' "$ldd_output"
      if printf '%s\n' "$ldd_output" | grep -q '=>'; then
        echo "error: $binary has dynamic library dependencies" >&2
        exit 1
      fi
    else
      echo "ldd not available; static linkage verified with file" >&2
    fi
    "$binary" --help >/dev/null
    echo "Verified static binary: $binary"
