#!/usr/bin/env python3
"""Self-test for scripts/release-catalog.py.

Run: python3 -I -B scripts/test_release_catalog.py
"""

from __future__ import annotations

import hashlib
import json
import pathlib
import re
import subprocess
import sys
import tempfile

SCRIPT = pathlib.Path(__file__).resolve().parent / "release-catalog.py"
SHA_RE = re.compile(r"^[0-9a-f]{64}$")


def run(
    dist: pathlib.Path,
    out: pathlib.Path,
    *extra: str,
    version: str = "v0.2.0-canary.20261227.1",
    tag: str = "v0.2.0-canary.20261227.1",
    repo: str = "fairly-certain/plugged-in-desktop",
) -> subprocess.CompletedProcess[str]:
    cmd = [
        sys.executable,
        "-I",
        "-B",
        str(SCRIPT),
        "--dist",
        str(dist),
        "--version",
        version,
        "--repo",
        repo,
        "--tag",
        tag,
        "--out",
        str(out),
        *extra,
    ]
    return subprocess.run(cmd, capture_output=True, text=True, check=False)


def main() -> int:
    with tempfile.TemporaryDirectory() as tmp:
        root = pathlib.Path(tmp)
        missing = root / "no-such-dist"
        out = root / "clients-plugged-in-desktop.json"
        suite_out = root / "suite-entry-plugged-in-desktop.json"

        # Validation checks must run before --dist is read.
        bad_cases = [
            ("--min-daemon-api", "-1", "must be"),
            ("--min-daemon-api", str(2**31), "must be"),
            ("--min-daemon-api", str(2**63), "must be"),
            ("--min-daemon-api", str(2**64 - 1), "must be"),
            ("--seat-wire-protocol", "0", "must be"),
            ("--seat-wire-protocol", str(2**31), "must be"),
            ("--seat-wire-protocol", str(2**32), "must be"),
            ("--rollout-percent", "-1", "must be"),
            ("--rollout-percent", "101", "must be"),
            ("--notes-url", "http://example.com/notes", "https://"),
            ("--notes-url", "https://", "https://"),
            ("--notes-url", "https://:443/file", "https://"),
            ("--notes-url", "https://host:/file", "https://"),
            ("--notes-url", "https://host:0/file", "https://"),
            ("--notes-url", "https://host:99999/", "https://"),
            ("--notes-url", "https://bad..host/file", "https://"),
            ("--notes-url", "https://.host/file", "https://"),
            ("--notes-url", "https://host./file", "https://"),
            ("--notes-url", "https://bad|host/file", "https://"),
            ("--notes-url", "https://user@example.com/file", "https://"),
            ("--notes-url", "https://user:pass@example.com/a", "https://"),
            ("--notes-url", "https://example.com/\u0085x", "https://"),
            ("--notes-url", "https://example.com/\u009bx", "https://"),
            ("--notes-url", "https://example.com/a\\b", "https://"),
            ("--notes-url", "https://[dead]/file", "https://"),
            ("--notes-url", "https://[::1]extra/file", "https://"),
            ("--notes-url", "https://[fe80::1%eth0]/file", "https://"),
            ("--notes-url", "https://2001:db8::1/file", "https://"),
            ("--channel", "nightly", "invalid choice"),
            ("--commit", "NOTHEX!", "lowercase hex"),
        ]
        for flag, value, needle in bad_cases:
            result = run(missing, out, flag, value)
            assert result.returncode != 0, f"{flag} {value} was accepted"
            assert needle in result.stderr, (flag, value, result.stderr)
            assert not out.exists()

        # Bad repo / tag / version checks.
        for bad_repo in ("https://evil.example/a/b", "owner/..", "../repo", "owner/."):
            result = run(missing, out, repo=bad_repo)
            assert result.returncode != 0 and "--repo" in result.stderr, (bad_repo, result.stderr)
        for bad_tag in ("../evil", ".", "..", "bad/tag"):
            result = run(missing, out, tag=bad_tag)
            assert result.returncode != 0 and "--tag" in result.stderr, (bad_tag, result.stderr)
        for bad_ver in ("0.2", "vv0.1.0-..", "v0.1.0-.."):
            result = run(missing, out, version=bad_ver)
            assert result.returncode != 0 and "not a release version" in result.stderr, (bad_ver, result.stderr)

        # Missing --dist fails cleanly.
        result = run(missing, out)
        assert result.returncode != 0 and "does not exist" in result.stderr, result.stderr

        # Valid multi-platform run with signatures and suite entry.
        dist = root / "dist"
        dist.mkdir()
        linux_bytes = b"\x7fELF-x64"
        linux_arm_bytes = b"\x7fELF-arm64"
        macos_bytes = b"PK\x03\x04-macos-zip"
        sig_bytes = b"S" * 64
        arm_sig_bytes = b"R" * 64
        mac_sig_bytes = b"M" * 64

        (dist / "plugged-in-desktop-0.2.0-canary.20261227.1-linux-x64").write_bytes(linux_bytes)
        (dist / "plugged-in-desktop-0.2.0-canary.20261227.1-linux-x64.sig").write_bytes(sig_bytes)
        (dist / "plugged-in-desktop-0.2.0-canary.20261227.1-linux-arm64").write_bytes(linux_arm_bytes)
        (dist / "plugged-in-desktop-0.2.0-canary.20261227.1-macos-arm64.zip").write_bytes(macos_bytes)

        # --require-signatures must reject unsigned targets.
        result = run(dist, out, "--require-signatures")
        assert result.returncode != 0 and "missing required signature" in result.stderr, result.stderr

        # --expected-targets must reject missing targets.
        result = run(dist, out, "--expected-targets", "macos-arm64,linux-x64,linux-arm64,macos-x64")
        assert result.returncode != 0 and "missing expected targets" in result.stderr, result.stderr

        # Non-colliding / non-symlink destination checks.
        result = run(dist, out, "--suite-entry-out", str(out))
        assert result.returncode != 0 and "collision" in result.stderr, result.stderr
        result = run(dist, root / "SHA256SUMS")
        assert result.returncode != 0 and "collision" in result.stderr, result.stderr
        sym_dest = root / "sym-out.json"
        sym_dest.symlink_to(root / "target.json")
        result = run(dist, sym_dest)
        assert result.returncode != 0 and "symlink destination" in result.stderr, result.stderr

        # Re-run negative URL and integer-bound cases against a valid populated --dist.
        for flag, value, needle in bad_cases:
            if flag in ("--notes-url", "--min-daemon-api", "--seat-wire-protocol"):
                result = run(dist, out, flag, value)
                assert result.returncode != 0, f"{flag} {value!r} was accepted with populated dist"
                assert needle in result.stderr, (flag, value, result.stderr)
                assert not out.exists()

        # Valid alternate URL forms (port and bracketed IPv6) and max signed 32-bit int.
        for valid_url in ("https://example.com:8443/file", "https://[2001:db8::1]:443/file"):
            result = run(dist, out, "--notes-url", valid_url)
            assert result.returncode == 0, (valid_url, result.stderr)
            out.unlink()

        # Warning path when --require-signatures is not set.
        result = run(
            dist,
            out,
            "--channel",
            "canary",
            "--commit",
            "abcdef1234567",
            "--min-daemon-api",
            str((1 << 31) - 1),
            "--seat-wire-protocol",
            "2",
            "--rollout-percent",
            "25",
            "--required",
            "--notes-url",
            "https://github.com/fairly-certain/plugged-in-desktop/releases/tag/v0.2.0-canary.20261227.1",
            "--suite-entry-out",
            str(suite_out),
        )
        assert result.returncode == 0, result.stderr
        assert "linux-arm64 has no .sig" in result.stderr

        catalog = json.loads(out.read_text(encoding="utf-8"))
        assert catalog["version"] == "0.2.0-canary.20261227.1"
        assert catalog["channel"] == "canary"
        assert catalog["min_daemon_api"] == (1 << 31) - 1
        assert catalog["seat_wire_protocol"] == 2
        assert catalog["rollout_percent"] == 25
        assert catalog["required"] is True
        assert set(catalog["targets"]) == {"linux-x64", "linux-arm64", "macos-arm64"}
        assert catalog["archive"] == "plugged-in-desktop-0.2.0-canary.20261227.1-linux-x64"
        assert catalog["archive_sha256"] == hashlib.sha256(linux_bytes).hexdigest()

        for target_name, info in catalog["targets"].items():
            assert info["url"].startswith("https://github.com/fairly-certain/plugged-in-desktop/releases/download/"), target_name
            assert SHA_RE.fullmatch(info["sha256"]), target_name
            if "sig_url" in info:
                assert info["sig_url"].startswith("https://")
                assert SHA_RE.fullmatch(info["sig_sha256"])

        x64 = catalog["targets"]["linux-x64"]
        assert x64["sig_sha256"] == hashlib.sha256(sig_bytes).hexdigest()
        assert x64["size"] == len(linux_bytes)
        assert "sig_url" not in catalog["targets"]["linux-arm64"]

        suite = json.loads(suite_out.read_text(encoding="utf-8"))
        assert set(suite) == {
            "version",
            "repo",
            "tag",
            "manifest_url",
            "manifest_sha256",
            "channel",
            "min_daemon_api",
            "seat_wire_protocol",
            "required",
        }
        assert suite["version"] == "0.2.0-canary.20261227.1"
        assert suite["repo"] == "fairly-certain/plugged-in-desktop"
        assert suite["tag"] == "v0.2.0-canary.20261227.1"
        assert suite["manifest_url"] == (
            "https://github.com/fairly-certain/plugged-in-desktop/releases/download/"
            "v0.2.0-canary.20261227.1/clients-plugged-in-desktop.json"
        )
        assert SHA_RE.fullmatch(suite["manifest_sha256"])
        assert suite["manifest_sha256"] == hashlib.sha256(out.read_bytes()).hexdigest()
        assert suite["channel"] == "canary"
        assert suite["min_daemon_api"] == (1 << 31) - 1
        assert suite["seat_wire_protocol"] == 2
        assert suite["required"] is True

        sums_text = (root / "SHA256SUMS").read_text(encoding="utf-8")
        assert f"{hashlib.sha256(linux_bytes).hexdigest()}  plugged-in-desktop-0.2.0-canary.20261227.1-linux-x64" in sums_text
        assert f"{hashlib.sha256(sig_bytes).hexdigest()}  plugged-in-desktop-0.2.0-canary.20261227.1-linux-x64.sig" in sums_text
        assert f"{hashlib.sha256(macos_bytes).hexdigest()}  plugged-in-desktop-0.2.0-canary.20261227.1-macos-arm64.zip" in sums_text

        # Empty .sig must fail closed even without --require-signatures.
        arm_sig = dist / "plugged-in-desktop-0.2.0-canary.20261227.1-linux-arm64.sig"
        arm_sig.write_bytes(b"")
        result = run(dist, out)
        assert result.returncode != 0 and "empty signature" in result.stderr, result.stderr

        # Symlink .sig must fail closed.
        arm_sig.unlink()
        arm_sig.symlink_to(dist / "plugged-in-desktop-0.2.0-canary.20261227.1-linux-x64.sig")
        result = run(dist, out)
        assert result.returncode != 0 and "symlink" in result.stderr, result.stderr

        # All targets signed + --require-signatures + --expected-targets succeeds.
        arm_sig.unlink()
        arm_sig.write_bytes(arm_sig_bytes)
        (dist / "plugged-in-desktop-0.2.0-canary.20261227.1-macos-arm64.zip.sig").write_bytes(mac_sig_bytes)
        result = run(
            dist,
            out,
            "--require-signatures",
            "--expected-targets",
            "macos-arm64,linux-x64,linux-arm64",
            "--suite-entry-out",
            str(suite_out),
        )
        assert result.returncode == 0, result.stderr
        suite = json.loads(suite_out.read_text(encoding="utf-8"))
        assert suite["manifest_sha256"] == hashlib.sha256(out.read_bytes()).hexdigest()

        # Non-regular entry (directory) and symlink inside --dist must fail closed.
        subdir = dist / "nested"
        subdir.mkdir()
        result = run(dist, out)
        assert result.returncode != 0 and "non-regular" in result.stderr, result.stderr
        subdir.rmdir()
        stray_link = dist / "stray"
        stray_link.symlink_to(dist / "plugged-in-desktop-0.2.0-canary.20261227.1-linux-x64")
        result = run(dist, out)
        assert result.returncode != 0 and "symlink" in result.stderr, result.stderr

    print("test_release_catalog: ok")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
