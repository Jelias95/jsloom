"""Interleave fresh native adds; require identical lock bytes across runs and builds."""

import argparse
import hashlib
import json
import os
import random
import statistics
import subprocess
import tempfile
from pathlib import Path

from launch import executable
from prepare import measure


def benchmark(options):
    cases = {"candidate": options.binary}
    if options.baseline:
        cases["baseline"] = options.baseline
    samples = {label: [] for label in cases}
    order = list(cases)
    rng = random.Random(42)
    digest = None
    node = subprocess.check_output(["node", "-v"], text=True).strip()
    for _ in range(options.runs):
        rng.shuffle(order)
        for label in order:
            with tempfile.TemporaryDirectory() as directory:
                root = Path(directory) / "app"
                root.mkdir()
                env = dict(
                    os.environ,
                    JSLOOM_HOME=str(root.parent / "home"),
                    npm_config_cache=str(root.parent / "npm"),
                    YARN_CACHE_FOLDER=str(root.parent / "yarn"),
                )
                binary = cases[label]
                (root / ".node-version").write_text(node)
                subprocess.run(
                    [binary, "init", "--native"],
                    cwd=root,
                    env=env,
                    stdout=subprocess.DEVNULL,
                    check=True,
                )
                samples[label].append(
                    measure([binary, "add", *options.packages], root, env)
                )
                lock = (root / "jsloom.lock").read_bytes()
                actual = hashlib.sha256(lock).hexdigest()
                if digest is not None and digest != actual:
                    raise RuntimeError(
                        "different lock graphs; timings are not comparable"
                    )
                digest = actual
    return {
        "requested": options.packages,
        "packages": len(json.loads(lock)["packages"]) - 1,
        "sha256": digest,
        "runs": options.runs,
        "median_ms": {
            label: round(statistics.median(values), 2)
            for label, values in samples.items()
        },
    }


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "packages", nargs="+", help="public npm packages, e.g. express@4.21.2"
    )
    parser.add_argument("--binary", type=executable, default="target/release/jsl")
    parser.add_argument("--baseline", type=executable)
    parser.add_argument("--runs", type=int, default=3)
    args = parser.parse_args()
    if args.runs < 1:
        parser.error("use at least one run")
    print(json.dumps(benchmark(args), indent=2))
