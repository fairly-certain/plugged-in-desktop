"""Regression cases for the fixture runner. No desktop binaries required."""

import contextlib
import io
import json
import subprocess
import unittest
from pathlib import Path
from unittest.mock import patch

import rune_smoke as smoke


def button(name, key):
    return {"role": "button", "key": key, "name": name, "actions": ["click"]}


READY = [button(smoke.SIDECAR, "private-peer"), button("View Screen on maybe", "view")]
MIXED = [
    READY[0],
    dict(READY[1], actions=["scroll-into-view"]),
    {
        "role": "status",
        "name": "View Screen on maybe. Monitor · Consent needed. Approve capture on the peer.",
    },
    {
        "role": "status",
        "name": "Sidecar Display on maybe. Sidecar · Host reports ready",
    },
]
LIVE = [
    {"name": "Sidecar Display"},
    {"name": "Screen viewer status: Live"},
    {"key": "devices-screen-canvas"},
    button("Stop viewing maybe", "devices-screen-stop-viewing"),
]
ON = button(
    "Control: On — pause remote keyboard and mouse control",
    "devices-screen-toggle-control",
)
PAUSED = button(
    "Control: Paused — resume remote keyboard and mouse control",
    "devices-screen-toggle-control",
)
VIEWER = [
    {"key": "viewer-capture"},
    {"name": "Relayed · Low-Bandwidth"},
    button("Peers & Link", "tab-peers"),
]
PEERS = [
    {"key": "peers-view"},
    {"key": "kvm-sharing-card"},
    button("Viewer", "tab-viewer"),
]


STARTING = [button("Cancel screen start on maybe", "devices-screen-cancel")]
CANCELLED = READY + [{"name": "Screen start cancelled"}]


class SmokeTests(unittest.TestCase):
    def invoke(self, *trees):
        pending = iter((*trees, MIXED, LIVE, STARTING, CANCELLED))
        self.taps = []

        def fake_rune(cmd, **kwargs):
            self.assertEqual(kwargs["timeout"], 20)
            self.assertEqual(kwargs["stderr"], subprocess.DEVNULL)
            self.assertEqual(kwargs["stdout"], subprocess.DEVNULL)
            self.assertEqual(
                cmd[1::2], ["--scene", "--size", "--tree", "--script", "--at"]
            )
            events = json.loads(Path(cmd[8]).read_text())
            self.taps.append([event["key"] for event in events])
            nodes = next(pending)
            if isinstance(nodes, Exception):
                raise nodes
            raw = (
                nodes
                if isinstance(nodes, str)
                else json.dumps({"accessibility": {"children": nodes}})
            )
            Path(cmd[6]).write_text(raw)
            return subprocess.CompletedProcess(cmd, 0)

        output = io.StringIO()
        with (
            patch("sys.argv", ["runner"]),
            patch("subprocess.run", fake_rune),
            contextlib.redirect_stdout(output),
        ):
            code = smoke.main()
        self.assertNotIn("private-peer", output.getvalue())
        rows = [json.loads(line) for line in output.getvalue().splitlines()]
        self.assertEqual(len(rows), 11)
        self.assertTrue(all(row["fixture_only"] for row in rows))
        return code, rows

    def test_replays_discovered_keys(self):
        code, rows = self.invoke(
            READY,
            LIVE + [ON],
            LIVE + [PAUSED],
            READY + [{"name": "Stopped viewing screen (preview)"}],
            VIEWER,
            PEERS,
            VIEWER,
        )
        self.assertEqual(code, 0)
        self.assertTrue(all(row["status"] == "passed" for row in rows))
        self.assertEqual(
            self.taps[3],
            [
                "private-peer",
                "devices-screen-toggle-control",
                "devices-screen-stop-viewing",
            ],
        )
        self.assertEqual(self.taps[6], ["tab-peers", "tab-viewer"])
        self.assertEqual(self.taps[8], ["private-peer"])
        self.assertEqual(self.taps[-1], ["devices-screen-cancel"])

    def test_cancel_rejects_disabled_or_stale_controls(self):
        for check, nodes in [
            (smoke.starting, [dict(STARTING[0], disabled=True)]),
            (smoke.starting, STARTING * 2),
            (smoke.cancelled, CANCELLED + STARTING),
            (smoke.cancelled, READY),
        ]:
            with self.assertRaises(smoke.Failure):
                check(smoke.Tree({"accessibility": {"children": nodes}}))

    def test_mixed_needs_independent_actions_and_reasons(self):
        for nodes in [
            MIXED[:-1],
            READY + MIXED[2:],
            [dict(MIXED[0], actions=[]), *MIXED[1:]],
        ]:
            with self.assertRaises(smoke.Failure):
                smoke.mixed(smoke.Tree({"accessibility": {"children": nodes}}))

    def test_missing_ambiguous_or_disabled_button(self):
        for nodes in [
            [],
            READY * 2,
            READY + [{"key": "private-peer"}],
            [dict(READY[0], disabled=True), READY[1]],
        ]:
            code, rows = self.invoke(nodes, VIEWER, PEERS, VIEWER)
            self.assertEqual(code, 1)
            self.assertEqual(rows[0]["status"], "failed")
            self.assertEqual(rows[1]["status"], "skipped")
            self.assertEqual(rows[-1]["status"], "passed")

    def test_stale_states(self):
        code, rows = self.invoke(
            READY, LIVE + [ON], LIVE + [ON], VIEWER, PEERS, VIEWER[:1]
        )
        self.assertEqual(code, 1)
        self.assertEqual(rows[2]["status"], "failed")
        self.assertEqual(rows[6]["error"], "missing_relay_label")

    def test_stop_requires_viewer_removal(self):
        with self.assertRaises(smoke.Failure):
            smoke.stopped(
                smoke.Tree(
                    {
                        "accessibility": {
                            "children": READY
                            + LIVE
                            + [{"name": "Stopped viewing screen (preview)"}]
                        }
                    }
                )
            )

    def test_redacted_failures(self):
        code, rows = self.invoke(
            subprocess.TimeoutExpired("private-peer", 20), "private-peer"
        )
        self.assertEqual(code, 1)
        self.assertEqual(rows[0]["error"], "timeout")
        self.assertEqual(rows[4]["error"], "invalid_tree")
