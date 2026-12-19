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

# Cut a release: bump the workspace version, run `ci` and the static build,
# regenerate CHANGELOG.md with git-cliff (see cliff.toml), commit, and tag
# `v<version>`. Usage: `just release` picks the next version from conventional
# commits since the last tag (`git cliff --bumped-version`);
# `just release 0.1.0` (or `v0.1.0`) sets it explicitly. Refuses to run with a
# dirty tree, an existing tag, or a version older than the current one.
[doc("Bump, verify, changelog, commit, and tag (VERSION: X.Y.Z, default from commits)")]
release VERSION="":
    #!/usr/bin/env bash
    set -euo pipefail
    test -z "$(git status --porcelain)" || { echo "dirty tree: commit or stash first" >&2; exit 1; }
    if git remote get-url origin >/dev/null 2>&1; then git fetch --tags --quiet origin; fi
    VER="{{VERSION}}"
    [[ -n "$VER" ]] || VER="$(git cliff --bumped-version 2>/dev/null)"
    VER="${VER#v}"
    [[ "$VER" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]] || { echo "not a version: '$VER' (want X.Y.Z)" >&2; exit 1; }
    CUR="$(cargo metadata --no-deps --format-version 1 | jq -r '.packages[] | select(.name == "kmet") | .version')"
    # Equal is allowed: the current version may never have been tagged (the
    # tag check below is what stops re-releasing it).
    printf '%s\n%s\n' "$CUR" "$VER" | sort -VC || { echo "version $VER older than $CUR" >&2; exit 1; }
    ! git rev-parse -q --verify "refs/tags/v$VER" >/dev/null || { echo "tag v$VER already exists" >&2; exit 1; }
    # Bumps [workspace.package] and Cargo.lock.
    cargo set-version --workspace "$VER"
    just ci
    just static
    git cliff --tag "v$VER" -o CHANGELOG.md
    git add Cargo.toml Cargo.lock CHANGELOG.md
    if ! git diff --cached --quiet; then
        git commit -m "chore(release): v$VER"
    fi
    git tag "v$VER"
    echo "Tagged v$VER. Run 'just publish' to push the commit and tag."

# Push the release commit and tag to trigger the GitHub release workflow.
# HEAD must be the `v<version>` tag created by `release`.
[doc("Push the release commit and tag to GitHub")]
publish:
    #!/usr/bin/env bash
    set -euo pipefail
    test -z "$(git status --porcelain)" || { echo "dirty tree: commit or stash first" >&2; exit 1; }
    VER="$(cargo metadata --no-deps --format-version 1 | jq -r '.packages[] | select(.name == "kmet") | .version')"
    [[ "$(git rev-parse HEAD)" == "$(git rev-parse -q --verify "v$VER^{commit}" || true)" ]] \
        || { echo "HEAD is not tagged v$VER: run 'just release' first" >&2; exit 1; }
    if git remote get-url origin >/dev/null 2>&1; then
        git push origin HEAD "v$VER"
    else
        echo "no 'origin' remote: push the commit and tag v$VER yourself" >&2
    fi

# Build the static binary and package it with a checksum for a GitHub release.
[doc("Build static binary and create dist tarball plus SHA256SUMS")]
release-assets target="x86_64-unknown-linux-musl":
    #!/usr/bin/env bash
    set -euo pipefail
    just static "{{target}}"
    version="$(cargo metadata --no-deps --format-version 1 | jq -r '.packages[] | select(.name == "kmet") | .version')"
    name="kmet-v${version}-{{target}}"
    rm -rf "dist/${name}" "dist/${name}.tar.gz" "dist/SHA256SUMS"
    mkdir -p "dist/${name}"
    cp "target/{{target}}/release/kmet" "dist/${name}/kmet"
    tar -C dist -czf "dist/${name}.tar.gz" "${name}"
    (cd dist && sha256sum "${name}.tar.gz" > SHA256SUMS)
    echo "Created dist/${name}.tar.gz and dist/SHA256SUMS"
