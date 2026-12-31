#!/usr/bin/env python3
"""Reject Cargo path dependencies and `file://` git sources that leave this checkout.

A `path = "../../elsewhere"` dependency builds against whatever happens to sit next to the
checkout, so CI and a fresh clone silently diverge. Run with `--self-test` to prove the checker
still catches both failures.
"""

import sys
import tempfile
import tomllib
from pathlib import Path

SKIP_DIRS = {".git", "target", "node_modules"}


def manifests(root: Path):
    """Every workspace-visible `Cargo.toml` under `root`, skipping build and VCS directories."""
    for manifest in sorted(root.rglob("Cargo.toml")):
        if any(part in SKIP_DIRS for part in manifest.relative_to(root).parts[:-1]):
            continue
        yield manifest


def dependency_entries(table):
    """Yield `("path" | "git", value)` for every dependency declaration in `table`."""
    for name, value in table.items():
        if name == "path" and isinstance(value, str):
            yield ("path", value)
        if name == "git" and isinstance(value, str) and value.startswith("file://"):
            yield ("git", value)
        if isinstance(value, dict):
            yield from dependency_entries(value)


def check(root: Path) -> list[str]:
    """Return one line per offending dependency, or an empty list when the checkout is clean."""
    failures = []
    for manifest in manifests(root):
        relative = manifest.relative_to(root)
        try:
            with manifest.open("rb") as file:
                data = tomllib.load(file)
        except (OSError, tomllib.TOMLDecodeError) as error:
            failures.append(f"{relative}: unreadable manifest: {error}")
            continue
        for kind, value in dependency_entries(data):
            if kind == "git":
                failures.append(f"{relative}: {value} uses a local file:// git source")
            elif not (manifest.parent / value).resolve().is_relative_to(root):
                failures.append(f"{relative}: {value} leaves the checkout")
    return failures


def self_test() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp).resolve()
        (root / "shared").mkdir()
        (root / "shared" / "Cargo.toml").write_text('[package]\nname = "shared"\n', encoding="utf-8")

        (root / "inside").mkdir()
        (root / "inside" / "Cargo.toml").write_text(
            '[package]\nname = "inside"\n\n[dependencies]\nshared = { path = "../shared" }\n',
            encoding="utf-8",
        )

        (root / "outside").mkdir()
        (root / "outside" / "Cargo.toml").write_text(
            '[package]\nname = "outside"\n\n[dependencies]\nelsewhere = { path = "../../elsewhere" }\n',
            encoding="utf-8",
        )

        (root / "localgit").mkdir()
        (root / "localgit" / "Cargo.toml").write_text(
            '[package]\nname = "localgit"\n\n[dependencies]\n'
            'fork = { git = "file:///tmp/fork" }\n',
            encoding="utf-8",
        )

        (root / "target" / "scratch").mkdir(parents=True)
        (root / "target" / "scratch" / "Cargo.toml").write_text(
            '[package]\nname = "scratch"\n\n[dependencies]\nelsewhere = { path = "../../../elsewhere" }\n',
            encoding="utf-8",
        )

        failures = check(root)
        expected = [
            "localgit/Cargo.toml: file:///tmp/fork uses a local file:// git source",
            "outside/Cargo.toml: ../../elsewhere leaves the checkout",
        ]
        if failures != expected:
            raise SystemExit(
                "self-test failed\nexpected: {}\nactual:   {}".format(expected, failures)
            )
    print("check-path-deps: self-test ok (in-checkout path accepted, escaping path and file:// git rejected)")


def main(argv: list[str]) -> int:
    if argv[1:] == ["--self-test"]:
        self_test()
        return 0
    if argv[1:]:
        raise SystemExit(f"usage: {Path(__file__).name} [--self-test]")
    root = Path(__file__).resolve().parents[1]
    failures = check(root)
    if failures:
        print("\n".join(failures), file=sys.stderr)
        return 1
    print(f"check-path-deps: {len(list(manifests(root)))} manifests stay inside the checkout")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
