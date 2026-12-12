"""Real Linux integration checks: Python 3, Git, Node, npm, and a built nv."""

import concurrent.futures
import json
import os
import selectors
import subprocess as sp
import tempfile
import unittest
from pathlib import Path

NV = Path(os.environ.get("NV_BIN", "target/debug/nv")).resolve()
REPO = Path(__file__).resolve().parents[1]


class ProjectCase(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.base = Path(tmp.name)
        self.app = self.base / "test app"
        self.app.mkdir()
        self.home = self.base / "nv"
        self.env = dict(os.environ, NV_HOME=str(self.home), npm_config_offline="true")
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
            FNM_DIR=str(fnm), NV_MANAGED_ONLY="0", NVM_DIR=str(self.base / "nvm")
        )
        (self.app / ".node-version").write_text(self.version)
        self.manifest = self.app / "package.json"

    def nv(self, *args, cwd=None, code=0):
        result = sp.run(
            [NV, *args],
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
            runs = list(pool.map(lambda _: self.nv("run", "ok"), range(6)))
        self.assertTrue(all("v" + self.version in r.stdout for r in runs))
        self.assertEqual(sum("nv: syncing" in r.stderr for r in runs), 1)
        self.assertFalse((self.home / "runtimes/node").exists())
        self.nv("run", "--no-sync", "fail", code=19)
        self.manifest.write_text(self.manifest.read_text() + "\n")
        self.nv("run", "--no-sync", "ok", code=1)
        self.assertEqual(
            json.loads(self.nv("info", "--json").stdout)["status"], "inputs changed"
        )
        self.assertIn("v" + self.version, self.nv("run", "ok").stdout)

    def test_no_sync_does_not_bootstrap_tools(self):
        self.assertEqual(set(self.nv("run").stdout.splitlines()), {"ok", "fail"})
        self.env["NV_MANAGED_ONLY"] = "1"
        self.nv("run", "--no-sync", "ok", code=1)
        self.assertFalse((self.home / "cache").exists())
        self.env["NV_MANAGED_ONLY"] = "0"
        (self.app / "bun.lock").touch()
        self.nv("run", "--no-sync", "ok", code=1)
        self.assertFalse((self.home / "runtimes").exists())

    def test_exec_replaces_nv_and_excludes_mutation_not_readers(self):
        self.nv("sync")
        with sp.Popen(
            [NV, "exec", "demo"],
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
                self.nv("run", "--no-sync", "ok")
                self.nv("sleep", "--apply", code=1)
                self.nv("gc", "--apply", code=1)
                self.nv("sync", code=1)
                self.assertTrue((self.app / "node_modules" / ".bin" / "demo").exists())
            finally:
                child.stdin.close()
                if child.poll() is None:
                    child.terminate()
        self.nv("sleep", "--apply")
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
        data = json.loads(self.nv("worktrees", "--json", cwd=second / "src").stdout)
        self.assertEqual({r["root"] for r in data}, {str(first), str(second)})
        self.assertEqual({r["checkout"]["linked"] for r in data}, {False, True})
        self.assertEqual(len({r["checkout"]["common"] for r in data}), 1)
        scoped = json.loads(self.nv("scan", "--json").stdout)
        self.assertEqual([entry["root"] for entry in scoped], [str(self.app)])
        cached = json.loads(self.nv("list", "--cached", "--json").stdout)
        self.assertEqual(
            {entry["root"] for entry in cached},
            {str(self.app), str(first), str(second)},
        )
        self.assertFalse((self.home / "runtimes").exists())
        self.nv("run", "ok", cwd=second)
        self.assertFalse((first / "package-lock.json").exists())
        self.assertEqual(
            json.loads(self.nv("info", "--json", cwd=first).stdout)["status"],
            "not synced",
        )


if __name__ == "__main__":
    unittest.main(verbosity=2)
