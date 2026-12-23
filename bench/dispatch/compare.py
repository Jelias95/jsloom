"""Isolated Linux comparison: current-directory JSON lookup, then exec a trusted engine."""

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


def locate(name):
    path = shutil.which(name)
    if not path:
        raise ValueError(f"missing executable: {name}")
    return os.path.abspath(path)


def measure(tmp, manager, options):
    root = tmp / (manager + " project")
    root.mkdir()
    (root / ".git").mkdir()
    engine = locate(manager)
    jsl = locate(options.jsl)
    env = dict(
        os.environ,
        JSLOOM_HOME=str(tmp / "state"),
        JSLOOM_MANAGED_ONLY="0",
        npm_config_offline="true",
        DENO_NO_UPDATE_CHECK="1",
        DENO_DIR=str(tmp / "deno-dir"),
        npm_config_update_notifier="false",
        npm_config_audit="false",
    )
    if manager != "npm":
        prefix = tmp / manager
        (prefix / "bin").mkdir(parents=True)
        (prefix / "bin" / manager).symlink_to(engine)
        env[manager.upper() + "_INSTALL"] = str(prefix)
    else:
        node = json.loads(
            subprocess.check_output(
                [
                    "node",
                    "-p",
                    "JSON.stringify([process.execPath,process.versions.node])",
                ]
            )
        )
        prefix = tmp / "fnm" / "node-versions" / ("v" + node[1]) / "installation"
        prefix.mkdir(parents=True)
        for folder in ("bin", "lib", "include"):
            (prefix / folder).symlink_to(Path(node[0]).parents[1] / folder)
        env["FNM_DIR"] = str(tmp / "fnm")
        (root / ".node-version").write_text(node[1])
    script = {"npm": "node", "bun": "bun", "deno": "deno run"}[manager] + " probe.cjs"
    scripts = {"probe": script, "fail": script + " fail"}
    if manager == "deno":
        manifest = root / "deno.json"
        data = {"tasks": scripts}
    else:
        manifest = root / "package.json"
        data = {"name": "dispatch-probe", "private": True, "scripts": scripts}
        if manager == "bun":
            data["packageManager"] = (
                "bun@"
                + subprocess.check_output([engine, "--version"], text=True).strip()
            )
    manifest.write_text(json.dumps(data))
    (root / "probe.cjs").write_text(
        "const p=require('node:process'); console.log(JSON.stringify(p.argv.slice(2)));"
        "if(p.argv[2]==='fail')p.exitCode=7;\n"
    )
    subprocess.run(
        [jsl, "sync"], cwd=root, env=env, check=True, stdout=subprocess.DEVNULL
    )
    args = ["--sample", "two words", "雪", "a'b", "$HOME", ""]
    expected = json.dumps(args, ensure_ascii=False, separators=(",", ":"))
    runners = {"blood": locate(options.blood), "rust": locate(options.rust)}

    def run(cmd, executable, code, line=None):
        child_env = dict(env, DISPATCH_ENGINE=executable)
        begin = time.perf_counter_ns()
        result = subprocess.run(
            cmd,
            check=False,
            env=child_env,
            cwd=root,
            capture_output=True,
            text=True,
            timeout=30,
        )
        elapsed = (time.perf_counter_ns() - begin) / 1e6
        if result.returncode != code or (
            line is not None and line not in result.stdout.splitlines()
        ):
            raise RuntimeError((cmd, result.returncode, result.stdout, result.stderr))
        return elapsed

    calls = {"jsl": ([jsl, "run", "--no-sync", "probe", "--", *args], jsl, 0, expected)}
    raw = [engine, "task" if manager == "deno" else "run", "probe"]
    if manager == "npm":
        raw.append("--")
    calls["manager"] = ([*raw, *args], engine, 0, expected)
    for name, program in runners.items():
        calls[name + " plan"] = ([program, "plan", manager, "probe"], engine, 0, script)
        for mode, target in [("delegate", engine), ("guarded", jsl)]:
            prefix = [program, mode, manager]
            run([*prefix, "missing"], target, 1)
            run([*prefix, "fail"], target, 7)
            calls[name + " " + mode] = ([*prefix, "probe", *args], target, 0, expected)
    samples = {name: [] for name in calls}
    order = list(calls)
    rand = random.Random(73)
    for iteration in range(options.runs + 1):
        rand.shuffle(order)
        for name in order:
            elapsed = run(*calls[name])
            if iteration:
                samples[name].append(elapsed)
    manifest.write_text(json.dumps({**data, "version": "1.2.3"}))
    for program in runners.values():
        run([program, "guarded", manager, "probe"], jsl, 1)
        run([program, "delegate", manager, "probe", *args], engine, 0, expected)
    manifest.write_text("{invalid")
    for program in runners.values():
        run([program, "delegate", manager, "probe"], engine, 1)
    return {key: round(statistics.median(times), 3) for key, times in samples.items()}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--jsl", default="jsl")
    parser.add_argument("--blood", default="./blood-dispatch")
    parser.add_argument("--rust", default="./rust-dispatch")
    parser.add_argument("--runs", type=int, default=21)
    parser.add_argument(
        "--managers",
        nargs="+",
        default=["npm", "bun", "deno"],
        choices=["npm", "bun", "deno"],
    )
    options = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        for manager in options.managers:
            print(manager, json.dumps(measure(Path(tmp), manager, options)), flush=True)


if __name__ == "__main__":
    main()
