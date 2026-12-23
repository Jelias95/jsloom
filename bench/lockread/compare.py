"""Run from a directory containing package-lock.json, lockread and rustscan (Linux)."""

import json
import random
import statistics
import subprocess
import time
from pathlib import Path


def main():
    lock = json.loads(Path("package-lock.json").read_bytes())
    expected = 64 * sum(
        31 * len(key.encode()) + len(row["version"].encode())
        for key, row in lock["packages"].items()
        if row.get("version") is not None
    )
    commands = {
        "Rust DOM": ["./rustscan", "dom"],
        "Rust streaming": ["./rustscan", "streaming"],
        "Rust typed": ["./rustscan", "typed"],
        "Blood Doc": ["./lockread"],
    }
    samples = {name: [] for name in commands}
    order = list(commands)
    rng = random.Random(73)
    for iteration in range(22):
        rng.shuffle(order)
        for name in order:
            start = time.perf_counter_ns()
            p = subprocess.run(
                ["/usr/bin/time", "-f", "%M", *commands[name]],
                capture_output=True,
                check=True,
            )
            elapsed = time.perf_counter_ns() - start
            if int(p.stdout) != expected:
                raise ValueError(f"{name}: expected {expected}, got {p.stdout!r}")
            if iteration:
                samples[name].append((elapsed / 64e6, int(p.stderr)))
    for name, rows in samples.items():
        ms, rss = zip(*rows)
        print(name, "ms/scan", statistics.median(ms), "KiB", statistics.median(rss))


if __name__ == "__main__":
    main()
