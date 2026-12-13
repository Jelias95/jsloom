"""Compare fresh installs from warm caches, current trees and peak RSS on Linux."""

import argparse
import json
import os
import random
import shutil
import statistics
import subprocess
import tempfile
import time
from pathlib import Path

from launch import executable


def measure(command, root, env, rss=False):
    if rss:
        command = ["/usr/bin/time", "-o", "peak", "-f", "%M", *command]
    start = time.perf_counter_ns()
    result = subprocess.run(
        command, check=False, cwd=root, env=env, capture_output=True
    )
    elapsed = (time.perf_counter_ns() - start) / 1e6
    if result.returncode:
        raise RuntimeError(f"{command}: {result.stderr.decode()}")
    if not (root / "node_modules").is_dir():
        raise RuntimeError(f"{command}: missing installation")
    return int((root / "peak").read_text()) / 1024 if rss else elapsed


def benchmark(options, tmp):
    bun = executable("bun")
    cases = {}
    env = dict(os.environ, BUN_INSTALL_CACHE_DIR=str(tmp / "bun-cache"))
    for label, binary in [
        ("baseline", options.baseline),
        ("candidate", options.binary),
    ]:
        if binary:
            for mode, flags in [("private", []), ("hardlink", ["--hardlink"])]:
                cases[f"{label} {mode}"] = (
                    [binary, "prepare", *flags],
                    dict(env, JSLOOM_HOME=str(tmp / label)),
                )
    install = [bun, "install", "--frozen-lockfile", "--ignore-scripts"]
    cases["bun copy"] = ([*install, "--backend=copyfile"], env)
    cases["bun hardlink"] = ([*install, "--backend=hardlink"], env)
    samples = {
        name: {k: [] for k in ("fresh_ms", "current_ms", "peak_mib")} for name in cases
    }
    order = list(cases)
    rng = random.Random(42)
    for i in range(-1, options.runs):
        rng.shuffle(order)
        for name in order:
            command, settings = cases[name]
            with tempfile.TemporaryDirectory(dir=tmp) as path:
                root = Path(path)
                for file in ("package.json", "bun.lock"):
                    shutil.copyfile(options.project / file, root / file)
                if i < 0:
                    measure(command, root, settings)
                    if command[0] != bun:
                        command.append("--offline")
                    continue
                for kind in ("fresh_ms", "current_ms", "peak_mib"):
                    if kind == "peak_mib":
                        shutil.rmtree(root / "node_modules")
                    samples[name][kind].append(
                        measure(command, root, settings, kind == "peak_mib")
                    )
    return {
        name: {key: round(statistics.median(data), 2) for key, data in metrics.items()}
        for name, metrics in samples.items()
    }


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("project", type=Path, help="standalone package.json + bun.lock")
    parser.add_argument("--binary", type=executable, default="target/release/jsl")
    parser.add_argument("--baseline", type=executable)
    parser.add_argument("--runs", type=int, default=11)
    opts = parser.parse_args()
    if opts.runs < 2:
        parser.error("use at least two runs")
    with tempfile.TemporaryDirectory() as directory:
        print(json.dumps(benchmark(opts, Path(directory)), indent=2))
