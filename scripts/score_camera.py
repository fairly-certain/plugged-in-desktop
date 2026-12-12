"""Score frame annotations from one continuous constant-rate camera recording."""

import argparse
import csv
import json
import math
from pathlib import Path


def score(rows, fps, expected):
    if not math.isfinite(fps) or fps <= 0 or expected < 1:
        raise ValueError("use a positive capture rate and trial count")
    intervals = []
    previous = -1
    misses = wrong = trials = 0
    for trials, row in enumerate(rows, start=1):
        if len(row) != 4:
            raise ValueError(f"trial {trials} needs four columns")
        trial, start, end, observed = row
        if int(trial) != trials or int(start) <= previous:
            raise ValueError(f"trial {trials} is missing, out of order or overlaps")
        previous = int(start)
        if not end and not observed:
            misses += 1
            continue
        if int(end) < previous:
            raise ValueError(f"trial {trials} responded before its input")
        previous = int(end)
        if int(observed) != trials:
            wrong += 1
            continue
        intervals.append(previous - int(start))
    if trials != expected:
        raise ValueError(f"expected {expected} trials, found {trials}")

    intervals.sort()
    result = dict(trials=trials, matched=len(intervals), misses=misses, wrong=wrong,
                  camera_fps=fps, frame_ms=round(1000 / fps, 4))
    # Never report a faster tail just because a slow sample disappeared.
    if len(intervals) == trials:
        for p in (50, 95, 99, 100):
            frames = intervals[math.ceil(trials * p / 100) - 1]
            result["max_ms" if p == 100 else f"p{p}_ms"] = round(frames * 1000 / fps, 3)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("annotations", type=Path)
    parser.add_argument("--fps", type=float, required=True, help="camera acquisition fps")
    parser.add_argument("--trials", type=int, required=True)
    args = parser.parse_args()
    try:
        with args.annotations.open(newline="", encoding="utf-8") as file:
            rows = csv.reader(file, strict=True)
            if next(rows, None) != ["trial", "input_frame", "response_frame", "displayed_id"]:
                raise ValueError("unexpected CSV header")
            result = score(rows, args.fps, args.trials)
    except (OSError, ValueError, csv.Error) as error:
        parser.error(str(error))
    print(json.dumps(result, allow_nan=False))
    return int(result["matched"] != result["trials"])


if __name__ == "__main__":
    raise SystemExit(main())
