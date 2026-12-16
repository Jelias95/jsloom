"""Interleaved warm timings; no changes to the caller's registry or projects."""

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


def executable(name):
    found = shutil.which(name)
    if not found:
        raise argparse.ArgumentTypeError(f"cannot find {name}")
    return str(Path(found).resolve())


def benchmark(options, tmp):
    home = tmp / "home"
    env = dict(
        os.environ,
        JSLOOM_HOME=str(home),
        npm_config_cache=str(home / "cache/npm"),
        npm_config_fund="false",
        npm_config_audit="false",
        npm_config_offline="true",
    )
    node = executable("node")
    version = subprocess.check_output(
        [node, "-p", "process.versions.node"], text=True
    ).strip()
    packages = tmp / "packages"
    packages.mkdir()
    for i in range(options.projects):
        member = packages / f"p{i}"
        member.mkdir()
        (member / "package.json").write_text(
            json.dumps({"name": f"jsloom-p{i}", "version": "1.0.0"})
        )
        # These subdirectories do not participate in workspace resolution.
        for j in range(12):
            (member / "src" / str(j)).mkdir(parents=True)
    (tmp / ".node-version").write_text(version)
    (tmp / "package.json").write_text(
        json.dumps(
            {
                "name": "jsloom-bench",
                "private": True,
                "workspaces": ["packages/*"],
                "scripts": {"probe": "node probe.cjs"},
            }
        )
    )
    (tmp / "probe.cjs").write_text(
        f'if(process.versions.node!=="{version}")process.exit(42)'
    )
    roots = tmp / "checkouts"
    roots.mkdir()
    for i in range(options.projects):
        checkout = roots / str(i)
        checkout.mkdir()
        (checkout / "package.json").write_text('{"private":true}')
        (checkout / ".git").mkdir()
    cases = {"direct node": ([node, "probe.cjs"], tmp)}
    binaries = [("candidate", options.binary)]
    if options.baseline:
        binaries.insert(0, ("baseline", options.baseline))
    for label, binary in binaries:
        # v0.2 uses a different workspace hash for some layouts. Warm each
        # checkout independently to ensure an install never enters the sample.
        work = tmp / f"app-{label}"
        work.mkdir()
        (work / ".git").mkdir()
        for file in ["package.json", ".node-version", "probe.cjs"]:
            shutil.copyfile(tmp / file, work / file)
        shutil.copytree(packages, work / "packages")
        subprocess.run(
            [binary, "run", "probe"],
            cwd=work,
            env=env,
            check=True,
            stdout=subprocess.DEVNULL,
        )
        for task, args, cwd in [
            ("node", ["node", "probe.cjs"], work),
            ("run", ["run", "probe"], work),
            ("info", ["info"], work),
            ("scan", ["scan", "."], roots),
        ]:
            cases[label + " " + task] = ([binary, *args], cwd)
        if label == "candidate":
            cases["candidate direct"] = ([binary, "run", "--direct", "probe"], work)
    cases["direct npm"] = (["npm", "run", "probe"], work)
    times = {key: [] for key in cases}
    order = list(cases)
    rng = random.Random(42)
    for i in range(-2, options.runs):
        rng.shuffle(order)
        for key in order:
            cmd, cwd = cases[key]
            start = time.perf_counter_ns()
            result = subprocess.run(
                cmd,
                check=False,
                cwd=cwd,
                env=env,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.PIPE,
            )
            elapsed = (time.perf_counter_ns() - start) / 1_000_000
            if result.returncode or b"jsl: syncing" in result.stderr:
                raise RuntimeError(
                    f"{key}: not a warm success: {result.stderr.decode()}"
                )
            if i >= 0:
                times[key].append(elapsed)
    return {
        "version": version,
        "runs": options.runs,
        "projects": options.projects,
        "timings_ms": {
            key: {
                "median": round(statistics.median(values), 3),
                "p95": round(
                    statistics.quantiles(values, n=20, method="inclusive")[-1], 3
                ),
            }
            for key, values in times.items()
        },
    }


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=executable, default="target/release/jsl")
    parser.add_argument("--baseline", type=executable)
    parser.add_argument("--projects", type=int, default=100)
    parser.add_argument("--runs", type=int, default=21)
    parser.add_argument(
        "--check", action="store_true", help="Guard warm launch cost vs Node and npm"
    )
    opts = parser.parse_args()
    if opts.runs < 2 or opts.projects < 1:
        parser.error("need at least two runs and one project")
    with tempfile.TemporaryDirectory() as name:
        report = benchmark(opts, Path(name))
        print(json.dumps(report, indent=2))
        if opts.check:
            timings = report["timings_ms"]
            fast = timings["candidate direct"]["median"]
            if (
                fast > 2 * timings["direct node"]["median"]
                or fast > 0.75 * timings["direct npm"]["median"]
            ):
                raise SystemExit("direct runner lost its startup advantage")
