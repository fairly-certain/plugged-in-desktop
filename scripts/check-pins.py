#!/usr/bin/env python3
"""Verify every `plugged-in` and `anomalyco/rune` git dependency across the workspace manifests
uses one exact 40-char revision per repository, that Cargo.lock resolved exactly that revision, and
that the root manifest's `[patch.crates-io]` table carries exactly the Rune patches Rune needs."""

from __future__ import annotations

import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
MANIFESTS = (ROOT / "Cargo.toml", ROOT / "crates/plugged-in-desktop-surface/Cargo.toml")
REPOS = {
    "plugged-in": "github.com/fairly-certain/plugged-in.git",
    "rune": "github.com/anomalyco/rune.git",
}
# Crates Rune's workspace patches upstream; the app must patch them from the same Rune rev so they
# unify with `plugged-in-wgpu`. Rune vendors AccessKit as internal `rune-accesskit-*` path crates
# since 1f013266, so the old `accesskit_*` patches are obsolete and must not come back.
REQUIRED_RUNE_PATCHES = ("wgpu-hal", "naga", "winit", "sctk-adwaita", "parley_engine")
OBSOLETE_RUNE_PATCHES = ("accesskit_windows", "accesskit_atspi_common", "accesskit_macos")
PATCH_RE = re.compile(r'^(?P<crate>[A-Za-z0-9_-]+)\s*=\s*\{[^}]*git\s*=\s*"(?P<url>[^"]+)"')
DEP_RE = re.compile(r'git\s*=\s*"(?P<url>[^"]+)"[^}\n]*?rev\s*=\s*"(?P<rev>[^"]+)"')
LOCK_RE = re.compile(r'^source = "git\+https://(?P<url>[^?"]+)\?rev=(?P<rev>[^#"]+)#(?P<resolved>[0-9a-f]+)"$')


def rune_patches(manifest: pathlib.Path) -> set[str]:
    """Crate names in `[patch.crates-io]` that point at the Rune git repository."""
    found: set[str] = set()
    in_patch = False
    for raw in manifest.read_text(encoding="utf-8").splitlines():
        line = raw.strip()
        if line.startswith("["):
            in_patch = line == "[patch.crates-io]"
            continue
        if not in_patch or not line or line.startswith("#"):
            continue
        m = PATCH_RE.match(line)
        if m and REPOS["rune"] in m.group("url"):
            found.add(m.group("crate"))
    return found


def main() -> int:
    errors: list[str] = []
    patches = rune_patches(MANIFESTS[0])
    for crate in REQUIRED_RUNE_PATCHES:
        if crate not in patches:
            errors.append(f"Cargo.toml [patch.crates-io] is missing required Rune patch {crate!r}")
    for crate in sorted(patches - set(REQUIRED_RUNE_PATCHES)):
        why = "obsolete (Rune vendors rune-accesskit-*)" if crate in OBSOLETE_RUNE_PATCHES else "unexpected"
        errors.append(f"Cargo.toml [patch.crates-io] has {why} Rune patch {crate!r}")
    pins: dict[str, set[str]] = {name: set() for name in REPOS}
    for manifest in MANIFESTS:
        for line in manifest.read_text(encoding="utf-8").splitlines():
            if line.lstrip().startswith("#"):
                continue
            for m in DEP_RE.finditer(line):
                for name, url in REPOS.items():
                    if url in m.group("url"):
                        rev = m.group("rev")
                        if not re.fullmatch(r"[0-9a-f]{40}", rev):
                            errors.append(f"{manifest.name}: {name} rev {rev!r} is not a 40-char SHA")
                        pins[name].add(rev)
    for name, revs in pins.items():
        if not revs:
            errors.append(f"no {name} git pins found")
        elif len(revs) != 1:
            errors.append(f"mismatched {name} revisions: {sorted(revs)}")

    lock = (ROOT / "Cargo.lock").read_text(encoding="utf-8")
    for line in lock.splitlines():
        m = LOCK_RE.match(line)
        if not m:
            continue
        for name, url in REPOS.items():
            if url in m.group("url") and pins[name]:
                want = next(iter(pins[name]))
                if m.group("rev") != want or not want.startswith(m.group("resolved")):
                    errors.append(f"Cargo.lock {name} source {m.group('rev')} != manifest pin {want}")

    if errors:
        for err in sorted(set(errors)):
            print(f"check-pins: {err}", file=sys.stderr)
        return 1
    for name, revs in pins.items():
        print(f"check-pins: {name} @ {next(iter(revs))}")
    print(f"check-pins: rune patches {', '.join(REQUIRED_RUNE_PATCHES)}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
