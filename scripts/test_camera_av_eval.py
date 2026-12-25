#!/usr/bin/env -S uv run --no-project --python 3.14 --with numpy --with scipy --with matplotlib --with loguru
"""Unit tests for camera_av_eval.py and latency-target.html."""

from __future__ import annotations

import csv
import math
import tempfile
import unittest
from pathlib import Path

import numpy as np

import camera_av_eval as cae
from score_camera import score as score_camera_rows


class ROITests(unittest.TestCase):
    def test_parse_and_validate_roi(self) -> None:
        roi = cae.parse_roi("60, 54, 220, 220")
        self.assertEqual(roi, cae.ROI(60, 54, 220, 220))
        cae.validate_roi(roi, 640, 360, "src")
        with self.assertRaises(ValueError):
            cae.validate_roi(cae.ROI(500, 0, 200, 100), 640, 360, "src")
        for bad in ("1,2,3", "0,0,0,10", "-1,0,10,10", "a,b,c,d"):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                cae.parse_roi(bad)

    def test_parse_rational(self) -> None:
        self.assertAlmostEqual(cae.parse_rational("240/1"), 240.0)
        self.assertAlmostEqual(cae.parse_rational("24000/1001"), 23.976023976, places=5)
        for bad in (None, "", "0/0", "N/A", "nan", "-10/1"):
            self.assertIsNone(cae.parse_rational(bad))


class EdgeAndROITests(unittest.TestCase):
    def test_subframe_50pct_crossing_and_hysteresis(self) -> None:
        fps = 240.0
        n = 480  # 2.0 s
        ts = np.arange(n, dtype=np.float64) / fps
        # Smooth ramp rising across 50% at exactly t = 0.500 s, falling at t = 1.100 s.
        rise = 1.0 / (1.0 + np.exp(-(ts - 0.500) / 0.004))
        fall = 1.0 / (1.0 + np.exp((ts - 1.100) / 0.004))
        trace = 20.0 + 210.0 * np.minimum(rise, fall)
        # Inject mid-level chatter well inside hysteresis band (must not double-trigger).
        trace[20] = 110.0
        trace[21] = 130.0
        edges, meta = cae.detect_luminance_edges(trace, ts, min_gap_ms=120.0)
        self.assertEqual([e.direction for e in edges], ["rise", "fall"])
        self.assertAlmostEqual(edges[0].time_s, 0.500, delta=0.0008)
        self.assertAlmostEqual(edges[1].time_s, 1.100, delta=0.0008)
        self.assertGreater(meta["high_level"] - meta["low_level"], 190.0)

    def test_rejects_flat_low_contrast_trace(self) -> None:
        ts = np.arange(100, dtype=np.float64) / 240.0
        flat = np.full(100, 128.0)
        with self.assertRaises(ValueError):
            cae.detect_luminance_edges(flat, ts)

    def test_auto_detect_flash_roi_and_leftmost_tiebreak(self) -> None:
        n, gh, gw = 120, 9, 16
        grid = np.full((n, gh, gw), 30.0, dtype=np.float32)
        # Stationary bright decoy in center (must be ignored because zero temporal variance).
        grid[:, 0:2, 7:9] = 240.0
        # Left flashing box (cols 1..4) and right flashing box (cols 11..14), equal area/contrast.
        grid[20:60, 2:6, 1:5] = 240.0
        grid[30:70, 2:6, 11:15] = 240.0
        x_slices = [(i * 40, (i + 1) * 40) for i in range(gw)]
        y_slices = [(i * 40, (i + 1) * 40) for i in range(gh)]

        roi_full, _ = cae.detect_flash_roi(grid, x_slices, y_slices, col_range=None)
        self.assertEqual(roi_full.x, 40)  # deterministic leftmost tie-break
        roi_right, _ = cae.detect_flash_roi(grid, x_slices, y_slices, col_range=(gw // 2, gw))
        self.assertEqual(roi_right.x, 440)

        with self.assertRaises(ValueError):
            cae.detect_flash_roi(np.full((n, gh, gw), 50.0, dtype=np.float32), x_slices, y_slices)


class AudioSyncTests(unittest.TestCase):
    def test_template_spec_and_resampling(self) -> None:
        t48 = cae.build_sync_template(48_000)
        t44 = cae.build_sync_template(44_100)
        self.assertEqual(t48.size, 6240)  # (10 ms + 120 ms) @ 48 kHz
        self.assertEqual(t44.size, round(44_100 * 0.010) + round(44_100 * 0.120))
        self.assertTrue(np.array_equal(t48, cae.build_sync_template(48_000)))
        self.assertLessEqual(float(np.max(np.abs(t48))), 0.90)

    def test_gcc_phat_periodic_no_ghosts_and_polarity_invariant(self) -> None:
        sr = 48_000
        rng = np.random.default_rng(7)
        dur_s = 4.2
        audio = rng.normal(0.0, 0.01, size=round(dur_s * sr)).astype(np.float64)
        tmpl = cae.build_sync_template(sr)
        expected_times = [0.528, 1.228, 1.928, 2.628, 3.328]
        for i, t0 in enumerate(expected_times):
            idx0 = round(t0 * sr)
            # Flip polarity on odd trials to verify phase/polarity invariance.
            sign = -1.0 if i % 2 == 1 else 1.0
            audio[idx0 : idx0 + tmpl.size] += sign * 0.75 * tmpl

        onsets, _ = cae.detect_audio_onsets(audio, sr, detector="gcc-phat")
        self.assertEqual(len(onsets), len(expected_times))
        for onset, exp_t in zip(onsets, expected_times, strict=True):
            self.assertLess(abs(onset.time_s - exp_t) * 1000.0, 0.25)

    def test_envelope_detector_clicks(self) -> None:
        sr = 48_000
        audio = np.zeros(sr * 2, dtype=np.float64)
        t_win = np.arange(round(0.015 * sr), dtype=np.float64) / sr
        burst = np.sin(2.0 * math.pi * 1500.0 * t_win) * 0.6
        for t0 in (0.40, 1.15):
            i0 = round(t0 * sr)
            audio[i0 : i0 + burst.size] = burst
        onsets, _ = cae.detect_audio_onsets(audio, sr, detector="envelope")
        self.assertEqual(len(onsets), 2)
        self.assertLess(abs(onsets[0].time_s - 0.40) * 1000.0, 2.5)
        self.assertLess(abs(onsets[1].time_s - 1.15) * 1000.0, 2.5)


class MatchingAndCSVTests(unittest.TestCase):
    def test_screen_pair_survivorship_bias_protection(self) -> None:
        src = [
            cae.Edge(1, 0.500, 120.0, 120, "rise"),
            cae.Edge(2, 1.000, 240.0, 240, "rise"),
        ]
        dst = [cae.Edge(1, 0.5375, 129.0, 129, "rise")]  # second trial missed
        res = cae.match_screen_pair(src, dst, edge_mode="rise")
        self.assertFalse(res["complete"])
        self.assertEqual((res["trials"], res["matched"], res["misses"]), (2, 1, 1))
        self.assertNotIn("p95_ms", res)
        self.assertAlmostEqual(res["matched_only_stats"]["p50_ms"], 37.5, places=3)

    def test_flash_chirp_signed_offset_and_itu_window(self) -> None:
        vedges = [
            cae.Edge(1, 1.000, 240.0, 240, "rise"),
            cae.Edge(2, 2.000, 480.0, 480, "rise"),
            cae.Edge(3, 3.000, 720.0, 720, "rise"),
        ]
        aonsets = [
            cae.AudioOnset(1, 0.970, 0.0, 50.0, "gcc-phat"),   # -30 ms lead (PASS)
            cae.AudioOnset(2, 2.045, 0.0, 50.0, "gcc-phat"),   # +45 ms boundary (PASS)
            cae.AudioOnset(3, 3.0452, 0.0, 50.0, "gcc-phat"),  # +45.2 ms lag (OUT)
        ]
        res = cae.match_flash_chirp(vedges, aonsets, edge_mode="rise")
        self.assertTrue(res["complete"])
        self.assertEqual(res["within_itu_45ms_count"], 2)
        self.assertFalse(res["all_within_itu_45ms"])
        self.assertAlmostEqual(res["pairs"][0]["offset_ms"], -30.0, places=3)
        self.assertTrue(res["pairs"][1]["within_itu_45ms"])
        self.assertFalse(res["pairs"][2]["within_itu_45ms"])

    def test_emit_score_camera_csv_roundtrip(self) -> None:
        src = [
            cae.Edge(1, 0.400, 96.0, 96, "rise"),
            cae.Edge(2, 1.100, 264.0, 264, "rise"),
        ]
        dst = [
            cae.Edge(1, 0.4375, 105.0, 105, "rise"),
            cae.Edge(2, 1.1375, 273.0, 273, "rise"),
        ]
        res = cae.match_screen_pair(src, dst, edge_mode="rise")
        with tempfile.TemporaryDirectory() as tmp:
            csv_path = Path(tmp) / "annotations.csv"
            cae.emit_score_camera_csv(csv_path, res)
            with csv_path.open(newline="", encoding="utf-8") as fh:
                reader = csv.reader(fh)
                header = next(reader)
                self.assertEqual(
                    header, ["trial", "input_frame", "response_frame", "displayed_id"]
                )
                scored = score_camera_rows(reader, 240.0, 2)
            self.assertEqual(scored["matched"], 2)
            self.assertAlmostEqual(scored["p50_ms"], 37.5, places=3)


class TargetHTMLAndSubprocessTests(unittest.TestCase):
    def test_latency_target_html_contract(self) -> None:
        html_path = Path(__file__).with_name("latency-target.html")
        text = html_path.read_text(encoding="utf-8")
        self.assertIn(
            'content="default-src \'none\'; script-src \'unsafe-inline\'; style-src \'unsafe-inline\'"',
            text,
        )
        self.assertIn('params.get("mode") === "auto"', text)
        self.assertIn('params.get("interval")', text)
        self.assertIn('id="auto-toggle"', text)
        self.assertIn("0x504C5547", text)
        self.assertIn("const CHIRP_F0 = 400;", text)
        self.assertIn("const CHIRP_F1 = 4000;", text)
        for bit in ("3", "2", "1", "0"):
            self.assertIn(f'data-bit="{bit}"', text)
        self.assertNotIn("http://", text)
        self.assertNotIn("https://", text)

    def test_run_cmd_fails_loudly_with_stderr(self) -> None:
        with self.assertRaises(RuntimeError) as ctx:
            cae.run_cmd(
                ["sh", "-c", "echo boom_err >&2; exit 7"],
                timeout=5.0,
            )
        self.assertIn("exit 7", str(ctx.exception))
        self.assertIn("boom_err", str(ctx.exception))


if __name__ == "__main__":
    unittest.main()
