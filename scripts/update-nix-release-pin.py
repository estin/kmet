#!/usr/bin/env python3
"""Refresh the Nix release pin from Kmet's published GitHub checksums."""

from __future__ import annotations

import argparse
import base64
import json
import os
import re
import subprocess
import tempfile
from pathlib import Path
from urllib.request import urlopen

ROOT = Path(__file__).resolve().parents[1]
ASSET_TARGET = "x86_64-unknown-linux-gnu"
PIN_PATH = ROOT / "nix" / "release-pin.json"


def release_version() -> str:
    metadata = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version", "1"],
        cwd=ROOT,
        check=True,
        capture_output=True,
        text=True,
    )
    packages = json.loads(metadata.stdout)["packages"]
    return next(package["version"] for package in packages if package["name"] == "kmet")


def parse_sha256sums(text: str, filename: str) -> str:
    for line in text.splitlines():
        fields = line.split(maxsplit=1)
        if len(fields) != 2 or fields[1].lstrip("*").strip() != filename:
            continue
        digest = fields[0]
        if not re.fullmatch(r"[0-9a-fA-F]{64}", digest):
            raise ValueError(f"invalid SHA-256 for {filename}: {digest}")
        return "sha256-" + base64.b64encode(bytes.fromhex(digest)).decode("ascii")
    raise ValueError(f"{filename} is not listed in SHA256SUMS")


def published_checksum(version: str) -> str:
    filename = f"kmet-v{version}-{ASSET_TARGET}.tar.gz"
    url = f"https://github.com/estin/kmet/releases/download/v{version}/SHA256SUMS"
    with urlopen(url, timeout=30) as response:
        contents = response.read().decode("ascii")
    return parse_sha256sums(contents, filename)


def update_pin(version: str, digest: str, pin_path: Path = PIN_PATH) -> bool:
    contents = json.dumps({"version": version, "sha256": digest}, indent=2) + "\n"
    if pin_path.exists() and pin_path.read_text(encoding="utf-8") == contents:
        return False
    with tempfile.NamedTemporaryFile(
        mode="w", encoding="utf-8", dir=pin_path.parent, delete=False
    ) as temporary:
        temporary.write(contents)
        temp_path = Path(temporary.name)
    os.replace(temp_path, pin_path)
    return True


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--version",
        help="release version (defaults to the workspace kmet package version)",
    )
    parser.add_argument(
        "--sha256sums",
        type=Path,
        help="read checksums from this local SHA256SUMS file instead of GitHub",
    )
    args = parser.parse_args()

    version = args.version or release_version()
    if args.sha256sums is None:
        digest = published_checksum(version)
    else:
        filename = f"kmet-v{version}-{ASSET_TARGET}.tar.gz"
        digest = parse_sha256sums(args.sha256sums.read_text(encoding="ascii"), filename)
    changed = update_pin(version, digest)
    status = "updated" if changed else "already current"
    print(f"Nix release pin {status}: v{version} {digest}")


if __name__ == "__main__":
    main()
