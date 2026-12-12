"""Summarize one or more successful compare_gpu_daemon test logs."""
import json
import statistics
import sys
from pathlib import Path


def samples(path):
    lines = path.read_text().splitlines()
    if not any(s.startswith("test result: ok. 1 passed") for s in lines):
        raise ValueError(f"missing test success in {path}")
    for line in lines:
        if line.startswith(("native ", "sample ", "frame ", "window ", "fence ")):
            yield line.split()


def report(paths):
    rows = [row for p in paths for row in samples(p)]
    result = {}
    for label, kind, column, scale in (
        ("native_ms", "native", 3, 1000),
        ("workload_ms", "sample", 3, 1000),
        ("cpu_ms", "sample", 4, 1000),
        ("first_pixel_ms", "gpu", 5, 1000),
        ("sync_us", "gpu", 6, 1),
        ("batch_us", "gpu", 7, 1),
        ("draw_hd_us", "hd", 5, 1),
        ("draw_only_hd_us", "hd_only", 5, 1),
        ("fenced_hd_us", "fenced", 5, 1),
        ("fence_wait_delete_us", "phases", 5, 1),
        ("fence_draw_us", "phases", 6, 1),
        ("fence_create_us", "phases", 7, 1),
        ("fence_flush_us", "phases", 8, 1),
        ("fence_drain_us", "phases", 9, 1),
        ("idle_finish_us", "idle_finish", 5, 1),
        ("window_us", "window", 3, 1),
        ("native_fence_us", "window", 4, 1),
        ("read_hd_ms", "hd", 6, 1000),
    ):
        names = ("spawn", "fork") if kind == "native" else ("direct", "remote")
        values = {name: [] for name in names}
        for row in rows:
            if (row[3] if row[0] == "frame" else row[0]) != kind:
                continue
            if kind == "native" and row[1] == "0":
                continue
            values[row[2]].append(float(row[column]) / scale)
        # Older captures only timed the complete fenced loop.
        if kind == "phases" and not any(values.values()):
            continue
        count = {"native": 10, "sample": 8, "window": 8}.get(kind, 16) * len(paths)
        if any(len(v) != count for v in values.values()):
            raise ValueError(f"incomplete measurements for {label}")
        a, b = map(statistics.median, values.values())
        result[label] = {
            names[0]: round(a, 3),
            names[1]: round(b, 3),
            "change_pct": round(100 * (b / a - 1), 2),
            "faster": sum(x > y for x, y in zip(*values.values())),
            "pairs": count,
        }
    # Round zero warms the context. All modes render the same frame sequence.
    trials = [row for row in rows if row[0] == "fence" and row[1] != "0"]
    if trials:
        modes = ("Sync", "Batched", "Deferred")
        groups = {mode: [float(row[3]) for row in trials if row[2] == mode] for mode in modes}
        if any(len(v) != 12 * len(paths) for v in groups.values()):
            raise ValueError("incomplete native fence trials")
        result["native_fence_submission_us"] = {
            mode: round(statistics.median(v), 3) for mode, v in groups.items()
        }
    return result


if __name__ == "__main__":
    if len(sys.argv) < 2:
        sys.exit("usage: report.py LOG [LOG ...]")
    print(json.dumps(report(list(map(Path, sys.argv[1:]))), indent=2))
