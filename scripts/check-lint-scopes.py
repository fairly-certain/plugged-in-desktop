#!/usr/bin/env python3
"""Keep every ast-grep rule's `files:` scope alive and every rule paired with a test.

Two silent-rot modes this catches:

* a rule scoped to a path that no longer exists (`src/screen_viewer_host.rs`) still passes
  `ast-grep test` while scanning nothing in the real tree;
* a rule whose test file was renamed or dropped keeps passing without any fixture.

Run with `--self-test` to prove both modes still fail.
"""

import re
import subprocess
import sys
import tempfile
from pathlib import Path

RULE_ID = re.compile(r"^id:[ \t]*[\"']?([A-Za-z0-9_.-]+)[\"']?[ \t]*$")
FILES_KEY = re.compile(r"^files:[ \t]*(.*)$")
LIST_ITEM = re.compile(r"^[ \t]+-[ \t]*(.*)$")
TOP_LEVEL_KEY = re.compile(r"^[A-Za-z0-9_-]+:")
TEST_SUFFIX = "-test.yml"


def glob_to_regex(pattern: str) -> re.Pattern[str]:
    """Translate an ast-grep glob: `**` crosses `/`, `*` and `?` stay inside one path segment."""
    out = ["^"]
    index = 0
    while index < len(pattern):
        char = pattern[index]
        if char == "*":
            if pattern.startswith("**", index):
                index += 2
                if pattern.startswith("/", index):
                    index += 1
                    out.append("(?:.*/)?")
                else:
                    out.append(".*")
                continue
            out.append("[^/]*")
        elif char == "?":
            out.append("[^/]")
        elif char == "[":
            end = pattern.find("]", index)
            if end == -1:
                out.append(re.escape(char))
            else:
                out.append(pattern[index : end + 1])
                index = end
        else:
            out.append(re.escape(char))
        index += 1
    out.append("$")
    return re.compile("".join(out))


def unquote(value: str) -> str:
    value = value.split(" #", 1)[0].strip()
    if len(value) >= 2 and value[0] == value[-1] and value[0] in "\"'":
        return value[1:-1]
    return value


def parse_rule(text: str) -> tuple[str | None, list[str] | None]:
    """Return `(id, files)` from one ast-grep rule file; `files` is `None` when the key is absent."""
    rule_id = None
    files: list[str] | None = None
    in_files = False
    for raw in text.splitlines():
        if rule_id is None:
            match = RULE_ID.match(raw)
            if match:
                rule_id = match.group(1)
                continue
        if in_files:
            item = LIST_ITEM.match(raw)
            if item:
                glob = unquote(item.group(1))
                if glob:
                    files.append(glob)
                continue
            if not raw.strip() or raw.lstrip().startswith("#"):
                continue
            in_files = False
        key = FILES_KEY.match(raw)
        if key:
            in_files = True
            files = []
            inline = key.group(1).strip()
            if inline.startswith("["):
                body = inline.strip("[]")
                for part in body.split(","):
                    glob = unquote(part)
                    if glob:
                        files.append(glob)
            continue
        if TOP_LEVEL_KEY.match(raw):
            in_files = False
    return rule_id, files


def tracked_files(root: Path) -> list[str]:
    """Every tracked or unignored path, so a rule can scope to a file that is only staged."""
    result = subprocess.run(
        ["git", "-c", "core.fsmonitor=false", "ls-files", "-z", "--cached", "--others", "--exclude-standard"],
        cwd=root,
        check=False,
        capture_output=True,
    )
    if result.returncode != 0:
        raise SystemExit(f"git ls-files failed: {result.stderr.decode(errors='replace').strip()}")
    return [entry for entry in result.stdout.decode(errors="surrogateescape").split("\0") if entry]


def check(rules_dir: Path, tests_dir: Path, tracked: list[str]) -> list[str]:
    """Return one line per broken scope or missing test pairing."""
    failures: list[str] = []
    if not rules_dir.is_dir():
        return [f"{rules_dir}: ast-grep rule directory is missing"]
    if not tests_dir.is_dir():
        return [f"{tests_dir}: ast-grep test directory is missing"]

    rule_ids: set[str] = set()
    for rule_path in sorted(rules_dir.glob("*.yml")):
        rule_id, files = parse_rule(rule_path.read_text(encoding="utf-8"))
        if rule_id is None:
            failures.append(f"{rule_path.name}: no `id:` key")
            continue
        if rule_id in rule_ids:
            failures.append(f"{rule_path.name}: duplicate rule id `{rule_id}`")
        rule_ids.add(rule_id)
        if not files:
            failures.append(f"{rule_path.name}: `files:` must list at least one scope glob")
            continue
        for glob in files:
            pattern = glob_to_regex(glob)
            if not any(pattern.match(path) for path in tracked):
                failures.append(f"{rule_path.name}: scope `{glob}` matches no tracked file")

    test_ids = set()
    for test_path in sorted(tests_dir.glob(f"*{TEST_SUFFIX}")):
        test_ids.add(test_path.name[: -len(TEST_SUFFIX)])
    for missing in sorted(rule_ids - test_ids):
        failures.append(f"{missing}: rule has no lint/ast-grep-tests/{missing}{TEST_SUFFIX}")
    for orphan in sorted(test_ids - rule_ids):
        failures.append(f"{orphan}: lint/ast-grep-tests/{orphan}{TEST_SUFFIX} has no matching rule")
    return failures


def self_test() -> None:
    def write(path: Path, body: str) -> None:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(body, encoding="utf-8")

    rule = "id: {id}\nlanguage: rust\nfiles:\n{files}\nrule:\n  kind: call_expression\n"

    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        rules = root / "lint" / "ast-grep"
        tests = root / "lint" / "ast-grep-tests"
        tracked = ["src/receiver.rs", "src/receiver/presentation.rs", "crates/leaf/src/lib.rs"]

        write(
            rules / "good.yml",
            rule.format(
                id="good",
                files='  - "src/receiver.rs"\n  - "src/receiver/**"\n  - "crates/**"',
            ),
        )
        write(tests / f"good{TEST_SUFFIX}", "id: good\nvalid: []\ninvalid: []\n")
        if check(rules, tests, tracked):
            raise SystemExit(f"self-test failed on a valid scope set: {check(rules, tests, tracked)}")

        write(
            rules / "dead.yml",
            rule.format(id="dead", files='  - "src/screen_viewer_host.rs"'),
        )
        write(tests / f"dead{TEST_SUFFIX}", "id: dead\nvalid: []\ninvalid: []\n")
        failures = check(rules, tests, tracked)
        if not any("scope `src/screen_viewer_host.rs` matches no tracked file" in line for line in failures):
            raise SystemExit(f"self-test failed to reject a dead scope: {failures}")
        (rules / "dead.yml").unlink()
        (tests / f"dead{TEST_SUFFIX}").unlink()

        write(rules / "unpaired.yml", rule.format(id="unpaired", files='  - "src/receiver.rs"'))
        failures = check(rules, tests, tracked)
        if not any("unpaired: rule has no" in line for line in failures):
            raise SystemExit(f"self-test failed to reject an unpaired rule: {failures}")
        (rules / "unpaired.yml").unlink()

        write(tests / f"orphan{TEST_SUFFIX}", "id: orphan\nvalid: []\ninvalid: []\n")
        failures = check(rules, tests, tracked)
        if not any("orphan: lint/ast-grep-tests" in line for line in failures):
            raise SystemExit(f"self-test failed to reject an orphan test: {failures}")
        (tests / f"orphan{TEST_SUFFIX}").unlink()

        if not glob_to_regex("src/*.rs").match("src/receiver.rs"):
            raise SystemExit("self-test: `src/*.rs` must match a direct child")
        if glob_to_regex("src/*.rs").match("src/receiver/presentation.rs"):
            raise SystemExit("self-test: `src/*.rs` must not cross a directory boundary")
        if not glob_to_regex("src/receiver/**").match("src/receiver/presentation.rs"):
            raise SystemExit("self-test: `src/receiver/**` must match nested files")
        if not glob_to_regex("**/*.rs").match("src/receiver.rs"):
            raise SystemExit("self-test: `**/*.rs` must match at the repository root too")
    print("check-lint-scopes: self-test ok (dead scope, unpaired rule, orphan test and glob edges)")


def main(argv: list[str]) -> int:
    if argv[1:] == ["--self-test"]:
        self_test()
        return 0
    if argv[1:]:
        raise SystemExit(f"usage: {Path(__file__).name} [--self-test]")
    root = Path(__file__).resolve().parents[1]
    failures = check(
        root / "lint" / "ast-grep",
        root / "lint" / "ast-grep-tests",
        tracked_files(root),
    )
    if failures:
        print("\n".join(failures), file=sys.stderr)
        return 1
    rules = sorted((root / "lint" / "ast-grep").glob("*.yml"))
    print(f"check-lint-scopes: {len(rules)} rules have live scopes and a paired test")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
