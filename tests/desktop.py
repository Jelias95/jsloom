"""Exercise the release executable on its target OS, including paths with spaces."""

import json
import os
import subprocess
import sys
from pathlib import Path
from tempfile import TemporaryDirectory


def cycle(binary, base, system):
    app = base / "sample project"
    app.mkdir()
    env = dict(
        os.environ, JSLOOM_HOME=str(base / "tool home"), npm_config_audit="false"
    )
    if system:
        version = subprocess.check_output(["node", "-v"], text=True).strip()[1:]
    else:
        version = "24.14.0"
        env["JSLOOM_MANAGED_ONLY"] = "1"

    def jsl(*args):
        print("jsl", *args, flush=True)
        return subprocess.check_output(
            [binary, *args], text=True, env=env, cwd=app, timeout=150
        ).strip()

    (app / ".node-version").write_text(version)
    manifest = app / "package.json"
    manifest.write_text(
        json.dumps(
            {
                "name": "desktop-cycle",
                "version": "1.0.0",
                "dependencies": {"semver": "7.7.2", "is-odd": "3.0.1"},
                "scripts": {"check": "node check.cjs"},
            }
        )
    )
    (app / "check.cjs").write_text(
        "const assert = require('node:assert/strict');\n"
        "assert.equal(require('semver').inc('1.2.3', 'minor'), '1.3.0');\n"
        "assert.equal(require('is-odd')(3), true);\n"
        "assert.deepEqual(process.argv.slice(2), ['two words']);\n"
        "console.log('checked');\n"
    )
    assert jsl("node", "-v") == f"v{version}"
    jsl("env")
    shim = base / "tool home" / "shims" / ("node.exe" if os.name == "nt" else "node")
    shim_version = subprocess.check_output([shim, "-v"], cwd=app, env=env, text=True)
    assert shim_version.strip() == f"v{version}"
    jsl("sync")
    source = app / "package-lock.json"
    original = (manifest.read_bytes(), source.read_bytes())
    assert "checked" in jsl("run", "--no-sync", "check", "two words").splitlines()
    assert jsl("run", "--direct", "--no-sync", "check", "two words") == "checked"
    assert json.loads(jsl("prepare", "--dry-run", "--json"))["packages"] == 3
    (base / "tool home/cache/npm").rename(base / "original npm cache")
    assert json.loads(jsl("migrate", "--verify", "--json"))["verified"]
    modules = app / "node_modules"
    modules.rename(base / "original modules")
    jsl("sync", "--locked", "--offline")
    assert jsl("exec", "--no-sync", "semver", "v1.2.3") == "1.2.3"
    assert "checked" in jsl("run", "--no-sync", "check", "two words").splitlines()
    assert jsl("run", "--direct", "check", "two words") == "checked"
    for state in ("prepared", "current"):
        assert json.loads(jsl("prepare", "--offline", "--json"))["state"] == state
    assert json.loads(jsl("doctor", "--json"))["status"] == "ready"
    jsl("sleep", "--apply")
    assert not modules.exists()
    jsl("prepare", "--offline", "--hardlink")
    package = modules / "semver" / "package.json"
    assert package.stat().st_nlink >= 2
    jsl("sleep", "--apply")
    assert not modules.exists()
    jsl("prepare", "--offline")
    assert package.stat().st_nlink == 1
    assert jsl("exec", "--no-sync", "semver", "v1.2.3") == "1.2.3"
    jsl("sleep", "--apply")
    jsl("migrate", "--rollback")
    assert not (app / "jsloom.lock").exists()
    assert "checked" in jsl("run", "check", "two words").splitlines()
    assert (manifest.read_bytes(), source.read_bytes()) == original

    tools = {"bun": "1.4.5", "pnpm": "12.29.0"}
    if system:
        deno = subprocess.check_output(["deno", "--version"], text=True).split()[1]
        standalone(binary, base, env, "deno", deno)
    else:
        tools["deno"] = "2.9.9"
    for name, version in tools.items():
        spec = f"{name}@{version}"
        label, location = jsl("install", spec).split(" ", 1)
        assert label == spec
        exe = Path(location) / (name + (".exe" if os.name == "nt" else ""))
        output = subprocess.check_output(
            [exe, "--version"], cwd=base, env=env, text=True
        )
        assert version in output.splitlines()[0].split()
        if name in ("bun", "deno"):
            standalone(binary, base, env, name, version)


def standalone(binary, base, env, name, version):
    project = base / f"{name} standalone"
    project.mkdir()
    script = f"{name} run check.ts"
    if name == "deno":
        (project / ".deno-version").write_text(version)
        config = {"tasks": {"check": script}}
        manifest = "deno.json"
        runtime = "Deno.version.deno"
    else:
        config = {"packageManager": f"bun@{version}", "scripts": {"check": script}}
        manifest = "package.json"
        runtime = "Bun.version"
    (project / manifest).write_text(json.dumps(config))
    (project / "check.ts").write_text(f"console.log('runtime=' + {runtime});")

    def launch(*args):
        return subprocess.check_output(
            [binary, *args], cwd=project, env=env, text=True, timeout=90
        )

    assert f"runtime={version}" in launch("run", "check").splitlines()
    assert f"runtime={version}" in launch("run", "--no-sync", "check").splitlines()
    report = json.loads(launch("doctor", "--json"))
    assert report["installed_manager"] == f"{name}@{version}"
    assert report["installed_node"] == "none"
    if name == "deno" and "JSLOOM_MANAGED_ONLY" not in env:
        assert report["selected_manager"]["source"] == "external"
    assert not (project / "jsloom.lock").exists()
    if name == "deno":
        member = project / "packages" / "web app"
        member.mkdir(parents=True)
        config["workspace"] = ["./packages/*"]
        (project / manifest).write_text(json.dumps(config))
        (member / "deno.jsonc").write_text('{"tasks":{"local":"deno run app.ts"}}')
        (member / "app.ts").write_text("console.log('member=' + Deno.version.deno);")
        selected = ["-C", str(member)]
        info = json.loads(launch(*selected, "info", "--json"))
        assert Path(info["root"]) == project and Path(info["package"]) == member
        assert f"member={version}" in launch(*selected, "run", "local").splitlines()
        inherited = launch(*selected, "run", "--no-sync", "check")
        assert f"runtime={version}" in inherited.splitlines()


if __name__ == "__main__":
    with TemporaryDirectory(prefix="jsl desktop ") as tmp:
        cycle(
            Path(sys.argv[1]).resolve(),
            Path(tmp).resolve(),
            "--system-node" in sys.argv,
        )
