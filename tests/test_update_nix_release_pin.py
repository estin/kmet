from __future__ import annotations

import importlib.util
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / "scripts" / "update-nix-release-pin.py"
SPEC = importlib.util.spec_from_file_location("update_nix_release_pin", SCRIPT)
assert SPEC is not None and SPEC.loader is not None
PIN_SCRIPT = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(PIN_SCRIPT)


class ReleasePinTests(unittest.TestCase):
    def test_parse_checksum_for_named_asset(self) -> None:
        digest = "a2e8603bdc7da5dc5082e89cf4955efad6224456665860d0c0f04a443d80c8e6"
        text = f"{digest}  other.tar.gz\n{digest} *kmet.tar.gz\n"
        self.assertEqual(
            PIN_SCRIPT.parse_sha256sums(text, "kmet.tar.gz"),
            "sha256-ouhgO9x9pdxQguic9JVe+tYiRFZmWGDQwPBKRD2AyOY=",
        )

    def test_missing_or_invalid_checksum_is_rejected(self) -> None:
        with self.assertRaisesRegex(ValueError, "not listed"):
            PIN_SCRIPT.parse_sha256sums("", "kmet.tar.gz")
        with self.assertRaisesRegex(ValueError, "invalid SHA-256"):
            PIN_SCRIPT.parse_sha256sums("bad  kmet.tar.gz", "kmet.tar.gz")

    def test_update_pin_is_atomic_and_idempotent(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            pin = Path(directory) / "release-pin.json"
            digest = "sha256-ouhgO9x9pdxQguic9JVe+tYiRFZmWGDQwPBKRD2AyOY="
            self.assertTrue(PIN_SCRIPT.update_pin("0.7.0", digest, pin))
            self.assertEqual(
                pin.read_text(encoding="utf-8"),
                '{\n  "version": "0.7.0",\n  "sha256": "sha256-ouhgO9x9pdxQguic9JVe+tYiRFZmWGDQwPBKRD2AyOY="\n}\n',
            )
            self.assertFalse(PIN_SCRIPT.update_pin("0.7.0", digest, pin))


if __name__ == "__main__":
    unittest.main()
