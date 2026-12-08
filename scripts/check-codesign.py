#!/usr/bin/env python3
"""Lint macOS app-bundle codesigning invariants in plugged-in-desktop/scripts/install-macos.sh."""

from __future__ import annotations

import re
import sys
from pathlib import Path

CANONICAL_CERT_PRIORITY = [
    "Fairly Certain Dev",
    "Apple Development:",
    "Developer ID Application:",
]
EXPECTED_BUNDLE_ID = "dev.fairlycertain.plugged-in"


def main() -> int:
    root = Path(__file__).resolve().parent.parent
    script = root / "scripts/install-macos.sh"
    errors: list[str] = []

    if not script.is_file():
        print(f"FAIL: missing {script}", file=sys.stderr)
        return 1

    text = script.read_text(encoding="utf-8")
    m_id = re.search(r'^BUNDLE_ID="([^"]+)"', text, re.MULTILINE)
    if not m_id or m_id.group(1) != EXPECTED_BUNDLE_ID:
        errors.append(
            f"{script}: BUNDLE_ID={m_id.group(1) if m_id else None!r}, expected {EXPECTED_BUNDLE_ID!r}"
        )

    m_prio = re.search(r"for\s+pattern\s+in\s+([^\n;]+)", text)
    prio = re.findall(r'"([^"]+)"', m_prio.group(1)) if m_prio else []
    if prio != CANONICAL_CERT_PRIORITY:
        errors.append(
            f"{script}: certificate priority {prio!r} != canonical {CANONICAL_CERT_PRIORITY!r}"
        )

    if '--identifier "$BUNDLE_ID"' not in text:
        errors.append(f'{script}: codesign must pass --identifier "$BUNDLE_ID"')
    if "codesign --verify --deep --strict" not in text:
        errors.append(f"{script}: must run `codesign --verify --deep --strict` before installing")

    seat_lease = root.parent / "plugged-in/crates/plugged-in-platform/src/seat_lease.rs"
    if seat_lease.is_file():
        sl_text = seat_lease.read_text(encoding="utf-8")
        if f'"{EXPECTED_BUNDLE_ID}"' not in sl_text:
            errors.append(
                f"{seat_lease}: ALLOWED_MACOS_SEAT_IDENTIFIERS missing {EXPECTED_BUNDLE_ID!r}"
            )

    if errors:
        for err in errors:
            print(f"FAIL [check-codesign]: {err}", file=sys.stderr)
        return 1

    print(f"check-codesign: ok ({EXPECTED_BUNDLE_ID})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
