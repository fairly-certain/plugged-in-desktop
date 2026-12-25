#!/usr/bin/env -S uv run --no-project --python 3.14 --with numpy --with scipy --with matplotlib --with loguru
"""Automated 240 fps Camera + Flash-Chirp glass-to-glass and A/V lip-sync evaluator.

Modes:
  screen-pair  Measure photon-to-photon latency between two flashing screen ROIs.
  flash-chirp  Measure glass-to-ear A/V lip-sync offset on one camera hardware clock.
  self-test    Synthesize a real 240 fps MP4 + 48 kHz audio track via ffmpeg and verify
               both measurement pipelines end to end.
"""

from __future__ import annotations

import argparse
import csv
import json
import math
import os
import signal
import subprocess
import sys
import tempfile
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any

import matplotlib
matplotlib.use("Agg")
import matplotlib.pyplot as plt
from matplotlib.gridspec import GridSpec
import numpy as np
from loguru import logger
from scipy import fft as sp_fft, ndimage, signal as sp_signal

# Deterministic acoustic template shared verbatim with latency-target.html.
CANONICAL_SR = 48_000
BURST_MS = 10
CHIRP_MS = 120
CHIRP_F0 = 400.0
CHIRP_F1 = 4000.0
BURST_SEED = 0x504C5547
ITU_BT1359_LIMIT_MS = 45.0

# Visual palette: high-contrast editorial on pure white.
COL_BG = "#FFFFFF"
COL_INK = "#111827"
COL_MUTED = "#4B5563"
COL_GRID = "#E5E7EB"
COL_DST = "#1D4ED8"
COL_AUDIO = "#C2410C"
COL_ITU_FILL = "#ECFDF5"
COL_ITU_EDGE = "#059669"
COL_TRUTH = "#374151"
COL_FAIL = "#B91C1C"


@dataclass(frozen=True)
class ROI:
    x: int
    y: int
    w: int
    h: int

    def as_dict(self) -> dict[str, int]:
        return {"x": self.x, "y": self.y, "w": self.w, "h": self.h}

    def as_str(self) -> str:
        return f"{self.x},{self.y},{self.w},{self.h}"


@dataclass(frozen=True)
class VideoMeta:
    width: int
    height: int
    rotation_deg: int
    r_fps: float | None
    avg_fps: float | None
    is_vfr: bool
    nb_frames: int | None
    duration_s: float | None
    video_codec: str
    has_audio: bool
    audio_codec: str | None
    audio_sample_rate: int | None
    audio_channels: int | None


@dataclass(frozen=True)
class Edge:
    index: int
    time_s: float
    frame_float: float
    frame_idx: int
    direction: str  # "rise" or "fall"


@dataclass(frozen=True)
class AudioOnset:
    index: int
    time_s: float
    sample_float: float
    score: float
    method: str


@dataclass(frozen=True)
class ScreenPairMatch:
    trial: int
    direction: str
    src_time_s: float
    dst_time_s: float
    src_frame: int
    dst_frame: int
    latency_ms: float


@dataclass(frozen=True)
class FlashChirpMatch:
    trial: int
    direction: str
    video_time_s: float
    audio_time_s: float
    offset_ms: float
    audio_score: float
    within_itu_45ms: bool


def parse_roi(spec: str) -> ROI:
    parts = [p.strip() for p in spec.split(",")]
    if len(parts) != 4:
        raise ValueError(f"ROI must be x,y,w,h (got {spec!r})")
    try:
        x, y, w, h = (int(p) for p in parts)
    except ValueError as exc:
        raise ValueError(f"ROI values must be integers (got {spec!r})") from exc
    if x < 0 or y < 0 or w <= 0 or h <= 0:
        raise ValueError(f"ROI must satisfy x>=0, y>=0, w>0, h>0 (got {spec!r})")
    return ROI(x, y, w, h)


def validate_roi(roi: ROI, width: int, height: int, label: str) -> None:
    if roi.x + roi.w > width or roi.y + roi.h > height:
        raise ValueError(
            f"{label} ROI {roi.as_str()} exceeds frame bounds {width}x{height}"
        )


def parse_rational(value: str | None) -> float | None:
    if not value or value in {"0/0", "N/A"}:
        return None
    if "/" in value:
        num_s, den_s = value.split("/", 1)
        num, den = float(num_s), float(den_s)
        if den == 0:
            return None
        fps = num / den
    else:
        fps = float(value)
    return fps if math.isfinite(fps) and fps > 0 else None


def run_cmd(
    cmd: list[str],
    *,
    timeout: float = 120.0,
    binary: bool = False,
) -> subprocess.CompletedProcess[Any]:
    try:
        proc = subprocess.run(
            cmd,
            capture_output=True,
            text=not binary,
            timeout=timeout,
            check=False,
        )
    except subprocess.TimeoutExpired as exc:
        raise RuntimeError(
            f"Command timed out after {timeout:.1f}s: {' '.join(cmd)}"
        ) from exc
    except OSError as exc:
        raise RuntimeError(f"Failed to execute {cmd[0]!r}: {exc}") from exc

    if proc.returncode != 0:
        stderr = (
            proc.stderr.decode("utf-8", errors="replace")
            if binary
            else proc.stderr
        ).strip()
        raise RuntimeError(
            f"Command failed (exit {proc.returncode}): {' '.join(cmd)}\n"
            f"stderr: {stderr or '(empty)'}"
        )
    return proc


def _terminate_proc_group(proc: subprocess.Popen[Any]) -> None:
    if proc.poll() is not None:
        return
    try:
        os.killpg(proc.pid, signal.SIGTERM)
    except ProcessLookupError:
        return
    try:
        proc.wait(timeout=3.0)
    except subprocess.TimeoutExpired:
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            return
        proc.wait(timeout=3.0)


def probe_video(path: Path, *, timeout: float = 30.0) -> VideoMeta:
    if not path.is_file():
        raise FileNotFoundError(f"Video file not found: {path}")
    proc = run_cmd(
        [
            "ffprobe",
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
            str(path),
        ],
        timeout=timeout,
    )
    info = json.loads(proc.stdout)
    streams = info.get("streams") or []
    vstream = next((s for s in streams if s.get("codec_type") == "video"), None)
    if vstream is None:
        raise ValueError(f"No video stream found in {path}")
    astream = next((s for s in streams if s.get("codec_type") == "audio"), None)

    width = int(vstream["width"])
    height = int(vstream["height"])
    rotation = 0
    for side in vstream.get("side_data_list") or []:
        if "rotation" in side:
            rotation = int(round(float(side["rotation"])))
            break
    if rotation == 0 and isinstance(vstream.get("tags"), dict):
        rot_tag = vstream["tags"].get("rotate")
        if rot_tag is not None:
            rotation = int(round(float(rot_tag)))

    # ffmpeg auto-rotates decoded frames by default for +/-90 and +/-270 displaymatrix.
    if abs(rotation) % 180 == 90:
        width, height = height, width

    r_fps = parse_rational(vstream.get("r_frame_rate"))
    avg_fps = parse_rational(vstream.get("avg_frame_rate"))
    is_vfr = False
    if r_fps is not None and avg_fps is not None:
        is_vfr = abs(r_fps - avg_fps) / max(r_fps, avg_fps) > 0.005

    nb_frames_raw = vstream.get("nb_frames")
    nb_frames = int(nb_frames_raw) if nb_frames_raw and str(nb_frames_raw).isdigit() else None
    dur_raw = vstream.get("duration") or (info.get("format") or {}).get("duration")
    duration_s = float(dur_raw) if dur_raw not in (None, "N/A") else None

    audio_sr = None
    audio_ch = None
    audio_codec = None
    if astream is not None:
        audio_codec = str(astream.get("codec_name") or "")
        sr_raw = astream.get("sample_rate")
        audio_sr = int(sr_raw) if sr_raw not in (None, "N/A") else None
        ch_raw = astream.get("channels")
        audio_ch = int(ch_raw) if ch_raw not in (None, "N/A") else None

    return VideoMeta(
        width=width,
        height=height,
        rotation_deg=rotation,
        r_fps=r_fps,
        avg_fps=avg_fps,
        is_vfr=is_vfr,
        nb_frames=nb_frames,
        duration_s=duration_s,
        video_codec=str(vstream.get("codec_name") or ""),
        has_audio=astream is not None,
        audio_codec=audio_codec,
        audio_sample_rate=audio_sr,
        audio_channels=audio_ch,
    )


def extract_frame_timestamps(
    path: Path,
    meta: VideoMeta,
    *,
    timeout: float = 120.0,
) -> tuple[np.ndarray, float, str]:
    """Extract per-frame presentation timestamps (seconds) via ffprobe."""
    proc = run_cmd(
        [
            "ffprobe",
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "frame=best_effort_timestamp_time,pts_time",
            "-of",
            "csv=p=0",
            str(path),
        ],
        timeout=timeout,
    )
    parsed: list[float] = []
    for line in proc.stdout.splitlines():
        line = line.strip()
        if not line:
            continue
        fields = [f.strip() for f in line.split(",")]
        val: float | None = None
        for f in fields:
            if f and f != "N/A":
                cand = float(f)
                if math.isfinite(cand):
                    val = cand
                    break
        if val is not None:
            parsed.append(val)

    if len(parsed) >= 2:
        ts = np.asarray(parsed, dtype=np.float64)
        # Ensure strictly non-decreasing; warn loudly if out of order.
        diffs = np.diff(ts)
        if np.any(diffs < -1e-6):
            raise ValueError(
                f"Non-monotonic frame timestamps detected in {path} "
                f"(min delta={float(diffs.min()) * 1000.0:.3f} ms)"
            )
        pos_diffs = diffs[diffs > 0]
        if len(pos_diffs) == 0:
            raise ValueError(f"All frame timestamps are identical in {path}")
        eff_fps = float(1.0 / np.median(pos_diffs))
        source = "ffprobe_vfr" if meta.is_vfr else "ffprobe_pts"
        return ts, eff_fps, source

    raise ValueError(
        f"ffprobe returned insufficient frame timestamps ({len(parsed)}) for {path}"
    )


def _compute_grid_slices(size: int, bins: int) -> list[tuple[int, int]]:
    bins = max(1, min(bins, size))
    edges = np.linspace(0, size, bins + 1, dtype=int)
    return [(int(edges[i]), int(edges[i + 1])) for i in range(bins) if edges[i + 1] > edges[i]]


def stream_video_luminance(
    path: Path,
    meta: VideoMeta,
    *,
    rois: dict[str, ROI] | None = None,
    grid: tuple[int, int] | None = (32, 18),
    timeout: float = 180.0,
) -> tuple[dict[str, np.ndarray], np.ndarray | None, list[tuple[int, int]], list[tuple[int, int]]]:
    """Stream raw gray8 luminance frames from ffmpeg and compute ROI/grid means."""
    width, height = meta.width, meta.height
    frame_bytes = width * height
    if rois:
        for name, roi in rois.items():
            validate_roi(roi, width, height, name)

    x_slices = _compute_grid_slices(width, grid[0]) if grid else []
    y_slices = _compute_grid_slices(height, grid[1]) if grid else []

    roi_lists: dict[str, list[float]] = {name: [] for name in (rois or {})}
    grid_frames: list[np.ndarray] = []

    cmd = [
        "ffmpeg",
        "-v",
        "error",
        "-i",
        str(path),
        "-an",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "gray",
        "-",
    ]
    with tempfile.TemporaryFile() as stderr_file:
        proc = subprocess.Popen(
            cmd,
            stdout=subprocess.PIPE,
            stderr=stderr_file,
            start_new_session=True,
        )
        try:
            assert proc.stdout is not None
            import time

            deadline = time.monotonic() + timeout
            while True:
                if time.monotonic() > deadline:
                    raise RuntimeError(
                        f"ffmpeg video decode timed out after {timeout:.1f}s: {' '.join(cmd)}"
                    )
                chunks: list[bytes] = []
                remaining = frame_bytes
                eof = False
                while remaining > 0:
                    if time.monotonic() > deadline:
                        raise RuntimeError(
                            f"ffmpeg video decode timed out after {timeout:.1f}s: {' '.join(cmd)}"
                        )
                    chunk = proc.stdout.read(remaining)
                    if not chunk:
                        eof = True
                        break
                    chunks.append(chunk)
                    remaining -= len(chunk)
                if eof:
                    if remaining != frame_bytes:
                        raise RuntimeError(
                            f"Truncated raw video frame from ffmpeg ({frame_bytes - remaining} of {frame_bytes} bytes)"
                        )
                    break
                buf = b"".join(chunks) if len(chunks) > 1 else chunks[0]
                frame = np.frombuffer(buf, dtype=np.uint8).reshape((height, width))
                if rois:
                    for name, roi in rois.items():
                        patch = frame[roi.y : roi.y + roi.h, roi.x : roi.x + roi.w]
                        roi_lists[name].append(float(patch.mean()))
                if grid:
                    g = np.empty((len(y_slices), len(x_slices)), dtype=np.float32)
                    for r_i, (y0, y1) in enumerate(y_slices):
                        row = frame[y0:y1, :]
                        for c_i, (x0, x1) in enumerate(x_slices):
                            g[r_i, c_i] = float(row[:, x0:x1].mean())
                    grid_frames.append(g)

            rc = proc.wait(timeout=15.0)
            stderr_file.seek(0)
            stderr_text = stderr_file.read().decode("utf-8", errors="replace").strip()
            if rc != 0:
                raise RuntimeError(
                    f"ffmpeg video decode failed (exit {rc}): {' '.join(cmd)}\n"
                    f"stderr: {stderr_text or '(empty)'}"
                )
        except Exception:
            _terminate_proc_group(proc)
            raise
        finally:
            if proc.stdout is not None:
                proc.stdout.close()

    if (rois and not any(roi_lists.values())) or (grid and not grid_frames):
        raise ValueError(f"Decoded zero video frames from {path}")

    roi_arrays = {k: np.asarray(v, dtype=np.float64) for k, v in roi_lists.items()}
    grid_array = np.stack(grid_frames, axis=0) if grid_frames else None
    return roi_arrays, grid_array, x_slices, y_slices


def detect_flash_roi(
    grid_array: np.ndarray,
    x_slices: list[tuple[int, int]],
    y_slices: list[tuple[int, int]],
    *,
    col_range: tuple[int, int] | None = None,
    min_range: float = 20.0,
) -> tuple[ROI, np.ndarray]:
    """Auto-detect the dominant high-contrast flashing box in a grid luminance cube."""
    _, gh, gw = grid_array.shape
    c0, c1 = col_range if col_range is not None else (0, gw)
    if c1 <= c0:
        raise ValueError(f"Empty column range {col_range} for grid width {gw}")

    sub = grid_array[:, :, c0:c1]
    dyn_range = np.percentile(sub, 95, axis=0) - np.percentile(sub, 5, axis=0)
    max_range = float(np.max(dyn_range))
    if max_range < min_range:
        raise ValueError(
            f"No flashing region detected in columns [{c0}, {c1}): "
            f"max dynamic range {max_range:.1f} < {min_range:.1f} gray levels"
        )

    mask = dyn_range >= (0.75 * max_range)
    labeled, n_comp = ndimage.label(mask)
    if n_comp == 0:
        raise ValueError("Connected-component labeling found zero flashing cells")

    best_label = 1
    best_score = -1.0
    best_pos = (gw, gh)
    for lbl in range(1, n_comp + 1):
        comp_mask = labeled == lbl
        ys_c, xs_c = np.where(comp_mask)
        # Prefer large, high-contrast solid boxes over stray single-cell glints.
        # Break ties deterministically by leftmost, then topmost position.
        score = float(comp_mask.sum()) * float(dyn_range[comp_mask].mean())
        pos = (int(xs_c.min()), int(ys_c.min()))
        if score > best_score + 1e-6 or (abs(score - best_score) <= 1e-6 and pos < best_pos):
            best_score = score
            best_label = lbl
            best_pos = pos

    comp = labeled == best_label
    ys, xs = np.where(comp)
    y_idx0, y_idx1 = int(ys.min()), int(ys.max())
    x_idx0, x_idx1 = int(xs.min()) + c0, int(xs.max()) + c0

    px0 = x_slices[x_idx0][0]
    px1 = x_slices[x_idx1][1]
    py0 = y_slices[y_idx0][0]
    py1 = y_slices[y_idx1][1]
    roi = ROI(x=px0, y=py0, w=px1 - px0, h=py1 - py0)

    # Compute exact area-weighted mean trace over the selected component cells.
    weights = np.zeros((gh, c1 - c0), dtype=np.float64)
    for r_i, c_i in zip(ys, xs, strict=True):
        y0, y1 = y_slices[int(r_i)]
        x0, x1 = x_slices[int(c_i) + c0]
        weights[int(r_i), int(c_i)] = float((y1 - y0) * (x1 - x0))
    weights /= weights.sum()
    trace = np.tensordot(sub.astype(np.float64), weights, axes=([1, 2], [0, 1]))
    return roi, trace


def extract_audio_f32(
    path: Path,
    *,
    sample_rate: int = CANONICAL_SR,
    timeout: float = 120.0,
) -> np.ndarray:
    """Extract mono float32 audio from video via ffmpeg."""
    proc = run_cmd(
        [
            "ffmpeg",
            "-v",
            "error",
            "-i",
            str(path),
            "-vn",
            "-ac",
            "1",
            "-ar",
            str(sample_rate),
            "-f",
            "f32le",
            "-",
        ],
        timeout=timeout,
        binary=True,
    )
    if not proc.stdout:
        raise ValueError(f"Decoded empty audio stream from {path}")
    if len(proc.stdout) % 4 != 0:
        raise RuntimeError(
            f"Decoded float32 audio byte count ({len(proc.stdout)}) is not divisible by 4"
        )
    audio = np.frombuffer(proc.stdout, dtype="<f4").astype(np.float64, copy=True)
    if audio.size == 0 or not np.all(np.isfinite(audio)):
        raise ValueError(f"Decoded audio contains non-finite values in {path}")
    return audio


def _mulberry32_samples(count: int, seed: int = BURST_SEED) -> np.ndarray:
    """Exact match to mulberry32() in latency-target.html returning values in [-1, 1)."""
    a = seed & 0xFFFFFFFF
    out = np.empty(count, dtype=np.float64)
    for i in range(count):
        a = (a + 0x6D2B79F5) & 0xFFFFFFFF
        t = ((a ^ (a >> 15)) * (1 | a)) & 0xFFFFFFFF
        t = (t + (((t ^ (t >> 7)) * (61 | t)) & 0xFFFFFFFF)) ^ t
        t &= 0xFFFFFFFF
        u = ((t ^ (t >> 14)) & 0xFFFFFFFF) / 4294967296.0
        out[i] = u * 2.0 - 1.0
    return out


def build_sync_template(sample_rate: int = CANONICAL_SR) -> np.ndarray:
    """Build the deterministic 10 ms broadband burst + 120 ms log-chirp (400->4000 Hz)."""
    burst_dur = BURST_MS / 1000.0
    chirp_dur = CHIRP_MS / 1000.0
    burst_len = round(sample_rate * burst_dur)
    chirp_len = round(sample_rate * chirp_dur)

    canon_len = round(CANONICAL_SR * burst_dur)
    canon_noise = _mulberry32_samples(canon_len, BURST_SEED)
    t_canon = np.arange(canon_len, dtype=np.float64) / CANONICAL_SR
    attack_s = 0.0005
    decay_s = 0.0010
    dur_s = canon_len / CANONICAL_SR
    w_burst = np.ones(canon_len, dtype=np.float64)
    m_att = t_canon < attack_s
    w_burst[m_att] = 0.5 - 0.5 * np.cos(np.pi * t_canon[m_att] / attack_s)
    m_dec = t_canon > (dur_s - decay_s)
    w_burst[m_dec] = 0.5 + 0.5 * np.cos(
        np.pi * (t_canon[m_dec] - (dur_s - decay_s)) / decay_s
    )
    canon_burst = canon_noise * w_burst * 0.85

    if sample_rate == CANONICAL_SR:
        burst = canon_burst
    else:
        pos = (np.arange(burst_len, dtype=np.float64) / sample_rate) * CANONICAL_SR
        burst = np.interp(pos, np.arange(canon_len, dtype=np.float64), canon_burst)

    t_chirp = np.arange(chirp_len, dtype=np.float64) / sample_rate
    ln_ratio = math.log(CHIRP_F1 / CHIRP_F0)
    k = (2.0 * math.pi * CHIRP_F0 * chirp_dur) / ln_ratio
    phase = k * (np.exp((t_chirp / chirp_dur) * ln_ratio) - 1.0)
    taper_s = 0.002
    w_chirp = np.ones(chirp_len, dtype=np.float64)
    m_in = t_chirp < taper_s
    w_chirp[m_in] = 0.5 - 0.5 * np.cos(np.pi * t_chirp[m_in] / taper_s)
    m_out = t_chirp > (chirp_dur - taper_s)
    w_chirp[m_out] = 0.5 + 0.5 * np.cos(
        np.pi * (t_chirp[m_out] - (chirp_dur - taper_s)) / taper_s
    )
    chirp = np.sin(phase) * w_chirp * 0.70

    return np.concatenate([burst, chirp])


def _estimate_levels(trace: np.ndarray, min_contrast: float) -> tuple[float, float]:
    p10, p90 = float(np.percentile(trace, 10)), float(np.percentile(trace, 90))
    c0, c1 = p10, p90
    if c1 - c0 < 1e-6:
        raise ValueError("Luminance trace has near-zero variation")
    for _ in range(12):
        mid = 0.5 * (c0 + c1)
        lo_vals = trace[trace <= mid]
        hi_vals = trace[trace > mid]
        if lo_vals.size == 0 or hi_vals.size == 0:
            break
        new_c0 = float(np.median(lo_vals))
        new_c1 = float(np.median(hi_vals))
        if abs(new_c0 - c0) < 1e-3 and abs(new_c1 - c1) < 1e-3:
            c0, c1 = new_c0, new_c1
            break
        c0, c1 = new_c0, new_c1

    if c1 - c0 < min_contrast:
        raise ValueError(
            f"Insufficient luminance contrast: {c1 - c0:.2f} < {min_contrast:.2f} gray levels"
        )
    return c0, c1


def detect_luminance_edges(
    trace: np.ndarray,
    timestamps: np.ndarray,
    *,
    min_contrast: float = 20.0,
    low_thresh: float = 0.25,
    high_thresh: float = 0.75,
    min_gap_ms: float = 120.0,
) -> tuple[list[Edge], dict[str, Any]]:
    """Detect exact sub-frame 50% rising and falling edges with Schmitt hysteresis."""
    if trace.size != timestamps.size:
        raise ValueError(
            f"Trace length ({trace.size}) does not match timestamp count ({timestamps.size})"
        )
    if trace.size < 3:
        raise ValueError("Need at least 3 video frames to detect edges")

    lo, hi = _estimate_levels(trace, min_contrast)
    norm = (trace - lo) / (hi - lo)

    edges: list[Edge] = []
    state = "high" if norm[0] >= 0.5 else "low"
    min_gap_s = min_gap_ms / 1000.0
    last_edge_s = -math.inf

    for i in range(1, norm.size):
        if state == "low" and norm[i] >= high_thresh:
            j = i - 1
            while j > 0 and norm[j] > 0.5:
                j -= 1
            y0, y1 = float(norm[j]), float(norm[j + 1])
            frac = (0.5 - y0) / (y1 - y0) if abs(y1 - y0) > 1e-9 else 0.5
            frac = max(0.0, min(1.0, frac))
            t_cross = float(timestamps[j] + frac * (timestamps[j + 1] - timestamps[j]))
            f_cross = j + frac
            if t_cross - last_edge_s >= min_gap_s:
                edges.append(
                    Edge(
                        index=len(edges) + 1,
                        time_s=t_cross,
                        frame_float=f_cross,
                        frame_idx=int(round(f_cross)),
                        direction="rise",
                    )
                )
                last_edge_s = t_cross
            state = "high"
        elif state == "high" and norm[i] <= low_thresh:
            j = i - 1
            while j > 0 and norm[j] < 0.5:
                j -= 1
            y0, y1 = float(norm[j]), float(norm[j + 1])
            frac = (0.5 - y0) / (y1 - y0) if abs(y1 - y0) > 1e-9 else 0.5
            frac = max(0.0, min(1.0, frac))
            t_cross = float(timestamps[j] + frac * (timestamps[j + 1] - timestamps[j]))
            f_cross = j + frac
            if t_cross - last_edge_s >= min_gap_s:
                edges.append(
                    Edge(
                        index=len(edges) + 1,
                        time_s=t_cross,
                        frame_float=f_cross,
                        frame_idx=int(round(f_cross)),
                        direction="fall",
                    )
                )
                last_edge_s = t_cross
            state = "low"

    meta = {"low_level": round(lo, 3), "high_level": round(hi, 3), "norm": norm}
    return edges, meta


def _parabolic_peak_offset(y: np.ndarray, idx: int) -> float:
    if idx <= 0 or idx >= y.size - 1:
        return 0.0
    a, b, c = float(y[idx - 1]), float(y[idx]), float(y[idx + 1])
    denom = a - 2.0 * b + c
    if abs(denom) < 1e-12:
        return 0.0
    return max(-0.5, min(0.5, 0.5 * (a - c) / denom))


def bandpass_filter_audio(
    audio: np.ndarray,
    sample_rate: int = CANONICAL_SR,
    low_hz: float = 350.0,
    high_hz: float = 4500.0,
) -> np.ndarray:
    nyq = sample_rate * 0.5
    hi = min(high_hz, nyq * 0.95)
    lo = max(20.0, low_hz)
    if lo >= hi:
        raise ValueError(f"Invalid bandpass range {lo}..{hi} Hz for sample rate {sample_rate}")
    sos = sp_signal.butter(4, [lo, hi], btype="bandpass", fs=sample_rate, output="sos")
    return sp_signal.sosfiltfilt(sos, audio)


def detect_audio_onsets(
    audio: np.ndarray,
    sample_rate: int = CANONICAL_SR,
    *,
    detector: str = "gcc-phat",
    min_gap_ms: float = 200.0,
    snr_threshold: float = 6.0,
    min_ncc: float = 0.25,
) -> tuple[list[AudioOnset], dict[str, Any]]:
    """Detect deterministic burst+chirp arrivals (GCC-PHAT) or RMS click onsets."""
    if audio.size < int(0.05 * sample_rate):
        raise ValueError("Audio track is too short for onset detection")

    filtered = bandpass_filter_audio(audio, sample_rate)
    min_dist = max(1, int(round(sample_rate * (min_gap_ms / 1000.0))))

    if detector == "gcc-phat":
        template = build_sync_template(sample_rate)
        tmpl_len = template.size
        tmpl_norm = float(np.linalg.norm(template))
        n_fft = sp_fft.next_fast_len(filtered.size + tmpl_len - 1)
        x_spec = np.fft.rfft(filtered, n_fft)
        t_spec = np.fft.rfft(template, n_fft)
        cross = x_spec * np.conj(t_spec)
        mag = np.abs(cross)
        # Regularized PHAT weighting suppresses out-of-band noise amplification.
        eps = max(1e-12, 0.02 * float(np.max(mag)))
        cc = np.fft.irfft(cross / (mag + eps), n_fft)[: filtered.size]
        env = np.abs(cc)
        med = float(np.median(env))
        mad = float(np.median(np.abs(env - med))) * 1.4826
        scale = max(mad, 1e-12)
        z_score = (env - med) / scale
        peaks, _ = sp_signal.find_peaks(z_score, height=snr_threshold, distance=min_dist)

        # Reject periodic PHAT ghosts (empty/silent windows) using local NCC.
        candidates: list[tuple[int, float, float]] = []
        for idx_raw in peaks:
            idx = int(idx_raw)
            seg = filtered[idx : idx + tmpl_len]
            if seg.size < tmpl_len // 2:
                continue
            tmpl_seg = template[: seg.size]
            denom = float(np.linalg.norm(seg) * np.linalg.norm(tmpl_seg))
            if denom < 1e-9:
                continue
            ncc = abs(float(np.dot(seg, tmpl_seg))) / denom
            # Scale slightly if clipped at end of recording.
            if ncc >= min_ncc:
                candidates.append((idx, float(z_score[idx]), ncc))

        onsets: list[AudioOnset] = []
        if candidates:
            max_ncc = max(c[2] for c in candidates)
            keep_floor = max(min_ncc, 0.35 * max_ncc)
            for idx, z_val, ncc in candidates:
                if ncc < keep_floor:
                    continue
                delta = _parabolic_peak_offset(z_score, idx)
                sample_f = float(idx) + delta
                onsets.append(
                    AudioOnset(
                        index=len(onsets) + 1,
                        time_s=sample_f / sample_rate,
                        sample_float=sample_f,
                        score=z_val,
                        method="gcc-phat",
                    )
                )
        return onsets, {
            "filtered": filtered,
            "score_trace": z_score,
            "score_label": "GCC-PHAT z-score",
            "method": "gcc-phat",
            "noise_floor_mad": scale,
            "template_norm": tmpl_norm,
        }

    if detector == "envelope":
        win = max(16, int(round(sample_rate * 0.002)))
        kernel = np.ones(win, dtype=np.float64) / win
        rms = np.sqrt(np.maximum(0.0, np.convolve(filtered * filtered, kernel, mode="same")))
        med = float(np.median(rms))
        mad = float(np.median(np.abs(rms - med))) * 1.4826
        scale = max(mad, 1e-12)
        z_score = (rms - med) / scale
        thresh = max(snr_threshold, 0.15 * float(np.max(z_score)))
        onsets = []
        last_idx = -min_dist
        for i in range(1, z_score.size):
            if i - last_idx < min_dist:
                continue
            if z_score[i - 1] < thresh <= z_score[i]:
                frac = (thresh - z_score[i - 1]) / max(1e-12, z_score[i] - z_score[i - 1])
                sample_f = (i - 1) + max(0.0, min(1.0, float(frac)))
                onsets.append(
                    AudioOnset(
                        index=len(onsets) + 1,
                        time_s=sample_f / sample_rate,
                        sample_float=sample_f,
                        score=float(z_score[i]),
                        method="envelope",
                    )
                )
                last_idx = i
        return onsets, {
            "filtered": filtered,
            "score_trace": z_score,
            "score_label": "RMS envelope z-score",
            "method": "envelope",
            "noise_floor_mad": scale,
        }

    raise ValueError(f"Unsupported detector mode: {detector!r}")


def _filter_edges(edges: list[Edge], edge_mode: str) -> list[Edge]:
    if edge_mode == "any":
        return list(edges)
    if edge_mode in {"rise", "fall"}:
        return [e for e in edges if e.direction == edge_mode]
    raise ValueError(f"Invalid edge_mode: {edge_mode!r}")


def _nearest_rank(sorted_vals: list[float], pct: int) -> float:
    idx = math.ceil(len(sorted_vals) * pct / 100.0) - 1
    idx = max(0, min(len(sorted_vals) - 1, idx))
    return sorted_vals[idx]


def summarize_latencies(values_ms: list[float], *, expected_count: int) -> dict[str, Any]:
    matched = len(values_ms)
    misses = max(0, expected_count - matched)
    complete = expected_count > 0 and matched == expected_count
    summary: dict[str, Any] = {
        "trials": expected_count,
        "matched": matched,
        "misses": misses,
        "complete": complete,
    }
    if matched > 0:
        ordered = sorted(float(v) for v in values_ms)
        arr = np.asarray(ordered, dtype=np.float64)
        stats = {
            "min_ms": round(float(arr.min()), 3),
            "p50_ms": round(_nearest_rank(ordered, 50), 3),
            "p95_ms": round(_nearest_rank(ordered, 95), 3),
            "p99_ms": round(_nearest_rank(ordered, 99), 3),
            "max_ms": round(float(arr.max()), 3),
            "mean_ms": round(float(arr.mean()), 3),
            "std_ms": round(float(arr.std(ddof=0)), 3),
        }
        # Only promote tail percentiles to top level when every trial matched,
        # preserving score_camera.py's anti-survivorship-bias contract.
        if complete:
            summary.update(stats)
        else:
            summary["matched_only_stats"] = stats
    return summary


def match_screen_pair(
    src_edges: list[Edge],
    dst_edges: list[Edge],
    *,
    edge_mode: str = "any",
    max_latency_ms: float = 500.0,
) -> dict[str, Any]:
    srcs = _filter_edges(src_edges, edge_mode)
    dsts = _filter_edges(dst_edges, edge_mode)
    used_dst: set[int] = set()
    matches: list[ScreenPairMatch] = []
    missed_trials: list[dict[str, Any]] = []

    for trial_num, s in enumerate(srcs, start=1):
        best_j: int | None = None
        for j, d in enumerate(dsts):
            if j in used_dst:
                continue
            if edge_mode == "any" and d.direction != s.direction:
                continue
            dt_ms = (d.time_s - s.time_s) * 1000.0
            if 0.0 <= dt_ms <= max_latency_ms:
                best_j = j
                break
        if best_j is None:
            missed_trials.append(
                {
                    "trial": trial_num,
                    "direction": s.direction,
                    "src_time_s": round(s.time_s, 6),
                    "src_frame": s.frame_idx,
                }
            )
            continue
        d = dsts[best_j]
        used_dst.add(best_j)
        matches.append(
            ScreenPairMatch(
                trial=trial_num,
                direction=s.direction,
                src_time_s=s.time_s,
                dst_time_s=d.time_s,
                src_frame=s.frame_idx,
                dst_frame=d.frame_idx,
                latency_ms=(d.time_s - s.time_s) * 1000.0,
            )
        )

    summary = summarize_latencies(
        [m.latency_ms for m in matches], expected_count=len(srcs)
    )
    summary["edge_mode"] = edge_mode
    summary["unmatched_dst_edges"] = len(dsts) - len(used_dst)
    summary["pairs"] = [asdict(m) for m in matches]
    summary["missed_trials"] = missed_trials
    return summary


def match_flash_chirp(
    video_edges: list[Edge],
    audio_onsets: list[AudioOnset],
    *,
    edge_mode: str = "any",
    max_lead_ms: float = 200.0,
    max_lag_ms: float = 500.0,
    itu_limit_ms: float = ITU_BT1359_LIMIT_MS,
) -> dict[str, Any]:
    vedges = _filter_edges(video_edges, edge_mode)
    used_audio: set[int] = set()
    matches: list[FlashChirpMatch] = []
    missed_trials: list[dict[str, Any]] = []

    for trial_num, v in enumerate(vedges, start=1):
        best_j: int | None = None
        best_abs = math.inf
        for j, a in enumerate(audio_onsets):
            if j in used_audio:
                continue
            off_ms = (a.time_s - v.time_s) * 1000.0
            if -max_lead_ms <= off_ms <= max_lag_ms and abs(off_ms) < best_abs:
                best_abs = abs(off_ms)
                best_j = j
        if best_j is None:
            missed_trials.append(
                {
                    "trial": trial_num,
                    "direction": v.direction,
                    "video_time_s": round(v.time_s, 6),
                    "video_frame": v.frame_idx,
                }
            )
            continue
        a = audio_onsets[best_j]
        used_audio.add(best_j)
        off_ms = (a.time_s - v.time_s) * 1000.0
        matches.append(
            FlashChirpMatch(
                trial=trial_num,
                direction=v.direction,
                video_time_s=v.time_s,
                audio_time_s=a.time_s,
                offset_ms=off_ms,
                audio_score=a.score,
                within_itu_45ms=abs(off_ms) <= itu_limit_ms,
            )
        )

    summary = summarize_latencies(
        [m.offset_ms for m in matches], expected_count=len(vedges)
    )
    within = sum(1 for m in matches if m.within_itu_45ms)
    summary["edge_mode"] = edge_mode
    summary["itu_bt1359_limit_ms"] = itu_limit_ms
    summary["within_itu_45ms_count"] = within
    summary["all_within_itu_45ms"] = bool(summary["complete"] and within == len(vedges))
    summary["unmatched_audio_onsets"] = len(audio_onsets) - len(used_audio)
    summary["pairs"] = [asdict(m) for m in matches]
    summary["missed_trials"] = missed_trials
    return summary


def emit_score_camera_csv(path: Path, pair_result: dict[str, Any]) -> None:
    """Write a score_camera.py-compatible CSV from screen-pair matches."""
    rows_by_trial: dict[int, tuple[int, str, str]] = {}
    for p in pair_result["pairs"]:
        t = int(p["trial"])
        rows_by_trial[t] = (int(p["src_frame"]), str(int(p["dst_frame"])), str(t))
    for m in pair_result["missed_trials"]:
        t = int(m["trial"])
        rows_by_trial[t] = (int(m["src_frame"]), "", "")

    expected = int(pair_result["trials"])
    previous = -1
    ordered_rows: list[list[str]] = []
    for trial in range(1, expected + 1):
        if trial not in rows_by_trial:
            raise ValueError(f"Missing trial {trial} while building score_camera CSV")
        start, end, obs = rows_by_trial[trial]
        if start <= previous:
            raise ValueError(
                f"Cannot emit score_camera CSV: trial {trial} input_frame {start} "
                f"does not strictly follow previous frame {previous}"
            )
        previous = start
        if end:
            end_i = int(end)
            if end_i < previous:
                raise ValueError(
                    f"Cannot emit score_camera CSV: trial {trial} response_frame {end_i} "
                    f"precedes input_frame {previous}"
                )
            previous = end_i
        ordered_rows.append([str(trial), str(start), end, obs])

    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("w", newline="", encoding="utf-8") as fh:
        writer = csv.writer(fh)
        writer.writerow(["trial", "input_frame", "response_frame", "displayed_id"])
        writer.writerows(ordered_rows)


def _style_axes(ax: plt.Axes) -> None:
    ax.set_facecolor(COL_BG)
    ax.spines["top"].set_visible(False)
    ax.spines["right"].set_visible(False)
    ax.spines["left"].set_color("#9CA3AF")
    ax.spines["bottom"].set_color("#9CA3AF")
    ax.tick_params(colors=COL_INK, labelsize=8.5)
    ax.grid(True, color=COL_GRID, linewidth=0.7, alpha=0.9)
    ax.set_axisbelow(True)


def render_report_png(
    path: Path,
    *,
    title: str,
    subtitle: str,
    timestamps: np.ndarray,
    src_norm: np.ndarray,
    dst_norm: np.ndarray | None = None,
    src_edges: list[Edge] | None = None,
    dst_edges: list[Edge] | None = None,
    audio_filtered: np.ndarray | None = None,
    audio_sr: int = CANONICAL_SR,
    audio_onsets: list[AudioOnset] | None = None,
    screen_pair: dict[str, Any] | None = None,
    flash_chirp: dict[str, Any] | None = None,
    truth_screen_ms: float | None = None,
    truth_av_ms: float | None = None,
) -> None:
    """Render a crisp editorial multi-panel PNG report on white background."""
    has_audio = audio_filtered is not None and audio_filtered.size > 0
    has_both_stats = screen_pair is not None and flash_chirp is not None

    if has_audio:
        fig = plt.figure(figsize=(12.6, 10.4), facecolor=COL_BG)
        outer = GridSpec(
            3,
            1,
            figure=fig,
            height_ratios=[1.08, 1.56, 1.15],
            hspace=0.56,
            left=0.075,
            right=0.960,
            top=0.840,
            bottom=0.062,
        )
        ax_lum = fig.add_subplot(outer[0])
        audio_gs = outer[1].subgridspec(2, 1, height_ratios=[0.78, 0.94], hspace=0.14)
        ax_wav = fig.add_subplot(audio_gs[0], sharex=ax_lum)
        ax_spec = fig.add_subplot(audio_gs[1], sharex=ax_lum)
        stat_gs = outer[2].subgridspec(1, 2, wspace=0.22)
    else:
        fig = plt.figure(figsize=(12.6, 6.9), facecolor=COL_BG)
        outer = GridSpec(
            2,
            1,
            figure=fig,
            height_ratios=[1.20, 1.18],
            hspace=0.56,
            left=0.075,
            right=0.960,
            top=0.805,
            bottom=0.10,
        )
        ax_lum = fig.add_subplot(outer[0])
        ax_wav = None
        ax_spec = None
        stat_gs = outer[1].subgridspec(1, 2, wspace=0.22)

    # Header block (no decorative eyebrows or pills).
    fig.text(0.075, 0.958, title, fontsize=15, fontweight="bold", color=COL_INK, va="top")
    fig.text(0.075, 0.922, subtitle, fontsize=9.5, color=COL_MUTED, va="top")

    # Panel 1: Normalized luminance step-response curves.
    _style_axes(ax_lum)
    ax_lum.plot(timestamps, src_norm, color=COL_INK, linewidth=1.3, label="Source screen")
    if dst_norm is not None:
        ax_lum.plot(
            timestamps, dst_norm, color=COL_DST, linewidth=1.3, alpha=0.92, label="Remote screen"
        )
    ax_lum.axhline(0.5, color="#9CA3AF", linestyle=":", linewidth=0.9, label="50% crossing")
    if src_edges:
        ax_lum.scatter(
            [e.time_s for e in src_edges],
            [0.5] * len(src_edges),
            color=COL_INK,
            s=30,
            zorder=5,
            label="Source edge",
        )
    if dst_edges:
        ax_lum.scatter(
            [e.time_s for e in dst_edges],
            [0.5] * len(dst_edges),
            color=COL_DST,
            marker="D",
            s=26,
            zorder=5,
            label="Remote edge",
        )
    ax_lum.set_ylabel("Normalized\nluminance", fontsize=9, color=COL_INK)
    ax_lum.set_ylim(-0.12, 1.15)
    ax_lum.set_xlim(float(timestamps[0]), float(timestamps[-1]))
    ax_lum.set_title(
        "1. Luminance Step-Response (50% Sub-Frame Edge Crossings)",
        fontsize=10.5,
        fontweight="bold",
        color=COL_INK,
        loc="left",
        pad=14,
    )
    ax_lum.legend(
        loc="lower right",
        bbox_to_anchor=(1.0, 1.03),
        ncol=5,
        frameon=False,
        fontsize=8,
        handlelength=1.6,
        columnspacing=1.1,
    )

    # Panel 2: Audio waveform + spectrogram + detected onsets.
    if ax_wav is not None and ax_spec is not None and audio_filtered is not None:
        t_audio = np.arange(audio_filtered.size, dtype=np.float64) / audio_sr
        _style_axes(ax_wav)
        # Downsample waveform envelope cleanly for plotting speed without losing peaks.
        stride = max(1, audio_filtered.size // 4000)
        ax_wav.plot(
            t_audio[::stride],
            audio_filtered[::stride],
            color="#374151",
            linewidth=0.65,
            alpha=0.9,
            label="Bandpass audio (350–4500 Hz)",
        )
        if audio_onsets:
            for idx, onset in enumerate(audio_onsets):
                ax_wav.axvline(
                    onset.time_s,
                    color=COL_AUDIO,
                    linewidth=1.2,
                    linestyle="--",
                    label="Detected burst+chirp onset" if idx == 0 else None,
                )
        ax_wav.set_ylabel("Audio\namplitude", fontsize=9, color=COL_INK)
        ax_wav.set_title(
            "2. Camera Audio Track & Burst+Chirp Onsets (Same Hardware Clock)",
            fontsize=10.5,
            fontweight="bold",
            color=COL_INK,
            loc="left",
            pad=14,
        )
        ax_wav.legend(
            loc="lower right",
            bbox_to_anchor=(1.0, 1.02),
            ncol=2,
            frameon=False,
            fontsize=8,
        )
        plt.setp(ax_wav.get_xticklabels(), visible=False)

        _style_axes(ax_spec)
        ax_spec.grid(False)
        nperseg = min(1024, max(256, audio_filtered.size // 20))
        noverlap = int(nperseg * 0.75)
        freqs, times, sxx = sp_signal.spectrogram(
            audio_filtered,
            fs=audio_sr,
            window="hann",
            nperseg=nperseg,
            noverlap=noverlap,
            scaling="spectrum",
        )
        band = (freqs >= 200.0) & (freqs <= 4800.0)
        sxx_db = 10.0 * np.log10(np.maximum(sxx[band, :], 1e-12))
        vmax = float(np.percentile(sxx_db, 99.5))
        vmin = vmax - 55.0
        ax_spec.pcolormesh(
            times,
            freqs[band],
            sxx_db,
            shading="auto",
            cmap="Greys",
            vmin=vmin,
            vmax=vmax,
        )
        if audio_onsets:
            for onset in audio_onsets:
                ax_spec.axvline(onset.time_s, color=COL_AUDIO, linewidth=1.1, linestyle="--")
        ax_spec.set_ylabel("Frequency (Hz)", fontsize=9, color=COL_INK)
        ax_spec.set_xlabel("Camera recording time (s)", fontsize=9, color=COL_INK)
        ax_spec.set_ylim(200.0, 4800.0)
    else:
        ax_lum.set_xlabel("Camera recording time (s)", fontsize=9, color=COL_INK)

    # Panel 3: Per-trial latency bars / A/V lip-sync offset vs ITU-R BT.1359 ±45 ms.
    def plot_screen_panel(ax: plt.Axes, result: dict[str, Any], panel_num: str) -> None:
        _style_axes(ax)
        pairs = result.get("pairs") or []
        if not pairs:
            ax.text(0.5, 0.5, "No matched screen-pair trials", ha="center", va="center", color=COL_MUTED)
            ax.set_title(f"{panel_num} Photon-to-Photon Latency", loc="left", fontsize=10.5, fontweight="bold")
            return
        xs = [p["trial"] for p in pairs]
        ys = [p["latency_ms"] for p in pairs]
        ax.bar(xs, ys, width=0.52, color=COL_DST, alpha=0.88, edgecolor="none", label="Measured trial")
        p50 = result.get("p50_ms")
        p95 = result.get("p95_ms")
        vmax = result.get("max_ms")
        if p50 is not None:
            ax.axhline(p50, color=COL_INK, linewidth=1.2, linestyle="-", label=f"p50 {p50:.2f} ms")
        if p95 is not None:
            ax.axhline(p95, color="#6B7280", linewidth=1.0, linestyle=":", label=f"p95 {p95:.2f} ms")
        if truth_screen_ms is not None:
            ax.axhline(
                truth_screen_ms,
                color=COL_AUDIO,
                linewidth=1.2,
                linestyle="--",
                label=f"Truth {truth_screen_ms:.2f} ms",
            )
        ymax = max(ys + ([truth_screen_ms] if truth_screen_ms is not None else [0.0])) * 1.32
        ax.set_ylim(0.0, max(10.0, ymax))
        ax.set_xticks(xs)
        ax.set_xlabel("Trial", fontsize=9, color=COL_INK)
        ax.set_ylabel("Photon delay (ms)", fontsize=9, color=COL_INK)
        tail = (
            f"p50 {p50:.2f} · p95 {p95:.2f} · max {vmax:.2f} ms"
            if p50 is not None and p95 is not None and vmax is not None
            else f"{result['matched']}/{result['trials']} matched"
        )
        ax.set_title(
            f"{panel_num} Screen-to-Screen Delay ({tail})",
            fontsize=9.4,
            fontweight="bold",
            color=COL_INK,
            loc="left",
            pad=38,
        )
        ax.legend(
            loc="lower left",
            bbox_to_anchor=(0.0, 1.01),
            ncol=2,
            frameon=False,
            fontsize=7.7,
            columnspacing=1.2,
            handlelength=1.5,
        )

    def plot_av_panel(ax: plt.Axes, result: dict[str, Any], panel_num: str) -> None:
        _style_axes(ax)
        limit = float(result.get("itu_bt1359_limit_ms", ITU_BT1359_LIMIT_MS))
        ax.axhspan(-limit, limit, color=COL_ITU_FILL, zorder=0, label=f"ITU-R BT.1359 (±{limit:.0f} ms)")
        ax.axhline(limit, color=COL_ITU_EDGE, linewidth=0.9, linestyle="--")
        ax.axhline(-limit, color=COL_ITU_EDGE, linewidth=0.9, linestyle="--")
        ax.axhline(0.0, color="#9CA3AF", linewidth=0.8)

        pairs = result.get("pairs") or []
        if not pairs:
            ax.text(0.5, 0.5, "No matched flash-chirp trials", ha="center", va="center", color=COL_MUTED)
            ax.set_title(f"{panel_num} Glass-to-Ear A/V Offset", loc="left", fontsize=10.5, fontweight="bold")
            return
        xs = [p["trial"] for p in pairs]
        ys = [p["offset_ms"] for p in pairs]
        colors = [COL_ITU_EDGE if p["within_itu_45ms"] else COL_AUDIO for p in pairs]
        ax.vlines(xs, 0.0, ys, color=colors, linewidth=2.2, alpha=0.85)
        ax.scatter(xs, ys, color=colors, s=46, zorder=5, label="Audio − video offset")
        p50 = result.get("p50_ms")
        if p50 is not None:
            ax.axhline(p50, color=COL_INK, linewidth=1.1, linestyle="-", label=f"p50 {p50:+.2f} ms")
        if truth_av_ms is not None:
            ax.axhline(
                truth_av_ms,
                color=COL_TRUTH,
                linewidth=1.1,
                linestyle=":",
                label=f"Truth {truth_av_ms:+.2f} ms",
            )
        all_vals = ys + [-limit, limit] + ([truth_av_ms] if truth_av_ms is not None else [])
        lo_y = min(all_vals)
        hi_y = max(all_vals)
        pad = max(18.0, (hi_y - lo_y) * 0.22)
        ax.set_ylim(lo_y - pad, hi_y + pad)
        ax.set_xticks(xs)
        ax.set_xlabel("Trial", fontsize=9, color=COL_INK)
        ax.set_ylabel("Audio − video (ms)", fontsize=9, color=COL_INK)
        p95 = result.get("p95_ms")
        vmax = result.get("max_ms")
        tail = (
            f"p50 {p50:+.2f} · p95 {p95:+.2f} · max {vmax:+.2f} ms"
            if p50 is not None and p95 is not None and vmax is not None
            else f"{result['matched']}/{result['trials']} matched"
        )
        ax.set_title(
            f"{panel_num} A/V Offset ({tail})",
            fontsize=9.4,
            fontweight="bold",
            color=COL_INK,
            loc="left",
            pad=38,
        )
        ax.legend(
            loc="lower left",
            bbox_to_anchor=(0.0, 1.01),
            ncol=2,
            frameon=False,
            fontsize=7.7,
            columnspacing=1.2,
            handlelength=1.5,
        )

    if has_both_stats:
        assert screen_pair is not None and flash_chirp is not None
        ax_sp = fig.add_subplot(stat_gs[0])
        ax_av = fig.add_subplot(stat_gs[1])
        plot_screen_panel(ax_sp, screen_pair, "3a.")
        plot_av_panel(ax_av, flash_chirp, "3b.")
    elif screen_pair is not None:
        ax_sp = fig.add_subplot(stat_gs[:])
        plot_screen_panel(ax_sp, screen_pair, "2." if not has_audio else "3.")
    elif flash_chirp is not None:
        ax_av = fig.add_subplot(stat_gs[:])
        plot_av_panel(ax_av, flash_chirp, "3.")

    path.parent.mkdir(parents=True, exist_ok=True)
    fig.savefig(path, dpi=160, facecolor=COL_BG)
    plt.close(fig)


def evaluate_video(
    video_path: Path,
    *,
    mode: str,
    roi_src: ROI | None = None,
    roi_dst: ROI | None = None,
    edge_mode: str = "any",
    detector: str = "gcc-phat",
    min_gap_ms: float = 120.0,
    audio_min_gap_ms: float = 200.0,
    audio_snr: float = 6.0,
    max_latency_ms: float = 500.0,
    max_audio_lead_ms: float = 200.0,
    max_audio_lag_ms: float = 500.0,
    emit_csv: Path | None = None,
    report_png: Path | None = None,
    truth_screen_ms: float | None = None,
    truth_av_ms: float | None = None,
) -> dict[str, Any]:
    """Run screen-pair, flash-chirp, or both on a camera recording."""
    meta = probe_video(video_path)
    timestamps, eff_fps, ts_source = extract_frame_timestamps(video_path, meta)
    frame_ms = 1000.0 / eff_fps

    need_dst = mode in {"screen-pair", "both"}
    need_audio = mode in {"flash-chirp", "both"}
    if need_audio and not meta.has_audio:
        raise ValueError(f"Mode {mode!r} requires an audio track, but {video_path} has none")

    explicit_rois: dict[str, ROI] = {}
    if roi_src is not None:
        explicit_rois["src"] = roi_src
    if need_dst and roi_dst is not None:
        explicit_rois["dst"] = roi_dst

    need_grid = (roi_src is None) or (need_dst and roi_dst is None)
    roi_traces, grid_arr, x_slices, y_slices = stream_video_luminance(
        video_path,
        meta,
        rois=explicit_rois or None,
        grid=(32, 18) if need_grid else None,
    )

    # Align frame counts if container reported one extra/missing frame timestamp.
    n_decoded = (
        len(next(iter(roi_traces.values())))
        if roi_traces
        else (int(grid_arr.shape[0]) if grid_arr is not None else 0)
    )
    if n_decoded != timestamps.size:
        if abs(n_decoded - timestamps.size) <= 2:
            n_common = min(n_decoded, timestamps.size)
            logger.warning(
                "Timestamp count ({}) differs slightly from decoded frames ({}); truncating to {}",
                timestamps.size,
                n_decoded,
                n_common,
            )
            timestamps = timestamps[:n_common]
            roi_traces = {k: v[:n_common] for k, v in roi_traces.items()}
            if grid_arr is not None:
                grid_arr = grid_arr[:n_common]
        else:
            raise ValueError(
                f"Decoded frame count ({n_decoded}) disagrees with ffprobe timestamps ({timestamps.size})"
            )

    if roi_src is None:
        assert grid_arr is not None
        gw = grid_arr.shape[2]
        col_range = (0, max(1, gw // 2)) if need_dst else None
        roi_src, src_trace = detect_flash_roi(grid_arr, x_slices, y_slices, col_range=col_range)
    else:
        src_trace = roi_traces["src"]

    dst_trace: np.ndarray | None = None
    if need_dst:
        if roi_dst is None:
            assert grid_arr is not None
            gw = grid_arr.shape[2]
            roi_dst, dst_trace = detect_flash_roi(
                grid_arr, x_slices, y_slices, col_range=(gw // 2, gw)
            )
        else:
            dst_trace = roi_traces["dst"]

    src_edges, src_meta = detect_luminance_edges(
        src_trace, timestamps, min_gap_ms=min_gap_ms
    )
    dst_edges: list[Edge] | None = None
    dst_meta: dict[str, Any] | None = None
    if dst_trace is not None:
        dst_edges, dst_meta = detect_luminance_edges(
            dst_trace, timestamps, min_gap_ms=min_gap_ms
        )

    screen_pair_result: dict[str, Any] | None = None
    if need_dst and dst_edges is not None:
        screen_pair_result = match_screen_pair(
            src_edges, dst_edges, edge_mode=edge_mode, max_latency_ms=max_latency_ms
        )
        if emit_csv is not None:
            emit_score_camera_csv(emit_csv, screen_pair_result)

    audio_filtered: np.ndarray | None = None
    audio_onsets: list[AudioOnset] | None = None
    audio_diag: dict[str, Any] | None = None
    flash_chirp_result: dict[str, Any] | None = None
    if need_audio:
        audio = extract_audio_f32(video_path, sample_rate=CANONICAL_SR)
        audio_onsets, audio_diag = detect_audio_onsets(
            audio,
            CANONICAL_SR,
            detector=detector,
            min_gap_ms=audio_min_gap_ms,
            snr_threshold=audio_snr,
        )
        audio_filtered = audio_diag["filtered"]
        flash_chirp_result = match_flash_chirp(
            src_edges,
            audio_onsets,
            edge_mode=edge_mode,
            max_lead_ms=max_audio_lead_ms,
            max_lag_ms=max_audio_lag_ms,
        )

    report: dict[str, Any] = {
        "video": str(video_path),
        "mode": mode,
        "edge_mode": edge_mode,
        "camera_fps": round(eff_fps, 4),
        "frame_ms": round(frame_ms, 4),
        "frame_count": int(timestamps.size),
        "timestamp_source": ts_source,
        "is_vfr": meta.is_vfr,
        "resolution": f"{meta.width}x{meta.height}",
        "rotation_deg": meta.rotation_deg,
        "roi_src": roi_src.as_dict(),
        "src_luminance_levels": {
            "low": src_meta["low_level"],
            "high": src_meta["high_level"],
        },
        "src_edges_detected": len(src_edges),
    }
    if roi_dst is not None and dst_meta is not None and dst_edges is not None:
        report["roi_dst"] = roi_dst.as_dict()
        report["dst_luminance_levels"] = {
            "low": dst_meta["low_level"],
            "high": dst_meta["high_level"],
        }
        report["dst_edges_detected"] = len(dst_edges)
    if screen_pair_result is not None:
        report["screen_pair"] = screen_pair_result
    if emit_csv is not None:
        report["emitted_csv"] = str(emit_csv)
    if flash_chirp_result is not None and audio_onsets is not None:
        report["audio_detector"] = detector
        report["audio_onsets_detected"] = len(audio_onsets)
        report["audio_onsets"] = [asdict(o) for o in audio_onsets]
        report["flash_chirp"] = flash_chirp_result

    if report_png is not None:
        subtitle_parts = [
            video_path.name,
            f"{meta.width}x{meta.height}",
            f"{eff_fps:.2f} fps ({frame_ms:.2f} ms/frame)",
            f"edge={edge_mode}",
        ]
        if screen_pair_result is not None:
            subtitle_parts.append(
                f"screen={screen_pair_result['matched']}/{screen_pair_result['trials']}"
            )
        if flash_chirp_result is not None:
            subtitle_parts.append(
                f"A/V={flash_chirp_result['matched']}/{flash_chirp_result['trials']}"
            )
        render_report_png(
            report_png,
            title="Camera Glass-to-Glass & A/V Lip-Sync Evaluation",
            subtitle="  ·  ".join(subtitle_parts),
            timestamps=timestamps,
            src_norm=src_meta["norm"],
            dst_norm=dst_meta["norm"] if dst_meta is not None else None,
            src_edges=_filter_edges(src_edges, edge_mode),
            dst_edges=_filter_edges(dst_edges, edge_mode) if dst_edges is not None else None,
            audio_filtered=audio_filtered,
            audio_sr=CANONICAL_SR,
            audio_onsets=audio_onsets,
            screen_pair=screen_pair_result,
            flash_chirp=flash_chirp_result,
            truth_screen_ms=truth_screen_ms,
            truth_av_ms=truth_av_ms,
        )
        report["report_png"] = str(report_png)

    return report


def synthesize_self_test_video(
    output_mp4: Path,
    *,
    fps: int = 240,
    width: int = 640,
    height: int = 360,
    duration_s: float = 4.2,
    trial_starts_s: tuple[float, ...] = (0.40, 1.10, 1.80, 2.50, 3.20),
    flash_dur_s: float = 0.22,
    screen_delay_s: float = 0.0375,  # 9 frames @ 240 fps
    audio_offset_s: float = 0.128,   # +128.0 ms audio lag
    sample_rate: int = CANONICAL_SR,
) -> dict[str, Any]:
    """Generate a realistic 240 fps MP4 + 48 kHz AAC audio test clip via ffmpeg."""
    rng = np.random.default_rng(20261225)
    n_frames = round(duration_s * fps)
    n_audio = round(duration_s * sample_rate)

    src_roi = ROI(x=60, y=54, w=220, h=220)
    dst_roi = ROI(x=360, y=54, w=220, h=220)

    # Synthesize 48 kHz mono audio with burst+chirp at exact offsets + light room noise.
    audio = rng.normal(0.0, 0.0056, size=n_audio).astype(np.float64)  # ~-45 dBFS floor
    template = build_sync_template(sample_rate)
    for t_start in trial_starts_s:
        idx0 = round((t_start + audio_offset_s) * sample_rate)
        idx1 = idx0 + template.size
        if 0 <= idx0 and idx1 <= n_audio:
            audio[idx0:idx1] += template * 0.78
    audio = np.clip(audio, -0.98, 0.98).astype("<f4")

    output_mp4.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(suffix=".f32", delete=False) as wav_tmp:
        wav_path = Path(wav_tmp.name)
        wav_tmp.write(audio.tobytes())

    cmd = [
        "ffmpeg",
        "-y",
        "-v",
        "error",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "gray",
        "-s",
        f"{width}x{height}",
        "-r",
        str(fps),
        "-i",
        "-",
        "-f",
        "f32le",
        "-ar",
        str(sample_rate),
        "-ac",
        "1",
        "-i",
        str(wav_path),
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-crf",
        "18",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "aac",
        "-b:a",
        "160k",
        "-movflags",
        "+faststart",
        "-shortest",
        str(output_mp4),
    ]

    try:
        with tempfile.TemporaryFile() as stderr_file:
            proc = subprocess.Popen(
                cmd,
                stdin=subprocess.PIPE,
                stderr=stderr_file,
                start_new_session=True,
            )
            try:
                assert proc.stdin is not None
                src_windows = [
                    (round(ts * fps), round((ts + flash_dur_s) * fps))
                    for ts in trial_starts_s
                ]
                dst_windows = [
                    (
                        round((ts + screen_delay_s) * fps),
                        round((ts + screen_delay_s + flash_dur_s) * fps),
                    )
                    for ts in trial_starts_s
                ]
                for f_idx in range(n_frames):
                    frame = np.full((height, width), 34, dtype=np.int16)

                    src_on = any(a <= f_idx < b for a, b in src_windows)
                    dst_on = any(a <= f_idx < b for a, b in dst_windows)
                    frame[
                        src_roi.y : src_roi.y + src_roi.h,
                        src_roi.x : src_roi.x + src_roi.w,
                    ] = (242 if src_on else 12)
                    frame[
                        dst_roi.y : dst_roi.y + dst_roi.h,
                        dst_roi.x : dst_roi.x + dst_roi.w,
                    ] = (242 if dst_on else 12)

                    # 4-bit binary trial parity strip along bottom edge (mirrors latency-target.html).
                    active_trial = sum(1 for a, _ in src_windows if f_idx >= a)
                    nibble = active_trial & 0x0F
                    strip_y0, strip_y1 = height - 42, height - 12
                    cell_w = (width - 100) // 4
                    for bit_pos in range(4):
                        bit_val = (nibble >> (3 - bit_pos)) & 1
                        cx0 = 40 + bit_pos * (cell_w + 6)
                        frame[strip_y0:strip_y1, cx0 : cx0 + cell_w] = 240 if bit_val else 12

                    noise = rng.normal(0.0, 1.5, size=(height, width))
                    noisy = np.clip(frame + noise, 0, 255).astype(np.uint8)
                    proc.stdin.write(noisy.tobytes())

                proc.stdin.close()
                rc = proc.wait(timeout=60.0)
                stderr_file.seek(0)
                stderr_text = stderr_file.read().decode("utf-8", errors="replace").strip()
                if rc != 0:
                    raise RuntimeError(
                        f"ffmpeg self-test synthesis failed (exit {rc}):\n"
                        f"stderr: {stderr_text or '(empty)'}"
                    )
            except Exception:
                _terminate_proc_group(proc)
                raise
    finally:
        wav_path.unlink(missing_ok=True)

    return {
        "fps": fps,
        "frame_ms": round(1000.0 / fps, 4),
        "trials": len(trial_starts_s),
        "trial_starts_s": list(trial_starts_s),
        "screen_delay_ms": round(screen_delay_s * 1000.0, 3),
        "audio_offset_ms": round(audio_offset_s * 1000.0, 3),
        "src_roi": src_roi.as_dict(),
        "dst_roi": dst_roi.as_dict(),
    }


def run_self_test(out_dir: Path) -> dict[str, Any]:
    out_dir.mkdir(parents=True, exist_ok=True)
    video_path = out_dir / "self_test_video.mp4"
    csv_path = out_dir / "annotations.csv"
    png_path = out_dir / "report.png"
    json_path = out_dir / "report.json"

    logger.info("Synthesizing 240 fps MP4 + 48 kHz AAC test video at {}", video_path)
    truth = synthesize_self_test_video(video_path)

    logger.info("Running screen-pair evaluation (auto-detected ROIs)...")
    screen_report = evaluate_video(
        video_path,
        mode="screen-pair",
        edge_mode="rise",
        emit_csv=csv_path,
    )

    logger.info("Running flash-chirp evaluation (source ROI + GCC-PHAT)...")
    av_report = evaluate_video(
        video_path,
        mode="flash-chirp",
        roi_src=ROI(**truth["src_roi"]),
        edge_mode="rise",
        detector="gcc-phat",
    )

    # Render combined editorial report reusing real ffmpeg decode results.
    unified = evaluate_video(
        video_path,
        mode="both",
        edge_mode="rise",
        detector="gcc-phat",
        report_png=png_path,
        truth_screen_ms=truth["screen_delay_ms"],
        truth_av_ms=truth["audio_offset_ms"],
    )

    sp_stats = screen_report["screen_pair"]
    av_stats = av_report["flash_chirp"]

    if not sp_stats["complete"] or sp_stats["matched"] != truth["trials"]:
        raise AssertionError(
            f"screen-pair matched {sp_stats['matched']}/{truth['trials']} trials"
        )
    if not av_stats["complete"] or av_stats["matched"] != truth["trials"]:
        raise AssertionError(
            f"flash-chirp matched {av_stats['matched']}/{truth['trials']} trials"
        )
    if av_report["audio_onsets_detected"] != truth["trials"]:
        raise AssertionError(
            f"expected {truth['trials']} audio onsets with zero ghosts, "
            f"detected {av_report['audio_onsets_detected']}"
        )

    screen_err_ms = abs(sp_stats["p50_ms"] - truth["screen_delay_ms"])
    av_err_ms = abs(av_stats["p50_ms"] - truth["audio_offset_ms"])
    if screen_err_ms >= 4.5:
        raise AssertionError(
            f"screen-pair p50 error {screen_err_ms:.3f} ms exceeds 4.5 ms "
            f"(measured={sp_stats['p50_ms']} ms, truth={truth['screen_delay_ms']} ms)"
        )
    if av_err_ms >= 2.5:
        raise AssertionError(
            f"flash-chirp p50 error {av_err_ms:.3f} ms exceeds 2.5 ms "
            f"(measured={av_stats['p50_ms']} ms, truth={truth['audio_offset_ms']} ms)"
        )

    # Cross-check emitted CSV against sibling score_camera.py if present.
    score_csv_result: dict[str, Any] | None = None
    score_camera_py = Path(__file__).with_name("score_camera.py")
    if score_camera_py.is_file():
        proc = run_cmd(
            [
                sys.executable,
                str(score_camera_py),
                str(csv_path),
                "--fps",
                str(truth["fps"]),
                "--trials",
                str(truth["trials"]),
            ],
            timeout=15.0,
        )
        score_csv_result = json.loads(proc.stdout)

    payload = {
        "self_test": "PASS",
        "truth": truth,
        "assertions": {
            "screen_p50_error_ms": round(screen_err_ms, 3),
            "screen_error_limit_ms": 4.5,
            "av_p50_error_ms": round(av_err_ms, 3),
            "av_error_limit_ms": 2.5,
        },
        "screen_pair": sp_stats,
        "flash_chirp": av_stats,
        "score_camera_csv_check": score_csv_result,
        "artifacts": {
            "video": str(video_path),
            "csv": str(csv_path),
            "png": str(png_path),
            "json": str(json_path),
        },
        "unified_meta": {
            "camera_fps": unified["camera_fps"],
            "frame_count": unified["frame_count"],
            "roi_src": unified["roi_src"],
            "roi_dst": unified["roi_dst"],
        },
    }
    json_path.write_text(json.dumps(payload, indent=2, allow_nan=False) + "\n", encoding="utf-8")
    return payload


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument(
        "video",
        nargs="?",
        type=Path,
        help="Input .mov/.mp4 high-fps camera recording (omit with --self-test)",
    )
    parser.add_argument(
        "--mode",
        choices=("screen-pair", "flash-chirp", "both", "self-test"),
        default="screen-pair",
        help="Evaluation mode (default: screen-pair)",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run end-to-end synthetic 240 fps MP4 + 48 kHz audio verification",
    )
    parser.add_argument(
        "--out-dir",
        type=Path,
        default=Path("camera-av-eval-out"),
        help="Output directory for --self-test artifacts",
    )
    parser.add_argument("--roi-src", type=parse_roi, help="Source screen ROI: x,y,w,h")
    parser.add_argument("--roi-dst", type=parse_roi, help="Remote screen ROI: x,y,w,h")
    parser.add_argument(
        "--edge-mode",
        choices=("any", "rise", "fall"),
        default="any",
        help="Match rising, falling, or both edge polarities (default: any)",
    )
    parser.add_argument(
        "--detector",
        choices=("gcc-phat", "envelope"),
        default="gcc-phat",
        help="Audio onset detector for flash-chirp mode (default: gcc-phat)",
    )
    parser.add_argument("--min-gap-ms", type=float, default=120.0)
    parser.add_argument("--audio-min-gap-ms", type=float, default=200.0)
    parser.add_argument("--audio-snr", type=float, default=6.0)
    parser.add_argument("--max-latency-ms", type=float, default=500.0)
    parser.add_argument("--max-audio-lead-ms", type=float, default=200.0)
    parser.add_argument("--max-audio-lag-ms", type=float, default=500.0)
    parser.add_argument("--emit-csv", type=Path, help="Write score_camera.py-compatible CSV")
    parser.add_argument("--report-png", type=Path, help="Write editorial PNG visual report")
    parser.add_argument("--report-json", type=Path, help="Write structured JSON report")
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)

    try:
        if args.self_test or args.mode == "self-test":
            payload = run_self_test(args.out_dir)
            print(json.dumps(payload, indent=2, allow_nan=False))
            return 0

        if args.video is None:
            parser.error("Provide a video path, or pass --self-test")

        payload = evaluate_video(
            args.video,
            mode=args.mode,
            roi_src=args.roi_src,
            roi_dst=args.roi_dst,
            edge_mode=args.edge_mode,
            detector=args.detector,
            min_gap_ms=args.min_gap_ms,
            audio_min_gap_ms=args.audio_min_gap_ms,
            audio_snr=args.audio_snr,
            max_latency_ms=args.max_latency_ms,
            max_audio_lead_ms=args.max_audio_lead_ms,
            max_audio_lag_ms=args.max_audio_lag_ms,
            emit_csv=args.emit_csv,
            report_png=args.report_png,
        )
        if args.report_json is not None:
            args.report_json.parent.mkdir(parents=True, exist_ok=True)
            args.report_json.write_text(
                json.dumps(payload, indent=2, allow_nan=False) + "\n", encoding="utf-8"
            )
        print(json.dumps(payload, indent=2, allow_nan=False))
        return 0
    except Exception as exc:
        logger.error("{}", exc)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
