"""Run real Bun and Deno projects with and without JSLoom, including cold starts."""

import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

from agents import JSL


class RuntimeTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.base = Path(tmp.name)
        self.app = self.base / "team project"
        self.app.mkdir()
        self.home = self.base / "tool home"
        self.env = dict(
            os.environ,
            JSLOOM_HOME=str(self.home),
            JSLOOM_MANAGED_ONLY="1",
            DENO_DIR=str(self.base / "deno cache"),
            BUN_INSTALL_CACHE_DIR=str(self.base / "bun cache"),
            DENO_NO_UPDATE_CHECK="1",
            CI="1",
        )

    def invoke(self, *args, code=0, cwd=None, env=None):
        result = subprocess.run(
            args,
            check=False,
            env=self.env if env is None else env,
            cwd=cwd or self.app,
            capture_output=True,
            text=True,
            timeout=150,
        )
        self.assertEqual(result.returncode, code, result.stdout + result.stderr)
        return result.stdout.strip()

    def jsl(self, *args, **kwargs):
        return self.invoke(JSL, *args, **kwargs)

    def info(self):
        return json.loads(self.jsl("info", "--json"))

    def check_runtime(self, runtime):
        data = self.info()
        self.assertEqual(data["node"], "none")
        self.assertEqual(data["runtime"], runtime)
        name, version = data["installed_manager"].split("@")
        self.assertEqual(name, runtime)
        self.assertIn(version, self.jsl("exec", "--no-sync", runtime, "--version"))
        self.jsl("env")
        binary = self.home / "shims" / runtime
        self.assertIn(version, self.invoke(binary, "--version"))
        self.assertFalse((self.home / "runtimes/node").exists())
        self.assertFalse((self.app / "jsloom.lock").exists())
        self.assertFalse((self.app / ".node-version").exists())
        self.assertEqual(json.loads(self.jsl("doctor", "--json"))["status"], "ready")
        return version

    def test_node_native_and_conflicting_init(self):
        self.jsl("init", "deno", "--manager", "pnpm", code=1)
        self.jsl("init", "bun", "--native", code=1)
        self.assertEqual(list(self.app.iterdir()), [])
        self.jsl("init")
        self.assertEqual(
            {f.name for f in self.app.iterdir()}, {"jsloom.lock", "package.json"}
        )
        self.assertEqual(self.info()["manager"], "jsloom")
        self.assertFalse((self.home / "runtimes").exists())
        self.jsl("init", "deno", code=1)
        self.assertFalse((self.app / "deno.json").exists())

    def test_deno_inspection_stays_local_and_respects_git_boundaries(self):
        config = self.app / "deno.jsonc"
        config.write_text(
            '{ // existing checkout\n "tasks": {"build": "deno run main.ts",}, }'
        )
        nested = self.app / "child"
        nested.mkdir()
        self.assertEqual(self.jsl("run", cwd=nested), "build")
        self.jsl("run", "--no-sync", "build", cwd=nested, code=1)
        (nested / ".git").mkdir()
        self.jsl("run", cwd=nested, code=1)
        self.assertFalse((self.home / "runtimes").exists())
        self.assertEqual(set(self.app.iterdir()), {config, nested})

    def test_init_does_not_clobber_standalone_sources(self):
        for runtime, source in [("deno", "main.ts"), ("bun", "tsconfig.json")]:
            path = self.app / source
            path.write_text("uncommitted work")
            self.jsl("init", runtime, code=1)
            self.assertEqual(path.read_text(), "uncommitted work")
            self.assertEqual(list(self.app.iterdir()), [path])
            path.unlink()
        self.assertFalse((self.home / "runtimes").exists())

    def test_deno(self):
        self.jsl("init", "deno")
        self.assertIn("dev", self.jsl("run").splitlines())
        self.assertFalse((self.app / "package.json").exists())
        config = self.app / "deno.json"
        data = json.loads(config.read_text())
        data["tasks"] = {
            "check": {"command": "deno run main.ts", "description": "check imports"},
            "exit": "deno eval 'Deno.exit(23)'",
        }
        config.write_text(json.dumps(data))
        (self.app / "main.ts").write_text(
            'import odd from "is-odd";\n'
            'const permission = await Deno.permissions.query({name:"write"});\n'
            "console.log(JSON.stringify([odd(3), Deno.args, permission.state]));\n"
        )
        self.jsl("run", "--no-sync", "check", code=1)
        self.jsl("add", "is-odd@3.0.1")
        self.assertTrue((self.app / "deno.lock").is_file())
        self.jsl("sync")
        version = self.check_runtime("deno")
        nested = self.app / "nested"
        nested.mkdir()
        args = ["two words", "--json", "$HOME"]
        result = self.jsl("run", "--no-sync", "--direct", "check", *args, cwd=nested)
        odd, received, permission = json.loads(result)
        self.assertTrue(odd)
        self.assertEqual(received, args)
        self.assertNotEqual(permission, "granted")
        self.jsl("run", "exit", code=23)
        self.assertEqual(self.info()["scripts"], ["check", "exit"])
        self.assertIn(
            str(self.app), {p["root"] for p in json.loads(self.jsl("scan", "--json"))}
        )
        original = self.standalone("deno", version, "task", "check", *args)
        self.assertEqual(json.loads(original), json.loads(result))
        self.invoke("git", "init", "-q")
        self.invoke("git", "add", "deno.json", "main.ts", "deno.lock")
        self.invoke(
            "git",
            "-c",
            "user.name=Test",
            "-c",
            "user.email=a@example.org",
            "commit",
            "-qm",
            "Deno fixture",
        )
        (self.app / "main.ts").write_text("Deno.exit(9);")
        self.assertTrue(json.loads(self.jsl("isolate", "--offline", "check"))[0])
        self.jsl("pin", f"deno@{version}", cwd=nested)
        self.assertEqual((self.app / ".deno-version").read_text().strip(), version)
        config.write_text(json.dumps({**json.loads(config.read_text()), "fmt": {}}))
        self.jsl("doctor", code=1)
        self.jsl("run", "--no-sync", "check", code=1)
        self.jsl("remove", "is-odd")
        self.assertNotIn("is-odd", json.loads(config.read_text()).get("imports", {}))
        self.assertFalse((self.app / "package.json").exists())
        self.assertFalse((self.home / "runtimes/node").exists())

    def test_deno_workspace(self):
        api = self.app / "packages/api"
        lib = self.app / "packages/lib"
        api.mkdir(parents=True)
        lib.mkdir()
        (self.app / "deno.jsonc").write_text(
            '{"workspace":["./packages/*"],"lock":{"path":"deps.lock"},'
            '"tasks":{"check":"echo root","shared":"echo inherited"},}'
        )
        config = api / "deno.json"
        config.write_text('{"tasks":{"check":"deno run main.ts"}}')
        (api / "main.ts").write_text('import odd from "is-odd"; console.log(odd(3));')
        sibling = lib / "package.json"
        sibling.write_text('{"name":"lib","scripts":{"check":"echo library"}}')
        self.jsl("sync", "--locked", cwd=api, code=1)
        self.assertFalse((self.home / "runtimes").exists())
        self.jsl("pin", "deno@2", cwd=lib)
        self.assertTrue((self.app / ".deno-version").is_file())
        self.jsl("add", "is-odd@3.0.1", cwd=api)
        self.assertIn("is-odd", json.loads(config.read_text())["imports"])
        lock = self.app / "deps.lock"
        original = lock.read_bytes()
        self.jsl("sync", "--offline", cwd=lib)
        self.assertEqual(self.jsl("run", "--no-sync", "check", cwd=api), "true")
        self.assertEqual(self.jsl("run", "--no-sync", "check", cwd=lib), "library")
        self.assertEqual(self.jsl("run", "--no-sync", "shared", cwd=api), "inherited")
        roots = [item["root"] for item in json.loads(self.jsl("scan", "--json"))]
        self.assertEqual(roots, [str(self.app)])
        sibling.write_text('{"name":"lib","dependencies":{"is-number":"7.0.0"}}')
        self.jsl("doctor", cwd=api, code=1)
        self.jsl("run", "--no-sync", "check", cwd=api, code=1)
        self.jsl("sync", "--locked", cwd=api, code=1)
        self.assertEqual(lock.read_bytes(), original)
        self.assertFalse((api / "deno.lock").exists())

    def test_bun(self):
        self.jsl("init", "bun")
        manifest = self.app / "package.json"
        data = json.loads(manifest.read_text())
        data["scripts"] = {"check": "bun check.ts"}
        manifest.write_text(json.dumps(data))
        (self.app / "check.ts").write_text(
            'import odd from "is-odd";\nconsole.log(odd(3), Bun.version);\n'
        )
        self.jsl("add", "is-odd@3.0.1")
        self.jsl("sync")
        version = self.check_runtime("bun")
        self.assertIn(f"true {version}", self.jsl("run", "--no-sync", "check"))
        original = self.standalone("bun", version, "run", "check")
        self.assertIn(f"true {version}", original)
        self.jsl("pin", f"bun@{version}")
        self.assertEqual((self.app / ".bun-version").read_text().strip(), version)
        self.jsl("remove", "is-odd")
        self.assertNotIn(
            "is-odd", json.loads(manifest.read_text()).get("dependencies", {})
        )
        self.assertTrue((self.app / "bun.lock").is_file())
        self.assertFalse((self.home / "runtimes/node").exists())

    def standalone(self, name, version, *args):
        spec, path = self.jsl("install", f"{name}@{version}").split(" ", 1)
        self.assertEqual(spec, f"{name}@{version}")
        env = dict(self.env, PATH=os.pathsep.join([path, self.env["PATH"]]))
        return self.invoke(name, *args, env=env)


if __name__ == "__main__":
    unittest.main()
