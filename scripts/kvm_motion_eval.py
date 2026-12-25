#!/usr/bin/env -S uv run --no-project --python 3.14 --with numpy --with matplotlib --with loguru
"""KVM cursor smoothness, motion fidelity & bezel edge-switch / focus handoff evaluator.

Modes:
  --self-test                      Compare clean 250 Hz vs degraded 60 Hz bunched trajectories
                                   and 20 simulated edge-switch handoffs, assert separation,
                                   and render PNG + JSON report.
  --analyze-log <events.jsonl>     Analyze a recorded pointer/scroll/edge-switch JSONL trace
                                   and render PNG + JSON report.
  --live-focus-bench               Benchmark live `io-fabric` daemon focus-switch RPC latency
                                   over its Unix socket (restoring original focus in finally).
"""

from __future__ import annotations

import argparse
import json
import math
import os
import socket
import sys
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import matplotlib

matplotlib.use("Agg")
import matplotlib.pyplot as plt
from matplotlib.colors import Normalize
from matplotlib.gridspec import GridSpec
import numpy as np
from loguru import logger

# Canvas dimensions for synthetic / reference trajectories (logical px).
DEFAULT_CANVAS_W = 1920.0
DEFAULT_CANVAS_H = 1080.0

# Coalescing / bunching thresholds (ms).
BUNCH_GAP_MS = 16.0
BUNCH_BURST_MS = 0.5

# IPC safety limit (matches io-fabric-protocol MAX_IPC_LINE_BYTES = 1 MiB).
MAX_IPC_LINE_BYTES = 1024 * 1024

VALID_KINDS = frozenset({"move", "scroll", "edge_switch", "focus_ack"})
SPATIAL_TRAJECTORIES = frozenset({"circle", "lissajous", "sweep"})
ALL_TRAJECTORIES = SPATIAL_TRAJECTORIES | frozenset({"scroll-ramp"})

# Editorial palette (high contrast on white).
COLOR_BG = "#FFFFFF"
COLOR_INK = "#111827"
COLOR_MUTED = "#4B5563"
COLOR_GRID = "#E5E7EB"
COLOR_REF = "#0F766E"       # Deep teal (clean / reference)
COLOR_DEG = "#C2410C"       # Burnt orange (degraded / measured)
COLOR_IDEAL = "#1F2937"     # Charcoal (ideal path)
COLOR_BUNCH = "#DC2626"     # Crimson (coalesced / bunched markers)
COLOR_GUIDE_250 = "#0284C7" # Sky blue (4 ms guide)
COLOR_GUIDE_60 = "#9333EA"  # Muted purple-violet (16.7 ms guide)


@dataclass(frozen=True)
class TrajectoryParams:
    kind: str
    width: float = DEFAULT_CANVAS_W
    height: float = DEFAULT_CANVAS_H

    @property
    def cx(self) -> float:
        return self.width / 2.0

    @property
    def cy(self) -> float:
        return self.height / 2.0

    @property
    def radius(self) -> float:
        return min(self.width, self.height) * 0.30


def eval_ideal_point(u: np.ndarray, params: TrajectoryParams) -> tuple[np.ndarray, np.ndarray]:
    """Evaluate parametric curve coordinates (x, y) for normalized parameter u in [0, 1]."""
    u_arr = np.asarray(u, dtype=np.float64)
    if params.kind == "circle":
        theta = 2.0 * np.pi * u_arr
        x = params.cx + params.radius * np.cos(theta)
        y = params.cy + params.radius * np.sin(theta)
        return x, y
    if params.kind == "lissajous":
        ax = params.width * 0.25
        ay = params.height * 0.28
        theta = 2.0 * np.pi * u_arr
        x = params.cx + ax * np.sin(2.0 * theta)
        y = params.cy + ay * np.sin(3.0 * theta)
        return x, y
    if params.kind == "sweep":
        margin_x = params.width * 0.12
        amp_y = params.height * 0.20
        x = margin_x + (params.width - 2.0 * margin_x) * u_arr
        y = params.cy + amp_y * np.sin(2.0 * np.pi * u_arr)
        return x, y
    raise ValueError(f"Unsupported spatial trajectory: {params.kind!r}")


def sample_ideal_curve(
    trajectory: str,
    n_samples: int = 2000,
    width: float = DEFAULT_CANVAS_W,
    height: float = DEFAULT_CANVAS_H,
) -> tuple[np.ndarray, np.ndarray]:
    """Return dense (x, y) polyline samples for an ideal spatial trajectory."""
    params = TrajectoryParams(kind=trajectory, width=width, height=height)
    u = np.linspace(0.0, 1.0, n_samples, dtype=np.float64)
    return eval_ideal_point(u, params)


def point_to_curve_distance(
    px: np.ndarray,
    py: np.ndarray,
    trajectory: str,
    width: float = DEFAULT_CANVAS_W,
    height: float = DEFAULT_CANVAS_H,
    n_ref_samples: int = 2048,
) -> np.ndarray:
    """Compute perpendicular distance (px) from points (px, py) to the ideal trajectory."""
    x = np.asarray(px, dtype=np.float64)
    y = np.asarray(py, dtype=np.float64)
    if x.size == 0:
        return np.empty(0, dtype=np.float64)

    params = TrajectoryParams(kind=trajectory, width=width, height=height)
    if trajectory == "circle":
        return np.abs(np.hypot(x - params.cx, y - params.cy) - params.radius)

    rx, ry = sample_ideal_curve(trajectory, n_samples=n_ref_samples, width=width, height=height)
    ax = rx[:-1]
    ay = ry[:-1]
    vx = rx[1:] - ax
    vy = ry[1:] - ay
    seg_len_sq = vx * vx + vy * vy
    # Avoid division by zero on degenerate segments.
    safe_len_sq = np.where(seg_len_sq > 1e-12, seg_len_sq, 1.0)

    out = np.empty_like(x)
    # Process in chunks to keep memory bounded even for long logs.
    chunk_size = 512
    for start in range(0, x.size, chunk_size):
        end = min(start + chunk_size, x.size)
        wx = x[start:end, None] - ax[None, :]
        wy = y[start:end, None] - ay[None, :]
        t = (wx * vx[None, :] + wy * vy[None, :]) / safe_len_sq[None, :]
        t = np.clip(t, 0.0, 1.0)
        proj_x = ax[None, :] + t * vx[None, :]
        proj_y = ay[None, :] + t * vy[None, :]
        dist_sq = (x[start:end, None] - proj_x) ** 2 + (y[start:end, None] - proj_y) ** 2
        out[start:end] = np.sqrt(np.min(dist_sq, axis=1))
    return out


def generate_trajectory_events(
    trajectory: str,
    target_hz: float = 250.0,
    duration_s: float = 2.0,
    width: float = DEFAULT_CANVAS_W,
    height: float = DEFAULT_CANVAS_H,
) -> list[dict[str, Any]]:
    """Generate clean, deterministic ideal event stream for a given trajectory."""
    if trajectory not in ALL_TRAJECTORIES:
        raise ValueError(f"Unknown trajectory {trajectory!r}; expected one of {sorted(ALL_TRAJECTORIES)}")
    if target_hz <= 0:
        raise ValueError(f"target_hz must be > 0, got {target_hz}")
    if duration_s <= 0:
        raise ValueError(f"duration_s must be > 0, got {duration_s}")

    n = max(2, int(round(target_hz * duration_s)) + 1)
    dt_ms = 1000.0 / target_hz
    times_ms = np.arange(n, dtype=np.float64) * dt_ms
    u = np.linspace(0.0, 1.0, n, dtype=np.float64)

    events: list[dict[str, Any]] = []
    if trajectory == "scroll-ramp":
        for i in range(n):
            ramp_dy = 1.0 + 9.0 * (1.0 - abs(2.0 * float(u[i]) - 1.0))
            events.append(
                {
                    "t_ms": round(float(times_ms[i]), 4),
                    "kind": "scroll",
                    "x": round(width / 2.0, 3),
                    "y": round(height / 2.0, 3),
                    "dx": 0.0,
                    "dy": round(ramp_dy, 3),
                }
            )
        return events

    params = TrajectoryParams(kind=trajectory, width=width, height=height)
    xs, ys = eval_ideal_point(u, params)
    for i in range(n):
        dx = 0.0 if i == 0 else float(xs[i] - xs[i - 1])
        dy = 0.0 if i == 0 else float(ys[i] - ys[i - 1])
        events.append(
            {
                "t_ms": round(float(times_ms[i]), 4),
                "kind": "move",
                "x": round(float(xs[i]), 3),
                "y": round(float(ys[i]), 3),
                "dx": round(dx, 3),
                "dy": round(dy, 3),
            }
        )
    return events


def generate_scroll_ramp_events(
    tick_hz: float = 60.0,
    duration_s: float = 2.0,
    *,
    degraded: bool = False,
    seed: int = 42,
) -> list[dict[str, Any]]:
    """Generate a clean or degraded (jittery/missed/bunched) scroll-ramp trace."""
    rng = np.random.default_rng(seed)
    base_dt = 1000.0 / tick_hz
    n = max(4, int(round(tick_hz * duration_s)))
    events: list[dict[str, Any]] = []
    t = 0.0
    i = 0
    while i < n:
        u = i / max(1, n - 1)
        ramp_dy = 1.0 + 9.0 * (1.0 - abs(2.0 * u - 1.0))
        events.append(
            {
                "t_ms": round(t, 4),
                "kind": "scroll",
                "x": 960.0,
                "y": 540.0,
                "dx": 0.0,
                "dy": round(ramp_dy, 3),
            }
        )
        i += 1
        if i >= n:
            break
        if not degraded:
            t += base_dt
        else:
            roll = rng.random()
            if roll < 0.14:
                # Dropped tick(s) -> gap of 2x-3x base interval
                t += base_dt * float(rng.uniform(2.0, 3.2))
            elif roll < 0.30:
                # Bunched tick -> arrives very close to prior tick
                t += float(rng.uniform(0.15, 0.45))
            else:
                t += max(0.8, base_dt + float(rng.normal(0.0, base_dt * 0.28)))
    return events


def generate_degraded_move_events(
    trajectory: str,
    target_hz: float = 60.0,
    duration_s: float = 2.0,
    *,
    seed: int = 42,
    width: float = DEFAULT_CANVAS_W,
    height: float = DEFAULT_CANVAS_H,
) -> list[dict[str, Any]]:
    """Generate a synthetic degraded ~60 Hz bunched & jittery pointer trajectory."""
    if trajectory not in SPATIAL_TRAJECTORIES:
        raise ValueError(f"Expected spatial trajectory, got {trajectory!r}")
    rng = np.random.default_rng(seed)
    params = TrajectoryParams(kind=trajectory, width=width, height=height)
    duration_ms = duration_s * 1000.0
    nominal_dt = 1000.0 / target_hz

    times: list[float] = [0.0]
    t = 0.0
    step = 0
    while t < duration_ms:
        # Inject deterministic periodic OS/transport stalls followed by coalesced bursts.
        if step > 0 and step % 6 == 0:
            stall = float(rng.uniform(22.0, 38.0))
            t += stall
            if t > duration_ms:
                break
            times.append(t)
            burst_len = int(rng.integers(2, 4))
            for _ in range(burst_len):
                t += float(rng.uniform(0.08, 0.38))
                if t > duration_ms:
                    break
                times.append(t)
        else:
            jitter_dt = max(1.0, nominal_dt + float(rng.normal(0.0, 3.2)))
            t += jitter_dt
            if t > duration_ms:
                break
            times.append(t)
        step += 1

    t_arr = np.asarray(times, dtype=np.float64)
    u = np.clip(t_arr / max(duration_ms, 1.0), 0.0, 1.0)
    xs, ys = eval_ideal_point(u, params)

    # Spatial jitter + occasional tracking overshoot spikes.
    noise_x = rng.normal(0.0, 7.5, size=t_arr.size)
    noise_y = rng.normal(0.0, 7.5, size=t_arr.size)
    spike_mask = rng.random(t_arr.size) < 0.08
    noise_x[spike_mask] += rng.normal(0.0, 18.0, size=int(np.sum(spike_mask)))
    noise_y[spike_mask] += rng.normal(0.0, 18.0, size=int(np.sum(spike_mask)))
    xs_noisy = xs + noise_x
    ys_noisy = ys + noise_y

    events: list[dict[str, Any]] = []
    for i in range(t_arr.size):
        dx = 0.0 if i == 0 else float(xs_noisy[i] - xs_noisy[i - 1])
        dy = 0.0 if i == 0 else float(ys_noisy[i] - ys_noisy[i - 1])
        events.append(
            {
                "t_ms": round(float(t_arr[i]), 4),
                "kind": "move",
                "x": round(float(xs_noisy[i]), 3),
                "y": round(float(ys_noisy[i]), 3),
                "dx": round(dx, 3),
                "dy": round(dy, 3),
            }
        )
    return events


def generate_edge_switch_events(
    trials: int = 20,
    *,
    degraded: bool = False,
    seed: int = 42,
    start_ms: float = 0.0,
) -> list[dict[str, Any]]:
    """Generate synthetic bezel edge_switch -> focus_ack event pairs."""
    rng = np.random.default_rng(seed)
    events: list[dict[str, Any]] = []
    t = start_ms
    for trial in range(trials):
        events.append(
            {
                "t_ms": round(t, 4),
                "kind": "edge_switch",
                "x": 1919.0 if trial % 2 == 0 else 0.0,
                "y": 540.0,
                "dx": 4.0 if trial % 2 == 0 else -4.0,
                "dy": 0.0,
                "trial": trial,
            }
        )
        if not degraded:
            latency = float(rng.uniform(1.6, 4.4))
            if trial == trials - 1:
                latency = float(rng.uniform(4.8, 6.2))
        else:
            latency = float(rng.uniform(11.0, 24.0))
            if trial in {trials // 3, trials - 1}:
                latency = float(rng.uniform(32.0, 48.0))
        events.append(
            {
                "t_ms": round(t + latency, 4),
                "kind": "focus_ack",
                "x": 1.0 if trial % 2 == 0 else 1918.0,
                "y": 540.0,
                "dx": 0.0,
                "dy": 0.0,
                "trial": trial,
            }
        )
        t += 120.0
    return events


def load_events_jsonl(path: Path) -> list[dict[str, Any]]:
    """Load and validate a JSONL event log strictly."""
    if not path.is_file():
        raise FileNotFoundError(f"Event log not found: {path}")
    events: list[dict[str, Any]] = []
    with path.open("r", encoding="utf-8") as fh:
        for line_no, raw in enumerate(fh, start=1):
            line = raw.strip()
            if not line:
                continue
            try:
                obj = json.loads(line)
            except json.JSONDecodeError as exc:
                raise ValueError(f"{path}:{line_no}: invalid JSON: {exc}") from exc
            if not isinstance(obj, dict):
                raise ValueError(f"{path}:{line_no}: expected JSON object, got {type(obj).__name__}")
            if "t_ms" not in obj or "kind" not in obj:
                raise ValueError(f"{path}:{line_no}: missing required 't_ms' or 'kind' field")
            kind = obj["kind"]
            if kind not in VALID_KINDS:
                raise ValueError(
                    f"{path}:{line_no}: invalid kind {kind!r}; expected one of {sorted(VALID_KINDS)}"
                )
            t_ms = obj["t_ms"]
            if not isinstance(t_ms, (int, float)) or not math.isfinite(float(t_ms)):
                raise ValueError(f"{path}:{line_no}: 't_ms' must be a finite number, got {t_ms!r}")
            events.append(obj)
    return events


def _summarize_values(values: np.ndarray) -> dict[str, float] | None:
    if values.size == 0:
        return None
    mean = float(np.mean(values))
    std = float(np.std(values, ddof=0))
    return {
        "min": round(float(np.min(values)), 4),
        "p50": round(float(np.percentile(values, 50)), 4),
        "p95": round(float(np.percentile(values, 95)), 4),
        "p99": round(float(np.percentile(values, 99)), 4),
        "max": round(float(np.max(values)), 4),
        "mean": round(mean, 4),
        "std": round(std, 4),
        "cv": round(std / mean, 4) if abs(mean) > 1e-12 else 0.0,
    }


def compute_bunching_metrics(
    intervals_ms: np.ndarray,
    gap_threshold_ms: float = BUNCH_GAP_MS,
    burst_threshold_ms: float = BUNCH_BURST_MS,
) -> dict[str, Any]:
    """Compute coalescing/bunching ratio: events arriving < 0.5 ms apart after a > 16 ms gap."""
    total_intervals = int(intervals_ms.size)
    if total_intervals == 0:
        return {
            "gap_threshold_ms": gap_threshold_ms,
            "burst_threshold_ms": burst_threshold_ms,
            "gap_count_over_16ms": 0,
            "short_interval_count_under_0_5ms": 0,
            "bunched_event_count": 0,
            "strict_immediate_bunch_count": 0,
            "bunching_ratio": 0.0,
            "strict_immediate_bunching_ratio": 0.0,
            "bunched_indices": [],
        }

    gap_count = int(np.sum(intervals_ms > gap_threshold_ms))
    short_count = int(np.sum(intervals_ms < burst_threshold_ms))

    after_gap = False
    bunched_indices: list[int] = []
    strict_immediate = 0
    for i, dt in enumerate(intervals_ms):
        if dt > gap_threshold_ms:
            after_gap = True
            continue
        if dt < burst_threshold_ms:
            if after_gap:
                bunched_indices.append(i)
            if i > 0 and intervals_ms[i - 1] > gap_threshold_ms:
                strict_immediate += 1
        else:
            after_gap = False

    # Denominator is total inter-event arrivals (intervals_ms.size).
    return {
        "gap_threshold_ms": gap_threshold_ms,
        "burst_threshold_ms": burst_threshold_ms,
        "gap_count_over_16ms": gap_count,
        "short_interval_count_under_0_5ms": short_count,
        "bunched_event_count": len(bunched_indices),
        "strict_immediate_bunch_count": strict_immediate,
        "bunching_ratio": round(len(bunched_indices) / total_intervals, 5),
        "strict_immediate_bunching_ratio": round(strict_immediate / total_intervals, 5),
        "bunched_indices": bunched_indices,
    }


def analyze_scroll_events(
    scroll_events: list[dict[str, Any]],
    expected_interval_ms: float | None = None,
) -> dict[str, Any]:
    """Analyze scroll-wheel regularity: interval CV, missed ticks, and bunched ticks."""
    if not scroll_events:
        return {
            "count": 0,
            "duration_ms": 0.0,
            "effective_hz": None,
            "expected_interval_ms": expected_interval_ms,
            "interval_ms": None,
            "interval_cv": None,
            "missed_tick_count": 0,
            "bunched_tick_count": 0,
        }

    times = np.asarray([float(e["t_ms"]) for e in scroll_events], dtype=np.float64)
    duration_ms = float(times[-1] - times[0]) if times.size >= 2 else 0.0
    if times.size < 2:
        return {
            "count": int(times.size),
            "duration_ms": round(duration_ms, 4),
            "effective_hz": None,
            "expected_interval_ms": expected_interval_ms,
            "interval_ms": None,
            "interval_cv": None,
            "missed_tick_count": 0,
            "bunched_tick_count": 0,
        }

    dts = np.diff(times)
    positive_dts = dts[dts >= 0.0]
    summary = _summarize_values(positive_dts)
    effective_hz = ((times.size - 1) / (duration_ms / 1000.0)) if duration_ms > 0 else None

    if expected_interval_ms is None:
        exp_dt = float(np.median(positive_dts)) if positive_dts.size > 0 else 0.0
    else:
        exp_dt = float(expected_interval_ms)

    missed_ticks = 0
    bunched_ticks = 0
    if exp_dt > 0:
        for dt in positive_dts:
            if dt > 1.5 * exp_dt:
                missed_ticks += max(1, int(round(dt / exp_dt)) - 1)
            elif dt < 0.5 * exp_dt:
                bunched_ticks += 1

    return {
        "count": int(times.size),
        "duration_ms": round(duration_ms, 4),
        "effective_hz": round(effective_hz, 3) if effective_hz is not None else None,
        "expected_interval_ms": round(exp_dt, 4) if exp_dt > 0 else None,
        "interval_ms": summary,
        "interval_cv": summary["cv"] if summary is not None else None,
        "missed_tick_count": int(missed_ticks),
        "bunched_tick_count": int(bunched_ticks),
    }


def analyze_edge_switches(events: list[dict[str, Any]]) -> dict[str, Any]:
    """Compute bezel edge_switch -> focus_ack (or fallback first remote event) latencies."""
    latencies: list[float] = []
    unmatched = 0
    fallback_count = 0
    pending_switch_t: float | None = None

    for ev in events:
        kind = ev["kind"]
        t = float(ev["t_ms"])
        if kind == "edge_switch":
            if pending_switch_t is not None:
                unmatched += 1
            pending_switch_t = t
        elif kind == "focus_ack" and pending_switch_t is not None:
            dt = t - pending_switch_t
            if dt >= 0.0:
                latencies.append(dt)
                pending_switch_t = None
            else:
                logger.warning("Ignoring negative edge_switch -> focus_ack delta: {:.3f} ms", dt)
        elif kind in {"move", "scroll"} and pending_switch_t is not None and ev.get("remote") is True:
            dt = t - pending_switch_t
            if dt >= 0.0:
                latencies.append(dt)
                fallback_count += 1
                pending_switch_t = None

    if pending_switch_t is not None:
        unmatched += 1

    arr = np.asarray(latencies, dtype=np.float64)
    return {
        "trial_count": len(latencies),
        "unmatched_switches": unmatched,
        "fallback_first_remote_event_count": fallback_count,
        "latency_ms": _summarize_values(arr),
        "raw_latencies_ms": [round(float(v), 4) for v in latencies],
    }


def analyze_events(
    events: list[dict[str, Any]],
    *,
    trajectory: str | None = None,
    expected_scroll_interval_ms: float | None = None,
    canvas_width: float = DEFAULT_CANVAS_W,
    canvas_height: float = DEFAULT_CANVAS_H,
) -> dict[str, Any]:
    """Analyze move, scroll, and edge_switch/focus_ack events."""
    move_events = [e for e in events if e["kind"] == "move"]
    scroll_events = [e for e in events if e["kind"] == "scroll"]

    move_times = np.asarray([float(e["t_ms"]) for e in move_events], dtype=np.float64)
    move_dts = np.diff(move_times) if move_times.size >= 2 else np.empty(0, dtype=np.float64)
    negative_intervals = int(np.sum(move_dts < 0.0))
    nonneg_dts = move_dts[move_dts >= 0.0]

    duration_ms = float(move_times[-1] - move_times[0]) if move_times.size >= 2 else 0.0
    effective_hz = ((move_times.size - 1) / (duration_ms / 1000.0)) if duration_ms > 0 else None

    bunching = compute_bunching_metrics(nonneg_dts)
    interval_summary = _summarize_values(nonneg_dts)

    path_metrics: dict[str, Any] | None = None
    path_errors: np.ndarray = np.empty(0, dtype=np.float64)
    if trajectory in SPATIAL_TRAJECTORIES and move_events:
        if any("x" not in e or "y" not in e for e in move_events):
            raise ValueError(f"Spatial trajectory analysis ({trajectory}) requires 'x' and 'y' on move events")
        xs = np.asarray([float(e["x"]) for e in move_events], dtype=np.float64)
        ys = np.asarray([float(e["y"]) for e in move_events], dtype=np.float64)
        path_errors = point_to_curve_distance(
            xs, ys, trajectory, width=canvas_width, height=canvas_height
        )
        path_metrics = {
            "trajectory": trajectory,
            "canvas_width": canvas_width,
            "canvas_height": canvas_height,
            "rms_px": round(float(np.sqrt(np.mean(path_errors ** 2))), 4),
            "mean_px": round(float(np.mean(path_errors)), 4),
            "p95_px": round(float(np.percentile(path_errors, 95)), 4),
            "max_px": round(float(np.max(path_errors)), 4),
        }

    scroll_metrics = analyze_scroll_events(
        scroll_events, expected_interval_ms=expected_scroll_interval_ms
    )
    edge_metrics = analyze_edge_switches(events)

    return {
        "total_event_count": len(events),
        "move": {
            "count": len(move_events),
            "duration_ms": round(duration_ms, 4),
            "effective_hz": round(effective_hz, 3) if effective_hz is not None else None,
            "negative_intervals": negative_intervals,
            "interval_ms": interval_summary,
            "bunching": bunching,
            "path_error": path_metrics,
        },
        "scroll": scroll_metrics,
        "edge_switch": edge_metrics,
    }


# ---------------------------------------------------------------------------
# Live `io-fabric` daemon Unix-socket IPC client & focus-switch benchmark
# ---------------------------------------------------------------------------


def candidate_socket_paths(explicit: Path | None = None) -> list[Path]:
    """Return candidate `io-fabric.sock` paths matching io-fabric-client resolution order."""
    if explicit is not None:
        return [explicit]
    candidates: list[Path] = []
    env_sock = os.environ.get("IO_FABRIC_SOCKET", "").strip()
    if env_sock:
        candidates.append(Path(env_sock))
    xdg_runtime = os.environ.get("XDG_RUNTIME_DIR", "").strip()
    if xdg_runtime:
        candidates.append(Path(xdg_runtime) / "io-fabric" / "io-fabric.sock")
    home = os.environ.get("HOME", "").strip()
    if home:
        candidates.append(Path(home) / ".cache" / "io-fabric" / "io-fabric.sock")
    return candidates


def resolve_socket_path(explicit: Path | None = None) -> Path:
    """Resolve an existing `io-fabric.sock` path or raise FileNotFoundError."""
    candidates = candidate_socket_paths(explicit)
    for path in candidates:
        if path.exists():
            return path
    searched = ", ".join(str(p) for p in candidates) if candidates else "<none>"
    raise FileNotFoundError(
        f"No running io-fabric daemon socket found. Checked: {searched}. "
        "Start `io-fabric daemon` or pass --socket PATH."
    )


def ipc_call(socket_path: Path, request: dict[str, Any], timeout_s: float = 5.0) -> dict[str, Any]:
    """Send one newline-delimited JSON RPC to io-fabric daemon and validate response."""
    payload = (json.dumps(request, separators=(",", ":")) + "\n").encode("utf-8")
    if len(payload) > MAX_IPC_LINE_BYTES:
        raise ValueError(f"IPC request exceeds MAX_IPC_LINE_BYTES ({MAX_IPC_LINE_BYTES})")

    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
        sock.settimeout(timeout_s)
        sock.connect(str(socket_path))
        sock.sendall(payload)

        chunks: list[bytes] = []
        total = 0
        while True:
            chunk = sock.recv(4096)
            if not chunk:
                break
            nl_idx = chunk.find(b"\n")
            if nl_idx != -1:
                piece = chunk[:nl_idx]
                total += len(piece)
                if total > MAX_IPC_LINE_BYTES:
                    raise RuntimeError(f"IPC response exceeded {MAX_IPC_LINE_BYTES} bytes")
                chunks.append(piece)
                break
            total += len(chunk)
            if total > MAX_IPC_LINE_BYTES:
                raise RuntimeError(f"IPC response exceeded {MAX_IPC_LINE_BYTES} bytes")
            chunks.append(chunk)

    raw_line = b"".join(chunks).decode("utf-8", errors="replace").strip()
    if not raw_line:
        raise RuntimeError(f"Empty IPC response from {socket_path} for op={request.get('op')!r}")
    try:
        response = json.loads(raw_line)
    except json.JSONDecodeError as exc:
        raise RuntimeError(f"Malformed IPC JSON response from {socket_path}: {exc}") from exc
    if not isinstance(response, dict) or "result" not in response:
        raise RuntimeError(f"Unexpected IPC response schema from {socket_path}: {response!r}")
    if response["result"] == "error":
        code = response.get("code", "unknown")
        message = response.get("message", "")
        raise RuntimeError(f"io-fabric IPC error ({code}): {message}")
    return response


def _connected_peer_ids(status: dict[str, Any]) -> list[str]:
    out: list[str] = []
    for peer in status.get("peers", []):
        state = peer.get("state")
        if isinstance(state, dict) and state.get("status") == "connected":
            pid = peer.get("peer_id")
            if isinstance(pid, str) and pid:
                out.append(pid)
    return out


def run_live_focus_bench(
    *,
    trials: int = 20,
    socket_path: Path | None = None,
    timeout_s: float = 5.0,
) -> dict[str, Any]:
    """Measure live io-fabric focus_peer RPC latency while always restoring original focus."""
    if trials < 1:
        raise ValueError(f"trials must be >= 1, got {trials}")

    sock = resolve_socket_path(socket_path)
    status_resp = ipc_call(sock, {"op": "status"}, timeout_s=timeout_s)
    status = status_resp.get("status")
    if not isinstance(status, dict):
        raise RuntimeError(f"Unexpected status payload from {sock}: {status_resp!r}")

    original_peer = str(status["focused_peer"])
    local_peer = str(status["local_manifest"]["peer_id"])
    connected = _connected_peer_ids(status)
    all_nodes = [local_peer] + [p for p in connected if p != local_peer]
    remote_targets = [p for p in all_nodes if p != original_peer]

    if remote_targets:
        target_peer = remote_targets[0]
        mode = "remote_toggle"
        logger.info(
            "Benchmarking {} focus-switch round trips between '{}' and '{}' via {}",
            trials,
            original_peer,
            target_peer,
            sock,
        )
    else:
        target_peer = original_peer
        mode = "local_only_no_remote_peer"
        logger.warning(
            "No connected remote peer on {} (focused='{}'); running {} idempotent local "
            "focus_peer RPC trials (does NOT measure cross-machine handoff).",
            sock,
            original_peer,
            trials,
        )

    switch_latencies_ms: list[float] = []
    round_trip_ms: list[float] = []
    restore_ok = False
    restore_error: str | None = None
    final_focused_peer: str | None = None

    try:
        for i in range(trials):
            t0 = time.perf_counter_ns()
            ipc_call(sock, {"op": "focus_peer", "peer_id": target_peer}, timeout_s=timeout_s)
            t1 = time.perf_counter_ns()
            ipc_call(sock, {"op": "focus_peer", "peer_id": original_peer}, timeout_s=timeout_s)
            t2 = time.perf_counter_ns()

            fwd_ms = (t1 - t0) / 1_000_000.0
            back_ms = (t2 - t1) / 1_000_000.0
            switch_latencies_ms.append(fwd_ms)
            switch_latencies_ms.append(back_ms)
            round_trip_ms.append(fwd_ms + back_ms)
            logger.debug(
                "Trial {}/{}: ->{} {:.3f} ms, ->{} {:.3f} ms (rt {:.3f} ms)",
                i + 1,
                trials,
                target_peer,
                fwd_ms,
                original_peer,
                back_ms,
                fwd_ms + back_ms,
            )
    finally:
        # Always restore the original focused_peer so we never alter the user's active focus.
        try:
            ipc_call(sock, {"op": "focus_peer", "peer_id": original_peer}, timeout_s=timeout_s)
            verify_resp = ipc_call(sock, {"op": "status"}, timeout_s=timeout_s)
            final_focused_peer = str(verify_resp["status"]["focused_peer"])
            restore_ok = final_focused_peer == original_peer
            if not restore_ok:
                restore_error = (
                    f"expected restored focused_peer={original_peer!r}, got {final_focused_peer!r}"
                )
                logger.error("Focus restore mismatch: {}", restore_error)
        except Exception as exc:
            restore_error = str(exc)
            logger.error("Failed to restore original focus '{}': {}", original_peer, exc)

    switch_arr = np.asarray(switch_latencies_ms, dtype=np.float64)
    rt_arr = np.asarray(round_trip_ms, dtype=np.float64)
    return {
        "socket_path": str(sock),
        "bench_mode": mode,
        "local_peer": local_peer,
        "original_focused_peer": original_peer,
        "target_peer": target_peer,
        "connected_peers": connected,
        "trials": trials,
        "rpc_calls_measured": len(switch_latencies_ms),
        "restore_ok": restore_ok,
        "final_focused_peer": final_focused_peer,
        "restore_error": restore_error,
        "single_switch_latency_ms": _summarize_values(switch_arr),
        "round_trip_latency_ms": _summarize_values(rt_arr),
        "raw_single_switch_ms": [round(float(v), 4) for v in switch_latencies_ms],
        "raw_round_trip_ms": [round(float(v), 4) for v in round_trip_ms],
    }


# ---------------------------------------------------------------------------
# Crisp editorial 3-panel visual report renderer
# ---------------------------------------------------------------------------


def _style_axis(ax: plt.Axes) -> None:
    ax.set_facecolor(COLOR_BG)
    ax.grid(True, color=COLOR_GRID, linewidth=0.8, zorder=0)
    ax.spines["top"].set_visible(False)
    ax.spines["right"].set_visible(False)
    ax.spines["left"].set_color("#9CA3AF")
    ax.spines["bottom"].set_color("#9CA3AF")
    ax.tick_params(colors=COLOR_MUTED, labelsize=8.5)
    ax.set_axisbelow(True)


def _add_latency_bars(
    ax: plt.Axes,
    series: list[tuple[str, dict[str, float] | None, str]],
    *,
    ylabel: str = "Latency (ms)",
) -> None:
    """Render grouped or single p50/p95/p99/max latency bars with non-overlapping value labels."""
    keys = ["p50", "p95", "p99", "max"]
    labels = ["p50", "p95", "p99", "max"]
    valid = [(name, stats, color) for name, stats, color in series if stats is not None]
    if not valid:
        ax.text(
            0.5,
            0.5,
            "No edge-switch / focus handoff\ntrials recorded",
            ha="center",
            va="center",
            transform=ax.transAxes,
            fontsize=9.5,
            color=COLOR_MUTED,
        )
        ax.set_xticks([])
        ax.set_yticks([])
        ax.set_ylabel(ylabel, fontsize=9, color=COLOR_INK)
        return

    x = np.arange(len(keys), dtype=np.float64)
    n = len(valid)
    width = 0.68 / n
    max_val = 0.0
    for idx, (name, stats, color) in enumerate(valid):
        vals = [float(stats[k]) for k in keys]
        max_val = max(max_val, max(vals))
        offset = (idx - (n - 1) / 2.0) * width
        bars = ax.bar(
            x + offset,
            vals,
            width=width * 0.90,
            color=color,
            label=name,
            edgecolor="none",
            zorder=3,
        )
        for bar, v in zip(bars, vals):
            fmt = f"{v:.2f}" if max_val < 5.0 else f"{v:.1f}"
            ax.annotate(
                fmt,
                xy=(bar.get_x() + bar.get_width() / 2.0, v),
                xytext=(0, 3),
                textcoords="offset points",
                ha="center",
                va="bottom",
                fontsize=7.8,
                color=COLOR_INK,
                fontweight="normal",
            )

    ax.set_xticks(x)
    ax.set_xticklabels(labels, fontsize=9, color=COLOR_INK)
    ax.set_ylabel(ylabel, fontsize=9, color=COLOR_INK)
    ax.set_ylim(0.0, max(max_val * 1.24, 1.0))
    if n > 1:
        ax.legend(
            loc="upper left",
            frameon=True,
            facecolor=COLOR_BG,
            edgecolor=COLOR_GRID,
            fontsize=8.0,
        )


def render_self_test_report(
    out_png: Path,
    *,
    trajectory: str,
    clean_events: list[dict[str, Any]],
    clean_metrics: dict[str, Any],
    degraded_events: list[dict[str, Any]],
    degraded_metrics: dict[str, Any],
) -> None:
    """Render 3-panel comparison PNG for --self-test."""
    fig = plt.figure(figsize=(16.8, 5.9), dpi=160, facecolor=COLOR_BG)
    gs = GridSpec(1, 3, width_ratios=[1.12, 1.25, 0.92], wspace=0.30)

    # Panel 1: Ideal vs degraded (x, y) trajectory with point-error colour coding
    ax1 = fig.add_subplot(gs[0])
    _style_axis(ax1)
    if trajectory in SPATIAL_TRAJECTORIES:
        ix, iy = sample_ideal_curve(trajectory, n_samples=1000)
        ax1.plot(ix, iy, color=COLOR_IDEAL, linewidth=1.6, linestyle="--", label="Ideal path", zorder=2)

        deg_moves = [e for e in degraded_events if e["kind"] == "move"]
        dx = np.asarray([float(e["x"]) for e in deg_moves], dtype=np.float64)
        dy = np.asarray([float(e["y"]) for e in deg_moves], dtype=np.float64)
        errs = point_to_curve_distance(dx, dy, trajectory)
        vmax = max(float(np.max(errs)), 5.0)
        norm = Normalize(vmin=0.0, vmax=vmax)
        cmap = plt.get_cmap("plasma_r")
        sc = ax1.scatter(
            dx,
            dy,
            c=errs,
            cmap=cmap,
            norm=norm,
            s=26,
            alpha=0.90,
            edgecolors="none",
            label="Degraded 60 Hz",
            zorder=3,
        )
        cbar = fig.colorbar(sc, ax=ax1, fraction=0.046, pad=0.03)
        cbar.set_label("Perp. Error (px)", fontsize=8.5, color=COLOR_INK)
        cbar.ax.tick_params(labelsize=7.8, colors=COLOR_MUTED)
        cbar.outline.set_edgecolor("#D1D5DB")

        ax1.set_aspect("equal", adjustable="datalim")
        ax1.invert_yaxis()
        ax1.set_xlabel("X Position (px)", fontsize=9, color=COLOR_INK)
        ax1.set_ylabel("Y Position (px, top-down)", fontsize=9, color=COLOR_INK)
        deg_rms = degraded_metrics["move"]["path_error"]["rms_px"]
        clean_rms = clean_metrics["move"]["path_error"]["rms_px"]
        ax1.set_title(
            f"1. Spatial Tracking ({trajectory})\nClean RMS {clean_rms:.2f} px · Degraded RMS {deg_rms:.1f} px",
            fontsize=10.2,
            fontweight="bold",
            color=COLOR_INK,
            pad=10,
            loc="left",
        )
        ax1.legend(
            loc="upper center",
            bbox_to_anchor=(0.5, -0.15),
            ncol=2,
            frameon=False,
            fontsize=8.0,
        )

    # Panel 2: Inter-event interval time series with 4 ms / 16.7 ms guides + bunching markers
    ax2 = fig.add_subplot(gs[1])
    _style_axis(ax2)
    clean_m = [e for e in clean_events if e["kind"] == "move"]
    deg_m = [e for e in degraded_events if e["kind"] == "move"]
    ct = np.asarray([float(e["t_ms"]) for e in clean_m], dtype=np.float64)
    dt_clean = np.diff(ct)
    dt_t_clean = ct[1:] / 1000.0

    dt_arr_deg = np.asarray([float(e["t_ms"]) for e in deg_m], dtype=np.float64)
    dt_deg = np.diff(dt_arr_deg)
    dt_t_deg = dt_arr_deg[1:] / 1000.0

    ax2.plot(dt_t_clean, dt_clean, color=COLOR_REF, linewidth=1.3, alpha=0.92, label="Clean 250 Hz", zorder=3)
    ax2.plot(dt_t_deg, dt_deg, color=COLOR_DEG, linewidth=1.1, alpha=0.85, label="Degraded 60 Hz", zorder=2)

    bunched_idx = degraded_metrics["move"]["bunching"]["bunched_indices"]
    if bunched_idx:
        bi = np.asarray(bunched_idx, dtype=np.int64)
        ax2.scatter(
            dt_t_deg[bi],
            dt_deg[bi],
            color=COLOR_BUNCH,
            marker="v",
            s=34,
            zorder=4,
            label=f"Bunched <0.5 ms after >16 ms ({len(bi)})",
        )

    ax2.axhline(4.0, color=COLOR_GUIDE_250, linestyle="--", linewidth=1.0, zorder=1)
    ax2.axhline(16.67, color=COLOR_GUIDE_60, linestyle="--", linewidth=1.0, zorder=1)
    max_t = max(float(dt_t_clean[-1]), float(dt_t_deg[-1]))
    ax2.set_xlim(0.0, max_t * 1.18)
    y_top = max(float(np.max(dt_deg)), 22.0) * 1.14
    ax2.set_ylim(-1.0, y_top)
    guide_bbox = {"facecolor": COLOR_BG, "edgecolor": "none", "pad": 1.4}
    ax2.text(max_t * 1.015, 4.0, "4.0 ms\n250 Hz", fontsize=7.1, color=COLOR_GUIDE_250, va="center", bbox=guide_bbox)
    ax2.text(max_t * 1.015, 16.67, "16.7 ms\n60 Hz", fontsize=7.1, color=COLOR_GUIDE_60, va="center", bbox=guide_bbox)

    ax2.set_xlabel("Elapsed Time (s)", fontsize=9, color=COLOR_INK)
    ax2.set_ylabel("Inter-event Interval Δt (ms)", fontsize=9, color=COLOR_INK)
    deg_hz = degraded_metrics["move"]["effective_hz"]
    deg_br = degraded_metrics["move"]["bunching"]["bunching_ratio"] * 100.0
    ax2.set_title(
        f"2. Polling Cadence & Coalescing\nDegraded {deg_hz:.1f} Hz · Bunching {deg_br:.1f}%",
        fontsize=10.2,
        fontweight="bold",
        color=COLOR_INK,
        pad=10,
        loc="left",
    )
    ax2.legend(
        loc="upper center",
        bbox_to_anchor=(0.48, -0.15),
        ncol=2,
        frameon=False,
        fontsize=7.8,
    )

    # Panel 3: Edge-switch / focus handoff latency bars
    ax3 = fig.add_subplot(gs[2])
    _style_axis(ax3)
    _add_latency_bars(
        ax3,
        [
            ("Clean (n=20)", clean_metrics["edge_switch"]["latency_ms"], COLOR_REF),
            ("Degraded (n=20)", degraded_metrics["edge_switch"]["latency_ms"], COLOR_DEG),
        ],
        ylabel="Handoff Latency (ms)",
    )
    ax3.set_title(
        "3. Bezel Edge-Switch Handoff\nSimulated edge_switch → focus_ack",
        fontsize=10.2,
        fontweight="bold",
        color=COLOR_INK,
        pad=10,
        loc="left",
    )

    clean_hz = clean_metrics["move"]["effective_hz"]
    clean_p95 = clean_metrics["move"]["interval_ms"]["p95"]
    deg_p95 = degraded_metrics["move"]["interval_ms"]["p95"]
    fig.suptitle(
        "KVM Cursor Motion Fidelity & Edge-Switch Self-Test",
        fontsize=13.5,
        fontweight="bold",
        color=COLOR_INK,
        x=0.045,
        y=0.96,
        ha="left",
    )
    fig.text(
        0.045,
        0.905,
        f"Synthetic reference ({clean_hz:.0f} Hz, p95 Δt {clean_p95:.2f} ms) vs degraded stream "
        f"({deg_hz:.1f} Hz, p95 Δt {deg_p95:.1f} ms) · Scroll CV clean "
        f"{clean_metrics['scroll']['interval_cv']:.3f} vs degraded {degraded_metrics['scroll']['interval_cv']:.3f}",
        fontsize=9.1,
        color=COLOR_MUTED,
        ha="left",
    )
    fig.subplots_adjust(left=0.055, right=0.975, top=0.77, bottom=0.22)
    out_png.parent.mkdir(parents=True, exist_ok=True)
    fig.savefig(out_png, dpi=160, facecolor=COLOR_BG)
    plt.close(fig)


def render_log_report(
    out_png: Path,
    *,
    source_name: str,
    events: list[dict[str, Any]],
    metrics: dict[str, Any],
    trajectory: str | None,
) -> None:
    """Render 3-panel PNG report for --analyze-log."""
    fig = plt.figure(figsize=(16.5, 5.8), dpi=160, facecolor=COLOR_BG)
    gs = GridSpec(1, 3, width_ratios=[1.12, 1.25, 0.90], wspace=0.30)

    move_events = [e for e in events if e["kind"] == "move"]
    ax1 = fig.add_subplot(gs[0])
    _style_axis(ax1)
    if move_events and all("x" in e and "y" in e for e in move_events):
        xs = np.asarray([float(e["x"]) for e in move_events], dtype=np.float64)
        ys = np.asarray([float(e["y"]) for e in move_events], dtype=np.float64)
        if trajectory in SPATIAL_TRAJECTORIES:
            ix, iy = sample_ideal_curve(trajectory, n_samples=1000)
            ax1.plot(ix, iy, color=COLOR_IDEAL, linewidth=1.5, linestyle="--", label="Ideal path", zorder=2)
            errs = point_to_curve_distance(xs, ys, trajectory)
            vmax = max(float(np.max(errs)), 1.0)
            sc = ax1.scatter(xs, ys, c=errs, cmap="plasma_r", norm=Normalize(0.0, vmax), s=22, alpha=0.9, zorder=3)
            cbar = fig.colorbar(sc, ax=ax1, fraction=0.046, pad=0.03)
            cbar.set_label("Perp. Error (px)", fontsize=8.5, color=COLOR_INK)
            cbar.outline.set_edgecolor("#D1D5DB")
            rms = metrics["move"]["path_error"]["rms_px"]
            p1_title = f"1. Recorded Path ({trajectory})\nRMS error {rms:.2f} px"
        else:
            ax1.plot(xs, ys, color=COLOR_REF, linewidth=1.3, alpha=0.85, label="Recorded pointer", zorder=3)
            p1_title = "1. Recorded Pointer Path\nNo ideal curve specified"
        ax1.set_aspect("equal", adjustable="datalim")
        ax1.invert_yaxis()
        ax1.set_xlabel("X Position (px)", fontsize=9, color=COLOR_INK)
        ax1.set_ylabel("Y Position (px, top-down)", fontsize=9, color=COLOR_INK)
        ax1.legend(loc="upper center", bbox_to_anchor=(0.5, -0.15), ncol=2, frameon=False, fontsize=8.0)
    else:
        ax1.text(0.5, 0.5, "No move (x, y) events\nin recorded log", ha="center", va="center", transform=ax1.transAxes, color=COLOR_MUTED)
        ax1.set_xticks([])
        ax1.set_yticks([])
        p1_title = "1. Recorded Pointer Path"
    ax1.set_title(p1_title, fontsize=10.2, fontweight="bold", color=COLOR_INK, pad=10, loc="left")

    ax2 = fig.add_subplot(gs[1])
    _style_axis(ax2)
    if len(move_events) >= 2:
        ts = np.asarray([float(e["t_ms"]) for e in move_events], dtype=np.float64)
        dts = np.diff(ts)
        nonneg_mask = dts >= 0.0
        t_plot = (ts[1:][nonneg_mask] - ts[0]) / 1000.0
        dt_plot = dts[nonneg_mask]
        ax2.plot(t_plot, dt_plot, color=COLOR_DEG, linewidth=1.1, alpha=0.9, label="Inter-event Δt", zorder=3)
        bi = metrics["move"]["bunching"]["bunched_indices"]
        if bi:
            b_idx = np.asarray(bi, dtype=np.int64)
            ax2.scatter(
                t_plot[b_idx],
                dt_plot[b_idx],
                color=COLOR_BUNCH,
                marker="v",
                s=34,
                zorder=4,
                label=f"Bunched ({len(b_idx)})",
            )
        ax2.axhline(4.0, color=COLOR_GUIDE_250, linestyle="--", linewidth=1.0, zorder=1)
        ax2.axhline(16.67, color=COLOR_GUIDE_60, linestyle="--", linewidth=1.0, zorder=1)
        max_t = max(float(t_plot[-1]), 0.1)
        ax2.set_xlim(0.0, max_t * 1.18)
        ax2.set_ylim(-0.5, max(float(np.max(dt_plot)), 20.0) * 1.14)
        guide_bbox = {"facecolor": COLOR_BG, "edgecolor": "none", "pad": 1.4}
        ax2.text(max_t * 1.015, 4.0, "4.0 ms\n250 Hz", fontsize=7.1, color=COLOR_GUIDE_250, va="center", bbox=guide_bbox)
        ax2.text(max_t * 1.015, 16.67, "16.7 ms\n60 Hz", fontsize=7.1, color=COLOR_GUIDE_60, va="center", bbox=guide_bbox)
        ax2.set_xlabel("Elapsed Time (s)", fontsize=9, color=COLOR_INK)
        ax2.set_ylabel("Inter-event Interval Δt (ms)", fontsize=9, color=COLOR_INK)
        ax2.legend(loc="upper center", bbox_to_anchor=(0.48, -0.15), ncol=2, frameon=False, fontsize=8.0)
        eff_hz = metrics["move"]["effective_hz"]
        br = metrics["move"]["bunching"]["bunching_ratio"] * 100.0
        p2_title = f"2. Polling Cadence & Coalescing\n{eff_hz:.1f} Hz · Bunching {br:.1f}%"
    else:
        ax2.text(0.5, 0.5, "Need >= 2 move events\nfor interval series", ha="center", va="center", transform=ax2.transAxes, color=COLOR_MUTED)
        ax2.set_xticks([])
        ax2.set_yticks([])
        p2_title = "2. Polling Cadence & Coalescing"
    ax2.set_title(p2_title, fontsize=10.2, fontweight="bold", color=COLOR_INK, pad=10, loc="left")

    ax3 = fig.add_subplot(gs[2])
    _style_axis(ax3)
    n_sw = metrics["edge_switch"]["trial_count"]
    _add_latency_bars(
        ax3,
        [(f"Measured (n={n_sw})", metrics["edge_switch"]["latency_ms"], COLOR_REF)],
        ylabel="Handoff Latency (ms)",
    )
    ax3.set_title(
        f"3. Bezel Edge-Switch Handoff\n{n_sw} matched trials",
        fontsize=10.2,
        fontweight="bold",
        color=COLOR_INK,
        pad=10,
        loc="left",
    )

    fig.suptitle(
        f"KVM Motion Trace Analysis — {source_name}",
        fontsize=13.2,
        fontweight="bold",
        color=COLOR_INK,
        x=0.045,
        y=0.96,
        ha="left",
    )
    fig.text(
        0.045,
        0.905,
        f"{metrics['total_event_count']} events · {metrics['move']['count']} move · "
        f"{metrics['scroll']['count']} scroll · {n_sw} edge-switch pairs",
        fontsize=9.1,
        color=COLOR_MUTED,
        ha="left",
    )
    fig.subplots_adjust(left=0.055, right=0.975, top=0.77, bottom=0.22)
    out_png.parent.mkdir(parents=True, exist_ok=True)
    fig.savefig(out_png, dpi=160, facecolor=COLOR_BG)
    plt.close(fig)


def render_live_bench_report(out_png: Path, result: dict[str, Any]) -> None:
    """Render 3-panel PNG report for --live-focus-bench."""
    fig = plt.figure(figsize=(15.5, 5.4), dpi=160, facecolor=COLOR_BG)
    gs = GridSpec(1, 3, width_ratios=[1.15, 1.0, 0.95], wspace=0.30)

    # Panel 1: Per-RPC single switch latency trace
    ax1 = fig.add_subplot(gs[0])
    _style_axis(ax1)
    sw = np.asarray(result["raw_single_switch_ms"], dtype=np.float64)
    idx = np.arange(1, sw.size + 1, dtype=np.int64)
    ax1.plot(idx, sw, color=COLOR_REF, marker="o", markersize=3.8, linewidth=1.3, label="focus_peer RPC", zorder=3)
    p50 = float(result["single_switch_latency_ms"]["p50"])
    ax1.axhline(p50, color=COLOR_IDEAL, linestyle="--", linewidth=1.0, label=f"p50 ({p50:.2f} ms)", zorder=2)
    ax1.set_xlabel("RPC Call Index", fontsize=9, color=COLOR_INK)
    ax1.set_ylabel("RPC Latency (ms)", fontsize=9, color=COLOR_INK)
    ax1.set_ylim(0.0, max(float(np.max(sw)) * 1.25, 0.5))
    ax1.legend(loc="upper right", frameon=True, facecolor=COLOR_BG, edgecolor=COLOR_GRID, fontsize=8.0)
    ax1.set_title(
        "1. Single Focus-Peer RPC Trace\nLocal Unix-socket control-plane call",
        fontsize=10.2,
        fontweight="bold",
        color=COLOR_INK,
        pad=10,
        loc="left",
    )

    # Panel 2: Round-trip latency per trial
    ax2 = fig.add_subplot(gs[1])
    _style_axis(ax2)
    rt = np.asarray(result["raw_round_trip_ms"], dtype=np.float64)
    t_idx = np.arange(1, rt.size + 1, dtype=np.int64)
    ax2.bar(t_idx, rt, color=COLOR_DEG, alpha=0.88, width=0.72, zorder=3)
    ax2.set_xlabel("Trial #", fontsize=9, color=COLOR_INK)
    ax2.set_ylabel("Round-Trip Latency (ms)", fontsize=9, color=COLOR_INK)
    ax2.set_ylim(0.0, max(float(np.max(rt)) * 1.25, 0.5))
    ax2.set_title(
        "2. Round-Trip Focus Toggle\noriginal → target → original",
        fontsize=10.2,
        fontweight="bold",
        color=COLOR_INK,
        pad=10,
        loc="left",
    )

    # Panel 3: Summary percentiles
    ax3 = fig.add_subplot(gs[2])
    _style_axis(ax3)
    _add_latency_bars(
        ax3,
        [
            ("Single RPC", result["single_switch_latency_ms"], COLOR_REF),
            ("Round-Trip", result["round_trip_latency_ms"], COLOR_DEG),
        ],
        ylabel="Latency (ms)",
    )
    ax3.set_title(
        "3. Focus-Switch Latency Summary\np50 / p95 / p99 / max",
        fontsize=10.2,
        fontweight="bold",
        color=COLOR_INK,
        pad=10,
        loc="left",
    )

    mode_label = (
        f"remote toggle: {result['original_focused_peer']} ↔ {result['target_peer']}"
        if result["bench_mode"] == "remote_toggle"
        else f"LOCAL ONLY (no remote peer connected): {result['original_focused_peer']}"
    )
    restore_label = "restored OK" if result["restore_ok"] else f"RESTORE FAILED ({result['restore_error']})"
    fig.suptitle(
        "Live io-fabric Focus-Switch Handoff Benchmark",
        fontsize=13.2,
        fontweight="bold",
        color=COLOR_INK,
        x=0.045,
        y=0.96,
        ha="left",
    )
    fig.text(
        0.045,
        0.90,
        f"{result['trials']} trials ({result['rpc_calls_measured']} RPCs) · {mode_label} · focus {restore_label}",
        fontsize=9.1,
        color=COLOR_MUTED,
        ha="left",
    )
    fig.subplots_adjust(left=0.055, right=0.975, top=0.77, bottom=0.14)
    out_png.parent.mkdir(parents=True, exist_ok=True)
    fig.savefig(out_png, dpi=160, facecolor=COLOR_BG)
    plt.close(fig)


# ---------------------------------------------------------------------------
# Self-test & CLI orchestration
# ---------------------------------------------------------------------------


def verify_self_test_separation(clean: dict[str, Any], degraded: dict[str, Any]) -> list[str]:
    """Verify all metrics cleanly separate clean 250 Hz vs degraded 60 Hz streams."""
    failures: list[str] = []

    clean_hz = clean["move"]["effective_hz"]
    deg_hz = degraded["move"]["effective_hz"]
    if not (clean_hz is not None and deg_hz is not None and clean_hz > 200.0 and deg_hz < 120.0):
        failures.append(f"Effective Hz failed to separate: clean={clean_hz}, degraded={deg_hz}")

    clean_br = clean["move"]["bunching"]["bunching_ratio"]
    deg_br = degraded["move"]["bunching"]["bunching_ratio"]
    if not (clean_br == 0.0 and deg_br > 0.15):
        failures.append(f"Bunching ratio failed to separate: clean={clean_br}, degraded={deg_br}")

    clean_rms = clean["move"]["path_error"]["rms_px"]
    deg_rms = degraded["move"]["path_error"]["rms_px"]
    if not (clean_rms < 0.5 and deg_rms > 5.0):
        failures.append(f"RMS path error failed to separate: clean={clean_rms}, degraded={deg_rms}")

    clean_p95 = clean["move"]["interval_ms"]["p95"]
    deg_p95 = degraded["move"]["interval_ms"]["p95"]
    if not (clean_p95 < 6.0 and deg_p95 > 16.0):
        failures.append(f"p95 interval failed to separate: clean={clean_p95}, degraded={deg_p95}")

    clean_cv = clean["scroll"]["interval_cv"]
    deg_cv = degraded["scroll"]["interval_cv"]
    deg_missed = degraded["scroll"]["missed_tick_count"]
    deg_bunched = degraded["scroll"]["bunched_tick_count"]
    if not (clean_cv < 0.05 and deg_cv > 0.30 and (deg_missed + deg_bunched) > 0):
        failures.append(
            f"Scroll regularity failed to separate: clean_cv={clean_cv}, deg_cv={deg_cv}, "
            f"missed={deg_missed}, bunched={deg_bunched}"
        )

    clean_sw_p95 = clean["edge_switch"]["latency_ms"]["p95"]
    deg_sw_p95 = degraded["edge_switch"]["latency_ms"]["p95"]
    if not (clean_sw_p95 < 10.0 and deg_sw_p95 > 15.0):
        failures.append(
            f"Edge-switch p95 failed to separate: clean={clean_sw_p95}, degraded={deg_sw_p95}"
        )

    return failures


def run_self_test(
    *,
    out_dir: Path,
    trajectory: str,
    target_hz: float,
    duration_s: float,
    trials: int,
    seed: int,
) -> int:
    spatial_traj = trajectory if trajectory in SPATIAL_TRAJECTORIES else "circle"
    clean_moves = generate_trajectory_events(spatial_traj, target_hz=target_hz, duration_s=duration_s)
    clean_scroll = generate_scroll_ramp_events(tick_hz=60.0, duration_s=duration_s, degraded=False, seed=seed)
    clean_sw = generate_edge_switch_events(trials=trials, degraded=False, seed=seed)
    clean_all = clean_moves + clean_scroll + clean_sw

    deg_moves = generate_degraded_move_events(
        spatial_traj, target_hz=60.0, duration_s=duration_s, seed=seed
    )
    deg_scroll = generate_scroll_ramp_events(tick_hz=60.0, duration_s=duration_s, degraded=True, seed=seed + 1)
    deg_sw = generate_edge_switch_events(trials=trials, degraded=True, seed=seed + 1)
    deg_all = deg_moves + deg_scroll + deg_sw

    expected_scroll_dt = 1000.0 / 60.0
    clean_metrics = analyze_events(
        clean_all, trajectory=spatial_traj, expected_scroll_interval_ms=expected_scroll_dt
    )
    deg_metrics = analyze_events(
        deg_all, trajectory=spatial_traj, expected_scroll_interval_ms=expected_scroll_dt
    )

    failures = verify_self_test_separation(clean_metrics, deg_metrics)
    out_dir.mkdir(parents=True, exist_ok=True)
    out_png = out_dir / "kvm_motion_report.png"
    out_json = out_dir / "kvm_motion_report.json"

    render_self_test_report(
        out_png,
        trajectory=spatial_traj,
        clean_events=clean_all,
        clean_metrics=clean_metrics,
        degraded_events=deg_all,
        degraded_metrics=deg_metrics,
    )

    payload = {
        "mode": "self-test",
        "trajectory": spatial_traj,
        "seed": seed,
        "passed": len(failures) == 0,
        "failures": failures,
        "clean": clean_metrics,
        "degraded": deg_metrics,
        "report_png": str(out_png),
    }
    out_json.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")

    logger.info("Wrote report PNG: {} ({} bytes)", out_png, out_png.stat().st_size)
    logger.info("Wrote report JSON: {}", out_json)
    logger.info(
        "Clean: {:.1f} Hz | p95 Δt {:.2f} ms | bunch {:.3f} | RMS {:.3f} px | scroll CV {:.3f} | edge p95 {:.2f} ms",
        clean_metrics["move"]["effective_hz"],
        clean_metrics["move"]["interval_ms"]["p95"],
        clean_metrics["move"]["bunching"]["bunching_ratio"],
        clean_metrics["move"]["path_error"]["rms_px"],
        clean_metrics["scroll"]["interval_cv"],
        clean_metrics["edge_switch"]["latency_ms"]["p95"],
    )
    logger.info(
        "Degraded: {:.1f} Hz | p95 Δt {:.2f} ms | bunch {:.3f} | RMS {:.3f} px | scroll CV {:.3f} | edge p95 {:.2f} ms",
        deg_metrics["move"]["effective_hz"],
        deg_metrics["move"]["interval_ms"]["p95"],
        deg_metrics["move"]["bunching"]["bunching_ratio"],
        deg_metrics["move"]["path_error"]["rms_px"],
        deg_metrics["scroll"]["interval_cv"],
        deg_metrics["edge_switch"]["latency_ms"]["p95"],
    )
    if failures:
        for msg in failures:
            logger.error("Self-test check failed: {}", msg)
        return 1
    return 0


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="KVM cursor smoothness, motion fidelity & bezel edge-switch evaluator."
    )
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument(
        "--self-test",
        action="store_true",
        help="Run synthetic clean vs degraded trajectory and edge-switch separation test.",
    )
    mode.add_argument(
        "--analyze-log",
        type=Path,
        metavar="EVENTS_JSONL",
        help="Analyze a recorded pointer/scroll/edge-switch JSONL trace.",
    )
    mode.add_argument(
        "--live-focus-bench",
        action="store_true",
        help="Benchmark live io-fabric daemon focus-switch RPC latency over Unix socket.",
    )
    parser.add_argument(
        "--trajectory",
        choices=sorted(ALL_TRAJECTORIES),
        default=None,
        help="Ideal reference curve for path error (default: circle for --self-test).",
    )
    parser.add_argument(
        "--target-hz",
        type=float,
        default=250.0,
        help="Target polling rate in Hz for reference generation (default: 250).",
    )
    parser.add_argument(
        "--duration-s",
        type=float,
        default=2.0,
        help="Duration in seconds for synthetic self-test trajectories (default: 2.0).",
    )
    parser.add_argument(
        "--trials",
        type=int,
        default=20,
        help="Number of edge-switch / focus-switch trials (default: 20).",
    )
    parser.add_argument(
        "--socket",
        type=Path,
        default=None,
        help="Override path to io-fabric Unix socket for --live-focus-bench.",
    )
    parser.add_argument(
        "--timeout-s",
        type=float,
        default=5.0,
        help="Unix socket RPC timeout in seconds (default: 5.0).",
    )
    parser.add_argument(
        "--seed",
        type=int,
        default=42,
        help="RNG seed for --self-test (default: 42).",
    )
    parser.add_argument(
        "--out-dir",
        type=Path,
        default=Path("kvm-motion-eval-out"),
        help="Directory for generated PNG and JSON reports.",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)

    if args.self_test:
        return run_self_test(
            out_dir=args.out_dir,
            trajectory=args.trajectory or "circle",
            target_hz=args.target_hz,
            duration_s=args.duration_s,
            trials=args.trials,
            seed=args.seed,
        )

    if args.analyze_log is not None:
        events = load_events_jsonl(args.analyze_log)
        metrics = analyze_events(events, trajectory=args.trajectory)
        args.out_dir.mkdir(parents=True, exist_ok=True)
        out_png = args.out_dir / "kvm_motion_report.png"
        out_json = args.out_dir / "kvm_motion_report.json"
        render_log_report(
            out_png,
            source_name=args.analyze_log.name,
            events=events,
            metrics=metrics,
            trajectory=args.trajectory,
        )
        payload = {
            "mode": "analyze-log",
            "source_log": str(args.analyze_log),
            "trajectory": args.trajectory,
            "metrics": metrics,
            "report_png": str(out_png),
        }
        out_json.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
        logger.info("Wrote report PNG: {} ({} bytes)", out_png, out_png.stat().st_size)
        logger.info("Wrote report JSON: {}", out_json)
        return 0

    if args.live_focus_bench:
        result = run_live_focus_bench(
            trials=args.trials,
            socket_path=args.socket,
            timeout_s=args.timeout_s,
        )
        args.out_dir.mkdir(parents=True, exist_ok=True)
        out_png = args.out_dir / "kvm_focus_bench.png"
        out_json = args.out_dir / "kvm_focus_bench.json"
        render_live_bench_report(out_png, result)
        payload = {
            "mode": "live-focus-bench",
            **result,
            "report_png": str(out_png),
        }
        out_json.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
        logger.info("Wrote report PNG: {} ({} bytes)", out_png, out_png.stat().st_size)
        logger.info("Wrote report JSON: {}", out_json)
        if not result["restore_ok"]:
            logger.error("Focus restore failed: {}", result["restore_error"])
            return 1
        return 0

    return 2


if __name__ == "__main__":
    raise SystemExit(main())
