#!/usr/bin/env python3
"""Lint macOS app-bundle codesigning and TCC invariance for plugged-in-desktop.

Default zero-arg mode verifies static invariants across:
  - scripts/install-macos.sh
  - Cargo.toml and crates/*/Cargo.toml
  - ../plugged-in/crates/plugged-in-platform/src/seat_lease.rs (when present)
  - .github/workflows/canary.yml (and .github/workflows/release.yml when present)

Live bundle modes inspect real `.app` bundles via `codesign` and `Info.plist`:
  - --app <path> [--expect-team-id <TEAM_ID>] [--require-stable-tcc] [--allow-adhoc]
  - --compare-upgrade <old.app> <new.app> [--expect-team-id <TEAM_ID>] [--allow-adhoc]
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass
import os
import plistlib
import re
import shlex
import stat
import subprocess
import sys
import xml.parsers.expat
from pathlib import Path
from typing import Callable

CANONICAL_CERT_PRIORITY = [
    "Fairly Certain Dev",
    "Apple Development:",
    "Developer ID Application:",
]
EXPECTED_BUNDLE_ID = "dev.fairlycertain.plugged-in"
EXPECTED_APP_NAME = "Plugged-In.app"
DEVELOPER_ID_PREFIX = "Developer ID Application:"
DEFAULT_CODESIGN_BIN = "/usr/bin/codesign"
REQUIRED_WORKFLOW_PATHS = (".github/workflows/canary.yml",)
OPTIONAL_WORKFLOW_PATHS = (".github/workflows/release.yml",)

REQUIRED_PLIST_KEYS = {
    "CFBundleShortVersionString": "${PKG_VERSION}",
    "CFBundleVersion": "${BUILD_NUMBER}",
    "SWBuildSHA": "${GIT_SHA}",
    "PluggedInBuildSHA": "${GIT_SHA}",
}
SEMVER = re.compile(r"^\d+\.\d+\.\d+$")
XML_COMMENT_RE = re.compile(r"<!--.*?-->", re.DOTALL)
PLIST_BUNDLE_ID_RE = re.compile(
    r"<key>\s*CFBundleIdentifier\s*</key>\s*<string>\s*([^<]*?)\s*</string>"
)
DESIGNATED_RE = re.compile(r"^\s*(?:#\s*)?designated\s*=>\s*(.+?)\s*$", re.MULTILINE)
CDHASH_RE = re.compile(r"\bcdhash\b", re.IGNORECASE)
PURE_CDHASH_RE = re.compile(r'^cdhash\s+H"[0-9a-fA-F]+"$')
SUBJECT_OU_RE = re.compile(
    r'certificate\s+leaf\[subject\.OU\]\s*=\s*(?:"([A-Za-z0-9]{10})"|([A-Za-z0-9]{10})(?![A-Za-z0-9]))'
)
IDENTIFIER_ARG_RE = re.compile(
    r'(?:^|\s)--identifier(?:=|\s+)(?P<val>"[^"]*"|\'[^\']*\'|\S+)'
)
ADHOC_SIGN_RE = re.compile(
    r'(?:^|\s)(?:--sign(?:=|\s+)|-s(?:=|\s+)?)(?:"-"|\'-\'|-(?=\s|$))'
)
SIGN_IDENTITY_RE = re.compile(
    r'(?:^|\s)(?:--sign(?:=|\s+)|-s(?:=|\s+))(?P<val>"[^"]*"|\'[^\']*\'|\S+)'
)
OPTIONS_RUNTIME_RE = re.compile(r"(?:^|\s)--options(?:=|\s+)runtime(?=\s|$)")
TIMESTAMP_FLAG_RE = re.compile(r"(?:^|\s)--timestamp(?=\s|$)")
VERIFY_FLAG_RE = re.compile(r"(?:^|\s)--verify(?=\s|$)")
VERIFY_DEEP_STRICT_RE = re.compile(r"--verify\b(?=.*--deep\b)(?=.*--strict\b)")
TEAM_ID_ENV_LINE_RE = re.compile(r"^\s*APPLE_TEAM_ID\s*:(.*)$")
SHELL_ASSIGN_RE = re.compile(
    r"""^\s*(?:(?:export|local|readonly|declare|typeset)(?:\s+(?:-[A-Za-z]+|--))*\s+)?([A-Za-z_][A-Za-z0-9_]*)=(?P<val>"[^"]*"|'[^']*'|[^\s;&|]+)\s*$"""
)
SECRET_DEV_ID_EXPR_RE = re.compile(
    r"^\$\{\{\s*secrets\.APPLE_DEVELOPER_ID_IDENTITY\s*\}\}$"
)
STEP_OUTPUT_EXPR_RE = re.compile(
    r"^\$\{\{\s*steps\.([A-Za-z0-9_-]+)\.outputs\.([A-Za-z0-9_-]+)\s*\}\}$"
)
SHELL_VAR_EXPANSION_RE = re.compile(
    r"""^(?:\$(?P<bare>[A-Za-z_][A-Za-z0-9_]*)|\$\{(?P<braced>[A-Za-z_][A-Za-z0-9_]*)\}|"\$(?P<dq_bare>[A-Za-z_][A-Za-z0-9_]*)"|"\$\{(?P<dq_braced>[A-Za-z_][A-Za-z0-9_]*)\}")$"""
)
YAML_KV_RE = re.compile(r"^([A-Za-z_][A-Za-z0-9_-]*)\s*:(.*)$")
COPY_CMD_RE = re.compile(
    r"^(?:(?:sudo|env)\s+)*(?:cp|install|ditto|mv|ln)\s+"
)
INSTALL_VALUE_FLAGS = frozenset({"-m", "-o", "-g", "-f", "-B", "-S", "-h"})
GITHUB_OUTPUT_REF_RE = re.compile(r"\$\{?GITHUB_OUTPUT\}?")
GITHUB_OUTPUT_REDIRECT_RE = re.compile(
    r'(?P<op>>>?)\s*(?:"\$GITHUB_OUTPUT"|"\$\{GITHUB_OUTPUT\}"|\$GITHUB_OUTPUT|\$\{GITHUB_OUTPUT\})(?:\s|$)'
)
GITHUB_OUTPUT_ECHO_RE = re.compile(
    r"""^\s*echo\s+(?P<payload>"[^"]*"|'[^']*'|\S+)\s*(?P<op>>>?)\s*(?:"\$GITHUB_OUTPUT"|"\$\{GITHUB_OUTPUT\}"|\$GITHUB_OUTPUT|\$\{GITHUB_OUTPUT\})\s*$"""
)
GITHUB_OUTPUT_PRINTF_RE = re.compile(
    r"""^\s*printf\s+(?P<fmt>"[^"]*"|'[^']*')\s+(?P<arg>"[^"]*"|'[^']*'|\S+)\s*(?P<op>>>?)\s*(?:"\$GITHUB_OUTPUT"|"\$\{GITHUB_OUTPUT\}"|\$GITHUB_OUTPUT|\$\{GITHUB_OUTPUT\})\s*$"""
)

CodesignRunner = Callable[[list[str]], tuple[int, str, str]]


@dataclass(frozen=True)
class WorkflowStep:
    job_name: str
    step_id: str | None
    env: dict[str, str]
    run: str


@dataclass(frozen=True)
class EmbeddedDylibTarget:
    label: str
    basename: str
    path: str
    var_names: frozenset[str]


@dataclass(frozen=True)
class BundleInspection:
    path: Path
    plist_bundle_id: str
    codesign_identifier: str
    team_identifier: str
    designated_requirement: str
    authorities: tuple[str, ...]


def make_codesign_runner(codesign_bin: str = DEFAULT_CODESIGN_BIN) -> CodesignRunner:
    def runner(args: list[str]) -> tuple[int, str, str]:
        try:
            proc = subprocess.run(
                [codesign_bin, *args],
                capture_output=True,
                text=True,
                check=False,
            )
        except OSError as exc:
            return 127, "", f"failed to execute {codesign_bin!r}: {exc}"
        return proc.returncode, proc.stdout, proc.stderr

    return runner


default_codesign_runner = make_codesign_runner(DEFAULT_CODESIGN_BIN)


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


def _strip_shell_comment(line: str) -> str:
    """Strip an unquoted inline `# ...` comment from a shell or YAML line."""
    in_single = False
    in_double = False
    escaped = False
    for idx, ch in enumerate(line):
        if escaped:
            escaped = False
            continue
        if in_single:
            if ch == "'":
                in_single = False
            continue
        if ch == "\\":
            escaped = True
            continue
        if in_double:
            if ch == '"':
                in_double = False
            continue
        if ch == "'":
            in_single = True
        elif ch == '"':
            in_double = True
        elif ch == "#" and (idx == 0 or line[idx - 1].isspace() or line[idx - 1] in ";&|()"):
            return line[:idx]
    return line


def _strip_matching_quotes(value: str) -> str:
    if len(value) >= 2 and value[0] == value[-1] and value[0] in ("'", '"'):
        return value[1:-1]
    return value


def _extract_shell_var_name(token: str) -> str | None:
    """Return VAR if token expands $VAR / ${VAR} (unquoted or double-quoted)."""
    m = SHELL_VAR_EXPANSION_RE.match(token.strip())
    if not m:
        return None
    return m.group("bare") or m.group("braced") or m.group("dq_bare") or m.group("dq_braced")


HEREDOC_START_RE = re.compile(
    r"<<(-?)\s*(?:'([A-Za-z_][A-Za-z0-9_-]*)'|\"([A-Za-z_][A-Za-z0-9_-]*)\"|([A-Za-z_][A-Za-z0-9_-]*))"
)
SHELL_UNSET_RE = re.compile(r"^unset(?:\s+(?:-[fv]\s+)*)(.+)$")


def _find_heredoc_delimiter(line: str) -> tuple[str, bool] | None:
    """Return (delimiter, strip_tabs) if an unquoted heredoc starts on `line`."""
    in_single = False
    in_double = False
    escaped = False
    i = 0
    n = len(line)
    while i < n:
        ch = line[i]
        if escaped:
            escaped = False
            i += 1
            continue
        if in_single:
            if ch == "'":
                in_single = False
            i += 1
            continue
        if ch == "\\":
            escaped = True
            i += 1
            continue
        if in_double:
            if ch == '"':
                in_double = False
            i += 1
            continue
        if ch == "'":
            in_single = True
            i += 1
            continue
        if ch == '"':
            in_double = True
            i += 1
            continue
        if ch == "<" and i + 1 < n and line[i + 1] == "<":
            if i + 2 < n and line[i + 2] == "<":
                i += 3
                continue
            m = HEREDOC_START_RE.match(line, i)
            if m:
                delim = m.group(2) or m.group(3) or m.group(4)
                return (delim, m.group(1) == "-")
        i += 1
    return None


def _join_shell_lines(text: str) -> list[str]:
    """Strip shell comments, skip heredoc bodies, and join trailing backslash continuations."""
    joined_lines: list[str] = []
    buf = ""
    heredoc_delim: str | None = None
    heredoc_strip_tabs = False
    for raw_line in text.splitlines():
        if heredoc_delim is not None:
            candidate = raw_line.lstrip("\t") if heredoc_strip_tabs else raw_line
            if candidate == heredoc_delim:
                heredoc_delim = None
                heredoc_strip_tabs = False
            continue
        cleaned = _strip_shell_comment(raw_line)
        stripped = cleaned.lstrip()
        if not buf and not stripped:
            continue
        if stripped.endswith("\\") and not stripped.endswith("\\\\"):
            buf += stripped[:-1].rstrip() + " "
        else:
            full_line = (buf + stripped).strip()
            buf = ""
            hd = _find_heredoc_delimiter(full_line)
            if hd is not None:
                heredoc_delim, heredoc_strip_tabs = hd
            joined_lines.append(full_line)
    if buf.strip():
        joined_lines.append(buf.strip())
    return joined_lines


def _split_shell_segments(line: str) -> list[str]:
    """Split a joined shell line on top-level command separators (`;`, `&&`, `||`, `|`)."""
    segments: list[str] = []
    in_single = False
    in_double = False
    escaped = False
    start = 0
    idx = 0
    n = len(line)
    while idx < n:
        ch = line[idx]
        if escaped:
            escaped = False
            idx += 1
            continue
        if in_single:
            if ch == "'":
                in_single = False
            idx += 1
            continue
        if ch == "\\":
            escaped = True
            idx += 1
            continue
        if in_double:
            if ch == '"':
                in_double = False
            idx += 1
            continue
        if ch == "'":
            in_single = True
            idx += 1
            continue
        if ch == '"':
            in_double = True
            idx += 1
            continue
        if ch in ";&|":
            seg = line[start:idx].strip()
            if seg:
                segments.append(seg)
            if idx + 1 < n and line[idx + 1] == ch and ch in "&|":
                idx += 2
            else:
                idx += 1
            start = idx
            continue
        idx += 1
    tail = line[start:].strip()
    if tail:
        segments.append(tail)
    return segments


def _tokenize_shell_cmd(cmd: str) -> list[str]:
    try:
        return shlex.split(cmd, posix=True)
    except ValueError:
        return [_strip_matching_quotes(tok) for tok in cmd.split()]


def _tokenize_shell_cmd_raw(cmd: str) -> list[str]:
    """Split a shell command into whitespace-delimited tokens while preserving quote chars."""
    tokens: list[str] = []
    cur: list[str] = []
    in_single = False
    in_double = False
    escaped = False
    for ch in cmd:
        if escaped:
            cur.append(ch)
            escaped = False
            continue
        if in_single:
            cur.append(ch)
            if ch == "'":
                in_single = False
            continue
        if ch == "\\":
            cur.append(ch)
            escaped = True
            continue
        if in_double:
            cur.append(ch)
            if ch == '"':
                in_double = False
            continue
        if ch == "'":
            in_single = True
            cur.append(ch)
        elif ch == '"':
            in_double = True
            cur.append(ch)
        elif ch.isspace():
            if cur:
                tokens.append("".join(cur))
                cur = []
        else:
            cur.append(ch)
    if cur:
        tokens.append("".join(cur))
    return tokens


def _parse_workflow_steps(text: str) -> list[WorkflowStep]:
    """Extract workflow steps with merged workflow -> job -> step env and raw run scripts."""
    lines = text.splitlines()
    workflow_env: dict[str, str] = {}
    job_env: dict[str, str] = {}
    steps: list[WorkflowStep] = []

    in_top_env = False
    in_jobs = False
    job_name_indent: int | None = None
    cur_job_name = ""
    job_key_indent: int | None = None
    in_job_env = False
    job_env_indent: int | None = None
    in_steps = False
    step_dash_indent: int | None = None
    step_key_indent: int | None = None

    cur_step_active = False
    cur_step_id: str | None = None
    cur_step_env: dict[str, str] = {}
    in_step_env = False
    step_env_indent: int | None = None
    in_step_run = False
    step_run_indent: int | None = None
    step_run_content_indent: int | None = None
    cur_step_run: list[str] = []

    def finalize_step() -> None:
        nonlocal cur_step_active, cur_step_id, cur_step_env, in_step_env, step_env_indent
        nonlocal in_step_run, step_run_indent, step_run_content_indent, cur_step_run
        if cur_step_active:
            merged_env = {**workflow_env, **job_env, **cur_step_env}
            steps.append(
                WorkflowStep(
                    job_name=cur_job_name,
                    step_id=cur_step_id,
                    env=merged_env,
                    run="\n".join(cur_step_run),
                )
            )
        cur_step_active = False
        cur_step_id = None
        cur_step_env = {}
        in_step_env = False
        step_env_indent = None
        in_step_run = False
        step_run_indent = None
        step_run_content_indent = None
        cur_step_run = []

    def parse_env_entry(content: str, target: dict[str, str]) -> None:
        m = YAML_KV_RE.match(content)
        if m:
            target[m.group(1)] = _strip_matching_quotes(m.group(2).strip())

    def handle_step_kv(key: str, raw_val: str, indent: int) -> None:
        nonlocal cur_step_id, in_step_env, step_env_indent, in_step_run, step_run_indent, step_run_content_indent, cur_step_run
        val = raw_val.strip()
        if key == "id":
            cur_step_id = _strip_matching_quotes(val) if val else None
        elif key == "env":
            in_step_env = True
            step_env_indent = indent
        elif key == "run":
            if val and val[0] in ("|", ">"):
                in_step_run = True
                step_run_indent = indent
                step_run_content_indent = None
            elif val:
                cur_step_run.append(_strip_matching_quotes(val))

    for raw_line in lines:
        if in_step_run:
            if not raw_line.strip():
                cur_step_run.append("")
                continue
            indent = len(raw_line) - len(raw_line.lstrip(" "))
            if step_run_indent is not None and indent > step_run_indent:
                if step_run_content_indent is None:
                    step_run_content_indent = indent
                strip_n = min(step_run_content_indent, indent)
                cur_step_run.append(raw_line[strip_n:])
                continue
            in_step_run = False
            step_run_indent = None
            step_run_content_indent = None

        cleaned = _strip_shell_comment(raw_line).rstrip()
        if not cleaned.strip():
            continue
        indent = len(cleaned) - len(cleaned.lstrip(" "))
        stripped = cleaned.strip()

        if in_step_env:
            if step_env_indent is not None and indent > step_env_indent:
                parse_env_entry(stripped, cur_step_env)
                continue
            in_step_env = False
            step_env_indent = None

        if in_top_env:
            if indent > 0:
                parse_env_entry(stripped, workflow_env)
                continue
            in_top_env = False

        if in_job_env:
            if job_env_indent is not None and indent > job_env_indent:
                parse_env_entry(stripped, job_env)
                continue
            in_job_env = False
            job_env_indent = None

        if indent == 0:
            finalize_step()
            in_jobs = False
            in_steps = False
            job_name_indent = None
            job_key_indent = None
            step_dash_indent = None
            step_key_indent = None
            job_env = {}
            if stripped == "env:":
                in_top_env = True
            elif stripped == "jobs:":
                in_jobs = True
            continue

        if not in_jobs:
            continue

        if job_name_indent is None or indent <= job_name_indent:
            if stripped.endswith(":"):
                finalize_step()
                job_name_indent = indent
                cur_job_name = stripped[:-1].strip()
                job_key_indent = None
                job_env = {}
                in_steps = False
                step_dash_indent = None
                step_key_indent = None
                continue

        if job_key_indent is None and job_name_indent is not None and indent > job_name_indent:
            job_key_indent = indent

        if in_steps and job_key_indent is not None and indent <= job_key_indent:
            finalize_step()
            in_steps = False
            step_dash_indent = None
            step_key_indent = None

        if not in_steps:
            if job_key_indent is not None and indent == job_key_indent:
                if stripped == "env:":
                    in_job_env = True
                    job_env_indent = indent
                elif stripped == "steps:":
                    in_steps = True
            continue

        if step_dash_indent is None and stripped.startswith("- "):
            step_dash_indent = indent

        if step_dash_indent is not None and indent == step_dash_indent and stripped.startswith("- "):
            finalize_step()
            cur_step_active = True
            after_dash = stripped[2:].lstrip()
            step_key_indent = indent + (len(stripped) - len(after_dash))
            m = YAML_KV_RE.match(after_dash)
            if m:
                handle_step_kv(m.group(1), m.group(2), indent)
            continue

        if cur_step_active and step_key_indent is not None and indent == step_key_indent:
            m = YAML_KV_RE.match(stripped)
            if m:
                handle_step_kv(m.group(1), m.group(2), indent)

    finalize_step()
    return steps


def _strip_shell_keyword_prefix(seg: str) -> str:
    return re.sub(r"^(?:(?:then|do|else)\s+)+", "", seg)


def _collect_step_secret_outputs(steps: list[WorkflowStep]) -> dict[str, set[str]]:
    """Return per-job `steps.<id>.outputs.<name>` refs populated from secrets.APPLE_DEVELOPER_ID_IDENTITY."""
    trusted_by_job: dict[str, set[str]] = {}
    for step in steps:
        if not step.step_id:
            continue
        current_secret_vars = {
            k for k, v in step.env.items() if SECRET_DEV_ID_EXPR_RE.match(v.strip())
        }
        job_outputs = trusted_by_job.setdefault(step.job_name, set())
        step_outputs: set[str] = set()
        output_alias_vars: set[str] = {"GITHUB_OUTPUT"}
        step_output_tainted = False
        for k, v in step.env.items():
            if GITHUB_OUTPUT_REF_RE.search(v):
                output_alias_vars.add(k)
                step_output_tainted = True
        for line in _join_shell_lines(step.run):
            for raw_seg in _split_shell_segments(line):
                seg = _strip_shell_keyword_prefix(raw_seg)
                m_unset = SHELL_UNSET_RE.match(seg)
                if m_unset:
                    for tok in _tokenize_shell_cmd(m_unset.group(1)):
                        current_secret_vars.discard(tok)
                        if tok != "GITHUB_OUTPUT":
                            output_alias_vars.discard(tok)
                    continue
                m_assign = SHELL_ASSIGN_RE.match(seg)
                if m_assign:
                    var_name = m_assign.group(1)
                    raw_val = m_assign.group("val")
                    rhs_var = _extract_shell_var_name(raw_val)
                    if rhs_var is not None and rhs_var in current_secret_vars:
                        current_secret_vars.add(var_name)
                    else:
                        current_secret_vars.discard(var_name)
                    if any(
                        re.search(rf"\$\{{?{re.escape(av)}\}}?(?![A-Za-z0-9_])", raw_val)
                        for av in output_alias_vars
                    ):
                        output_alias_vars.add(var_name)
                        step_output_tainted = True
                        job_outputs.difference_update(step_outputs)
                        step_outputs.clear()
                    elif var_name != "GITHUB_OUTPUT":
                        output_alias_vars.discard(var_name)
                    continue
                mentions_output = any(
                    re.search(rf"\$\{{?{re.escape(av)}\}}?(?![A-Za-z0-9_])", seg)
                    for av in output_alias_vars
                )
                if not mentions_output:
                    continue
                m_redir = GITHUB_OUTPUT_REDIRECT_RE.search(seg)
                if m_redir is None:
                    # Any non-redirect reference (e.g. `tee -a "$GITHUB_OUTPUT"`, `exec 3>>"$GITHUB_OUTPUT"`,
                    # `printf -v out ... "$GITHUB_OUTPUT"`, or alias write) taints this step's outputs.
                    step_output_tainted = True
                    job_outputs.difference_update(step_outputs)
                    step_outputs.clear()
                    continue
                if m_redir.group("op") == ">":
                    # Truncating `$GITHUB_OUTPUT` wipes all outputs emitted earlier in this step.
                    job_outputs.difference_update(step_outputs)
                    step_outputs.clear()
                m_echo = GITHUB_OUTPUT_ECHO_RE.match(seg)
                if m_echo:
                    raw_payload = m_echo.group("payload").strip()
                    is_single_quoted = len(raw_payload) >= 2 and raw_payload[0] == "'" and raw_payload[-1] == "'"
                    payload = _strip_matching_quotes(raw_payload)
                    if "=" not in payload:
                        step_output_tainted = True
                        job_outputs.difference_update(step_outputs)
                        step_outputs.clear()
                        continue
                    out_name, rhs = payload.split("=", 1)
                    out_name = out_name.strip()
                    rhs = rhs.strip()
                    ref = f"steps.{step.step_id}.outputs.{out_name}"
                    if not step_output_tainted and SECRET_DEV_ID_EXPR_RE.match(rhs):
                        job_outputs.add(ref)
                        step_outputs.add(ref)
                    elif not step_output_tainted and not is_single_quoted:
                        var_name = _extract_shell_var_name(rhs)
                        if var_name and var_name in current_secret_vars:
                            job_outputs.add(ref)
                            step_outputs.add(ref)
                        else:
                            job_outputs.discard(ref)
                    else:
                        job_outputs.discard(ref)
                    continue
                m_printf = GITHUB_OUTPUT_PRINTF_RE.match(seg)
                if m_printf:
                    fmt = _strip_matching_quotes(m_printf.group("fmt"))
                    arg = m_printf.group("arg").strip()
                    m_fmt = re.match(r"^([A-Za-z0-9_-]+)=%s(?:\\n)?$", fmt)
                    if not m_fmt:
                        # E.g. `printf '%s\n' "identity=Apple Development: Test" >> "$GITHUB_OUTPUT"`.
                        step_output_tainted = True
                        job_outputs.difference_update(step_outputs)
                        step_outputs.clear()
                        continue
                    out_name = m_fmt.group(1)
                    ref = f"steps.{step.step_id}.outputs.{out_name}"
                    var_name = _extract_shell_var_name(arg)
                    if not step_output_tainted and (
                        (var_name and var_name in current_secret_vars)
                        or SECRET_DEV_ID_EXPR_RE.match(_strip_matching_quotes(arg))
                    ):
                        job_outputs.add(ref)
                        step_outputs.add(ref)
                    else:
                        job_outputs.discard(ref)
                    continue
                # Any other unrecognized write to `$GITHUB_OUTPUT` (e.g. `exec 3>>"$GITHUB_OUTPUT"`) taints the step.
                step_output_tainted = True
                job_outputs.difference_update(step_outputs)
                step_outputs.clear()
    return trusted_by_job


def _is_trusted_identity_env_value(value: str, trusted_outputs: set[str]) -> bool:
    stripped = value.strip()
    if SECRET_DEV_ID_EXPR_RE.match(stripped):
        return True
    m_out = STEP_OUTPUT_EXPR_RE.match(stripped)
    if m_out:
        ref = f"steps.{m_out.group(1)}.outputs.{m_out.group(2)}"
        return ref in trusted_outputs
    return False


def _is_bundle_dylib_path(value: str) -> bool:
    if not value.endswith(".dylib"):
        return False
    return bool(
        re.search(r"(?:^|/)(?:Contents|Frameworks)/.*\.dylib$", value)
        or re.search(r"\.app/.*\.dylib$", value)
        or re.search(r"^\$\{?(?:app|APP|APP_PATH|BUNDLE_PATH)\}?(?:/.*)?\.dylib$", value)
    )


def _is_bundle_dir_path(value: str, app_vars: set[str]) -> bool:
    if re.search(r"(?:^|/)(?:Contents|Frameworks)(?:/|$)", value):
        return True
    if re.search(r"\.app(?:/|$)", value):
        return True
    for var in app_vars:
        if value in (f"${var}", f"${{{var}}}") or value.startswith(f"${var}/") or value.startswith(f"${{{var}}}/"):
            return True
    return False


def _expand_path_vars(path: str, var_values: dict[str, str]) -> str:
    """Expand `$var`/`${var}` references whose values are known in `var_values`."""
    norm = _normalize_shell_path(path)
    for _ in range(4):
        changed = False
        for k, v in var_values.items():
            prefix = f"${k}/"
            if norm == f"${k}":
                norm = _normalize_shell_path(v)
                changed = True
            elif norm.startswith(prefix):
                norm = _normalize_shell_path(v.rstrip("/") + "/" + norm[len(prefix) :])
                changed = True
        if not changed:
            break
    return norm


def _collect_embedded_dylibs(steps: list[WorkflowStep]) -> list[EmbeddedDylibTarget]:
    """Detect `.dylib` files embedded into the `.app` bundle via in-order assignments and copies."""
    by_path: dict[str, EmbeddedDylibTarget] = {}

    def record(path: str, var_values: dict[str, str], var_name: str | None = None) -> None:
        norm = _expand_path_vars(path, var_values)
        basename = norm.rsplit("/", 1)[-1]
        existing = by_path.get(norm)
        if existing is not None:
            if var_name and var_name not in existing.var_names:
                by_path[norm] = EmbeddedDylibTarget(
                    label=existing.label,
                    basename=basename,
                    path=existing.path,
                    var_names=existing.var_names | {var_name},
                )
            return
        by_path[norm] = EmbeddedDylibTarget(
            label=norm,
            basename=basename,
            path=norm,
            var_names=frozenset({var_name}) if var_name else frozenset(),
        )

    for step in steps:
        if not step.run:
            continue
        cur_app_vars: set[str] = {"app"}
        cur_var_values: dict[str, str] = {}
        cur_dylib_vars: dict[str, str] = {}
        for k, v in step.env.items():
            cur_var_values[k] = v
            if v == EXPECTED_APP_NAME or v.endswith(f"/{EXPECTED_APP_NAME}"):
                cur_app_vars.add(k)
            if v.endswith(".dylib"):
                expanded = _expand_path_vars(v, cur_var_values)
                cur_dylib_vars[k] = expanded
                if _is_bundle_dylib_path(expanded):
                    record(expanded, cur_var_values, var_name=k)

        for line in _join_shell_lines(step.run):
            for raw_seg in _split_shell_segments(line):
                seg = _strip_shell_keyword_prefix(raw_seg)
                m_unset = SHELL_UNSET_RE.match(seg)
                if m_unset:
                    for tok in _tokenize_shell_cmd(m_unset.group(1)):
                        cur_app_vars.discard(tok)
                        cur_var_values.pop(tok, None)
                        cur_dylib_vars.pop(tok, None)
                    continue
                m_assign = SHELL_ASSIGN_RE.match(seg)
                if m_assign:
                    var_name = m_assign.group(1)
                    raw_rhs = m_assign.group("val")
                    rhs_var = _extract_shell_var_name(raw_rhs)
                    unquoted_rhs = _strip_matching_quotes(raw_rhs)
                    expanded_rhs = _expand_path_vars(unquoted_rhs, cur_var_values)
                    cur_var_values[var_name] = expanded_rhs
                    if expanded_rhs == EXPECTED_APP_NAME or expanded_rhs.endswith(f"/{EXPECTED_APP_NAME}"):
                        cur_app_vars.add(var_name)
                    else:
                        cur_app_vars.discard(var_name)
                    if rhs_var is not None and rhs_var in cur_dylib_vars:
                        resolved_rhs = cur_dylib_vars[rhs_var]
                        cur_dylib_vars[var_name] = resolved_rhs
                        if _is_bundle_dylib_path(resolved_rhs):
                            record(resolved_rhs, cur_var_values, var_name=var_name)
                    elif expanded_rhs.endswith(".dylib"):
                        cur_dylib_vars[var_name] = expanded_rhs
                        if _is_bundle_dylib_path(expanded_rhs):
                            record(expanded_rhs, cur_var_values, var_name=var_name)
                    else:
                        cur_dylib_vars.pop(var_name, None)
                    continue
                if not COPY_CMD_RE.match(seg):
                    continue
                tokens = _tokenize_shell_cmd(seg)
                if not tokens:
                    continue
                idx = 0
                while idx < len(tokens) and tokens[idx] in ("sudo", "env"):
                    idx += 1
                if idx >= len(tokens):
                    continue
                verb = tokens[idx]
                idx += 1
                positional: list[str] = []
                while idx < len(tokens):
                    tok = tokens[idx]
                    if tok == "--":
                        positional.extend(tokens[idx + 1 :])
                        break
                    if tok.startswith("-") and tok != "-":
                        if verb == "install" and tok in INSTALL_VALUE_FLAGS:
                            idx += 2
                            continue
                        idx += 1
                        continue
                    positional.append(tok)
                    idx += 1
                if len(positional) < 2:
                    continue
                sources, dest = positional[:-1], positional[-1]
                dest_var = _extract_shell_var_name(dest)
                if dest_var and dest_var in cur_dylib_vars and _is_bundle_dylib_path(cur_dylib_vars[dest_var]):
                    record(cur_dylib_vars[dest_var], cur_var_values, var_name=dest_var)
                    continue
                expanded_dest = _expand_path_vars(dest, cur_var_values)
                if _is_bundle_dylib_path(expanded_dest):
                    record(expanded_dest, cur_var_values)
                    continue
                if _is_bundle_dir_path(dest, cur_app_vars) or _is_bundle_dir_path(expanded_dest, cur_app_vars):
                    for src in sources:
                        src_var = _extract_shell_var_name(src)
                        resolved_src = cur_dylib_vars.get(src_var, src) if src_var else src
                        if resolved_src.endswith(".dylib"):
                            basename = resolved_src.rsplit("/", 1)[-1]
                            record(f"{expanded_dest.rstrip('/')}/{basename}", cur_var_values)

    return list(by_path.values())


def _get_codesign_raw_target(cmd: str) -> str:
    tokens = _tokenize_shell_cmd_raw(cmd)
    return tokens[-1] if len(tokens) >= 2 else ""


def _is_dylib_signing_cmd(cmd: str, dylib_vars: dict[str, str]) -> bool:
    raw_target = _get_codesign_raw_target(cmd)
    if not raw_target:
        return False
    target_var = _extract_shell_var_name(raw_target)
    if target_var is not None:
        return target_var in dylib_vars
    target = _strip_matching_quotes(raw_target)
    return target.endswith(".dylib")


def _is_app_bundle_target(cmd: str, app_vars: set[str]) -> bool:
    raw_target = _get_codesign_raw_target(cmd)
    if not raw_target:
        return False
    target_var = _extract_shell_var_name(raw_target)
    if target_var is not None:
        return target_var in app_vars
    if len(raw_target) >= 2 and raw_target[0] == "'" and raw_target[-1] == "'":
        # Single-quoted strings never expand shell variables (e.g. `'$app'`).
        literal = raw_target[1:-1]
        return literal == EXPECTED_APP_NAME or (
            literal.endswith(f"/{EXPECTED_APP_NAME}") and "$" not in literal
        )
    target = _strip_matching_quotes(raw_target)
    return target == EXPECTED_APP_NAME or target.endswith(f"/{EXPECTED_APP_NAME}")


def _normalize_shell_path(path: str) -> str:
    """Normalize `${var}` to `$var` and collapse repeated slashes for exact path comparison."""
    norm = re.sub(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}", r"$\1", path.strip())
    return re.sub(r"/{2,}", "/", norm)


def _resolve_codesign_dylib_target(
    cmd: str,
    cur_dylib_vars: dict[str, str],
    cur_var_values: dict[str, str],
) -> str | None:
    """Resolve the exact target path of a dylib codesign command using live per-step variables."""
    raw_target = _get_codesign_raw_target(cmd)
    if not raw_target:
        return None
    target_var = _extract_shell_var_name(raw_target)
    if target_var is not None:
        resolved = cur_dylib_vars.get(target_var)
        return _expand_path_vars(resolved, cur_var_values) if resolved is not None else None
    if len(raw_target) >= 2 and raw_target[0] == "'" and raw_target[-1] == "'":
        literal = raw_target[1:-1]
        if "$" in literal:
            return None
        target = literal
    else:
        target = _strip_matching_quotes(raw_target)
    if not target.endswith(".dylib"):
        return None
    return _expand_path_vars(target, cur_var_values)


def _matches_embedded_dylib_target(
    resolved_target: str,
    emb: EmbeddedDylibTarget,
) -> bool:
    if not _is_bundle_dylib_path(resolved_target):
        return False
    norm_emb = _normalize_shell_path(emb.path)
    if emb.basename == "*.dylib":
        emb_dir = norm_emb.rsplit("/", 1)[0] if "/" in norm_emb else ""
        return bool(emb_dir) and resolved_target.startswith(emb_dir + "/")
    return resolved_target == norm_emb


def _has_valid_developer_id_identity(cmd: str, trusted_id_vars: set[str]) -> bool:
    if ADHOC_SIGN_RE.search(cmd):
        return False
    matches = list(SIGN_IDENTITY_RE.finditer(cmd))
    if not matches:
        return False
    for match in matches:
        raw_val = match.group("val").strip()
        var_name = _extract_shell_var_name(raw_val)
        if var_name is not None:
            if var_name not in trusted_id_vars:
                return False
            continue
        unquoted = _strip_matching_quotes(raw_val).strip()
        if not unquoted.startswith(DEVELOPER_ID_PREFIX):
            return False
        if not unquoted[len(DEVELOPER_ID_PREFIX) :].strip():
            return False
    return True


def _has_valid_identifier_flag(
    cmd: str,
    bundle_id_defined: bool,
    bundle_id_value: str | None,
) -> bool:
    matches = list(IDENTIFIER_ARG_RE.finditer(cmd))
    if not matches:
        return False
    for match in matches:
        raw_val = match.group("val").strip()
        var_name = _extract_shell_var_name(raw_val)
        if var_name is not None:
            if var_name != "BUNDLE_ID":
                return False
            if not bundle_id_defined or bundle_id_value != EXPECTED_BUNDLE_ID:
                return False
            continue
        unquoted = _strip_matching_quotes(raw_val)
        if unquoted != EXPECTED_BUNDLE_ID:
            return False
    return True


def check_workflow_tcc(workflow: Path, text: str) -> list[str]:
    """Verify a GitHub Actions workflow preserves macOS bundle ID, signing flags, and Team ID wiring."""
    errors: list[str] = []

    plist_text = XML_COMMENT_RE.sub("", text)
    bundle_ids = PLIST_BUNDLE_ID_RE.findall(plist_text)
    if not bundle_ids:
        errors.append(
            f"{workflow}: must set <key>CFBundleIdentifier</key> to {EXPECTED_BUNDLE_ID}"
        )
    else:
        for found in bundle_ids:
            if found != EXPECTED_BUNDLE_ID:
                errors.append(
                    f"{workflow}: CFBundleIdentifier={found!r}, expected {EXPECTED_BUNDLE_ID!r}"
                )

    steps = _parse_workflow_steps(text)
    trusted_outputs_by_job = _collect_step_secret_outputs(steps)
    embedded_dylibs = _collect_embedded_dylibs(steps)

    signing_cmds: list[str] = []
    verify_cmds: list[str] = []
    valid_dev_id_dylib_targets: list[str] = []
    dev_id_app_signing_seen = False

    for step in steps:
        if not step.run:
            continue
        trusted_outputs = trusted_outputs_by_job.get(step.job_name, set())
        trusted_id_vars = {
            k for k, v in step.env.items() if _is_trusted_identity_env_value(v, trusted_outputs)
        }
        bundle_id_defined = "BUNDLE_ID" in step.env
        bundle_id_value: str | None = step.env.get("BUNDLE_ID")
        cur_app_vars: set[str] = set()
        cur_var_values: dict[str, str] = {}
        cur_dylib_vars: dict[str, str] = {}
        for k, v in step.env.items():
            cur_var_values[k] = v
            if v == EXPECTED_APP_NAME or v.endswith(f"/{EXPECTED_APP_NAME}"):
                cur_app_vars.add(k)
            if v.endswith(".dylib"):
                cur_dylib_vars[k] = _expand_path_vars(v, cur_var_values)

        for line in _join_shell_lines(step.run):
            for raw_seg in _split_shell_segments(line):
                seg = _strip_shell_keyword_prefix(raw_seg)
                m_unset = SHELL_UNSET_RE.match(seg)
                if m_unset:
                    for tok in _tokenize_shell_cmd(m_unset.group(1)):
                        trusted_id_vars.discard(tok)
                        cur_app_vars.discard(tok)
                        cur_var_values.pop(tok, None)
                        cur_dylib_vars.pop(tok, None)
                        if tok == "BUNDLE_ID":
                            bundle_id_defined = False
                            bundle_id_value = None
                    continue
                m_assign = SHELL_ASSIGN_RE.match(seg)
                if m_assign:
                    var_name = m_assign.group(1)
                    raw_rhs = m_assign.group("val")
                    rhs_var = _extract_shell_var_name(raw_rhs)
                    unquoted_rhs = _strip_matching_quotes(raw_rhs)
                    expanded_rhs = _expand_path_vars(unquoted_rhs, cur_var_values)
                    cur_var_values[var_name] = expanded_rhs
                    if var_name == "BUNDLE_ID":
                        bundle_id_defined = True
                        if rhs_var is not None:
                            bundle_id_value = None
                        else:
                            bundle_id_value = unquoted_rhs
                    if rhs_var is not None and rhs_var in trusted_id_vars:
                        trusted_id_vars.add(var_name)
                    elif var_name in trusted_id_vars:
                        trusted_id_vars.discard(var_name)
                    if expanded_rhs == EXPECTED_APP_NAME or expanded_rhs.endswith(f"/{EXPECTED_APP_NAME}"):
                        cur_app_vars.add(var_name)
                    else:
                        cur_app_vars.discard(var_name)
                    if rhs_var is not None and rhs_var in cur_dylib_vars:
                        cur_dylib_vars[var_name] = cur_dylib_vars[rhs_var]
                    elif expanded_rhs.endswith(".dylib"):
                        cur_dylib_vars[var_name] = expanded_rhs
                    else:
                        cur_dylib_vars.pop(var_name, None)
                    continue

                if not re.match(r"^codesign(?:\s|$)", seg):
                    continue
                if VERIFY_FLAG_RE.search(seg):
                    verify_cmds.append(seg)
                    continue

                signing_cmds.append(seg)
                is_dylib = _is_dylib_signing_cmd(seg, cur_dylib_vars)
                is_app = _is_app_bundle_target(seg, cur_app_vars)
                has_identifier = _has_valid_identifier_flag(
                    seg, bundle_id_defined, bundle_id_value
                )
                has_valid_id = _has_valid_developer_id_identity(seg, trusted_id_vars)
                has_runtime_and_ts = bool(
                    OPTIONS_RUNTIME_RE.search(seg) and TIMESTAMP_FLAG_RE.search(seg)
                )

                if not is_dylib and not has_identifier:
                    errors.append(
                        f"{workflow}: codesign signing step must pass --identifier {EXPECTED_BUNDLE_ID}: {seg}"
                    )
                if not has_valid_id:
                    errors.append(
                        f"{workflow}: Developer ID codesign step must pass a Developer ID Application "
                        f"--sign identity (or variable wired from secrets.APPLE_DEVELOPER_ID_IDENTITY): {seg}"
                    )
                elif not has_runtime_and_ts:
                    errors.append(
                        f"{workflow}: Developer ID codesign step must pass --options runtime --timestamp: {seg}"
                    )
                else:
                    if is_dylib:
                        resolved_target = _resolve_codesign_dylib_target(
                            seg, cur_dylib_vars, cur_var_values
                        )
                        if resolved_target is not None:
                            valid_dev_id_dylib_targets.append(resolved_target)
                    if is_app and has_identifier:
                        dev_id_app_signing_seen = True

    if not signing_cmds:
        errors.append(f"{workflow}: missing codesign signing step")
    if signing_cmds and not dev_id_app_signing_seen:
        errors.append(
            f"{workflow}: missing non-ad-hoc Developer ID codesign signing step targeting {EXPECTED_APP_NAME} / $app"
        )

    for emb in embedded_dylibs:
        if not any(_matches_embedded_dylib_target(t, emb) for t in valid_dev_id_dylib_targets):
            errors.append(
                f"{workflow}: embedded dylib {emb.label!r} must be signed with Developer ID "
                f"(--options runtime --timestamp)"
            )

    if not any(VERIFY_DEEP_STRICT_RE.search(cmd) for cmd in verify_cmds):
        errors.append(f"{workflow}: must run `codesign --verify --deep --strict`")

    team_id_values: list[str] = []
    for raw_line in text.splitlines():
        cleaned = _strip_shell_comment(raw_line)
        m = TEAM_ID_ENV_LINE_RE.match(cleaned)
        if m:
            team_id_values.append(_strip_matching_quotes(m.group(1).strip()).strip())
    if not team_id_values or any(not val for val in team_id_values):
        errors.append(
            f"{workflow}: must wire a non-empty APPLE_TEAM_ID into the build"
        )

    return errors


def check_static_repo(root: Path) -> list[str]:
    errors: list[str] = []
    script = root / "scripts/install-macos.sh"
    if not script.is_file():
        return [f"missing {script}"]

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

    for rel in REQUIRED_WORKFLOW_PATHS:
        wf = root / rel
        if not wf.is_file():
            errors.append(f"missing workflow {wf}")
            continue
        errors.extend(check_workflow_tcc(wf, wf.read_text(encoding="utf-8")))

    for rel in OPTIONAL_WORKFLOW_PATHS:
        wf = root / rel
        if wf.is_file():
            errors.extend(check_workflow_tcc(wf, wf.read_text(encoding="utf-8")))

    return errors


def parse_codesign_dvv(output: str) -> tuple[str, str, tuple[str, ...]]:
    """Extract Identifier, TeamIdentifier, and Authority values from `codesign -dvv` output."""
    identifier = ""
    team_identifier = ""
    authorities: list[str] = []
    for line in output.splitlines():
        if line.startswith("Identifier="):
            identifier = line.split("=", 1)[1].strip()
        elif line.startswith("TeamIdentifier="):
            team_identifier = line.split("=", 1)[1].strip()
        elif line.startswith("Authority="):
            authorities.append(line.split("=", 1)[1].strip())
    return identifier, team_identifier, tuple(authorities)


def parse_designated_requirement(output: str) -> str | None:
    m = DESIGNATED_RE.search(output)
    return m.group(1).strip() if m else None


def has_bundle_id_anchor(designated: str, bundle_id: str) -> bool:
    return re.search(rf'\bidentifier\s+"{re.escape(bundle_id)}"', designated) is not None


def has_cdhash(designated: str) -> bool:
    return CDHASH_RE.search(designated) is not None


def is_pure_cdhash_requirement(designated: str) -> bool:
    return PURE_CDHASH_RE.fullmatch(designated.strip()) is not None


def extract_subject_ou(designated: str) -> str | None:
    m = SUBJECT_OU_RE.search(designated)
    if not m:
        return None
    return m.group(1) or m.group(2)


def _read_regular_file_bytes(path: Path) -> bytes:
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0)
    fd = os.open(path, flags)
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            raise ValueError(f"{path} is not a regular file")
        with os.fdopen(fd, "rb", closefd=False) as handle:
            return handle.read()
    finally:
        os.close(fd)


def inspect_app_bundle(
    app_path: Path,
    runner: CodesignRunner = default_codesign_runner,
    *,
    codesign_bin: str | None = None,
) -> tuple[BundleInspection | None, list[str]]:
    errors: list[str] = []
    if codesign_bin is not None:
        runner = make_codesign_runner(codesign_bin)

    try:
        app_st = os.lstat(app_path)
    except OSError:
        return None, [f"{app_path}: app bundle directory does not exist"]
    if stat.S_ISLNK(app_st.st_mode):
        return None, [f"{app_path}: refusing symlink app bundle"]
    if not stat.S_ISDIR(app_st.st_mode):
        return None, [f"{app_path}: app bundle path is not a directory"]

    contents_path = app_path / "Contents"
    try:
        contents_st = os.lstat(contents_path)
    except OSError:
        return None, [f"{contents_path}: missing Contents directory"]
    if stat.S_ISLNK(contents_st.st_mode):
        return None, [f"{contents_path}: refusing symlink Contents directory"]
    if not stat.S_ISDIR(contents_st.st_mode):
        return None, [f"{contents_path}: Contents is not a directory"]

    plist_path = contents_path / "Info.plist"
    try:
        plist_st = os.lstat(plist_path)
    except OSError:
        return None, [f"{plist_path}: missing Info.plist"]
    if stat.S_ISLNK(plist_st.st_mode):
        return None, [f"{plist_path}: refusing symlink Info.plist"]
    if not stat.S_ISREG(plist_st.st_mode):
        return None, [f"{plist_path}: Info.plist is not a regular file"]

    try:
        plist_data = plistlib.loads(_read_regular_file_bytes(plist_path))
    except (plistlib.InvalidFileException, xml.parsers.expat.ExpatError, OSError, ValueError) as exc:
        return None, [f"{plist_path}: invalid Info.plist: {exc}"]
    if not isinstance(plist_data, dict):
        return None, [f"{plist_path}: Info.plist root must be a dict"]
    raw_id = plist_data.get("CFBundleIdentifier")
    if not isinstance(raw_id, str) or not raw_id.strip():
        return None, [f"{plist_path}: missing or empty CFBundleIdentifier"]
    plist_bundle_id = raw_id.strip()

    rc, out, err = runner(["--verify", "--deep", "--strict", str(app_path)])
    if rc != 0:
        detail = (err or out).strip()
        errors.append(f"{app_path}: codesign --verify --deep --strict failed (rc={rc}): {detail}")
        return None, errors

    rc, out, err = runner(["-dvv", str(app_path)])
    if rc != 0:
        detail = (err or out).strip()
        errors.append(f"{app_path}: codesign -dvv failed (rc={rc}): {detail}")
        return None, errors
    codesign_id, team_id, authorities = parse_codesign_dvv(f"{err}\n{out}")
    if not codesign_id:
        errors.append(f"{app_path}: codesign -dvv missing Identifier=")

    rc, out, err = runner(["-dr", "-", str(app_path)])
    if rc != 0:
        detail = (err or out).strip()
        errors.append(f"{app_path}: codesign -dr - failed (rc={rc}): {detail}")
        return None, errors
    designated = parse_designated_requirement(f"{out}\n{err}")
    if not designated:
        errors.append(f"{app_path}: codesign -dr - missing designated requirement")

    if errors:
        return None, errors

    return (
        BundleInspection(
            path=app_path,
            plist_bundle_id=plist_bundle_id,
            codesign_identifier=codesign_id,
            team_identifier=team_id,
            designated_requirement=designated or "",
            authorities=authorities,
        ),
        [],
    )


def _is_unset_team_id(team_id: str) -> bool:
    return not team_id or team_id.lower() == "not set"


def check_app_bundle(
    app_path: Path,
    *,
    expected_bundle_id: str = EXPECTED_BUNDLE_ID,
    expect_team_id: str | None = None,
    require_stable_tcc: bool = False,
    allow_adhoc: bool = False,
    runner: CodesignRunner = default_codesign_runner,
    codesign_bin: str | None = None,
) -> tuple[BundleInspection | None, list[str]]:
    inspection, errors = inspect_app_bundle(
        app_path,
        runner=runner,
        codesign_bin=codesign_bin,
    )
    if inspection is None:
        return None, errors

    if inspection.plist_bundle_id != expected_bundle_id:
        errors.append(
            f"{app_path}: Info.plist CFBundleIdentifier={inspection.plist_bundle_id!r}, expected {expected_bundle_id!r}"
        )
    if inspection.codesign_identifier != expected_bundle_id:
        errors.append(
            f"{app_path}: codesign Identifier={inspection.codesign_identifier!r}, expected {expected_bundle_id!r}"
        )
    has_team_id = not _is_unset_team_id(inspection.team_identifier)
    adhoc_cdhash_allowed = (
        allow_adhoc
        and not require_stable_tcc
        and expect_team_id is None
        and not has_team_id
        and is_pure_cdhash_requirement(inspection.designated_requirement)
    )
    if not adhoc_cdhash_allowed and not has_bundle_id_anchor(
        inspection.designated_requirement, expected_bundle_id
    ):
        errors.append(
            f'{app_path}: designated requirement must anchor identifier "{expected_bundle_id}": '
            f"{inspection.designated_requirement}"
        )

    if expect_team_id is not None:
        expected_team = expect_team_id.strip()
        if _is_unset_team_id(expected_team):
            errors.append(f"--expect-team-id must be a valid Team ID, got {expect_team_id!r}")
        elif not has_team_id:
            errors.append(
                f"{app_path}: TeamIdentifier is {inspection.team_identifier!r}, expected {expected_team!r}"
            )
        elif inspection.team_identifier != expected_team:
            errors.append(
                f"{app_path}: TeamIdentifier={inspection.team_identifier!r}, expected {expected_team!r}"
            )

    enforce_stable_tcc = require_stable_tcc or expect_team_id is not None or has_team_id
    if enforce_stable_tcc:
        if not has_team_id:
            errors.append(
                f"{app_path}: TeamIdentifier must be set for stable macOS TCC grants, got {inspection.team_identifier!r}"
            )
        if has_cdhash(inspection.designated_requirement):
            errors.append(
                f"{app_path}: designated requirement uses cdhash (invalidates TCC grants across rebuilds): "
                f"{inspection.designated_requirement}"
            )
        req_ou = extract_subject_ou(inspection.designated_requirement)
        target_ou = expect_team_id.strip() if expect_team_id is not None else inspection.team_identifier
        if not req_ou:
            errors.append(
                f"{app_path}: designated requirement must pin certificate leaf[subject.OU]: "
                f"{inspection.designated_requirement}"
            )
        elif not _is_unset_team_id(target_ou) and req_ou != target_ou:
            errors.append(
                f"{app_path}: designated requirement subject.OU={req_ou!r} does not match TeamIdentifier {target_ou!r}"
            )
    elif not adhoc_cdhash_allowed and has_cdhash(inspection.designated_requirement):
        errors.append(
            f"{app_path}: designated requirement uses cdhash (invalidates TCC grants across rebuilds): "
            f"{inspection.designated_requirement}"
        )

    return inspection, errors


def compare_upgrade_pair(
    old_app: Path,
    new_app: Path,
    *,
    expected_bundle_id: str = EXPECTED_BUNDLE_ID,
    expect_team_id: str | None = None,
    allow_adhoc: bool = False,
    runner: CodesignRunner = default_codesign_runner,
    codesign_bin: str | None = None,
) -> list[str]:
    require_stable = not allow_adhoc
    old_info, old_errors = check_app_bundle(
        old_app,
        expected_bundle_id=expected_bundle_id,
        expect_team_id=expect_team_id,
        require_stable_tcc=require_stable,
        allow_adhoc=allow_adhoc,
        runner=runner,
        codesign_bin=codesign_bin,
    )
    new_info, new_errors = check_app_bundle(
        new_app,
        expected_bundle_id=expected_bundle_id,
        expect_team_id=expect_team_id,
        require_stable_tcc=require_stable,
        allow_adhoc=allow_adhoc,
        runner=runner,
        codesign_bin=codesign_bin,
    )
    errors = [*old_errors, *new_errors]
    if old_info is None or new_info is None:
        return errors

    if old_info.plist_bundle_id != new_info.plist_bundle_id:
        errors.append(
            f"CFBundleIdentifier drifted across upgrade: {old_info.plist_bundle_id!r} -> {new_info.plist_bundle_id!r}"
        )
    if old_info.codesign_identifier != new_info.codesign_identifier:
        errors.append(
            f"codesign Identifier drifted across upgrade: {old_info.codesign_identifier!r} -> {new_info.codesign_identifier!r}"
        )
    if old_info.team_identifier != new_info.team_identifier:
        errors.append(
            f"TeamIdentifier drifted across upgrade: {old_info.team_identifier!r} -> {new_info.team_identifier!r}"
        )
    if not allow_adhoc and (
        _is_unset_team_id(old_info.team_identifier) or _is_unset_team_id(new_info.team_identifier)
    ):
        errors.append(
            f"TeamIdentifier must be set across upgrade unless --allow-adhoc is passed "
            f"({old_info.team_identifier!r} -> {new_info.team_identifier!r})"
        )
    if old_info.designated_requirement != new_info.designated_requirement:
        errors.append(
            "designated requirement drifted across upgrade:\n"
            f"  old: {old_info.designated_requirement}\n"
            f"  new: {new_info.designated_requirement}"
        )

    return errors


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Verify macOS codesigning and TCC permission invariance for plugged-in-desktop."
    )
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument(
        "--app",
        type=Path,
        metavar="PATH",
        help="Verify a live .app bundle's bundle ID, Team ID, and designated requirement.",
    )
    mode.add_argument(
        "--compare-upgrade",
        nargs=2,
        type=Path,
        metavar=("OLD_APP", "NEW_APP"),
        help="Verify two .app bundles preserve TCC identity across an upgrade.",
    )
    parser.add_argument(
        "--expect-team-id",
        default=None,
        help="Require TeamIdentifier and designated leaf[subject.OU] to match this Team ID.",
    )
    parser.add_argument(
        "--require-stable-tcc",
        action="store_true",
        help="Reject ad-hoc/cdhash designated requirements and require leaf[subject.OU].",
    )
    parser.add_argument(
        "--allow-adhoc",
        action="store_true",
        help="Allow unset TeamIdentifier and cdhash requirements in --compare-upgrade.",
    )
    parser.add_argument(
        "--codesign-bin",
        default=None,
        metavar="PATH",
        help=f"Path to codesign executable (default: {DEFAULT_CODESIGN_BIN}).",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    if args.allow_adhoc and (args.expect_team_id is not None or args.require_stable_tcc):
        print(
            "FAIL [check-codesign]: --allow-adhoc cannot be combined with --expect-team-id or --require-stable-tcc",
            file=sys.stderr,
        )
        return 1

    if args.app is not None:
        _, errors = check_app_bundle(
            args.app,
            expect_team_id=args.expect_team_id,
            require_stable_tcc=args.require_stable_tcc,
            allow_adhoc=args.allow_adhoc,
            codesign_bin=args.codesign_bin,
        )
        label = f"app {args.app}"
    elif args.compare_upgrade is not None:
        old_app, new_app = args.compare_upgrade
        errors = compare_upgrade_pair(
            old_app,
            new_app,
            expect_team_id=args.expect_team_id,
            allow_adhoc=args.allow_adhoc,
            codesign_bin=args.codesign_bin,
        )
        label = f"upgrade {old_app} -> {new_app}"
    else:
        if (
            args.expect_team_id is not None
            or args.require_stable_tcc
            or args.allow_adhoc
            or args.codesign_bin is not None
        ):
            print(
                "FAIL [check-codesign]: --expect-team-id, --require-stable-tcc, --allow-adhoc, and --codesign-bin require --app or --compare-upgrade",
                file=sys.stderr,
            )
            return 1
        root = Path(__file__).resolve().parent.parent
        errors = check_static_repo(root)
        label = EXPECTED_BUNDLE_ID

    if errors:
        for err in errors:
            print(f"FAIL [check-codesign]: {err}", file=sys.stderr)
        return 1

    print(f"check-codesign: ok ({label})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
