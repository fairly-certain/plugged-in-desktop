"""Replay keyed taps in deterministic Rune fixtures only."""

import argparse
import json
import subprocess
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
TREE_LIMIT = 4 * 1024 * 1024
SIDECAR = "Open Sidecar Display on maybe"


class Failure(Exception):
    """Only fixed diagnostic codes may enter the report."""


def require(condition, code):
    if not condition:
        raise Failure(code)


def walk(node):
    if not isinstance(node, dict) or not isinstance(node.get("children", []), list):
        raise Failure("invalid_tree")
    yield node
    for child in node.get("children", []):
        yield from walk(child)


class Tree:
    def __init__(self, data):
        require(isinstance(data, dict), "invalid_tree")
        self.nodes = list(walk(data.get("accessibility")))
        self.keys = [node.get("key") for node in self.nodes]
        self.names = [node.get("name") for node in self.nodes]

    def button(self, name, expected=None):
        matches = [
            n for n in self.nodes if n.get("role") == "button" and n.get("name") == name
        ]
        require(len(matches) == 1, "missing_or_ambiguous_button")
        node = matches[0]
        key = node.get("key")
        require(
            isinstance(key, str) and 0 < len(key) <= 256 and self.keys.count(key) == 1,
            "invalid_or_ambiguous_key",
        )
        require(expected is None or key == expected, "wrong_button_key")
        actions = node.get("actions")
        require(
            isinstance(actions, list)
            and "click" in actions
            and not node.get("disabled"),
            "button_unavailable",
        )
        return key


def devices(tree):
    for key in (
        "devices-screen-viewer-card",
        "devices-screen-stop-viewing",
        "devices-screen-canvas",
    ):
        require(key not in tree.keys, "viewer_still_open")
    tree.button("View Screen on maybe")
    return tree.button(SIDECAR)


def mixed(tree):
    monitor = [
        n
        for n in tree.nodes
        if n.get("role") == "button" and n.get("name") == "View Screen on maybe"
    ]
    require(
        len(monitor) == 1 and "click" not in monitor[0].get("actions", ["click"]),
        "monitor_should_require_consent",
    )
    statuses = {n.get("name") for n in tree.nodes if n.get("role") == "status"}
    require(
        "View Screen on maybe. Monitor · Approve screen sharing on the other computer."
        in statuses
        and "Sidecar Display on maybe. Extra display · Host reports ready" in statuses,
        "missing_source_reasons",
    )
    return tree.button(SIDECAR)


def hosting(tree):
    tree.button("Stop sharing your screen", "devices-host-screen-stop")
    require("devices-host-mirror-warning" in tree.keys, "missing_mirror_warning")
    require("devices-screen-viewer-card" not in tree.keys, "viewer_still_open")
    return tree.button(
        "View Screen on studio-mac (view-only)", "devices-host-view-screen"
    )


def reciprocal(tree):
    tree.button("Stop sharing your screen", "devices-host-screen-stop")
    require("devices-host-view-screen" not in tree.keys, "reverse_still_offered")
    require("devices-host-mirror-warning" in tree.keys, "missing_mirror_warning")
    require("devices-screen-canvas" in tree.keys, "missing_reverse_canvas")
    tree.button(
        "Enable Control — restart screen session with interactive remote control",
        "devices-screen-toggle-control",
    )
    return tree.button("Stop viewing studio-mac", "devices-screen-stop-viewing")


def host_preserved(tree):
    hosting(tree)
    require("Stopped viewing screen (preview)" in tree.names, "missing_stop_notice")


def starting(tree):
    key = "devices-screen-cancel"
    require(tree.keys.count(key) == 1, "missing_or_ambiguous_cancel")
    node = tree.nodes[tree.keys.index(key)]
    require(
        node.get("name") == "Cancel screen start on maybe"
        and node.get("role") == "button"
        and "click" in node.get("actions", [])
        and not node.get("disabled"),
        "cancel_unavailable",
    )
    return key


def cancelled(tree):
    devices(tree)
    require("devices-screen-cancel" not in tree.keys, "cancel_still_open")
    require("Screen start cancelled" in tree.names, "missing_cancel_notice")


def live(tree):
    require(
        "Sidecar Display" in tree.names
        and "Screen viewer status: Live" in tree.names
        and "devices-screen-canvas" in tree.keys,
        "sidecar_not_live",
    )
    return tree.button("Stop viewing maybe", "devices-screen-stop-viewing")


def start(tree):
    live(tree)
    return tree.button(
        "Control: On — pause remote keyboard and mouse control",
        "devices-screen-toggle-control",
    )


def pause(tree):
    stop = live(tree)
    tree.button(
        "Control: Paused — resume remote keyboard and mouse control",
        "devices-screen-toggle-control",
    )
    return stop


def stopped(tree):
    devices(tree)
    require("Stopped viewing screen (preview)" in tree.names, "missing_stop_notice")


def viewer(tree):
    require(
        "viewer-capture" in tree.keys and "peers-view" not in tree.keys,
        "missing_viewer",
    )
    require("Relayed · Low-Bandwidth" in tree.names, "missing_relay_label")
    return tree.button("Peers & Link", "tab-peers")


def peers(tree):
    require(
        "peers-view" in tree.keys
        and "kvm-sharing-card" in tree.keys
        and "viewer-capture" not in tree.keys,
        "missing_sharing_details",
    )
    return tree.button("Viewer", "tab-viewer")


def replay(binary, scene, keys, timeout):
    # A fresh directory per prefix prevents stale trees from satisfying later checks.
    with tempfile.TemporaryDirectory() as directory:
        script = Path(directory) / "script.json"
        tree = Path(directory) / "tree.json"
        events = [
            {"t": i / 10, "type": "tap", "key": key} for i, key in enumerate(keys, 1)
        ]
        script.write_text(json.dumps(events), encoding="utf-8")
        cmd = [
            binary,
            "--scene",
            scene,
            "--size",
            "1200x800",
            "--tree",
            tree,
            "--script",
            script,
            "--at",
            str((len(keys) + 1) / 10),
        ]
        result = subprocess.run(
            cmd,
            check=False,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=timeout,
        )
        require(result.returncode == 0, "rune_failed")
        require(tree.is_file(), "missing_tree")
        with tree.open("rb") as stream:
            raw = stream.read(TREE_LIMIT + 1)
        require(len(raw) <= TREE_LIMIT, "tree_too_large")
        return Tree(json.loads(raw))


def run(binary, scene, stages, timeout):
    keys = []
    failed = False
    for stage, check in stages:
        start_time = time.monotonic()
        result = {
            "fixture_only": True,
            "scene": scene,
            "stage": stage,
            "status": "skipped",
        }
        if not failed:
            try:
                key = check(replay(binary, scene, keys, timeout))
                if key:
                    keys.append(key)
                result["status"] = "passed"
            except Failure as exc:
                result["error"] = str(exc)
            except subprocess.TimeoutExpired:
                result["error"] = "timeout"
            except OSError:
                result["error"] = "binary_or_file_unavailable"
            except (ValueError, RecursionError):
                result["error"] = "invalid_tree"
            if "error" in result:
                failed = True
                result["status"] = "failed"
        result["elapsed_ms"] = round((time.monotonic() - start_time) * 1000)
        print(json.dumps(result), flush=True)
    return not failed


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--somewhere",
        type=Path,
        default=ROOT.parent / "somewhere-desktop/target/debug/somewhere-desktop",
    )
    parser.add_argument(
        "--plugged-in", type=Path, default=ROOT / "target/debug/plugged-in-desktop"
    )
    parser.add_argument(
        "--timeout", type=int, default=20, help="seconds per replay (1–300)"
    )
    args = parser.parse_args()
    if not 1 <= args.timeout <= 300:
        parser.error("--timeout must be between 1 and 300 seconds")
    sidecar = run(
        args.somewhere.absolute(),
        "devices",
        [("devices", devices), ("start", start), ("pause", pause), ("stop", stopped)],
        args.timeout,
    )
    relay = run(
        args.plugged_in.absolute(),
        "viewer-relayed",
        [("viewer", viewer), ("peers", peers), ("return", viewer)],
        args.timeout,
    )
    independent = run(
        args.somewhere.absolute(),
        "devices-mixed",
        [("source-decisions", mixed), ("sidecar-live", live)],
        args.timeout,
    )
    cancellation = run(
        args.somewhere.absolute(),
        "devices-starting",
        [("starting", starting), ("cancel", cancelled)],
        args.timeout,
    )
    reverse = run(
        args.somewhere.absolute(),
        "devices-host",
        [
            ("hosting", hosting),
            ("reciprocal", reciprocal),
            ("host-preserved", host_preserved),
        ],
        args.timeout,
    )
    return 0 if sidecar and relay and independent and cancellation and reverse else 1


if __name__ == "__main__":
    raise SystemExit(main())
