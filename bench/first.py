"""Time fresh JSLoom homes with an empty or npm-populated download cache."""

import argparse
import json
import os
import random
import shutil
import statistics
import subprocess
import tempfile
from pathlib import Path

from launch import executable
from prepare import measure


def benchmark(options, tmp):
    seed = tmp / "seed"
    seed.mkdir()
    for name in ("package.json", "package-lock.json"):
        shutil.copyfile(options.project / name, seed / name)
    version = subprocess.check_output(["node", "-v"], text=True).strip()
    (seed / ".node-version").write_text(version)
    cache = tmp / "npm"
    env = dict(
        os.environ,
        JSLOOM_HOME=str(tmp / "seed-home"),
        npm_config_cache=str(cache),
        YARN_CACHE_FOLDER=str(tmp / "empty-yarn"),
    )
    env.pop("JSLOOM_MANAGED_ONLY", None)
    subprocess.run(
        ["npm", "ci", "--ignore-scripts", "--no-audit", "--no-fund"],
        cwd=seed,
        env=env,
        check=True,
        stdout=subprocess.DEVNULL,
    )
    subprocess.run(
        [options.binary, "migrate"],
        cwd=seed,
        env=env,
        check=True,
        stdout=subprocess.DEVNULL,
    )
    commands = {"native": ["sync", "--locked"], "adaptive": ["prepare"]}
    binaries = {"baseline": options.baseline, "candidate": options.binary}
    samples = {
        (mode, state, name): []
        for mode in commands
        for state in ("empty", "npm")
        for name in binaries
    }
    order = list(samples)
    rng = random.Random(57)
    for _ in range(options.runs):
        rng.shuffle(order)
        for mode, state, name in order:
            with tempfile.TemporaryDirectory(dir=tmp) as work:
                root = Path(work) / "app"
                root.mkdir()
                for file in ("package.json", "package-lock.json", ".node-version"):
                    shutil.copyfile(seed / file, root / file)
                if mode == "native":
                    shutil.copyfile(seed / "jsloom.lock", root / "jsloom.lock")
                settings = dict(env, JSLOOM_HOME=str(root.parent / "home"))
                if state == "empty":
                    settings["npm_config_cache"] = str(root.parent / "empty")
                elapsed = measure([binaries[name], *commands[mode]], root, settings)
                samples[mode, state, name].append(elapsed)
    return {
        " ".join(key): round(statistics.median(times), 2)
        for key, times in samples.items()
    }


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("project", type=Path)
    parser.add_argument("--baseline", type=executable, required=True)
    parser.add_argument("--binary", type=executable, default="target/release/jsl")
    parser.add_argument("--runs", type=int, default=5)
    args = parser.parse_args()
    if args.runs < 1:
        parser.error("use at least one run")
    with tempfile.TemporaryDirectory() as directory:
        print(json.dumps(benchmark(args, Path(directory)), indent=2))
