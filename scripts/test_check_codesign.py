#!/usr/bin/env python3
"""Unit and CLI tests for scripts/check-codesign.py.

Run: python3 -B scripts/test_check_codesign.py
"""

from __future__ import annotations

import importlib.util
import json
import os
import pathlib
import plistlib
import stat
import subprocess
import sys
import tempfile
import unittest

SCRIPT = pathlib.Path(__file__).resolve().parent / "check-codesign.py"
REPO_ROOT = SCRIPT.parent.parent

_SPEC = importlib.util.spec_from_file_location("check_codesign", SCRIPT)
assert _SPEC is not None and _SPEC.loader is not None
check_codesign = importlib.util.module_from_spec(_SPEC)
sys.modules["check_codesign"] = check_codesign
_SPEC.loader.exec_module(check_codesign)

BUNDLE_ID = check_codesign.EXPECTED_BUNDLE_ID
DEV_TEAM = "ABC1234567"
OTHER_TEAM = "XYZ9876543"


def dev_designated(
    bundle_id: str = BUNDLE_ID,
    team_id: str = DEV_TEAM,
    *,
    quoted_ou: bool = True,
) -> str:
    ou = f'"{team_id}"' if quoted_ou else team_id
    return (
        f'identifier "{bundle_id}" and anchor apple generic and '
        f"certificate 1[field.1.2.840.113635.100.6.2.6] and "
        f"certificate leaf[field.1.2.840.113635.100.6.1.13] and "
        f"certificate leaf[subject.OU] = {ou}"
    )


def adhoc_designated(cdhash_hex: str) -> str:
    return f'cdhash H"{cdhash_hex}"'


def make_app(
    root: pathlib.Path,
    name: str,
    bundle_id: str | None = BUNDLE_ID,
    *,
    corrupt_plist: bool = False,
    omit_plist: bool = False,
) -> pathlib.Path:
    app = root / name
    contents = app / "Contents"
    contents.mkdir(parents=True, exist_ok=True)
    plist_path = contents / "Info.plist"
    if omit_plist:
        return app
    if corrupt_plist:
        plist_path.write_bytes(b"<<<not-a-plist>>>")
        return app
    data = {"CFBundleName": "Plugged-In"}
    if bundle_id is not None:
        data["CFBundleIdentifier"] = bundle_id
    plist_path.write_bytes(plistlib.dumps(data))
    return app


def make_runner(bundles: dict[str, dict[str, object]]):
    def runner(args: list[str]) -> tuple[int, str, str]:
        target = args[-1]
        info = bundles[target]
        if args[:3] == ["--verify", "--deep", "--strict"]:
            rc = int(info.get("verify_rc", 0))
            return rc, "", str(info.get("verify_err", "a sealed resource is missing or invalid"))
        if args[0] == "-dvv":
            ident = info.get("identifier", BUNDLE_ID)
            team = info.get("team_id", DEV_TEAM)
            stderr = (
                f"Executable={target}/Contents/MacOS/plugged-in-desktop\n"
                f"Identifier={ident}\n"
                f"Format=app bundle with Mach-O thin (arm64)\n"
                f"TeamIdentifier={team}\n"
            )
            return int(info.get("dvv_rc", 0)), "", stderr
        if args[:2] == ["-dr", "-"]:
            req = str(info.get("designated", dev_designated()))
            prefix = str(info.get("dr_prefix", "designated => "))
            stdout = f"{prefix}{req}\n"
            return int(info.get("dr_rc", 0)), stdout, ""
        raise AssertionError(f"unexpected codesign args: {args}")

    return runner


def write_codesign_stub(bin_dir: pathlib.Path, spec_path: pathlib.Path) -> pathlib.Path:
    stub = bin_dir / "codesign"
    stub.write_text(
        "#!/usr/bin/env python3\n"
        "import json, sys\n"
        f"spec = json.loads(open({str(spec_path)!r}, encoding='utf-8').read())\n"
        "args = sys.argv[1:]\n"
        "target = args[-1]\n"
        "info = spec[target]\n"
        "if args[:3] == ['--verify', '--deep', '--strict']:\n"
        "    rc = int(info.get('verify_rc', 0))\n"
        "    if rc != 0:\n"
        "        print(info.get('verify_err', 'verify failed'), file=sys.stderr)\n"
        "    raise SystemExit(rc)\n"
        "if args[0] == '-dvv':\n"
        "    print(f\"Identifier={info['identifier']}\", file=sys.stderr)\n"
        "    print(f\"TeamIdentifier={info['team_id']}\", file=sys.stderr)\n"
        "    raise SystemExit(0)\n"
        "if args[:2] == ['-dr', '-']:\n"
        "    prefix = info.get('dr_prefix', 'designated => ')\n"
        "    print(f\"{prefix}{info['designated']}\")\n"
        "    raise SystemExit(0)\n"
        "raise SystemExit(2)\n",
        encoding="utf-8",
    )
    stub.chmod(stub.stat().st_mode | stat.S_IEXEC)
    return stub


class StaticRepoChecksTest(unittest.TestCase):
    def test_real_repo_passes_static_checks(self) -> None:
        errors = check_codesign.check_static_repo(REPO_ROOT)
        self.assertEqual(errors, [], f"expected no errors, got: {errors}")

    def test_cli_zero_arg_passes(self) -> None:
        proc = subprocess.run(
            [sys.executable, "-B", str(SCRIPT)],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn(BUNDLE_ID, proc.stdout)

    def test_cli_rejects_invalid_flag_combinations(self) -> None:
        missing_bin = str(REPO_ROOT / "no-such-codesign")
        bad_invocations = [
            (["--codesign-bin", missing_bin], "require --app or --compare-upgrade"),
            (["--app", str(REPO_ROOT), "--allow-adhoc", "--expect-team-id", DEV_TEAM], "cannot be combined"),
            (["--app", str(REPO_ROOT), "--allow-adhoc", "--require-stable-tcc"], "cannot be combined"),
        ]
        for args, needle in bad_invocations:
            proc = subprocess.run(
                [sys.executable, "-B", str(SCRIPT), *args],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(proc.returncode, 0, f"expected failure for {args}")
            self.assertIn(needle, proc.stderr)

    def test_optional_release_workflow_checked_when_present(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            (root / "scripts").mkdir()
            (root / ".github/workflows").mkdir(parents=True)
            (root / "scripts/install-macos.sh").write_bytes(
                (REPO_ROOT / "scripts/install-macos.sh").read_bytes()
            )
            (root / "Cargo.toml").write_bytes((REPO_ROOT / "Cargo.toml").read_bytes())
            canary = root / ".github/workflows/canary.yml"
            canary.write_bytes((REPO_ROOT / ".github/workflows/canary.yml").read_bytes())
            self.assertEqual(check_codesign.check_static_repo(root), [])

            release = root / ".github/workflows/release.yml"
            release.write_text(
                canary.read_text(encoding="utf-8").replace(
                    f"--identifier {BUNDLE_ID} ", ""
                ),
                encoding="utf-8",
            )
            errors = check_codesign.check_static_repo(root)
            self.assertTrue(any("release.yml" in e and "--identifier" in e for e in errors), errors)

    def test_missing_canary_workflow_fails_closed(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            (root / "scripts").mkdir()
            (root / "scripts/install-macos.sh").write_bytes(
                (REPO_ROOT / "scripts/install-macos.sh").read_bytes()
            )
            (root / "Cargo.toml").write_bytes((REPO_ROOT / "Cargo.toml").read_bytes())
            errors = check_codesign.check_static_repo(root)
            self.assertTrue(any("missing workflow" in e for e in errors), errors)

    def test_workflows_catch_mutations(self) -> None:
        for rel in check_codesign.REQUIRED_WORKFLOW_PATHS:
            wf = REPO_ROOT / rel
            original = wf.read_text(encoding="utf-8")
            with self.subTest(workflow=rel):
                self.assertEqual(check_codesign.check_workflow_tcc(wf, original), [])

                wrong_id = original.replace(
                    f"<string>{BUNDLE_ID}</string>", "<string>com.example.drifted</string>"
                )
                self.assertTrue(
                    any("CFBundleIdentifier" in e for e in check_codesign.check_workflow_tcc(wf, wrong_id))
                )

                no_plist_id = original.replace(
                    f"<key>CFBundleIdentifier</key><string>{BUNDLE_ID}</string>", ""
                )
                self.assertTrue(
                    any("CFBundleIdentifier" in e for e in check_codesign.check_workflow_tcc(wf, no_plist_id))
                )

                no_ident_flag = original.replace(f"--identifier {BUNDLE_ID} ", "")
                self.assertTrue(
                    any("--identifier" in e for e in check_codesign.check_workflow_tcc(wf, no_ident_flag))
                )

                # Removing --options runtime or --timestamp from either app or opus_lib must fail.
                no_app_runtime = original.replace(
                    f"--force --deep --options runtime --timestamp --identifier {BUNDLE_ID}",
                    f"--force --deep --timestamp --identifier {BUNDLE_ID}",
                )
                self.assertTrue(
                    any("--options runtime" in e for e in check_codesign.check_workflow_tcc(wf, no_app_runtime))
                )

                no_app_timestamp = original.replace(
                    f"--force --deep --options runtime --timestamp --identifier {BUNDLE_ID}",
                    f"--force --deep --options runtime --identifier {BUNDLE_ID}",
                )
                self.assertTrue(
                    any("--timestamp" in e for e in check_codesign.check_workflow_tcc(wf, no_app_timestamp))
                )

                no_dylib_timestamp = original.replace(
                    'codesign --force --options runtime --timestamp --sign "$IDENTITY" "$opus_lib"',
                    'codesign --force --options runtime --sign "$IDENTITY" "$opus_lib"',
                )
                self.assertTrue(
                    any("--timestamp" in e for e in check_codesign.check_workflow_tcc(wf, no_dylib_timestamp))
                )

                no_verify = original.replace('codesign --verify --deep --strict "$app"', "true")
                self.assertTrue(
                    any(
                        "codesign --verify --deep --strict" in e
                        for e in check_codesign.check_workflow_tcc(wf, no_verify)
                    )
                )

                team_line = "APPLE_TEAM_ID: ${{ secrets.APPLE_TEAM_ID || vars.APPLE_TEAM_ID }}"
                no_team_pin = original.replace(team_line, "")
                self.assertTrue(
                    any("APPLE_TEAM_ID" in e for e in check_codesign.check_workflow_tcc(wf, no_team_pin))
                )

                for bad_team in (
                    "APPLE_TEAM_ID:",
                    'APPLE_TEAM_ID: ""',
                    "APPLE_TEAM_ID: ''",
                    "APPLE_TEAM_ID: # ${{ secrets.APPLE_TEAM_ID }}",
                ):
                    mutated = original.replace(team_line, bad_team)
                    self.assertTrue(
                        any("APPLE_TEAM_ID" in e for e in check_codesign.check_workflow_tcc(wf, mutated)),
                        f"{rel}: expected failure for {bad_team!r}",
                    )

                for adhoc_flag in ('--sign "-"', "--sign '-'", '-s "-"', "-s '-'", "-s -", "-s-"):
                    mutated_app = original.replace(
                        f'--identifier {BUNDLE_ID} --sign "$IDENTITY" "$app"',
                        f'--identifier {BUNDLE_ID} {adhoc_flag} "$app"',
                    )
                    self.assertTrue(
                        any("Developer ID" in e for e in check_codesign.check_workflow_tcc(wf, mutated_app)),
                        f"{rel}: expected failure for app {adhoc_flag!r}",
                    )
                    mutated_dylib = original.replace(
                        '--sign "$IDENTITY" "$opus_lib"',
                        f'{adhoc_flag} "$opus_lib"',
                    )
                    self.assertTrue(
                        any("Developer ID" in e for e in check_codesign.check_workflow_tcc(wf, mutated_dylib)),
                        f"{rel}: expected failure for dylib {adhoc_flag!r}",
                    )

                no_sign_flag = original.replace('--sign "$IDENTITY" "$app"', '"$app"')
                self.assertTrue(
                    any("Developer ID" in e for e in check_codesign.check_workflow_tcc(wf, no_sign_flag)),
                    f"{rel}: expected failure when --sign is removed",
                )

                commented_strict = original.replace(
                    'codesign --verify --deep --strict "$app"',
                    'codesign --verify --deep # --strict "$app"',
                )
                self.assertTrue(
                    any(
                        "codesign --verify --deep --strict" in e
                        for e in check_codesign.check_workflow_tcc(wf, commented_strict)
                    ),
                    f"{rel}: expected failure when --strict is moved into inline comment",
                )

                quoted_hash = original.replace(
                    '--sign "$IDENTITY"', '--sign "Developer ID Application: Test #1"'
                )
                self.assertEqual(
                    check_codesign.check_workflow_tcc(wf, quoted_hash),
                    [],
                    f"{rel}: # inside quotes must not be stripped as a comment",
                )

                # P1 #1: removing libopus.0.dylib signing command must fail.
                no_dylib_sign = original.replace(
                    'codesign --force --options runtime --timestamp --sign "$IDENTITY" "$opus_lib"',
                    "",
                )
                dylib_errs = check_codesign.check_workflow_tcc(wf, no_dylib_sign)
                self.assertTrue(
                    any("embedded dylib" in e and "libopus.0.dylib" in e for e in dylib_errs),
                    dylib_errs,
                )

                # P1 #1: literal copy of an unsigned dylib into Frameworks/ must fail.
                unsigned_literal_dylib = original.replace(
                    'codesign --force --options runtime --timestamp --sign "$IDENTITY" "$opus_lib"',
                    'codesign --force --options runtime --timestamp --sign "$IDENTITY" "$opus_lib"\n'
                    '            cp -L "$opus_root/lib/libextra.dylib" "$app/Contents/Frameworks/libextra.dylib"',
                )
                extra_dylib_errs = check_codesign.check_workflow_tcc(wf, unsigned_literal_dylib)
                self.assertTrue(
                    any("embedded dylib" in e and "libextra.dylib" in e for e in extra_dylib_errs),
                    extra_dylib_errs,
                )

                # P1 #1: removing the $app signing command must fail.
                app_sign_line = (
                    f'codesign --force --deep --options runtime --timestamp '
                    f'--identifier {BUNDLE_ID} --sign "$IDENTITY" "$app"'
                )
                no_app_sign = original.replace(app_sign_line, "")
                app_sign_errs = check_codesign.check_workflow_tcc(wf, no_app_sign)
                self.assertTrue(
                    any("Plugged-In.app" in e or "$app" in e for e in app_sign_errs),
                    app_sign_errs,
                )

                # P1 #1: signing a non-app target with --identifier must not satisfy the app check.
                wrong_app_target = original.replace(
                    app_sign_line,
                    f'codesign --force --deep --options runtime --timestamp '
                    f'--identifier {BUNDLE_ID} --sign "$IDENTITY" "$other_target"',
                )
                wrong_target_errs = check_codesign.check_workflow_tcc(wf, wrong_app_target)
                self.assertTrue(
                    any("Plugged-In.app" in e or "$app" in e for e in wrong_target_errs),
                    wrong_target_errs,
                )

                # P1 #1: signing the source dylib outside the bundle must not satisfy embedded dylib check.
                source_dylib_sign = original.replace(
                    'codesign --force --options runtime --timestamp --sign "$IDENTITY" "$opus_lib"',
                    'codesign --force --options runtime --timestamp --sign "$IDENTITY" "/opt/homebrew/opt/opus/lib/libopus.0.dylib"',
                )
                source_dylib_errs = check_codesign.check_workflow_tcc(wf, source_dylib_sign)
                self.assertTrue(
                    any("embedded dylib" in e and "libopus.0.dylib" in e for e in source_dylib_errs),
                    source_dylib_errs,
                )

                # P1 #1: single-quoted '$app' must not satisfy app bundle target check.
                single_quoted_app = original.replace(
                    app_sign_line,
                    f'codesign --force --deep --options runtime --timestamp '
                    f'--identifier {BUNDLE_ID} --sign "$IDENTITY" \'$app\'',
                )
                sq_app_errs = check_codesign.check_workflow_tcc(wf, single_quoted_app)
                self.assertTrue(
                    any("Plugged-In.app" in e or "$app" in e for e in sq_app_errs),
                    sq_app_errs,
                )

                # P1 #1: literal Plugged-In.app target passes.
                literal_app_target = original.replace(
                    app_sign_line,
                    f'codesign --force --deep --options runtime --timestamp '
                    f'--identifier {BUNDLE_ID} --sign "$IDENTITY" "$RUNNER_TEMP/bundle/Plugged-In.app"',
                )
                self.assertEqual(check_codesign.check_workflow_tcc(wf, literal_app_target), [])

                # P1 #2: single-quoted GITHUB_OUTPUT payload must not be trusted.
                sq_output = original.replace(
                    'echo "identity=$IDENTITY" >> "$GITHUB_OUTPUT"',
                    "echo 'identity=$IDENTITY' >> \"$GITHUB_OUTPUT\"",
                )
                self.assertTrue(
                    any("Developer ID Application" in e for e in check_codesign.check_workflow_tcc(wf, sq_output))
                )

                # P1 #2: subsequent GITHUB_OUTPUT overwrite with untrusted identity must revoke trust.
                overwrite_output = original.replace(
                    'echo "identity=$IDENTITY" >> "$GITHUB_OUTPUT"',
                    'echo "identity=$IDENTITY" >> "$GITHUB_OUTPUT"\n          echo "identity=Apple Development: Test" >> "$GITHUB_OUTPUT"',
                )
                self.assertTrue(
                    any("Developer ID Application" in e for e in check_codesign.check_workflow_tcc(wf, overwrite_output))
                )

                # P1 #3: BUNDLE_ID assignment inside plist heredoc XML comment must not define BUNDLE_ID.
                heredoc_bundle_id = original.replace(
                    f"<key>CFBundleIdentifier</key><string>{BUNDLE_ID}</string>",
                    f"<key>CFBundleIdentifier</key><string>{BUNDLE_ID}</string>\n"
                    f'            <!-- BUNDLE_ID="{BUNDLE_ID}" -->',
                ).replace(f"--identifier {BUNDLE_ID}", '--identifier "$BUNDLE_ID"')
                self.assertTrue(
                    any("--identifier" in e for e in check_codesign.check_workflow_tcc(wf, heredoc_bundle_id))
                )

                # P1 #1: reassigning opus_lib to the source after copying must fail.
                reassigned_dylib_sign = original.replace(
                    'codesign --force --options runtime --timestamp --sign "$IDENTITY" "$opus_lib"',
                    'opus_lib="/opt/homebrew/opt/opus/lib/libopus.0.dylib"\n'
                    '            codesign --force --options runtime --timestamp --sign "$IDENTITY" "$opus_lib"',
                )
                reassigned_errs = check_codesign.check_workflow_tcc(wf, reassigned_dylib_sign)
                self.assertTrue(
                    any("embedded dylib" in e and "libopus.0.dylib" in e for e in reassigned_errs),
                    reassigned_errs,
                )

                # P1 #1: signing a same-named dylib inside a different .app bundle must fail.
                other_app_dylib = original.replace(
                    'codesign --force --options runtime --timestamp --sign "$IDENTITY" "$opus_lib"',
                    'codesign --force --options runtime --timestamp --sign "$IDENTITY" "/tmp/Other.app/Contents/Frameworks/libopus.0.dylib"',
                )
                other_app_errs = check_codesign.check_workflow_tcc(wf, other_app_dylib)
                self.assertTrue(
                    any("embedded dylib" in e and "libopus.0.dylib" in e for e in other_app_errs),
                    other_app_errs,
                )

                # P1 #1: rebinding app to /tmp/Other.app and recomputing opus_lib must fail.
                rebound_app_dylib = original.replace(
                    'codesign --force --options runtime --timestamp --sign "$IDENTITY" "$opus_lib"',
                    'app="/tmp/Other.app"\n'
                    '            opus_lib="$app/Contents/Frameworks/libopus.0.dylib"\n'
                    '            codesign --force --options runtime --timestamp --sign "$IDENTITY" "$opus_lib"',
                )
                rebound_errs = check_codesign.check_workflow_tcc(wf, rebound_app_dylib)
                self.assertTrue(
                    any("embedded dylib" in e and "libopus.0.dylib" in e for e in rebound_errs),
                    rebound_errs,
                )

                # P1 #2: overwriting GITHUB_OUTPUT with `>`, `printf '%s\n'`, or `tee -a` must revoke trust.
                for overwrite_cmd in (
                    'echo "identity=Apple Development: Test" > "$GITHUB_OUTPUT"',
                    "printf '%s\\n' \"identity=Apple Development: Test\" >> \"$GITHUB_OUTPUT\"",
                    'printf "identity=Apple Development: Test\\n" | tee -a "$GITHUB_OUTPUT" >/dev/null',
                ):
                    mutated_ow = original.replace(
                        'echo "identity=$IDENTITY" >> "$GITHUB_OUTPUT"',
                        'echo "identity=$IDENTITY" >> "$GITHUB_OUTPUT"\n          ' + overwrite_cmd,
                    )
                    self.assertTrue(
                        any("Developer ID Application" in e for e in check_codesign.check_workflow_tcc(wf, mutated_ow)),
                        f"expected failure for {overwrite_cmd}",
                    )

                # P1 #2: overwriting GITHUB_OUTPUT via alias variables (plain, readonly, declare, exec fd)
                # established before or after the trusted write must revoke trust.
                for alias_setup in (
                    'output="$GITHUB_OUTPUT"',
                    'readonly output="$GITHUB_OUTPUT"',
                    'declare -r output="$GITHUB_OUTPUT"',
                    'exec 3>>"$GITHUB_OUTPUT"',
                ):
                    alias_ow = original.replace(
                        'echo "identity=$IDENTITY" >> "$GITHUB_OUTPUT"',
                        f'          {alias_setup}\n'
                        '          echo "identity=$IDENTITY" >> "$GITHUB_OUTPUT"\n'
                        '          echo "identity=Apple Development: Test" >> "$output"',
                    )
                    self.assertTrue(
                        any("Developer ID Application" in e for e in check_codesign.check_workflow_tcc(wf, alias_ow)),
                        f"expected failure for alias setup: {alias_setup}",
                    )

                # P1 #3: increasing indentation of the signing run: | block by +2 spaces (valid YAML) must still pass!
                reindented_lines: list[str] = []
                in_sign_step = False
                in_sign_run = False
                for raw_l in original.splitlines():
                    if in_sign_run:
                        if raw_l.strip() and not raw_l.startswith("          "):
                            in_sign_run = False
                            in_sign_step = False
                            reindented_lines.append(raw_l)
                        else:
                            reindented_lines.append(("  " + raw_l) if raw_l.strip() else raw_l)
                        continue
                    reindented_lines.append(raw_l)
                    if "Bundle, sign and notarise Plugged-In.app" in raw_l:
                        in_sign_step = True
                    elif in_sign_step and raw_l.strip() == "run: |":
                        in_sign_run = True
                reindented_wf = "\n".join(reindented_lines) + "\n"
                self.assertNotEqual(
                    reindented_wf,
                    original,
                    "reindentation mutation must actually modify the signing run block",
                )
                self.assertEqual(
                    check_codesign.check_workflow_tcc(wf, reindented_wf),
                    [],
                    "valid +2-space YAML block scalar indentation must pass",
                )

                # P1 #3: indented `PLIST` inside an XML comment in the plist heredoc must not
                # prematurely close the heredoc and let a commented BUNDLE_ID assignment apply.
                indented_plist_comment = original.replace(
                    f"<key>CFBundleIdentifier</key><string>{BUNDLE_ID}</string>",
                    f"<key>CFBundleIdentifier</key><string>{BUNDLE_ID}</string>\n"
                    f"            <!--\n"
                    f"              PLIST\n"
                    f'              BUNDLE_ID="{BUNDLE_ID}"\n'
                    f"            -->",
                ).replace(f"--identifier {BUNDLE_ID}", '--identifier "$BUNDLE_ID"')
                self.assertTrue(
                    any("--identifier" in e for e in check_codesign.check_workflow_tcc(wf, indented_plist_comment))
                )

                # P1 #3: unset BUNDLE_ID after assignment must revoke BUNDLE_ID definition.
                unset_bundle_id = original.replace(
                    app_sign_line,
                    f'BUNDLE_ID="{BUNDLE_ID}"\n          unset BUNDLE_ID\n          '
                    + app_sign_line.replace(f"--identifier {BUNDLE_ID}", '--identifier "$BUNDLE_ID"'),
                )
                self.assertTrue(
                    any("--identifier" in e for e in check_codesign.check_workflow_tcc(wf, unset_bundle_id))
                )

                # P1 #2: non-Developer-ID hardcoded identities must fail.
                for bad_id in (
                    '"Apple Development: Test"',
                    '"Fairly Certain Dev"',
                    '"Developer ID Application:"',
                    '"Developer ID #1"',
                    "'$IDENTITY'",
                ):
                    mutated_id = original.replace('--sign "$IDENTITY"', f"--sign {bad_id}")
                    id_errs = check_codesign.check_workflow_tcc(wf, mutated_id)
                    self.assertTrue(
                        any("Developer ID Application" in e for e in id_errs),
                        f"{rel}: expected failure for --sign {bad_id}: {id_errs}",
                    )

                # P1 #2: poisoning the upstream secret env var in the apple step must fail.
                poisoned_upstream = original.replace(
                    "IDENTITY: ${{ secrets.APPLE_DEVELOPER_ID_IDENTITY }}",
                    'IDENTITY: "Apple Development: Test"',
                )
                self.assertTrue(
                    any(
                        "Developer ID Application" in e
                        for e in check_codesign.check_workflow_tcc(wf, poisoned_upstream)
                    )
                )

                # P1 #2: clobbering IDENTITY in the upstream apple step before GITHUB_OUTPUT must fail.
                upstream_clobber = original.replace(
                    'echo "identity=$IDENTITY" >> "$GITHUB_OUTPUT"',
                    'IDENTITY="Apple Development: Test"\n          echo "identity=$IDENTITY" >> "$GITHUB_OUTPUT"',
                )
                self.assertTrue(
                    any(
                        "Developer ID Application" in e
                        for e in check_codesign.check_workflow_tcc(wf, upstream_clobber)
                    )
                )

                # P1 #2: reassigning IDENTITY to a non-secret literal before codesign must fail.
                clobbered_identity = original.replace(
                    app_sign_line,
                    'IDENTITY="Apple Development: Test"\n          ' + app_sign_line,
                )
                self.assertTrue(
                    any(
                        "Developer ID Application" in e
                        for e in check_codesign.check_workflow_tcc(wf, clobbered_identity)
                    )
                )

                # P1 #2: direct secrets.APPLE_DEVELOPER_ID_IDENTITY env wiring passes.
                direct_secret = original.replace(
                    "IDENTITY: ${{ steps.apple.outputs.identity }}",
                    "IDENTITY: ${{ secrets.APPLE_DEVELOPER_ID_IDENTITY }}",
                )
                self.assertEqual(check_codesign.check_workflow_tcc(wf, direct_secret), [])

                # P1 #3: XML-commented CFBundleIdentifier must fail.
                xml_commented_plist = original.replace(
                    f"<key>CFBundleIdentifier</key><string>{BUNDLE_ID}</string>",
                    f"<!-- <key>CFBundleIdentifier</key><string>{BUNDLE_ID}</string> -->",
                )
                self.assertTrue(
                    any(
                        "CFBundleIdentifier" in e
                        for e in check_codesign.check_workflow_tcc(wf, xml_commented_plist)
                    )
                )

                # P1 #3: --identifier "$BUNDLE_ID" must fail when BUNDLE_ID is undefined,
                # commented out, or wrong, and pass when defined to EXPECTED_BUNDLE_ID.
                bundle_id_var_undef = original.replace(
                    f"--identifier {BUNDLE_ID} ", '--identifier "$BUNDLE_ID" '
                )
                self.assertTrue(
                    any(
                        "--identifier" in e
                        for e in check_codesign.check_workflow_tcc(wf, bundle_id_var_undef)
                    )
                )

                bundle_id_var_commented = bundle_id_var_undef.replace(
                    'codesign --force --deep --options runtime --timestamp --identifier "$BUNDLE_ID"',
                    f'# BUNDLE_ID="{BUNDLE_ID}"\n'
                    '          codesign --force --deep --options runtime --timestamp --identifier "$BUNDLE_ID"',
                )
                self.assertTrue(
                    any(
                        "--identifier" in e
                        for e in check_codesign.check_workflow_tcc(wf, bundle_id_var_commented)
                    )
                )

                bundle_id_var_wrong = bundle_id_var_undef.replace(
                    'codesign --force --deep --options runtime --timestamp --identifier "$BUNDLE_ID"',
                    'BUNDLE_ID="com.example.drifted"\n'
                    '          codesign --force --deep --options runtime --timestamp --identifier "$BUNDLE_ID"',
                )
                self.assertTrue(
                    any(
                        "--identifier" in e
                        for e in check_codesign.check_workflow_tcc(wf, bundle_id_var_wrong)
                    )
                )

                bundle_id_var_shell_ok = bundle_id_var_undef.replace(
                    'codesign --force --deep --options runtime --timestamp --identifier "$BUNDLE_ID"',
                    f'BUNDLE_ID="{BUNDLE_ID}"\n'
                    '          codesign --force --deep --options runtime --timestamp --identifier "$BUNDLE_ID"',
                )
                self.assertEqual(
                    check_codesign.check_workflow_tcc(wf, bundle_id_var_shell_ok),
                    [],
                )

                bundle_id_var_env_ok = bundle_id_var_undef.replace(
                    "IDENTITY: ${{ steps.apple.outputs.identity }}",
                    f"IDENTITY: ${{{{ steps.apple.outputs.identity }}}}\n"
                    f"          BUNDLE_ID: {BUNDLE_ID}",
                )
                self.assertEqual(
                    check_codesign.check_workflow_tcc(wf, bundle_id_var_env_ok),
                    [],
                )


class BundleAndUpgradeChecksTest(unittest.TestCase):
    def test_default_codesign_bin_is_absolute_usr_bin(self) -> None:
        self.assertEqual(check_codesign.DEFAULT_CODESIGN_BIN, "/usr/bin/codesign")

    def test_extract_subject_ou_quoted_and_unquoted(self) -> None:
        quoted = dev_designated(BUNDLE_ID, DEV_TEAM, quoted_ou=True)
        unquoted = dev_designated(BUNDLE_ID, DEV_TEAM, quoted_ou=False)
        self.assertEqual(check_codesign.extract_subject_ou(quoted), DEV_TEAM)
        self.assertEqual(check_codesign.extract_subject_ou(unquoted), DEV_TEAM)
        self.assertIsNone(
            check_codesign.extract_subject_ou(dev_designated(BUNDLE_ID, "ABC12345678", quoted_ou=False))
        )
        self.assertIsNone(
            check_codesign.extract_subject_ou(dev_designated(BUNDLE_ID, "SHORT", quoted_ou=True))
        )

    def test_identical_developer_id_upgrade_passes_quoted_and_unquoted_ou(self) -> None:
        for quoted_ou in (True, False):
            with self.subTest(quoted_ou=quoted_ou):
                with tempfile.TemporaryDirectory() as tmp:
                    root = pathlib.Path(tmp)
                    old_app = make_app(root, "Old.app")
                    new_app = make_app(root, "New.app")
                    req = dev_designated(BUNDLE_ID, DEV_TEAM, quoted_ou=quoted_ou)
                    runner = make_runner(
                        {
                            str(old_app): {
                                "identifier": BUNDLE_ID,
                                "team_id": DEV_TEAM,
                                "designated": req,
                            },
                            str(new_app): {
                                "identifier": BUNDLE_ID,
                                "team_id": DEV_TEAM,
                                "designated": req,
                            },
                        }
                    )
                    errors = check_codesign.compare_upgrade_pair(
                        old_app, new_app, expect_team_id=DEV_TEAM, runner=runner
                    )
                    self.assertEqual(errors, [])

    def test_drifted_team_id_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            old_app = make_app(root, "Old.app")
            new_app = make_app(root, "New.app")
            runner = make_runner(
                {
                    str(old_app): {
                        "identifier": BUNDLE_ID,
                        "team_id": DEV_TEAM,
                        "designated": dev_designated(BUNDLE_ID, DEV_TEAM),
                    },
                    str(new_app): {
                        "identifier": BUNDLE_ID,
                        "team_id": OTHER_TEAM,
                        "designated": dev_designated(BUNDLE_ID, OTHER_TEAM),
                    },
                }
            )
            errors = check_codesign.compare_upgrade_pair(old_app, new_app, runner=runner)
            self.assertTrue(any("TeamIdentifier drifted" in e for e in errors), errors)
            self.assertTrue(any("designated requirement drifted" in e for e in errors), errors)

    def test_drifted_bundle_id_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            old_app = make_app(root, "Old.app", BUNDLE_ID)
            new_app = make_app(root, "New.app", "com.example.renamed")
            runner = make_runner(
                {
                    str(old_app): {
                        "identifier": BUNDLE_ID,
                        "team_id": DEV_TEAM,
                        "designated": dev_designated(BUNDLE_ID, DEV_TEAM),
                    },
                    str(new_app): {
                        "identifier": "com.example.renamed",
                        "team_id": DEV_TEAM,
                        "designated": dev_designated("com.example.renamed", DEV_TEAM),
                    },
                }
            )
            errors = check_codesign.compare_upgrade_pair(old_app, new_app, runner=runner)
            self.assertTrue(any("CFBundleIdentifier" in e for e in errors), errors)
            self.assertTrue(any("codesign Identifier" in e for e in errors), errors)

    def test_adhoc_cdhash_fails_stable_tcc_and_upgrade_by_default(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            old_app = make_app(root, "Old.app")
            new_app = make_app(root, "New.app")
            runner = make_runner(
                {
                    str(old_app): {
                        "identifier": BUNDLE_ID,
                        "team_id": "not set",
                        "dr_prefix": "# designated => ",
                        "designated": adhoc_designated("0123456789abcdef" * 2 + "01234567"),
                    },
                    str(new_app): {
                        "identifier": BUNDLE_ID,
                        "team_id": "not set",
                        "dr_prefix": "# designated => ",
                        "designated": adhoc_designated("fedcba9876543210" * 2 + "89abcdef"),
                    },
                }
            )
            _, app_errors = check_codesign.check_app_bundle(
                old_app, require_stable_tcc=True, runner=runner
            )
            self.assertTrue(any("cdhash" in e for e in app_errors), app_errors)
            self.assertTrue(any("TeamIdentifier" in e for e in app_errors), app_errors)

            _, team_errors = check_codesign.check_app_bundle(
                old_app, expect_team_id=DEV_TEAM, runner=runner
            )
            self.assertTrue(any("not set" in e for e in team_errors), team_errors)
            self.assertTrue(any("cdhash" in e for e in team_errors), team_errors)

            upgrade_errors = check_codesign.compare_upgrade_pair(old_app, new_app, runner=runner)
            self.assertTrue(any("cdhash" in e for e in upgrade_errors), upgrade_errors)
            self.assertTrue(any("designated requirement drifted" in e for e in upgrade_errors), upgrade_errors)

            # Even with --allow-adhoc, drifted cdhash fails.
            drifted_adhoc_errors = check_codesign.compare_upgrade_pair(
                old_app, new_app, allow_adhoc=True, runner=runner
            )
            self.assertTrue(
                any("designated requirement drifted" in e for e in drifted_adhoc_errors),
                drifted_adhoc_errors,
            )

            # Even identical ad-hoc cdhash fails when --allow-adhoc is not set.
            same_hash_runner = make_runner(
                {
                    str(old_app): {
                        "identifier": BUNDLE_ID,
                        "team_id": "not set",
                        "dr_prefix": "# designated => ",
                        "designated": adhoc_designated("a" * 40),
                    },
                    str(new_app): {
                        "identifier": BUNDLE_ID,
                        "team_id": "not set",
                        "dr_prefix": "# designated => ",
                        "designated": adhoc_designated("a" * 40),
                    },
                }
            )
            default_same_errors = check_codesign.compare_upgrade_pair(
                old_app, new_app, runner=same_hash_runner
            )
            self.assertTrue(any("cdhash" in e for e in default_same_errors), default_same_errors)
            self.assertTrue(any("identifier" in e for e in default_same_errors), default_same_errors)
            self.assertEqual(
                check_codesign.compare_upgrade_pair(
                    old_app, new_app, allow_adhoc=True, runner=same_hash_runner
                ),
                [],
            )

            # Pure cdhash with --allow-adhoc still fails if Info.plist or codesign Identifier mismatches.
            bad_id_app = make_app(root, "BadId.app", "com.example.other")
            bad_id_runner = make_runner(
                {
                    str(old_app): {
                        "identifier": BUNDLE_ID,
                        "team_id": "not set",
                        "dr_prefix": "# designated => ",
                        "designated": adhoc_designated("a" * 40),
                    },
                    str(bad_id_app): {
                        "identifier": BUNDLE_ID,
                        "team_id": "not set",
                        "dr_prefix": "# designated => ",
                        "designated": adhoc_designated("a" * 40),
                    },
                }
            )
            bad_id_errors = check_codesign.compare_upgrade_pair(
                old_app, bad_id_app, allow_adhoc=True, runner=bad_id_runner
            )
            self.assertTrue(any("CFBundleIdentifier" in e for e in bad_id_errors), bad_id_errors)

    def test_allow_adhoc_still_enforces_stable_tcc_for_signed_team_bundles(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            old_app = make_app(root, "OldSigned.app")
            new_app = make_app(root, "NewSigned.app")
            missing_ou_req = f'identifier "{BUNDLE_ID}" and anchor apple generic'
            runner = make_runner(
                {
                    str(old_app): {
                        "identifier": BUNDLE_ID,
                        "team_id": DEV_TEAM,
                        "designated": missing_ou_req,
                    },
                    str(new_app): {
                        "identifier": BUNDLE_ID,
                        "team_id": DEV_TEAM,
                        "designated": missing_ou_req,
                    },
                }
            )
            _, single_errors = check_codesign.check_app_bundle(
                old_app, allow_adhoc=True, runner=runner
            )
            self.assertTrue(
                any("certificate leaf[subject.OU]" in e for e in single_errors), single_errors
            )

            cmp_errors = check_codesign.compare_upgrade_pair(
                old_app, new_app, allow_adhoc=True, runner=runner
            )
            self.assertTrue(
                any("certificate leaf[subject.OU]" in e for e in cmp_errors), cmp_errors
            )

            # Signed bundle with cdhash also fails under --allow-adhoc.
            cdhash_signed_runner = make_runner(
                {
                    str(old_app): {
                        "identifier": BUNDLE_ID,
                        "team_id": DEV_TEAM,
                        "designated": adhoc_designated("c" * 40),
                    },
                }
            )
            _, cdhash_signed_errors = check_codesign.check_app_bundle(
                old_app, allow_adhoc=True, runner=cdhash_signed_runner
            )
            self.assertTrue(any("cdhash" in e for e in cdhash_signed_errors), cdhash_signed_errors)
            self.assertTrue(
                any("certificate leaf[subject.OU]" in e for e in cdhash_signed_errors),
                cdhash_signed_errors,
            )

            # Even without TeamIdentifier, a non-pure cdhash requirement is rejected under --allow-adhoc.
            mixed_cdhash_runner = make_runner(
                {
                    str(old_app): {
                        "identifier": BUNDLE_ID,
                        "team_id": "not set",
                        "designated": f'identifier "{BUNDLE_ID}" and cdhash H"{"d" * 40}"',
                    },
                }
            )
            _, mixed_errors = check_codesign.check_app_bundle(
                old_app, allow_adhoc=True, runner=mixed_cdhash_runner
            )
            self.assertTrue(any("cdhash" in e for e in mixed_errors), mixed_errors)

            # CLI regression check for --compare-upgrade --allow-adhoc on signed bundles missing subject.OU.
            bin_dir = root / "bin"
            bin_dir.mkdir()
            spec_path = root / "codesign-spec.json"
            spec_path.write_text(
                json.dumps(
                    {
                        str(old_app): {
                            "identifier": BUNDLE_ID,
                            "team_id": DEV_TEAM,
                            "designated": missing_ou_req,
                        },
                        str(new_app): {
                            "identifier": BUNDLE_ID,
                            "team_id": DEV_TEAM,
                            "designated": missing_ou_req,
                        },
                    }
                ),
                encoding="utf-8",
            )
            stub = write_codesign_stub(bin_dir, spec_path)
            cli_proc = subprocess.run(
                [
                    sys.executable,
                    "-B",
                    str(SCRIPT),
                    "--compare-upgrade",
                    str(old_app),
                    str(new_app),
                    "--allow-adhoc",
                    "--codesign-bin",
                    str(stub),
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(cli_proc.returncode, 0)
            self.assertIn("certificate leaf[subject.OU]", cli_proc.stderr)

    def test_symlinks_malformed_xml_and_missing_codesign_bin(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            real_app = make_app(root, "Real.app")
            runner = make_runner(
                {
                    str(real_app): {
                        "identifier": BUNDLE_ID,
                        "team_id": DEV_TEAM,
                        "designated": dev_designated(BUNDLE_ID, DEV_TEAM, quoted_ou=False),
                    }
                }
            )

            sym_app = root / "Sym.app"
            os.symlink(real_app, sym_app)
            _, sym_app_errs = check_codesign.check_app_bundle(sym_app, runner=runner)
            self.assertTrue(any("symlink app bundle" in e for e in sym_app_errs), sym_app_errs)

            sym_contents_app = root / "SymContents.app"
            sym_contents_app.mkdir()
            os.symlink(real_app / "Contents", sym_contents_app / "Contents")
            _, sym_contents_errs = check_codesign.check_app_bundle(sym_contents_app, runner=runner)
            self.assertTrue(any("symlink Contents" in e for e in sym_contents_errs), sym_contents_errs)

            sym_plist_app = make_app(root, "SymPlist.app", omit_plist=True)
            os.symlink(real_app / "Contents" / "Info.plist", sym_plist_app / "Contents" / "Info.plist")
            _, sym_plist_errs = check_codesign.check_app_bundle(sym_plist_app, runner=runner)
            self.assertTrue(any("symlink Info.plist" in e for e in sym_plist_errs), sym_plist_errs)

            bad_xml_app = make_app(root, "BadXml.app", omit_plist=True)
            (bad_xml_app / "Contents" / "Info.plist").write_bytes(b"<plist><unclosed")
            _, xml_errs = check_codesign.check_app_bundle(bad_xml_app, runner=runner)
            self.assertTrue(any("invalid Info.plist" in e for e in xml_errs), xml_errs)

            missing_bin = str(root / "does-not-exist-codesign")
            _, bin_errs = check_codesign.check_app_bundle(real_app, codesign_bin=missing_bin)
            self.assertTrue(any("failed to execute" in e for e in bin_errs), bin_errs)

            cli_missing = subprocess.run(
                [
                    sys.executable,
                    "-B",
                    str(SCRIPT),
                    "--app",
                    str(real_app),
                    "--codesign-bin",
                    missing_bin,
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(cli_missing.returncode, 0)
            self.assertIn("failed to execute", cli_missing.stderr)
            self.assertNotIn("Traceback", cli_missing.stderr)

    def test_missing_corrupted_plist_and_failed_verify(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            missing = make_app(root, "Missing.app", omit_plist=True)
            corrupt = make_app(root, "Corrupt.app", corrupt_plist=True)
            bad_sig = make_app(root, "BadSig.app")
            runner = make_runner(
                {
                    str(bad_sig): {"verify_rc": 1, "verify_err": "invalid signature"},
                }
            )
            _, miss_errs = check_codesign.check_app_bundle(missing, runner=runner)
            self.assertTrue(any("missing Info.plist" in e for e in miss_errs), miss_errs)

            _, corr_errs = check_codesign.check_app_bundle(corrupt, runner=runner)
            self.assertTrue(any("invalid Info.plist" in e for e in corr_errs), corr_errs)

            _, sig_errs = check_codesign.check_app_bundle(bad_sig, runner=runner)
            self.assertTrue(
                any("codesign --verify --deep --strict failed" in e for e in sig_errs), sig_errs
            )

    def test_cli_app_and_compare_upgrade_with_codesign_bin(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            bin_dir = root / "bin"
            bin_dir.mkdir()
            old_app = make_app(root, "Old.app")
            new_app = make_app(root, "New.app")
            drift_app = make_app(root, "Drift.app")
            adhoc_a = make_app(root, "AdhocA.app")
            adhoc_b = make_app(root, "AdhocB.app")
            spec_path = root / "codesign-spec.json"
            spec_path.write_text(
                json.dumps(
                    {
                        str(old_app): {
                            "identifier": BUNDLE_ID,
                            "team_id": DEV_TEAM,
                            "designated": dev_designated(BUNDLE_ID, DEV_TEAM, quoted_ou=False),
                        },
                        str(new_app): {
                            "identifier": BUNDLE_ID,
                            "team_id": DEV_TEAM,
                            "designated": dev_designated(BUNDLE_ID, DEV_TEAM, quoted_ou=False),
                        },
                        str(drift_app): {
                            "identifier": BUNDLE_ID,
                            "team_id": OTHER_TEAM,
                            "designated": dev_designated(BUNDLE_ID, OTHER_TEAM, quoted_ou=True),
                        },
                        str(adhoc_a): {
                            "identifier": BUNDLE_ID,
                            "team_id": "not set",
                            "dr_prefix": "# designated => ",
                            "designated": adhoc_designated("b" * 40),
                        },
                        str(adhoc_b): {
                            "identifier": BUNDLE_ID,
                            "team_id": "not set",
                            "dr_prefix": "# designated => ",
                            "designated": adhoc_designated("b" * 40),
                        },
                    }
                ),
                encoding="utf-8",
            )
            stub = write_codesign_stub(bin_dir, spec_path)

            ok_app = subprocess.run(
                [
                    sys.executable,
                    "-B",
                    str(SCRIPT),
                    "--app",
                    str(old_app),
                    "--expect-team-id",
                    DEV_TEAM,
                    "--codesign-bin",
                    str(stub),
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(ok_app.returncode, 0, ok_app.stderr)

            ok_cmp = subprocess.run(
                [
                    sys.executable,
                    "-B",
                    str(SCRIPT),
                    "--compare-upgrade",
                    str(old_app),
                    str(new_app),
                    "--expect-team-id",
                    DEV_TEAM,
                    "--codesign-bin",
                    str(stub),
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(ok_cmp.returncode, 0, ok_cmp.stderr)

            bad_cmp = subprocess.run(
                [
                    sys.executable,
                    "-B",
                    str(SCRIPT),
                    "--compare-upgrade",
                    str(old_app),
                    str(drift_app),
                    "--codesign-bin",
                    str(stub),
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(bad_cmp.returncode, 0)
            self.assertIn("TeamIdentifier drifted", bad_cmp.stderr)

            bad_adhoc = subprocess.run(
                [
                    sys.executable,
                    "-B",
                    str(SCRIPT),
                    "--compare-upgrade",
                    str(adhoc_a),
                    str(adhoc_b),
                    "--codesign-bin",
                    str(stub),
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(bad_adhoc.returncode, 0)
            self.assertIn("cdhash", bad_adhoc.stderr)

            ok_adhoc = subprocess.run(
                [
                    sys.executable,
                    "-B",
                    str(SCRIPT),
                    "--compare-upgrade",
                    str(adhoc_a),
                    str(adhoc_b),
                    "--allow-adhoc",
                    "--codesign-bin",
                    str(stub),
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(ok_adhoc.returncode, 0, ok_adhoc.stderr)


if __name__ == "__main__":
    unittest.main()
