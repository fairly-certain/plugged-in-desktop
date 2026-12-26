#!/usr/bin/env python3
"""Verify every `plugged-in`, `io-fabric`, and `fairly-certain/rune` git dependency across the
workspace manifests uses one exact 40-char revision per repository, that Cargo.lock resolved
exactly that revision (including transitive `io-fabric-audio`), that no obsolete Rune
`[patch.crates-io]` overrides remain, and that baseline performance guards hold (`opt-level >= 2`
for dev dependencies, `lto = "thin"` for release, and no unannotated `.set_observer(` calls in
non-test Rust code)."""

from __future__ import annotations

import pathlib
import re
import sys
import tomllib
from urllib.parse import parse_qs, urlparse

ROOT = pathlib.Path(__file__).resolve().parent.parent
MANIFESTS = (
    ROOT / "Cargo.toml",
    ROOT / "crates/plugged-in-desktop-surface/Cargo.toml",
    ROOT / "crates/plugged-in-desktop-io-fabric/Cargo.toml",
)
REPOS = {
    "plugged-in": "https://github.com/fairly-certain/plugged-in.git",
    "io-fabric": "https://github.com/fairly-certain/io-fabric.git",
    "rune": "https://github.com/fairly-certain/rune.git",
}
LEGACY_REPO_URLS = {
    "rune": ("https://github.com/anomalyco/rune.git",),
}
# `fairly-certain/rune` uses native `rune-gpu`/`rune-wayland`/`rune-mac`/`rune-text` and vendors
# AccessKit, so all legacy `[patch.crates-io]` overrides are obsolete and must not return.
OBSOLETE_RUNE_PATCHES = (
    "wgpu-hal",
    "naga",
    "winit",
    "sctk-adwaita",
    "parley_engine",
    "accesskit_windows",
    "accesskit_atspi_common",
    "accesskit_macos",
)
SHA_RE = re.compile(r"^[0-9a-f]{40}$")
SET_OBSERVER_RE = re.compile(r"\.set_observer\s*\(")
ALLOW_GPU_TIMESTAMPS_MARKER = "allow-gpu-timestamps"
CFG_TEST_RE = re.compile(r"#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]")


def match_repo(url: str) -> str | None:
    """Return the logical repo name if `url` points at one of our tracked git repos (or a legacy URL)."""
    norm = url.rstrip("/")
    for name, canonical in REPOS.items():
        candidates = (canonical, *LEGACY_REPO_URLS.get(name, ()))
        for cand in candidates:
            bare = cand.removesuffix(".git")
            if norm == cand or norm == bare:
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


def check_profiles(root_data: dict, errors: list[str]) -> None:
    profile = root_data.get("profile")
    if not isinstance(profile, dict):
        errors.append("Cargo.toml must define [profile.dev.package.\"*\"] and [profile.release]")
        return

    dev_pkg_star = ((profile.get("dev") or {}).get("package") or {}).get("*")
    opt_level = dev_pkg_star.get("opt-level") if isinstance(dev_pkg_star, dict) else None
    if isinstance(opt_level, bool) or not isinstance(opt_level, int) or opt_level < 2:
        errors.append(
            f'Cargo.toml [profile.dev.package."*"].opt-level must be >= 2 (got {opt_level!r})'
        )

    release = profile.get("release")
    lto = release.get("lto") if isinstance(release, dict) else None
    if lto != "thin":
        errors.append(f'Cargo.toml [profile.release].lto must be "thin" (got {lto!r})')


def _strip_rust_comments_and_strings(line: str, in_block_comment: bool) -> tuple[str, bool, str]:
    """Return `(code_only, next_in_block_comment, comment_text)` for a single Rust source line."""
    code: list[str] = []
    comments: list[str] = []
    i = 0
    n = len(line)
    while i < n:
        if in_block_comment:
            end = line.find("*/", i)
            if end == -1:
                comments.append(line[i:])
                i = n
            else:
                comments.append(line[i:end])
                in_block_comment = False
                i = end + 2
            continue
        ch = line[i]
        nxt = line[i + 1] if i + 1 < n else ""
        if ch == "/" and nxt == "/":
            comments.append(line[i + 2 :])
            break
        if ch == "/" and nxt == "*":
            in_block_comment = True
            i += 2
            continue
        if ch == '"':
            i += 1
            while i < n:
                if line[i] == "\\":
                    i += 2
                    continue
                if line[i] == '"':
                    i += 1
                    break
                i += 1
            code.append('""')
            continue
        if ch == "'" and i + 2 < n and (line[i + 2] == "'" or (line[i + 1] == "\\" and i + 3 < n)):
            i += 1
            if i < n and line[i] == "\\":
                i += 2
            else:
                i += 1
            if i < n and line[i] == "'":
                i += 1
            code.append("''")
            continue
        code.append(ch)
        i += 1
    return "".join(code), in_block_comment, " ".join(comments)


def find_unannotated_set_observers(text: str, rel_path: str) -> list[str]:
    """Find `.set_observer(` calls outside `#[cfg(test)]` blocks unless explicitly annotated."""
    hits: list[str] = []
    lines = text.splitlines()
    in_block_comment = False
    brace_depth = 0
    test_depth: int | None = None
    pending_cfg_test = False
    prev_comment = ""

    for lineno, raw in enumerate(lines, start=1):
        code, in_block_comment, comment = _strip_rust_comments_and_strings(raw, in_block_comment)
        stripped = code.strip()
        if test_depth is None:
            if CFG_TEST_RE.search(stripped):
                pending_cfg_test = True
            if pending_cfg_test and stripped.endswith(";") and "{" not in stripped:
                pending_cfg_test = False
            elif pending_cfg_test and "{" in stripped:
                test_depth = brace_depth
                pending_cfg_test = False
            elif SET_OBSERVER_RE.search(code):
                annotated = (
                    ALLOW_GPU_TIMESTAMPS_MARKER in comment
                    or ALLOW_GPU_TIMESTAMPS_MARKER in prev_comment
                )
                if not annotated:
                    hits.append(
                        f"{rel_path}:{lineno}: direct `.set_observer(` in non-test code "
                        f"(use `.set_completion_observer(` or annotate with `{ALLOW_GPU_TIMESTAMPS_MARKER}`)"
                    )

        brace_depth += code.count("{") - code.count("}")
        if test_depth is not None and brace_depth <= test_depth:
            test_depth = None

        if comment or not stripped:
            prev_comment = comment if comment else prev_comment
        else:
            prev_comment = ""

    return hits


def check_observer_calls(root: pathlib.Path, errors: list[str]) -> int:
    source_dirs = [root / "src"]
    crates_dir = root / "crates"
    if crates_dir.is_dir():
        for crate_src in sorted(crates_dir.glob("*/src")):
            if crate_src.is_dir():
                source_dirs.append(crate_src)

    scanned = 0
    for src_dir in source_dirs:
        if not src_dir.is_dir():
            continue
        for path in sorted(src_dir.rglob("*.rs")):
            scanned += 1
            rel = path.relative_to(root).as_posix()
            errors.extend(find_unannotated_set_observers(path.read_text(encoding="utf-8"), rel))
    return scanned


def verify_workspace(root: pathlib.Path) -> tuple[list[str], dict[str, str], int]:
    errors: list[str] = []
    pins: dict[str, set[str]] = {name: set() for name in REPOS}
    urls_seen: dict[str, set[str]] = {name: set() for name in REPOS}

    manifests = (
        root / "Cargo.toml",
        root / "crates/plugged-in-desktop-surface/Cargo.toml",
        root / "crates/plugged-in-desktop-io-fabric/Cargo.toml",
    )
    root_data = tomllib.loads(manifests[0].read_text(encoding="utf-8"))
    check_profiles(root_data, errors)

    crates_io_patches = (root_data.get("patch") or {}).get("crates-io") or {}
    if not isinstance(crates_io_patches, dict):
        errors.append("Cargo.toml [patch.crates-io] must be a TOML table")
        crates_io_patches = {}

    for crate, spec in crates_io_patches.items():
        if not isinstance(spec, dict):
            continue
        git_url = spec.get("git")
        if isinstance(git_url, str) and match_repo(git_url) == "rune":
            why = (
                "obsolete (Rune no longer patches this crate)"
                if crate in OBSOLETE_RUNE_PATCHES
                else "unexpected"
            )
            errors.append(f"Cargo.toml [patch.crates-io] has {why} Rune patch {crate!r}")

    for manifest in manifests:
        rel = manifest.relative_to(root).as_posix()
        data = root_data if manifest == manifests[0] else tomllib.loads(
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

    lock_data = tomllib.loads((root / "Cargo.lock").read_text(encoding="utf-8"))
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
        if base_url != REPOS[repo]:
            errors.append(
                f"Cargo.lock {pkg.get('name')} ({repo}) source URL {base_url!r} != canonical {REPOS[repo]!r}"
            )
        if rev_param != want or resolved != want:
            errors.append(
                f"Cargo.lock {pkg.get('name')} ({repo}) source rev={rev_param!r}#{resolved!r} != manifest pin {want}"
            )

    scanned = check_observer_calls(root, errors)
    resolved_pins = {name: next(iter(revs)) for name, revs in pins.items() if len(revs) == 1}
    return sorted(set(errors)), resolved_pins, scanned


def self_test() -> int:
    # Profile checks.
    errs: list[str] = []
    check_profiles(
        {"profile": {"dev": {"package": {"*": {"opt-level": 2}}}, "release": {"lto": "thin"}}},
        errs,
    )
    assert not errs, f"expected clean profiles, got {errs}"

    errs = []
    check_profiles(
        {"profile": {"dev": {"package": {"*": {"opt-level": 1}}}, "release": {"lto": False}}},
        errs,
    )
    assert any("opt-level must be >= 2" in e for e in errs), errs
    assert any('lto must be "thin"' in e for e in errs), errs

    # Observer checks.
    assert not find_unannotated_set_observers(
        "fn f(s: &S) { s.set_completion_observer(cb); }\n", "src/a.rs"
    )
    assert not find_unannotated_set_observers(
        "fn f(s: &S) {\n  // allow-gpu-timestamps: perf harness\n  s.set_observer(cb);\n}\n",
        "src/a.rs",
    )
    assert not find_unannotated_set_observers(
        "#[cfg(test)]\nmod tests {\n  fn t(s: &S) { s.set_observer(cb); }\n}\n",
        "src/a.rs",
    )
    bad = find_unannotated_set_observers(
        "fn f(s: &S) {\n  s.set_observer(cb);\n}\n", "src/a.rs"
    )
    assert len(bad) == 1 and "src/a.rs:2:" in bad[0], bad

    # Legacy Rune URL matching & io-fabric canonical URL matching.
    assert match_repo("https://github.com/anomalyco/rune.git") == "rune"
    assert match_repo("https://github.com/fairly-certain/rune.git") == "rune"
    assert match_repo("https://github.com/fairly-certain/io-fabric.git") == "io-fabric"
    assert match_repo("https://github.com/fairly-certain/io-fabric") == "io-fabric"
    assert match_repo("https://github.com/evil/io-fabric.git") is None
    print("check-pins: self-test ok")
    return 0


def main() -> int:
    if "--self-test" in sys.argv[1:]:
        return self_test()
    errors, pins, scanned = verify_workspace(ROOT)
    if errors:
        for err in errors:
            print(f"check-pins: {err}", file=sys.stderr)
        return 1
    for name, rev in pins.items():
        print(f"check-pins: {name} @ {rev}")
    print(f"check-pins: profiles ok; observer guard ok ({scanned} Rust files scanned)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
