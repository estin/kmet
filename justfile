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

# Build and verify the glibc 2.28 release binary with cargo-zigbuild.
[doc("Build and verify the glibc 2.28 release binary")]
release-binary target="x86_64-unknown-linux-gnu.2.28" target_dir="x86_64-unknown-linux-gnu":
    #!/usr/bin/env bash
    set -euo pipefail
    target_rustflags_env="CARGO_TARGET_$(printf '%s' "{{target_dir}}" | tr '[:lower:]-' '[:upper:]_')_RUSTFLAGS"
    export RUSTFLAGS=""
    export "${target_rustflags_env}="
    cargo zigbuild --release --locked --target "{{target}}" -p kmet \
      --config "target.{{target_dir}}.rustflags=[]"
    binary="target/{{target_dir}}/release/kmet"
    ldd_output="$(ldd "$binary")"
    printf '%s\n' "$ldd_output"
    while read -r dep; do
      [ -n "$dep" ] || continue
      case "$dep" in
        linux-vdso.so.1|ld-linux-x86-64.so.2|ld-linux-aarch64.so.1|libc.so.6|libm.so.6|libdl.so.2|libpthread.so.0|librt.so.1|libgcc_s.so.1)
          ;;
        *)
          echo "error: unexpected dynamic dependency: $dep" >&2
          exit 1
          ;;
      esac
    done < <(printf '%s\n' "$ldd_output" | awk 'NF { print $1 }' | sed 's#.*/##' | sort -u)
    glibc_versions="$(objdump -T "$binary" | grep -o 'GLIBC_[0-9][0-9.]*' | sed 's/^GLIBC_//' | sort -Vu)"
    if [ -z "$glibc_versions" ]; then
      echo "error: no GLIBC symbol versions found in $binary" >&2
      exit 1
    fi
    max_glibc="$(printf '%s\n' "$glibc_versions" | tail -n1)"
    if [ "$(printf '%s\n2.28\n' "$max_glibc" | sort -V | tail -n1)" != "2.28" ]; then
      echo "error: $binary requires GLIBC_$max_glibc, newer than 2.28" >&2
      exit 1
    fi
    echo "Maximum GLIBC symbol version: $max_glibc"
    "$binary" --help >/dev/null
    echo "Verified glibc release binary: $binary"

# Refresh the Nix binary release pin from GitHub's SHA256SUMS asset.
[doc("Update nix/release-pin.json after the GitHub release is published")]
update-nix-release-pin:
    python3 scripts/update-nix-release-pin.py

# Cut a release: bump the workspace version, run `ci` and the release binary build,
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
    if git remote get-url origin >/dev/null 2>&1; then
        git pull --rebase --quiet
        git fetch --tags --force --quiet origin
    fi
    CUR="$(cargo metadata --no-deps --format-version 1 | jq -r '.packages[] | select(.name == "kmet") | .version')"
    # After a rebase the local current-version tag can point at the pre-rebase
    # release commit. Re-point it to the matching release commit in this history.
    CURRENT_TAG="$(git rev-parse -q --verify "v$CUR^{commit}" || true)"
    if [[ -n "$CURRENT_TAG" ]] && ! git merge-base --is-ancestor "$CURRENT_TAG" HEAD 2>/dev/null; then
        RELEASE_COMMIT="$(git log --format='%H%x09%s' HEAD | awk -F '\t' -v msg="chore(release): v$CUR" '$2 == msg { print $1; exit }')"
        if [[ -n "$RELEASE_COMMIT" ]]; then
            git tag -f "v$CUR" "$RELEASE_COMMIT" >&2
        fi
    fi
    VER="{{VERSION}}"
    [[ -n "$VER" ]] || VER="$(git cliff --bumped-version 2>/dev/null)"
    VER="${VER#v}"
    [[ "$VER" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]] || { echo "not a version: '$VER' (want X.Y.Z)" >&2; exit 1; }
    # Equal is allowed: the current version may never have been tagged (the
    # tag check below is what stops re-releasing it).
    printf '%s\n%s\n' "$CUR" "$VER" | sort -VC || { echo "version $VER older than $CUR" >&2; exit 1; }
    ! git rev-parse -q --verify "refs/tags/v$VER" >/dev/null || { echo "tag v$VER already exists" >&2; exit 1; }
    # Bumps [workspace.package] and Cargo.lock.
    cargo set-version --workspace "$VER"
    just ci
    just release-binary
    git cliff --tag "v$VER" -o CHANGELOG.md
    git add Cargo.toml Cargo.lock CHANGELOG.md
    if ! git diff --cached --quiet; then
        git commit -m "chore(release): v$VER"
    fi
    git tag "v$VER"
    echo "Tagged v$VER. After 'just publish', the release workflow updates the Nix pin; run 'just update-nix-release-pin' to retry manually."

# Push the release commit and tag to trigger the GitHub release workflow.
# HEAD must be the `v<version>` tag created by `release`.
[doc("Push the release commit and tag to GitHub")]
publish:
    #!/usr/bin/env bash
    set -euo pipefail
    test -z "$(git status --porcelain)" || { echo "dirty tree: commit or stash first" >&2; exit 1; }
    VER="$(cargo metadata --no-deps --format-version 1 | jq -r '.packages[] | select(.name == "kmet") | .version')"
    TAG_COMMIT="$(git rev-parse -q --verify "v$VER^{commit}" || true)"
    if [[ "$(git rev-parse HEAD)" != "$TAG_COMMIT" ]]; then
        if [[ "$(git log -1 --format=%s HEAD)" == "chore(release): v$VER" ]]; then
            git tag -f "v$VER" HEAD
        elif [[ -n "$TAG_COMMIT" ]] \
            && git merge-base --is-ancestor "$TAG_COMMIT" HEAD \
            && [[ "$(git log -1 --format=%s "$TAG_COMMIT")" == "chore(release): v$VER" ]]; then
            :
        else
            echo "HEAD is not tagged v$VER: run 'just release' first" >&2
            exit 1
        fi
    fi
    if git remote get-url origin >/dev/null 2>&1; then
        git push origin HEAD "v$VER"
    else
        echo "no 'origin' remote: push the commit and tag v$VER yourself" >&2
    fi

# Build the glibc release binary and package it with a checksum for GitHub.
[doc("Build glibc release binary and create dist tarball plus SHA256SUMS")]
release-assets target="x86_64-unknown-linux-gnu.2.28" target_dir="x86_64-unknown-linux-gnu":
    #!/usr/bin/env bash
    set -euo pipefail
    just release-binary "{{target}}" "{{target_dir}}"
    version="$(cargo metadata --no-deps --format-version 1 | jq -r '.packages[] | select(.name == "kmet") | .version')"
    name="kmet-v${version}-{{target_dir}}"
    rm -rf "dist/${name}" "dist/${name}.tar.gz" "dist/SHA256SUMS"
    mkdir -p "dist/${name}"
    cp "target/{{target_dir}}/release/kmet" "dist/${name}/kmet"
    tar -C dist -czf "dist/${name}.tar.gz" "${name}"
    (cd dist && sha256sum "${name}.tar.gz" > SHA256SUMS)
    echo "Created dist/${name}.tar.gz and dist/SHA256SUMS"
