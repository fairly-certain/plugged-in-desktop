#!/usr/bin/env python3
"""Verify every `plugged-in` and `anomalyco/rune` git dependency across the workspace manifests
uses one exact 40-char revision per repository, that Cargo.lock resolved exactly that revision, and
that the root manifest's `[patch.crates-io]` table carries exactly the Rune patches Rune needs."""

from __future__ import annotations

import pathlib
import re
import sys
import tomllib
from urllib.parse import parse_qs, urlparse

ROOT = pathlib.Path(__file__).resolve().parent.parent
MANIFESTS = (ROOT / "Cargo.toml", ROOT / "crates/plugged-in-desktop-surface/Cargo.toml")
REPOS = {
    "plugged-in": "https://github.com/fairly-certain/plugged-in.git",
    "rune": "https://github.com/anomalyco/rune.git",
}
# Crates Rune's workspace patches upstream; the app must patch them from the same Rune rev so they
# unify with `plugged-in-wgpu`. Rune vendors AccessKit as internal `rune-accesskit-*` path crates
# since 1f013266, so the old `accesskit_*` patches are obsolete and must not come back.
REQUIRED_RUNE_PATCHES = ("wgpu-hal", "naga", "winit", "sctk-adwaita", "parley_engine")
OBSOLETE_RUNE_PATCHES = ("accesskit_windows", "accesskit_atspi_common", "accesskit_macos")
SHA_RE = re.compile(r"^[0-9a-f]{40}$")


def match_repo(url: str) -> str | None:
    """Return the logical repo name if `url` points at one of our tracked git repos."""
    norm = url.rstrip("/")
    for name, canonical in REPOS.items():
        bare = canonical.removesuffix(".git")
        if norm == canonical or norm == bare:
            return name
    return None


def iter_dep_specs(manifest_data: dict) -> list[tuple[str, str, dict]]:
    """Yield `(section, crate_name, spec_dict)` for every dependency and patch table entry."""
    out: list[tuple[str, str, dict]] = []

    def collect(section: str, table: object) -> None:
        if not isinstance(table, dict):
            return
        for crate, spec in table.items():
            if isinstance(spec, dict):
                out.append((section, crate, spec))

    for key in ("dependencies", "dev-dependencies", "build-dependencies"):
        collect(key, manifest_data.get(key))

    workspace = manifest_data.get("workspace")
    if isinstance(workspace, dict):
        collect("workspace.dependencies", workspace.get("dependencies"))

    targets = manifest_data.get("target")
    if isinstance(targets, dict):
        for cfg, tbl in targets.items():
            if isinstance(tbl, dict):
                for key in ("dependencies", "dev-dependencies", "build-dependencies"):
                    collect(f"target.{cfg}.{key}", tbl.get(key))

    patch = manifest_data.get("patch")
    if isinstance(patch, dict):
        for registry, tbl in patch.items():
            collect(f"patch.{registry}", tbl)

    return out


def main() -> int:
    errors: list[str] = []
    pins: dict[str, set[str]] = {name: set() for name in REPOS}
    urls_seen: dict[str, set[str]] = {name: set() for name in REPOS}

    root_data = tomllib.loads(MANIFESTS[0].read_text(encoding="utf-8"))
    crates_io_patches = (root_data.get("patch") or {}).get("crates-io") or {}
    if not isinstance(crates_io_patches, dict):
        errors.append("Cargo.toml [patch.crates-io] must be a TOML table")
        crates_io_patches = {}

    rune_patches: dict[str, dict] = {}
    for crate, spec in crates_io_patches.items():
        if not isinstance(spec, dict):
            continue
        git_url = spec.get("git")
        if isinstance(git_url, str) and match_repo(git_url) == "rune":
            rune_patches[crate] = spec

    for crate in REQUIRED_RUNE_PATCHES:
        if crate not in rune_patches:
            errors.append(
                f"Cargo.toml [patch.crates-io] is missing required Rune patch {crate!r}"
            )
            continue
        spec = rune_patches[crate]
        if spec.get("package") and spec.get("package") != crate:
            errors.append(
                f"Cargo.toml [patch.crates-io.{crate}] remaps package to {spec.get('package')!r}"
            )
        rev = spec.get("rev")
        if not isinstance(rev, str) or not SHA_RE.fullmatch(rev):
            errors.append(
                f"Cargo.toml [patch.crates-io.{crate}] must pin a 40-char rev (got {rev!r})"
            )

    for crate in sorted(set(rune_patches) - set(REQUIRED_RUNE_PATCHES)):
        why = (
            "obsolete (Rune vendors rune-accesskit-*)"
            if crate in OBSOLETE_RUNE_PATCHES
            else "unexpected"
        )
        errors.append(f"Cargo.toml [patch.crates-io] has {why} Rune patch {crate!r}")

    for manifest in MANIFESTS:
        rel = manifest.relative_to(ROOT).as_posix()
        data = root_data if manifest == MANIFESTS[0] else tomllib.loads(
            manifest.read_text(encoding="utf-8")
        )
        for section, crate, spec in iter_dep_specs(data):
            git_url = spec.get("git")
            if not isinstance(git_url, str):
                continue
            repo = match_repo(git_url)
            if repo is None:
                continue
            urls_seen[repo].add(git_url)
            if git_url != REPOS[repo]:
                errors.append(
                    f"{rel} [{section}].{crate}: git URL {git_url!r} != canonical {REPOS[repo]!r}"
                )
            rev = spec.get("rev")
            if not isinstance(rev, str) or not SHA_RE.fullmatch(rev):
                errors.append(
                    f"{rel} [{section}].{crate}: {repo} rev {rev!r} is missing or not a 40-char SHA"
                )
            else:
                pins[repo].add(rev)

    for name, revs in pins.items():
        if not revs:
            errors.append(f"no {name} git pins found")
        elif len(revs) != 1:
            errors.append(f"mismatched {name} revisions: {sorted(revs)}")
        if len(urls_seen[name]) > 1:
            errors.append(f"mismatched {name} git URLs: {sorted(urls_seen[name])}")

    lock_data = tomllib.loads((ROOT / "Cargo.lock").read_text(encoding="utf-8"))
    for pkg in lock_data.get("package", []):
        if not isinstance(pkg, dict):
            continue
        source = pkg.get("source")
        if not isinstance(source, str) or not source.startswith("git+"):
            continue
        parsed = urlparse(source.removeprefix("git+"))
        base_url = f"{parsed.scheme}://{parsed.netloc}{parsed.path}"
        repo = match_repo(base_url)
        if repo is None or len(pins[repo]) != 1:
            continue
        want = next(iter(pins[repo]))
        rev_param = parse_qs(parsed.query).get("rev", [None])[0]
        resolved = parsed.fragment
        if rev_param != want or not resolved or not want.startswith(resolved):
            errors.append(
                f"Cargo.lock {pkg.get('name')} ({repo}) source rev={rev_param!r}#{resolved!r} != manifest pin {want}"
            )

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
