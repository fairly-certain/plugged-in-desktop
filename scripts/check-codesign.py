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


REQUIRED_PLIST_KEYS = {
    "CFBundleShortVersionString": "${PKG_VERSION}",
    "CFBundleVersion": "${BUILD_NUMBER}",
    "SWBuildSHA": "${GIT_SHA}",
    "PluggedInBuildSHA": "${GIT_SHA}",
}
SEMVER = re.compile(r"^\d+\.\d+\.\d+$")


def check_bundle_versioning(script: Path, text: str) -> list[str]:
    """G5 (ADR-006): numeric CFBundleVersion, strict-semver short version, SHA in SWBuildSHA."""
    errors: list[str] = []
    for key, value in REQUIRED_PLIST_KEYS.items():
        pattern = rf"<key>{key}</key>\s*<string>{re.escape(value)}</string>"
        if not re.search(pattern, text):
            errors.append(f"{script}: Info.plist must set {key} = {value}")
    if re.search(r"\+\$\{?GIT_SHA", text):
        errors.append(f"{script}: CFBundleVersion must not embed `+<sha>` build metadata")
    if 'BUILD_NUMBER="${BUILD_NUMBER:-$(git -C' not in text or "rev-list --count HEAD" not in text:
        errors.append(f"{script}: BUILD_NUMBER must default to `git rev-list --count HEAD`")
    if '"$BUILD_NUMBER" =~ ^[0-9]+$' not in text:
        errors.append(f"{script}: must reject a non-numeric BUILD_NUMBER")
    return errors


def check_cargo_versions(root: Path) -> list[str]:
    errors: list[str] = []
    for manifest in [root / "Cargo.toml", *sorted((root / "crates").glob("*/Cargo.toml"))]:
        m = re.search(r'^version = "([^"]+)"', manifest.read_text(encoding="utf-8"), re.MULTILINE)
        if m and not SEMVER.match(m.group(1)):
            errors.append(f"{manifest}: version {m.group(1)!r} must be strict MAJOR.MINOR.PATCH")
    return errors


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

    errors.extend(check_bundle_versioning(script, text))
    errors.extend(check_cargo_versions(root))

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
