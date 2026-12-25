#!/usr/bin/env -S uv run --no-project --python 3.14 --with numpy --with matplotlib --with loguru --with pytest
"""Unit & integration tests for scripts/kvm_motion_eval.py."""

from __future__ import annotations

import json
import math
import os
import socket
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from typing import Any

import numpy as np

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import kvm_motion_eval as kme


class _MockIoFabricDaemon:
    """Minimal real AF_UNIX newline-delimited JSON server matching io-fabric-protocol IPC."""

    def __init__(
        self,
        sock_path: Path,
        *,
        local_peer: str = "linux",
        focused_peer: str = "linux",
        connected_peers: list[str] | None = None,
        fail_on_focus_call: int | None = None,
        error_on_status: bool = False,
    ) -> None:
        self.sock_path = sock_path
        self.local_peer = local_peer
        self.focused_peer = focused_peer
        self.connected_peers = connected_peers if connected_peers is not None else []
        self.fail_on_focus_call = fail_on_focus_call
        self.error_on_status = error_on_status
        self.focus_history: list[str] = []
        self.focus_call_count = 0
        self._stop = threading.Event()
        self._server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock_path.parent.mkdir(parents=True, exist_ok=True)
        self._server.bind(str(self.sock_path))
        self._server.listen(8)
        self._server.settimeout(0.2)
        self._thread = threading.Thread(target=self._serve, daemon=True)

    def start(self) -> None:
        self._thread.start()

    def stop(self) -> None:
        self._stop.set()
        self._thread.join(timeout=2.0)
        self._server.close()
        if self.sock_path.exists():
            self.sock_path.unlink()

    def _serve(self) -> None:
        while not self._stop.is_set():
            try:
                conn, _ = self._server.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            with conn:
                conn.settimeout(2.0)
                buf = b""
                while b"\n" not in buf:
                    chunk = conn.recv(4096)
                    if not chunk:
                        break
                    buf += chunk
                line = buf.split(b"\n", 1)[0].decode("utf-8").strip()
                if not line:
                    continue
                req = json.loads(line)
                resp = self._handle(req)
                conn.sendall((json.dumps(resp) + "\n").encode("utf-8"))

    def _handle(self, req: dict[str, Any]) -> dict[str, Any]:
        op = req.get("op")
        if op == "status":
            if self.error_on_status:
                return {"result": "error", "code": "denied", "message": "boom"}
            return {
                "result": "status",
                "status": {
                    "protocol_version": 1,
                    "local_fingerprint": "0" * 64,
                    "listen_addr": "0.0.0.0:45454",
                    "local_manifest": {
                        "peer_id": self.local_peer,
                        "hostname": self.local_peer,
                        "os": "linux",
                        "endpoints": [],
                        "bluetooth_devices": [],
                    },
                    "focused_peer": self.focused_peer,
                    "peers": [
                        {
                            "peer_id": pid,
                            "remote_addr": "192.168.0.20:45454",
                            "state": {"status": "connected"},
                        }
                        for pid in self.connected_peers
                    ],
                    "trusted_peers": [],
                    "rules": [],
                    "pinned_rules": {},
                    "active_call_clients": [],
                    "active_leases": [],
                },
            }
        if op == "focus_peer":
            self.focus_call_count += 1
            target = str(req["peer_id"])
            if self.fail_on_focus_call is not None and self.focus_call_count == self.fail_on_focus_call:
                return {"result": "error", "code": "injected", "message": "simulated rpc failure"}
            self.focused_peer = target
            self.focus_history.append(target)
            return {"result": "ack", "message": f"focused {target}"}
        return {"result": "error", "code": "unknown_op", "message": str(op)}


class TestTrajectoryAndMetrics(unittest.TestCase):
    def test_ideal_trajectories_zero_error_and_exact_hz(self) -> None:
        for traj in ("circle", "lissajous", "sweep"):
            events = kme.generate_trajectory_events(traj, target_hz=250.0, duration_s=1.0)
            self.assertEqual(len(events), 251)
            metrics = kme.analyze_events(events, trajectory=traj)
            self.assertAlmostEqual(metrics["move"]["effective_hz"], 250.0, places=3)
            self.assertEqual(metrics["move"]["bunching"]["bunching_ratio"], 0.0)
            self.assertLess(metrics["move"]["path_error"]["rms_px"], 0.01)
            self.assertLess(metrics["move"]["path_error"]["max_px"], 0.02)

        events_1k = kme.generate_trajectory_events("circle", target_hz=1000.0, duration_s=0.5)
        self.assertEqual(len(events_1k), 501)
        m1k = kme.analyze_events(events_1k, trajectory="circle")
        self.assertAlmostEqual(m1k["move"]["effective_hz"], 1000.0, places=2)
        self.assertAlmostEqual(m1k["move"]["interval_ms"]["p50"], 1.0, places=3)

    def test_circle_perpendicular_error_exact(self) -> None:
        params = kme.TrajectoryParams(kind="circle")
        xs = np.array([params.cx + params.radius + 12.5, params.cx, params.cx - params.radius + 7.0])
        ys = np.array([params.cy, params.cy + params.radius - 4.0, params.cy])
        errs = kme.point_to_curve_distance(xs, ys, "circle")
        np.testing.assert_allclose(errs, [12.5, 4.0, 7.0], atol=1e-9)

    def test_scroll_ramp_generator_and_regularity(self) -> None:
        clean = kme.generate_scroll_ramp_events(tick_hz=60.0, duration_s=1.0, degraded=False, seed=1)
        clean_m = kme.analyze_scroll_events(clean, expected_interval_ms=1000.0 / 60.0)
        self.assertLess(clean_m["interval_cv"], 0.01)
        self.assertEqual(clean_m["missed_tick_count"], 0)
        self.assertEqual(clean_m["bunched_tick_count"], 0)

        deg = kme.generate_scroll_ramp_events(tick_hz=60.0, duration_s=2.0, degraded=True, seed=7)
        deg_m = kme.analyze_scroll_events(deg, expected_interval_ms=1000.0 / 60.0)
        self.assertGreater(deg_m["interval_cv"], 0.35)
        self.assertGreater(deg_m["missed_tick_count"], 0)
        self.assertGreater(deg_m["bunched_tick_count"], 0)

        # Deterministic exact missed/bunched tick check:
        custom = [
            {"t_ms": 0.0, "kind": "scroll"},
            {"t_ms": 16.7, "kind": "scroll"},
            {"t_ms": 50.1, "kind": "scroll"},  # 33.4 ms -> 1 missed tick
            {"t_ms": 50.4, "kind": "scroll"},  # 0.3 ms -> 1 bunched tick
            {"t_ms": 67.1, "kind": "scroll"},
        ]
        cm = kme.analyze_scroll_events(custom, expected_interval_ms=16.7)
        self.assertEqual(cm["missed_tick_count"], 1)
        self.assertEqual(cm["bunched_tick_count"], 1)

    def test_bunching_ratio_logic(self) -> None:
        # Uniform 4 ms intervals: no gaps, no bunching.
        self.assertEqual(kme.compute_bunching_metrics(np.full(20, 4.0))["bunching_ratio"], 0.0)

        # Short interval WITHOUT preceding >16 ms gap must not count as post-gap bunching.
        no_gap = np.array([4.0, 0.2, 4.0, 0.3, 4.0])
        res_no_gap = kme.compute_bunching_metrics(no_gap)
        self.assertEqual(res_no_gap["short_interval_count_under_0_5ms"], 2)
        self.assertEqual(res_no_gap["bunched_event_count"], 0)
        self.assertEqual(res_no_gap["bunching_ratio"], 0.0)

        # Gap of 25 ms followed by 2 coalesced arrivals (0.1 ms, 0.2 ms), then normal 4 ms.
        burst = np.array([4.0, 25.0, 0.1, 0.2, 4.0, 20.0, 0.3, 4.0])
        res_burst = kme.compute_bunching_metrics(burst)
        self.assertEqual(res_burst["gap_count_over_16ms"], 2)
        self.assertEqual(res_burst["bunched_event_count"], 3)
        self.assertEqual(res_burst["strict_immediate_bunch_count"], 2)
        self.assertEqual(res_burst["bunched_indices"], [2, 3, 6])
        self.assertAlmostEqual(res_burst["bunching_ratio"], 3 / 8, places=5)
        self.assertAlmostEqual(res_burst["strict_immediate_bunching_ratio"], 2 / 8, places=5)

    def test_edge_switch_matching_and_fallback(self) -> None:
        events = [
            {"t_ms": 10.0, "kind": "edge_switch"},
            {"t_ms": 13.5, "kind": "focus_ack"},            # 3.5 ms
            {"t_ms": 50.0, "kind": "edge_switch"},            # unmatched (next switch arrives)
            {"t_ms": 60.0, "kind": "edge_switch"},
            {"t_ms": 66.0, "kind": "move", "remote": True},   # 6.0 ms fallback
            {"t_ms": 100.0, "kind": "edge_switch"},           # trailing unmatched
        ]
        res = kme.analyze_edge_switches(events)
        self.assertEqual(res["trial_count"], 2)
        self.assertEqual(res["unmatched_switches"], 2)
        self.assertEqual(res["fallback_first_remote_event_count"], 1)
        self.assertEqual(res["raw_latencies_ms"], [3.5, 6.0])
        self.assertAlmostEqual(res["latency_ms"]["p50"], 4.75, places=3)

    def test_jsonl_loader_validation(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            p = Path(td) / "valid.jsonl"
            p.write_text(
                '\n{"t_ms": 0, "kind": "move", "x": 10, "y": 20}\n\n'
                '{"t_ms": 4, "kind": "move", "x": 12, "y": 22}\n',
                encoding="utf-8",
            )
            loaded = kme.load_events_jsonl(p)
            self.assertEqual(len(loaded), 2)

            bad_json = Path(td) / "bad.jsonl"
            bad_json.write_text("{not json}\n", encoding="utf-8")
            with self.assertRaises(ValueError):
                kme.load_events_jsonl(bad_json)

            bad_kind = Path(td) / "kind.jsonl"
            bad_kind.write_text('{"t_ms": 0, "kind": "teleport"}\n', encoding="utf-8")
            with self.assertRaises(ValueError):
                kme.load_events_jsonl(bad_kind)

            bad_t = Path(td) / "t.jsonl"
            bad_t.write_text('{"t_ms": "oops", "kind": "move"}\n', encoding="utf-8")
            with self.assertRaises(ValueError):
                kme.load_events_jsonl(bad_t)

            with self.assertRaises(FileNotFoundError):
                kme.load_events_jsonl(Path(td) / "missing.jsonl")

    def test_self_test_and_analyze_log_cli(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            out_dir = Path(td) / "selftest"
            rc = kme.main(["--self-test", "--out-dir", str(out_dir)])
            self.assertEqual(rc, 0)
            png = out_dir / "kvm_motion_report.png"
            js = out_dir / "kvm_motion_report.json"
            self.assertTrue(png.is_file())
            self.assertGreater(png.stat().st_size, 20_000)
            data = json.loads(js.read_text(encoding="utf-8"))
            self.assertTrue(data["passed"])
            self.assertEqual(data["failures"], [])
            self.assertGreater(data["clean"]["move"]["effective_hz"], 200.0)
            self.assertLess(data["degraded"]["move"]["effective_hz"], 120.0)
            self.assertEqual(data["clean"]["move"]["bunching"]["bunching_ratio"], 0.0)
            self.assertGreater(data["degraded"]["move"]["bunching"]["bunching_ratio"], 0.15)

            # Analyze a written JSONL log
            log_path = Path(td) / "trace.jsonl"
            events = (
                kme.generate_degraded_move_events("lissajous", target_hz=60.0, duration_s=1.0, seed=9)
                + kme.generate_edge_switch_events(trials=5, degraded=True, seed=9)
            )
            log_path.write_text("\n".join(json.dumps(e) for e in events) + "\n", encoding="utf-8")
            log_out = Path(td) / "log_report"
            rc2 = kme.main(
                ["--analyze-log", str(log_path), "--trajectory", "lissajous", "--out-dir", str(log_out)]
            )
            self.assertEqual(rc2, 0)
            self.assertGreater((log_out / "kvm_motion_report.png").stat().st_size, 20_000)
            log_data = json.loads((log_out / "kvm_motion_report.json").read_text(encoding="utf-8"))
            self.assertEqual(log_data["metrics"]["edge_switch"]["trial_count"], 5)
            self.assertGreater(log_data["metrics"]["move"]["path_error"]["rms_px"], 5.0)


class TestLiveFocusBench(unittest.TestCase):
    def test_remote_toggle_and_restore(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sock = Path(td) / "io-fabric.sock"
            daemon = _MockIoFabricDaemon(sock, local_peer="linux", focused_peer="linux", connected_peers=["mac"])
            daemon.start()
            try:
                res = kme.run_live_focus_bench(trials=6, socket_path=sock, timeout_s=2.0)
                self.assertEqual(res["bench_mode"], "remote_toggle")
                self.assertEqual(res["target_peer"], "mac")
                self.assertEqual(res["rpc_calls_measured"], 12)
                self.assertTrue(res["restore_ok"])
                self.assertEqual(daemon.focused_peer, "linux")
                self.assertEqual(res["final_focused_peer"], "linux")
                self.assertEqual(daemon.focus_history[-1], "linux")
                self.assertGreaterEqual(res["single_switch_latency_ms"]["p99"], res["single_switch_latency_ms"]["p50"])
            finally:
                daemon.stop()

    def test_restores_original_focus_even_on_rpc_failure(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sock = Path(td) / "io-fabric.sock"
            daemon = _MockIoFabricDaemon(
                sock,
                local_peer="linux",
                focused_peer="mac",
                connected_peers=["mac"],
                fail_on_focus_call=2,
            )
            daemon.start()
            try:
                with self.assertRaises(RuntimeError):
                    kme.run_live_focus_bench(trials=5, socket_path=sock, timeout_s=2.0)
                # Must have restored back to "mac" even though call #2 failed after switching to "linux"!
                self.assertEqual(daemon.focused_peer, "mac")
            finally:
                daemon.stop()

    def test_no_remote_peer_warns_and_succeeds(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sock = Path(td) / "io-fabric.sock"
            daemon = _MockIoFabricDaemon(sock, local_peer="linux", focused_peer="linux", connected_peers=[])
            daemon.start()
            try:
                out_dir = Path(td) / "bench_out"
                rc = kme.main(["--live-focus-bench", "--trials", "4", "--socket", str(sock), "--out-dir", str(out_dir)])
                self.assertEqual(rc, 0)
                data = json.loads((out_dir / "kvm_focus_bench.json").read_text(encoding="utf-8"))
                self.assertEqual(data["bench_mode"], "local_only_no_remote_peer")
                self.assertTrue(data["restore_ok"])
                self.assertGreater((out_dir / "kvm_focus_bench.png").stat().st_size, 20_000)
            finally:
                daemon.stop()

    def test_error_response_fails_loudly(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sock = Path(td) / "io-fabric.sock"
            daemon = _MockIoFabricDaemon(sock, error_on_status=True)
            daemon.start()
            try:
                with self.assertRaisesRegex(RuntimeError, "denied"):
                    kme.run_live_focus_bench(trials=2, socket_path=sock, timeout_s=2.0)
            finally:
                daemon.stop()

    def test_candidate_socket_resolution_order(self) -> None:
        explicit = Path("/custom/sock")
        self.assertEqual(kme.candidate_socket_paths(explicit), [explicit])
        saved = {k: os.environ.get(k) for k in ("IO_FABRIC_SOCKET", "XDG_RUNTIME_DIR", "HOME")}
        try:
            os.environ["IO_FABRIC_SOCKET"] = "/env/io.sock"
            os.environ["XDG_RUNTIME_DIR"] = "/run/user/1000"
            os.environ["HOME"] = "/home/tester"
            paths = kme.candidate_socket_paths(None)
            self.assertEqual(
                paths,
                [
                    Path("/env/io.sock"),
                    Path("/run/user/1000/io-fabric/io-fabric.sock"),
                    Path("/home/tester/.cache/io-fabric/io-fabric.sock"),
                ],
            )
        finally:
            for k, v in saved.items():
                if v is None:
                    os.environ.pop(k, None)
                else:
                    os.environ[k] = v


if __name__ == "__main__":
    unittest.main()
