#!/usr/bin/env python3
"""Reusable Boat QA smoke script for plugged-in-desktop.

Run via:
    python3 ../somewhere/tools/scripts/boat-desktop-qa.py run <machine> \
        --app plugged-in-desktop --script scripts/boat-qa-smoke.py --out <dir>

Expects the Boat harness environment variables ``DESKTOP_APP_BIN``,
``QA_OUT_DIR``, and ``CUA_DRIVER_BIN`` plus ``cua_qa`` on ``PYTHONPATH``.
Uses screen-coordinate ``xdotool mousemove X Y`` clicks (never ``--window``)
so Rune / X11 hit-testing matches real pointer input under Xvfb.
"""

from __future__ import annotations

import json
import os
import subprocess
import time
from pathlib import Path
from typing import Any

from cua_qa import CuaSession, audit_geometry

BIN = os.environ["DESKTOP_APP_BIN"]
OUT = Path(os.environ["QA_OUT_DIR"])
DRIVER = os.environ["CUA_DRIVER_BIN"]

HARNESS_LISTEN_ADDR = "127.0.0.1:24940"
WINDOW_SIZE = ("1280", "780")

GEOMETRY_KEYS: tuple[str, ...] = (
    "duplicate_labels",
    "out_of_bounds",
    "overlapping_pairs",
    "oversized_elements",
)

REQUIRED_CHECKS: tuple[str, ...] = (
    "scenes_rendered",
    "prod_viewer_present",
    "prod_topology_vdisp_guarded",
    "prod_peers_rendered",
    "prod_permissions_rendered",
    "prod_geometry_clean",
    "harness_waiting_form",
    "harness_loopback_rejected",
    "harness_escape_dismisses_notice",
    "harness_peers_not_duplicated",
    "harness_geometry_clean",
)

SCENE_JOBS: tuple[tuple[str, str, str, str], ...] = (
    ("viewer-relayed", "dark", "800x600", "viewer-relayed_800x600_dark.png"),
    ("viewer-relayed", "dark", "1024x700", "viewer-relayed_1024x700_dark.png"),
    ("viewer-relayed", "light", "1280x780", "viewer-relayed_1280x780_light.png"),
    ("onboarding", "dark", "1280x780", "onboarding_dark.png"),
    ("onboarding", "light", "1280x780", "onboarding_light.png"),
    ("connect", "light", "1280x780", "connect_light.png"),
    ("peers", "light", "1280x780", "peers_light.png"),
    ("topology", "dark", "1280x780", "topology_dark.png"),
)


def check_passed(value: Any) -> bool:
    if isinstance(value, bool):
        return value
    if isinstance(value, dict):
        return value.get("passed") is True
    return False


def element_labels(state: dict[str, Any]) -> list[str]:
    return [str(e.get("label") or "") for e in (state.get("elements") or [])]


def has_label(labels: list[str], needle: str, *, exact: bool = False) -> bool:
    if exact:
        return any(lbl == needle for lbl in labels)
    return any(needle in lbl for lbl in labels)


def normalize_geometry_audit(step: str, state: dict[str, Any]) -> dict[str, Any]:
    raw = audit_geometry(state)
    duplicate_labels = raw.get("duplicate_labels") or {}
    out_of_bounds = raw.get("out_of_bounds") or []
    overlapping_pairs = raw.get("overlapping_pairs") or []
    oversized_elements = raw.get("oversized_elements") or []
    return {
        "step": step,
        "window": raw.get("window") or {"width": 0, "height": 0},
        "element_count": int(raw.get("element_count") or 0),
        "duplicate_labels": duplicate_labels,
        "out_of_bounds": out_of_bounds,
        "overlapping_pairs": overlapping_pairs,
        "oversized_elements": oversized_elements,
        "counts": {
            "duplicate_labels": len(duplicate_labels),
            "out_of_bounds": len(out_of_bounds),
            "overlapping_pairs": len(overlapping_pairs),
            "oversized_elements": len(oversized_elements),
        },
    }


def record_geometry_audit(
    audits: list[dict[str, Any]],
    warnings: list[dict[str, Any]],
    step: str,
    state: dict[str, Any],
) -> dict[str, Any]:
    audit = normalize_geometry_audit(step, state)
    audits.append(audit)
    issues = {key: audit[key] for key in GEOMETRY_KEYS if audit[key]}
    if issues:
        warnings.append({"step": step, **issues})
    return audit


def summarize_geometry_audits(audits: list[dict[str, Any]]) -> dict[str, Any]:
    totals = {key: sum(int(a["counts"][key]) for a in audits) for key in GEOMETRY_KEYS}
    return {
        "audited_steps": len(audits),
        "totals": totals,
        "steps_with_findings": [
            a["step"] for a in audits if any(int(v) > 0 for v in a["counts"].values())
        ],
    }


def build_phase_geometry_check(phase_audits: list[dict[str, Any]]) -> dict[str, Any]:
    oob = sum(int(a["counts"]["out_of_bounds"]) for a in phase_audits)
    overlaps = sum(int(a["counts"]["overlapping_pairs"]) for a in phase_audits)
    oversized = sum(int(a["counts"]["oversized_elements"]) for a in phase_audits)
    duplicates = sum(int(a["counts"]["duplicate_labels"]) for a in phase_audits)
    return {
        "passed": bool(phase_audits) and oob == 0 and overlaps == 0 and oversized == 0,
        "audited_steps": [a["step"] for a in phase_audits],
        "out_of_bounds": oob,
        "overlapping_pairs": overlaps,
        "oversized_elements": oversized,
        "duplicate_labels": duplicates,
    }


def run_scene(scene: str, theme: str, size: str, filename: str) -> dict[str, Any]:
    out_png = OUT / "scenes" / filename
    out_png.parent.mkdir(parents=True, exist_ok=True)
    cmd = [BIN, "--scene", scene, "--theme", theme, "--size", size, "--snap", str(out_png)]
    proc = subprocess.run(cmd, capture_output=True, text=True, timeout=30)
    exists = out_png.is_file()
    size_bytes = out_png.stat().st_size if exists else 0
    return {
        "scene": scene,
        "theme": theme,
        "size": size,
        "file": str(out_png),
        "rc": proc.returncode,
        "exists": exists,
        "bytes": size_bytes,
        "ok": proc.returncode == 0 and exists and size_bytes > 0,
        "stderr_tail": proc.stderr[-300:],
    }


def xdo(*args: str, settle: float = 0.45) -> None:
    subprocess.run(["xdotool", *args], check=False)
    if settle > 0:
        time.sleep(settle)


def find_xwin(pid: int) -> str | None:
    for _ in range(30):
        proc = subprocess.run(
            ["xdotool", "search", "--pid", str(pid)],
            capture_output=True,
            text=True,
            check=False,
        )
        ids = [line.strip() for line in proc.stdout.splitlines() if line.strip()]
        if ids:
            return ids[-1]
        time.sleep(0.25)
    return None


def click_el_xdo(
    win_id: str,
    state: dict[str, Any],
    label: str,
    *,
    contains: bool = False,
) -> dict[str, Any]:
    els = state.get("elements") or []
    matches = [
        e
        for e in els
        if (
            (label in (e.get("label") or ""))
            if contains
            else ((e.get("label") or "") == label)
        )
    ]
    if not matches:
        return {"found": False, "label": label, "available": element_labels(state)}
    frame = matches[0].get("frame") or {}
    cx = int(frame.get("x", 0)) + int(frame.get("w", 0)) // 2
    cy = int(frame.get("y", 0)) + int(frame.get("h", 0)) // 2
    xdo("windowactivate", "--sync", win_id, settle=0.1)
    xdo("mousemove", str(cx), str(cy), settle=0.1)
    xdo("click", "1", settle=0.55)
    return {"found": True, "label": matches[0].get("label"), "xy": [cx, cy]}


def terminate_proc(proc: subprocess.Popen[Any]) -> None:
    if proc.poll() is not None:
        return
    proc.terminate()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=5)


def launch_and_prepare(proc: subprocess.Popen[Any], label: str) -> str:
    win_id = find_xwin(proc.pid)
    if not win_id:
        raise RuntimeError(f"Timed out waiting for X11 window for {label} (pid {proc.pid})")
    time.sleep(1.2)
    xdo("windowmove", "--sync", win_id, "0", "0", settle=0.2)
    xdo("windowsize", "--sync", win_id, WINDOW_SIZE[0], WINDOW_SIZE[1], settle=0.6)
    return win_id


def run_prod_checks(
    cua: CuaSession,
    report: dict[str, Any],
    checks: dict[str, Any],
    geometry_audits: list[dict[str, Any]],
    geometry_warnings: list[dict[str, Any]],
) -> None:
    phase_audits: list[dict[str, Any]] = []
    with (OUT / "prod.log").open("w", encoding="utf-8") as prod_log:
        proc = subprocess.Popen([BIN], stdout=prod_log, stderr=prod_log)
        try:
            win_id = launch_and_prepare(proc, "production seat mode")

            # Viewer tab
            state = cua.snapshot(proc.pid, screenshot_out=str(OUT / "prod_01_viewer.png"))
            labels = element_labels(state)
            audit = record_geometry_audit(geometry_audits, geometry_warnings, "prod_viewer", state)
            phase_audits.append(audit)
            report["prod"].append({"step": "viewer", "audit": audit, "labels": labels})
            checks["prod_viewer_present"] = (
                "Viewer" in labels
                and "Open Peers & Link" in labels
                and "Viewer address" not in labels
                and "Start sharing" not in labels
            )

            # Topology tab: Add virtual display must stay disabled / must not flip state
            xdo("windowactivate", "--sync", win_id, "key", "--clearmodifiers", "ctrl+2", settle=0.6)
            before = cua.snapshot(proc.pid, screenshot_out=str(OUT / "prod_02_topology.png"))
            before_labels = element_labels(before)
            topo_audit = record_geometry_audit(
                geometry_audits, geometry_warnings, "prod_topology", before
            )
            phase_audits.append(topo_audit)
            click_res = click_el_xdo(win_id, before, "Add virtual display", contains=True)
            after = cua.snapshot(
                proc.pid,
                screenshot_out=str(OUT / "prod_03_topology_after_vdisp.png"),
            )
            after_labels = element_labels(after)
            report["prod"].append(
                {
                    "step": "topology_vdisp",
                    "audit": topo_audit,
                    "click": click_res,
                    "labels_before": before_labels,
                    "labels_after": after_labels,
                }
            )
            topology_loaded = has_label(before_labels, "Left", exact=True) and has_label(
                before_labels, "Right", exact=True
            )
            flipped_before = any("Detach virtual display" in lbl for lbl in before_labels)
            flipped_after = any("Detach virtual display" in lbl for lbl in after_labels)
            checks["prod_topology_vdisp_guarded"] = (
                topology_loaded and (not flipped_before) and (not flipped_after)
            )

            # Peers & Link tab
            xdo("windowactivate", "--sync", win_id, "key", "--clearmodifiers", "ctrl+3", settle=0.6)
            peers = cua.snapshot(proc.pid, screenshot_out=str(OUT / "prod_04_peers.png"))
            peers_labels = element_labels(peers)
            peers_audit = record_geometry_audit(
                geometry_audits, geometry_warnings, "prod_peers", peers
            )
            phase_audits.append(peers_audit)
            report["prod"].append({"step": "peers", "audit": peers_audit, "labels": peers_labels})
            checks["prod_peers_rendered"] = (
                "Peers & Link" in peers_labels and "Retry" in peers_labels
            )

            # Linux Permissions tab
            xdo("windowactivate", "--sync", win_id, "key", "--clearmodifiers", "ctrl+4", settle=0.6)
            perms = cua.snapshot(proc.pid, screenshot_out=str(OUT / "prod_05_permissions.png"))
            perms_labels = element_labels(perms)
            perms_audit = record_geometry_audit(
                geometry_audits, geometry_warnings, "prod_permissions", perms
            )
            phase_audits.append(perms_audit)
            report["prod"].append(
                {"step": "permissions", "audit": perms_audit, "labels": perms_labels}
            )
            checks["prod_permissions_rendered"] = (
                "Permissions" in perms_labels and "Refresh" in perms_labels
            )
            checks["prod_geometry_clean"] = build_phase_geometry_check(phase_audits)
        finally:
            terminate_proc(proc)


def run_harness_checks(
    cua: CuaSession,
    report: dict[str, Any],
    checks: dict[str, Any],
    geometry_audits: list[dict[str, Any]],
    geometry_warnings: list[dict[str, Any]],
) -> None:
    phase_audits: list[dict[str, Any]] = []
    cmd = [BIN, "--listen", HARNESS_LISTEN_ADDR, "--source", "synthetic"]
    with (OUT / "harness.log").open("w", encoding="utf-8") as harness_log:
        proc = subprocess.Popen(cmd, stdout=harness_log, stderr=harness_log)
        try:
            win_id = launch_and_prepare(proc, "CLI harness mode")

            # Waiting screen with direct share form
            waiting = cua.snapshot(proc.pid, screenshot_out=str(OUT / "harness_01_waiting.png"))
            waiting_labels = element_labels(waiting)
            waiting_audit = record_geometry_audit(
                geometry_audits, geometry_warnings, "harness_waiting", waiting
            )
            phase_audits.append(waiting_audit)
            report["harness"].append(
                {"step": "waiting", "audit": waiting_audit, "labels": waiting_labels}
            )
            checks["harness_waiting_form"] = (
                "Viewer address" in waiting_labels and "Start sharing" in waiting_labels
            )

            # Submit own --listen address; self-loopback must be rejected with a dismissible notice
            res_in = click_el_xdo(win_id, waiting, "Viewer address", contains=True)
            xdo("key", "--clearmodifiers", "ctrl+a", "BackSpace", settle=0.2)
            xdo("type", "--delay", "20", HARNESS_LISTEN_ADDR, settle=0.3)
            typed = cua.snapshot(proc.pid)
            res_btn = click_el_xdo(win_id, typed, "Start sharing", contains=False)
            time.sleep(0.7)
            loop = cua.snapshot(
                proc.pid,
                screenshot_out=str(OUT / "harness_02_loopback_rejected.png"),
            )
            loop_labels = element_labels(loop)
            report["harness"].append(
                {
                    "step": "loopback_submit",
                    "input_click": res_in,
                    "btn_click": res_btn,
                    "labels": loop_labels,
                }
            )
            checks["harness_loopback_rejected"] = (
                bool(res_in.get("found"))
                and bool(res_btn.get("found"))
                and "Dismiss" in loop_labels
                and "Start sharing" in loop_labels
                and "Restart sharing" not in loop_labels
                and "Stop sharing" not in loop_labels
            )

            # Escape dismisses the plain notice bar
            xdo("windowactivate", "--sync", win_id, "key", "--clearmodifiers", "Escape", settle=0.5)
            after_esc = cua.snapshot(proc.pid, screenshot_out=str(OUT / "harness_03_after_esc.png"))
            esc_labels = element_labels(after_esc)
            report["harness"].append({"step": "after_esc", "labels": esc_labels})
            checks["harness_escape_dismisses_notice"] = "Dismiss" not in esc_labels

            # Peers & Link must not duplicate the direct sharing form
            xdo("windowactivate", "--sync", win_id, "key", "--clearmodifiers", "ctrl+3", settle=0.5)
            peers = cua.snapshot(proc.pid, screenshot_out=str(OUT / "harness_04_peers.png"))
            peers_labels = element_labels(peers)
            peers_audit = record_geometry_audit(
                geometry_audits, geometry_warnings, "harness_peers", peers
            )
            phase_audits.append(peers_audit)
            report["harness"].append(
                {"step": "harness_peers", "audit": peers_audit, "labels": peers_labels}
            )
            checks["harness_peers_not_duplicated"] = (
                "Retry" in peers_labels
                and "Open Viewer" in peers_labels
                and "Viewer address" not in peers_labels
                and "Start sharing" not in peers_labels
            )
            checks["harness_geometry_clean"] = build_phase_geometry_check(phase_audits)
        finally:
            terminate_proc(proc)


def main() -> int:
    OUT.mkdir(parents=True, exist_ok=True)
    run_id = os.environ.get("QA_RUN_ID")
    checks: dict[str, Any] = {name: False for name in REQUIRED_CHECKS}
    geometry_audits: list[dict[str, Any]] = []
    geometry_warnings: list[dict[str, Any]] = []
    report: dict[str, Any] = {
        "run_id": run_id,
        "scenes": [],
        "prod": [],
        "harness": [],
        "passed": False,
        "checks": checks,
        "failed_checks": [],
        "geometry_summary": {},
        "geometry_audits": geometry_audits,
        "geometry_warnings": geometry_warnings,
    }

    try:
        # 1. Fixed fixture scenes (including narrow 800x600 and 1024x700 viewer-relayed checks)
        for scene, theme, size, filename in SCENE_JOBS:
            report["scenes"].append(run_scene(scene, theme, size, filename))
        checks["scenes_rendered"] = len(report["scenes"]) == len(SCENE_JOBS) and all(
            bool(entry.get("ok")) for entry in report["scenes"]
        )

        # 2 & 3. Live production seat mode and CLI harness mode
        cua = CuaSession(DRIVER, session="pi-qa-smoke")
        cua.start()
        try:
            run_prod_checks(cua, report, checks, geometry_audits, geometry_warnings)
            run_harness_checks(cua, report, checks, geometry_audits, geometry_warnings)
        finally:
            cua.end()
    except Exception as exc:  # noqa: BLE001
        report["error"] = f"{type(exc).__name__}: {exc}"
    finally:
        report["geometry_summary"] = summarize_geometry_audits(geometry_audits)
        failed = [
            name
            for name in dict.fromkeys((*REQUIRED_CHECKS, *checks.keys()))
            if not check_passed(checks.get(name))
        ]
        passed = ("error" not in report) and bool(checks) and not failed
        report["passed"] = passed
        report["failed_checks"] = failed
        (OUT / "report.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")

    status = "PASS" if report["passed"] else "FAIL"
    print(f"BOAT_QA_SMOKE_{status} failed={report['failed_checks']}")
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
