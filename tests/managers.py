"""Real public-registry migration cycles. Requires npm, pnpm, Yarn Classic and Bun."""

import hashlib
import json
import shutil
import subprocess
import sys
import unittest

from agents import ProjectCase

CONSUMER = """
const assert = require("node:assert/strict");
const odd = require("is-odd");
const fromOdd = require("node:module").createRequire(require.resolve("is-odd"));
assert.equal(require("is-odd/package.json").version, "3.0.1");
assert.equal(fromOdd("is-number/package.json").version, "6.0.0");
assert.equal(odd("3"), true);
assert.equal(odd(4), false);
assert.equal(fromOdd("is-number")("3.5"), true);
assert.equal(fromOdd("is-number")(" "), false);
console.log("consumer passed");
"""
MANIFEST = {
    "name": "manager-cycle",
    "version": "1.0.0",
    "private": True,
    "scripts": {"check": "node consumer.cjs", "postinstall": "node postinstall.cjs"},
    "dependencies": {"is-odd": "3.0.1"},
}
POSTINSTALL = (
    "require('node:fs').writeFileSync("
    "'postinstall-ran', process.env.npm_lifecycle_event + '\\n');\n"
)
LOCKFILE = {
    "npm": "package-lock.json",
    "pnpm": "pnpm-lock.yaml",
    "yarn": "yarn.lock",
    "bun": "bun.lock",
}


class ManagerCycle(ProjectCase):
    manager = "npm"

    def setUp(self):
        super().setUp()
        if self.manager == "bun":
            prefix = self.base / "bun"
            (prefix / "bin").mkdir(parents=True)
            (prefix / "bin/bun").symlink_to(shutil.which("bun"))
            self.env["BUN_INSTALL"] = str(prefix)
        home = self.base / "user"
        for folder in (".cache", ".config", "share"):
            (home / folder).mkdir(parents=True)
        (home / "npmrc").touch()
        self.env.pop("npm_config_offline", None)
        for name in ("NODE_ENV", "npm_config_production", "npm_config_omit"):
            self.env.pop(name, None)
        self.env.update(
            HOME=str(home),
            XDG_CACHE_HOME=str(home / ".cache"),
            XDG_CONFIG_HOME=str(home / ".config"),
            XDG_DATA_HOME=str(home / "share"),
            npm_config_cache=str(home / ".cache/npm"),
            npm_config_userconfig=str(home / "npmrc"),
            npm_config_audit="false",
            npm_config_fund="false",
            npm_config_update_notifier="false",
            YARN_CACHE_FOLDER=str(home / ".cache/yarn"),
            YARN_ENABLE_TELEMETRY="0",
            BUN_INSTALL_CACHE_DIR=str(home / ".cache/bun"),
            NO_UPDATE_NOTIFIER="1",
            CI="1",
        )
        self.manifest.write_text(json.dumps(MANIFEST, indent=2) + "\n")
        (self.app / "consumer.cjs").write_text(CONSUMER)
        (self.app / "postinstall.cjs").write_text(POSTINSTALL)
        self.lock = self.app / "jsloom.lock"
        self.source = self.app / LOCKFILE[self.manager]
        self.modules = self.app / "node_modules"

    def command(self, root, *args):
        result = subprocess.run(
            args,
            check=False,
            cwd=root,
            env=self.env,
            capture_output=True,
            text=True,
            timeout=120,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        return result.stdout

    def install(self, manager, root, *, frozen=False):
        args = ["install", "--ignore-scripts"]
        if frozen:
            if manager == "npm":
                args[0] = "ci"
            else:
                args.append("--frozen-lockfile")
        self.command(root, manager, *args)
        self.assertIn(
            "consumer passed", self.command(root, manager, "run", "check").splitlines()
        )

    def jsl_json(self, *args):
        return json.loads(self.jsl(*args, "--json").stdout)

    def snapshot(self):
        """Every project file outside the installed dependency tree, by bytes."""
        files = {}
        for path in sorted(self.app.rglob("*")):
            rel = path.relative_to(self.app)
            if rel.parts[0] == "node_modules" or path.is_symlink():
                continue
            if path.is_file():
                files[str(rel)] = path.read_bytes()
        return files

    def test_offline_native_install_from_yarn_with_punctuation(self):
        if self.manager != "yarn":
            self.skipTest("Yarn Classic cache")
        self.manifest.write_text(
            json.dumps({"private": True, "dependencies": {"ipaddr.js": "1.9.1"}})
        )
        self.command(self.app, "yarn", "install", "--ignore-scripts")
        self.modules.rename(self.base / "original")
        self.jsl("migrate")
        self.jsl("sync", "--locked", "--offline")
        result = self.jsl("node", "-p", "require('ipaddr.js').parse('::1').kind()")
        self.assertEqual(result.stdout.strip(), "ipv6")

    def test_pnpm_peer_hosts_keep_their_identity(self):
        if self.manager != "pnpm":
            self.skipTest("pnpm snapshot format")
        self.manifest.write_text(
            json.dumps(
                {
                    "name": "peer-consumer",
                    "private": True,
                    "scripts": {"check": "node peer.cjs"},
                    "dependencies": {"react-dom": "18.3.1", "debug": "2.6.9"},
                }
            )
        )
        (self.app / "peer.cjs").write_text(
            "const resolve = require('node:module').createRequire(require.resolve('react-dom'));\n"
            "const assert = require('node:assert/strict');\n"
            "assert.strictEqual(resolve('react'), require('react'));\n"
            "assert.equal(require('react').version, '18.3.1');\n"
            "assert.equal(typeof require('debug'), 'function');\n"
            "console.log(require('react-dom/server').renderToStaticMarkup(require('react').createElement('p', null, 'ok')));"
        )
        self.command(self.app, "pnpm", "install", "--lockfile-only", "--ignore-scripts")
        original = self.source.read_bytes()
        self.assertEqual(
            self.jsl("run", "--prepare", "--direct", "check").stdout.strip(),
            "<p>ok</p>",
        )
        self.assertEqual(self.source.read_bytes(), original)
        self.jsl("migrate", "--verify")
        self.jsl("sync", "--locked", "--offline")
        self.assertEqual(
            self.jsl("run", "--no-sync", "check").stdout.strip(), "<p>ok</p>"
        )

    def test_native_ranges_and_aliases_resolve_independently(self):
        if self.manager != "npm":
            self.skipTest("native public registry resolution")
        self.manifest.unlink()
        self.jsl("init", "--native")
        self.jsl("add", "is-odd@3.0.1", "is-number@7.0.0", "legacy@npm:is-number@5.0.0")
        output = self.jsl(
            "node",
            "-e",
            "const load = require('node:module').createRequire(require.resolve('is-odd'));"
            "console.log(require('is-number/package.json').version,require('legacy/package.json').version,load('is-number/package.json').version);",
        )
        self.assertEqual(output.stdout.strip(), "7.0.0 5.0.0 6.0.0")
        self.assertIn("legacy 5.0.0 ->", self.jsl("outdated", code=1).stdout)

    def test_alias_identity_survives_real_lock_and_offline_install(self):
        manifest = {
            "private": True,
            "dependencies": {
                "legacy": "npm:is-number@5.0.0",
                "is-number": "7.0.0",
                "codec": "npm:@jridgewell/sourcemap-codec@1.5.5",
            },
        }
        self.manifest.write_text(json.dumps(manifest))
        self.command(self.app, self.manager, "install", "--ignore-scripts")
        original = self.source.read_bytes()
        consumer = (
            "const assert=require('node:assert/strict');"
            "assert.equal(require('legacy/package.json').name,'is-number');"
            "assert.equal(require('legacy/package.json').version,'5.0.0');"
            "assert.equal(require('is-number/package.json').version,'7.0.0');"
            "assert.equal(require('codec').encode([[[0]]]),'A');"
        )
        self.command(self.app, "node", "-e", consumer)
        self.modules.rename(self.base / "original")
        self.jsl("migrate", "--verify")
        self.jsl("sync", "--offline")
        self.command(self.app, "node", "-e", consumer)
        self.assertEqual(self.source.read_bytes(), original)
        self.jsl("remove", "legacy")
        self.assertFalse((self.modules / "legacy").exists())
        self.assertTrue((self.modules / "is-number").is_dir())

    def test_bun_manager_preserves_node_for_node_projects(self):
        if self.manager != "bun":
            self.skipTest("Bun running a Node script")
        self.manifest.unlink()
        self.jsl("init", "node", "--manager", "bun")
        data = json.loads(self.manifest.read_text())
        self.assertTrue(data["packageManager"].startswith("bun@"))
        data["scripts"]["version"] = "node -p process.versions.node"
        self.manifest.write_text(json.dumps(data))
        self.assertIn(self.version, self.jsl("run", "version").stdout.splitlines())
        report = self.jsl_json("doctor")
        self.assertEqual(report["runtime"], "node")
        self.assertEqual(report["installed_node"], self.version)
        self.assertTrue(report["installed_manager"].startswith("bun@"))
        self.assertFalse(self.lock.exists())

    def test_cycle(self):
        self.install(self.manager, self.app)
        self.assertFalse((self.app / "postinstall-ran").exists())
        original = self.snapshot()
        self.assertIn(self.source.name, original)

        plan = self.jsl_json("migrate", "--dry-run", "--verify")
        self.assertEqual(
            (plan["from"], plan["to"], plan["packages"], plan["active_packages"]),
            (LOCKFILE[self.manager], "jsloom.lock", 2, 2),
        )
        self.assertTrue(
            plan["dry_run"] and plan["verified"] and plan["move_node_modules"]
        )
        self.assertEqual(plan["requires_build"], ["root"])
        self.assertFalse(self.lock.exists())
        self.assertEqual(self.snapshot(), original)

        report = self.jsl_json("migrate", "--verify")
        self.assertFalse(report["dry_run"])
        self.assertTrue(report["verified"])
        self.assertEqual(report["packages"], 2)
        self.assertEqual(
            report["source_sha256"],
            hashlib.sha256(self.source.read_bytes()).hexdigest(),
        )
        self.assertEqual(report["requires_build"], ["root"])
        self.assertTrue(self.lock.exists())
        self.assertEqual(set(self.snapshot()) - set(original), {"jsloom.lock"})
        for name, body in original.items():
            self.assertEqual(self.app.joinpath(name).read_bytes(), body, name)
        self.assertEqual(self.jsl_json("info")["manager"], "jsloom")

        self.jsl("sync", "--locked", code=1)
        self.assertTrue((self.modules / "is-odd/package.json").is_file())

        aside = self.base / "manager-modules"
        self.modules.rename(aside)
        self.jsl("sync", "--locked", code=1)
        self.assertFalse(self.modules.exists())
        self.assertFalse((self.app / "postinstall-ran").exists())
        self.jsl("sync", "--locked", "--allow-build", "root")
        self.assertEqual((self.app / "postinstall-ran").read_text(), "postinstall\n")
        self.assertEqual(self.jsl_json("doctor")["status"], "ready")
        self.assertIn(
            "consumer passed",
            self.command(self.app, self.manager, "run", "check").splitlines(),
        )
        self.assertIn("consumer passed", self.jsl("run", "--no-sync", "check").stdout)
        self.assertTrue((aside / "is-odd/package.json").is_file())
        self.assertEqual(
            json.loads((aside / "is-odd/package.json").read_text())["version"], "3.0.1"
        )
        native = self.snapshot()
        lock_bytes = self.lock.read_bytes()

        bun_dir = self.base / "export" / "bun"
        bun_dir.mkdir(parents=True)
        self.jsl("export", "--manager", "bun", "--output-dir", bun_dir, code=1)
        self.assertEqual(list(bun_dir.iterdir()), [])

        for target in ("npm", "pnpm", "yarn"):
            with self.subTest(export=target):
                directory = self.base / "export" / target
                directory.mkdir(parents=True)
                args = ["export", "--manager", target, "--output-dir", directory]
                self.jsl(*args, "--dry-run")
                self.assertEqual(list(directory.iterdir()), [])
                self.jsl(*args)
                exported = directory / LOCKFILE[target]
                self.assertTrue(exported.is_file())
                before = exported.read_bytes()
                self.jsl(*args, code=1)
                self.assertEqual(exported.read_bytes(), before)
                shutil.copy(self.app / "package.json", directory)
                shutil.copy(self.app / "consumer.cjs", directory)
                self.install(target, directory, frozen=True)
                self.assertEqual(exported.read_bytes(), before)
        self.assertEqual(self.lock.read_bytes(), lock_bytes)
        self.assertEqual(self.snapshot(), native)

        rolled = self.jsl_json("migrate", "--rollback", "--dry-run")
        self.assertEqual(
            (rolled["from"], rolled["to"]), ("jsloom.lock", LOCKFILE[self.manager])
        )
        self.assertTrue(self.lock.exists())
        self.jsl("migrate", "--rollback")
        self.assertFalse(self.lock.exists())
        for name, body in original.items():
            self.assertEqual((self.app / name).read_bytes(), body, name)
        manager = self.jsl_json("info")["manager"]
        self.assertEqual(manager.split("@")[0], self.manager)
        self.jsl("migrate", "--rollback", code=1)
        self.assertFalse(self.lock.exists())
        self.assertIn("consumer passed", self.jsl("run", "check").stdout)
        for name, body in original.items():
            self.assertEqual((self.app / name).read_bytes(), body, name)

        shutil.rmtree(self.modules)
        self.install(self.manager, self.app, frozen=True)
        self.assertEqual(self.source.read_bytes(), original[self.source.name])


if __name__ == "__main__":
    if len(sys.argv) != 2 or sys.argv[1] not in LOCKFILE:
        raise SystemExit("usage: managers.py npm|pnpm|yarn|bun")
    ManagerCycle.manager = sys.argv.pop()
    unittest.main(verbosity=2)
