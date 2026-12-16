"""Real Linux integration checks: Python 3, Git, Node, npm, and a built jsl."""

import concurrent.futures
import json
import os
import selectors
import subprocess as sp
import tempfile
import unittest
from pathlib import Path

JSL = Path(os.environ.get("JSLOOM_BIN", "target/debug/jsl")).resolve()
REPO = Path(__file__).resolve().parents[1]


class ProjectCase(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.base = Path(tmp.name)
        self.app = self.base / "test app"
        self.app.mkdir()
        self.home = self.base / "jsloom"
        self.env = dict(
            os.environ, JSLOOM_HOME=str(self.home), npm_config_offline="true"
        )
        self.version = sp.check_output(
            ["node", "-p", "process.versions.node"], text=True
        ).strip()
        # Present the runner's real Node distribution under an isolated fnm
        # root, including when setup-node installed it outside a manager.
        prefix = Path(
            sp.check_output(["node", "-p", "process.execPath"], text=True).strip()
        ).parents[1]
        fnm = self.base / "fnm"
        installation = fnm / "node-versions" / f"v{self.version}" / "installation"
        installation.mkdir(parents=True)
        for folder in ["bin", "lib", "include"]:
            (installation / folder).symlink_to(prefix / folder)
        self.env.update(
            FNM_DIR=str(fnm), JSLOOM_MANAGED_ONLY="0", NVM_DIR=str(self.base / "nvm")
        )
        (self.app / ".node-version").write_text(self.version)
        self.manifest = self.app / "package.json"

    def jsl(self, *args, cwd=None, code=0):
        result = sp.run(
            [JSL, *args],
            check=False,
            cwd=cwd or self.app,
            env=self.env,
            capture_output=True,
            text=True,
            timeout=45,
        )
        self.assertEqual(result.returncode, code, result.stderr)
        return result


class AgentTests(ProjectCase):
    def setUp(self):
        super().setUp()
        self.manifest.write_text(
            json.dumps(
                {
                    "name": "integration",
                    "private": True,
                    "workspaces": ["tools/*"],
                    "scripts": {
                        "ok": "node -p process.version",
                        "fail": 'node -e "process.exit(19)"',
                    },
                }
            )
        )
        tool = self.app / "tools" / "demo"
        tool.mkdir(parents=True)
        (tool / "package.json").write_text(
            json.dumps(
                {
                    "name": "demo",
                    "version": "1.0.0",
                    "bin": {"demo": "bin.cjs"},
                }
            )
        )
        script = tool / "bin.cjs"
        script.write_text(
            "#!/usr/bin/env node\nconsole.log(process.pid);process.stdin.resume();\n"
        )
        script.chmod(0o755)

    def test_concurrent_cold_start_and_stale_guard(self):
        with concurrent.futures.ThreadPoolExecutor(max_workers=6) as pool:
            runs = list(pool.map(lambda _: self.jsl("run", "ok"), range(6)))
        self.assertTrue(all("v" + self.version in r.stdout for r in runs))
        self.assertEqual(sum("jsl: syncing" in r.stderr for r in runs), 1)
        self.assertFalse((self.home / "runtimes/node").exists())
        self.jsl("run", "--no-sync", "fail", code=19)
        self.manifest.write_text(self.manifest.read_text() + "\n")
        self.jsl("run", "--no-sync", "ok", code=1)
        self.assertEqual(
            json.loads(self.jsl("info", "--json").stdout)["status"], "inputs changed"
        )
        self.assertIn("v" + self.version, self.jsl("run", "ok").stdout)

    def test_missing_tree_is_not_rescued_by_an_unrelated_pnp_marker(self):
        self.jsl("sync")
        modules = self.app / "node_modules"
        saved = self.app / "saved"
        modules.rename(saved)
        (self.app / ".pnp.cjs").touch()
        self.jsl("run", "--no-sync", "ok", code=1)
        for command, code in [("info", 0), ("doctor", 1)]:
            result = self.jsl(command, "--json", code=code)
            self.assertEqual(
                json.loads(result.stdout)["status"], "missing dependencies"
            )
            self.assertEqual(result.stderr, "")
        self.jsl("doctor", "--all", code=1)
        self.jsl("doctor", "--all", "--json", code=1)
        saved.rename(modules)
        self.jsl("doctor", "--all")
        self.assertIn("v" + self.version, self.jsl("run", "--no-sync", "ok").stdout)

    def test_invalid_launch_never_runs_install_hooks(self):
        data = json.loads(self.manifest.read_text())
        data["scripts"]["postinstall"] = "touch installed"
        self.manifest.write_text(json.dumps(data))
        for args, code in [
            (["exec", "../tool"], 1),
            (["run", "absent"], 1),
            (["run", "--prepare"], 2),
            (["run", "--direct"], 2),
            (["run", "--prepare", "--no-sync", "ok"], 2),
            (["exec", "--no-sync", "--prepare", "demo"], 2),
        ]:
            self.jsl(*args, code=code)
            self.assertFalse((self.app / "installed").exists(), args)
            self.assertFalse((self.app / "package-lock.json").exists(), args)
        self.jsl("run", "ok")
        self.assertTrue((self.app / "installed").exists())

    def test_cleanup_rejects_malformed_duration_before_removing_anything(self):
        self.jsl("sync")
        self.jsl("clean", "--inactive", "0dd", "--apply", code=2)
        self.assertIn("v" + self.version, self.jsl("run", "--no-sync", "ok").stdout)

    def test_direct_workspace_arguments_environment_and_fallback(self):
        member = self.app / "tools" / "demo"
        package = member / "package.json"
        data = json.loads(package.read_text())
        data["scripts"] = {
            "args": "node args.cjs fixed",
            "local": "demo fixed",
            "prechain": "echo before",
            "chain": "node args.cjs",
            "postchain": "echo after",
            "shell": "node args.cjs 'two words' && echo complete",
        }
        package.write_text(json.dumps(data))
        (member / "args.cjs").write_text(
            "console.log(JSON.stringify([process.cwd(), process.env.INIT_CWD, "
            "process.env.npm_lifecycle_event, ...process.argv.slice(2)]))"
        )
        (member / "bin.cjs").write_text(
            "#!/usr/bin/env node\nconsole.log(JSON.stringify(process.argv.slice(2)))\n"
        )
        nested = member / "src"
        nested.mkdir()
        args = ["two words", "; exit 22", "$(echo hi)", "--flag", ""]
        self.jsl("sync")
        result = self.jsl("run", "--direct", "args", *args, cwd=nested)
        self.assertEqual(
            json.loads(result.stdout),
            [str(member), str(nested), "args", "fixed", *args],
        )
        result = self.jsl("run", "--direct", "local", *args, cwd=member)
        self.assertEqual(json.loads(result.stdout), ["fixed", *args])
        chain = self.jsl("run", "--direct", "chain", cwd=member).stdout.splitlines()
        self.assertLess(chain.index("before"), chain.index("after"))
        shell = self.jsl("run", "--direct", "shell", cwd=member).stdout.splitlines()
        self.assertEqual(json.loads(shell[-2])[-1], "two words")
        self.assertEqual(shell[-1], "complete")
        self.jsl("run", "--direct", "fail", code=19)
        package.write_text(package.read_text() + "\n")
        self.jsl("run", "--direct", "--no-sync", "args", cwd=member, code=1)

    def test_exact_bundled_npm_pin_works_offline_without_bypassing_checksums(self):
        npm = sp.check_output(["npm", "--version"], text=True).strip()
        data = json.loads(self.manifest.read_text())
        data["packageManager"] = f"npm@{npm}"
        self.manifest.write_text(json.dumps(data))
        self.jsl("sync")
        self.assertIn("v" + self.version, self.jsl("run", "--no-sync", "ok").stdout)
        self.assertFalse((self.home / "managers").exists())
        data["packageManager"] += "+sha512." + "0" * 128
        self.manifest.write_text(json.dumps(data))
        self.assertIn(
            "not installed", self.jsl("run", "--no-sync", "ok", code=1).stderr
        )

    def test_no_sync_does_not_bootstrap_tools(self):
        self.assertEqual(set(self.jsl("run").stdout.splitlines()), {"ok", "fail"})
        self.env["JSLOOM_MANAGED_ONLY"] = "1"
        self.jsl("run", "--no-sync", "ok", code=1)
        self.assertFalse((self.home / "cache").exists())
        self.env["JSLOOM_MANAGED_ONLY"] = "0"
        (self.app / "bun.lock").touch()
        self.jsl("run", "--no-sync", "ok", code=1)
        self.assertFalse((self.home / "runtimes").exists())

    def test_exec_replaces_jsl_and_excludes_mutation_not_readers(self):
        self.jsl("sync")
        with sp.Popen(
            [JSL, "exec", "demo"],
            cwd=self.app,
            env=self.env,
            stdin=sp.PIPE,
            stdout=sp.PIPE,
            text=True,
        ) as child:
            try:
                with selectors.DefaultSelector() as selector:
                    selector.register(child.stdout, selectors.EVENT_READ)
                    self.assertTrue(
                        selector.select(timeout=15), "local CLI did not start"
                    )
                self.assertEqual(child.stdout.readline().strip(), str(child.pid))
                self.jsl("run", "--no-sync", "ok")
                self.jsl("sleep", "--apply", code=1)
                self.jsl("gc", "--apply", code=1)
                self.jsl("sync", code=1)
                self.assertTrue((self.app / "node_modules" / ".bin" / "demo").exists())
            finally:
                child.stdin.close()
                if child.poll() is None:
                    child.terminate()
        self.jsl("sleep", "--apply")
        self.assertFalse((self.app / "node_modules").exists())

    def test_worktrees_outside_scan_share_metadata_not_state(self):
        first, second = self.base / "main", self.base / "outside"
        sp.run(["git", "clone", "-q", "--no-hardlinks", str(REPO), first], check=True)
        sp.run(
            ["git", "-C", first, "worktree", "add", "-q", "--detach", second, "HEAD"],
            check=True,
        )
        for path in (first, second):
            (path / "package.json").write_bytes(self.manifest.read_bytes())
            (path / ".node-version").write_text(self.version)
        data = json.loads(self.jsl("worktrees", "--json", cwd=second / "src").stdout)
        self.assertEqual({r["root"] for r in data}, {str(first), str(second)})
        self.assertEqual({r["checkout"]["linked"] for r in data}, {False, True})
        self.assertEqual(len({r["checkout"]["common"] for r in data}), 1)
        scoped = json.loads(self.jsl("scan", "--json").stdout)
        self.assertEqual([entry["root"] for entry in scoped], [str(self.app)])
        cached = json.loads(self.jsl("list", "--cached", "--json").stdout)
        self.assertEqual(
            {entry["root"] for entry in cached},
            {str(self.app), str(first), str(second)},
        )
        self.assertFalse((self.home / "runtimes").exists())
        self.jsl("run", "ok", cwd=second)
        self.assertFalse((first / "package-lock.json").exists())
        self.assertEqual(
            json.loads(self.jsl("info", "--json", cwd=first).stdout)["status"],
            "not synced",
        )


if __name__ == "__main__":
    unittest.main(verbosity=2)
