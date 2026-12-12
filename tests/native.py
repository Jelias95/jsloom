"""Offline end-to-end tests using local npm-format tarballs and real Node."""

import base64
import hashlib
import io
import json
import shutil
import sqlite3
import tarfile
import unittest

from agents import ProjectCase


class NativeTests(ProjectCase):
    def setUp(self):
        super().setUp()
        self.lock = self.app / "nv.lock"
        self.source = self.app / "package-lock.json"
        self.modules = self.app / "node_modules"
        self.env["HTTPS_PROXY"] = "http://127.0.0.1:1"
        self.env["NO_PROXY"] = ""

    def fixture(self, *, extra=None, link=False):
        metadata = {
            "name": "@sample/tool",
            "version": "1.2.3",
            "bin": {"hello": "cli.cjs"},
        }
        files = {
            "package.json": json.dumps(metadata),
            "cli.cjs": "#!/usr/bin/env node\nconsole.log(JSON.stringify(process.argv.slice(2)))\n",
        }
        files.update(extra or {})
        stream = io.BytesIO()
        with tarfile.open(fileobj=stream, mode="w:gz") as tar:
            for name, body in files.items():
                entry = tarfile.TarInfo("tool v1.2/" + name)
                data = body.encode()
                entry.size = len(data)
                tar.addfile(entry, io.BytesIO(data))
            if link:
                entry = tarfile.TarInfo("tool v1.2/redirect")
                entry.type = tarfile.SYMTYPE
                entry.linkname = "../../unrelated"
                tar.addfile(entry)
        archive = stream.getvalue()
        digest = hashlib.sha512(archive)
        cached = self.home / "store" / "sha512" / (digest.hexdigest() + ".tgz")
        cached.parent.mkdir(parents=True, exist_ok=True)
        cached.write_bytes(archive)
        record = {
            "version": "1.2.3",
            "integrity": "sha512-" + base64.b64encode(digest.digest()).decode(),
            "resolved": "https://registry.npmjs.org/@sample/tool/-/tool-1.2.3.tgz",
        }
        root = {"dependencies": {"@sample/tool": "^1.0.0"}}
        self.source.write_text(
            json.dumps(
                {
                    "lockfileVersion": 3,
                    "packages": {"": root, "node_modules/@sample/tool": record},
                }
            )
        )
        self.manifest.write_text(json.dumps({**root, "scripts": {"test": "hello"}}))
        return cached

    def test_preview_migrate_launch_sleep_restore_and_rollback(self):
        cache = self.fixture()
        before = {f: f.read_bytes() for f in self.app.iterdir()}
        plan = json.loads(self.nv("migrate", "--dry-run", "--json").stdout)
        self.assertEqual(plan["packages"], 1)
        self.assertEqual(before, {f: f.read_bytes() for f in self.app.iterdir()})
        self.nv("migrate")
        self.assertEqual(json.loads(self.nv("info", "--json").stdout)["manager"], "nv")
        args = ["a b", "--flag", "$(echo nope)", "it's fine"]
        self.assertEqual(json.loads(self.nv("run", "test", "--", *args).stdout), args)
        self.assertEqual(
            json.loads(self.nv("exec", "--no-sync", "hello", *args).stdout), args
        )
        (self.modules / "@sample/tool/cli.cjs").write_text("broken")
        self.nv("sleep", "--apply")
        self.assertFalse(self.modules.exists())
        self.assertTrue(cache.is_file())
        self.assertEqual(json.loads(self.nv("run", "test", "ok").stdout), ["ok"])
        self.nv("migrate", "--rollback", "--dry-run")
        self.assertTrue(self.lock.exists())
        self.nv("migrate", "--rollback")
        self.assertFalse(self.lock.exists())
        self.assertEqual(json.loads(self.nv("info", "--json").stdout)["manager"], "npm")
        self.assertEqual(before, {f: f.read_bytes() for f in before})

    def test_worktrees_share_only_on_request_and_reject_damaged_content(self):
        self.fixture()
        self.nv("migrate")
        other = self.base / "second"
        shutil.copytree(self.app, other)
        self.nv("sync", "--offline", "--hardlink")
        self.nv("sync", "--offline", "--hardlink", cwd=other)
        a = self.modules / "@sample/tool/cli.cjs"
        b = other / "node_modules/@sample/tool/cli.cjs"
        self.assertTrue(a.samefile(b))
        self.assertEqual(a.stat().st_mode & 0o222, 0)
        self.assertEqual(self.nv("exec", "--no-sync", "hello").stdout.strip(), "[]")
        self.nv("sync", "--offline", cwd=other)
        self.assertFalse(a.samefile(b))
        a.chmod(0o755)
        a.write_text("damaged")
        a.chmod(0o555)
        self.nv("sync", "--hardlink", "--offline", cwd=other, code=1)
        self.assertEqual(
            self.nv("exec", "--no-sync", "hello", cwd=other).stdout.strip(), "[]"
        )

    def test_registry_failure_restores_files_and_last_working_install(self):
        self.fixture()
        self.nv("migrate")
        self.nv("sync", "--offline")
        before = {file: file.read_bytes() for file in (self.manifest, self.lock)}
        with sqlite3.connect(self.home / "registry.db") as db:
            db.execute(
                "CREATE TRIGGER fail_record BEFORE UPDATE OF stamp ON projects "
                "BEGIN SELECT RAISE(ABORT, 'cannot commit'); END"
            )
        db.close()
        self.assertIn("cannot commit", self.nv("remove", "@sample/tool", code=1).stderr)
        self.assertEqual(before, {file: file.read_bytes() for file in before})
        self.assertEqual(self.nv("exec", "--no-sync", "hello").stdout.strip(), "[]")

    def test_locked_drift_and_offline_miss_do_not_publish(self):
        archive = self.fixture()
        self.nv("migrate")
        lock = self.lock.read_bytes()
        archive.unlink()
        self.assertIn("not cached", self.nv("sync", "--offline", code=1).stderr)
        self.manifest.write_text("{}")
        self.nv("sync", "--locked", code=1)
        self.assertEqual(self.lock.read_bytes(), lock)
        self.assertFalse(self.modules.exists())

    def test_stale_migration_does_not_touch_unmanaged_install(self):
        self.fixture()
        self.modules.mkdir()
        sentinel = self.modules / "unsaved"
        sentinel.write_text("keep")
        original = self.manifest.read_bytes()
        self.manifest.write_text("{}")
        self.nv("migrate", code=1)
        self.assertFalse(self.lock.exists())
        self.manifest.write_bytes(original)
        plan = json.loads(self.nv("migrate", "--dry-run", "--json").stdout)
        self.assertTrue(plan["move_node_modules"])
        self.nv("migrate")
        self.nv("sync", code=1)
        self.assertEqual(sentinel.read_text(), "keep")
        self.source.write_bytes(self.source.read_bytes() + b"\n")
        self.nv("migrate", "--rollback", code=1)
        self.assertTrue(self.lock.exists())

    def test_forged_marker_cannot_authorize_replacement(self):
        self.fixture()
        self.nv("migrate")
        self.nv("sync")
        self.modules.rename(self.app / "original")
        self.modules.mkdir()
        (self.modules / ".nv-installed").touch()
        sentinel = self.modules / "local"
        sentinel.write_text("unsaved")
        self.nv("sync", code=1)
        self.assertEqual(sentinel.read_text(), "unsaved")

    def test_dependency_removal_blocks_lossy_rollback(self):
        self.fixture()
        self.nv("migrate")
        self.nv("sync")
        self.nv("remove", "@sample/tool")
        self.assertFalse((self.modules / ".bin/hello").exists())
        self.nv("migrate", "--rollback", code=1)
        self.assertTrue(self.lock.exists())

    def test_refuses_unsupported_sources_without_writing_a_lock(self):
        self.fixture()
        lock = json.loads(self.source.read_text())
        package = lock["packages"]["node_modules/@sample/tool"]
        package["resolved"] = (
            "https://registry.npmjs.org/different/-/different-1.2.3.tgz"
        )
        self.source.write_text(json.dumps(lock))
        self.nv("migrate", code=1)
        self.assertFalse(self.lock.exists())
        self.assertFalse(self.modules.exists())

    def test_integrity_failure_preserves_ready_install(self):
        cache = self.fixture()
        self.nv("migrate")
        self.nv("sync")
        cache.write_bytes(b"corrupted")
        self.assertIn("integrity", self.nv("sync", code=1).stderr)
        self.assertEqual(self.nv("exec", "--no-sync", "hello").stdout.strip(), "[]")

    def test_rejects_builds_and_links_discovered_in_archive(self):
        for files, link in [({"binding.gyp": "{}"}, False), ({}, True)]:
            with self.subTest(files=files, link=link):
                self.fixture(extra=files, link=link)
                self.nv("migrate")
                self.nv("sync", code=1)
                self.assertFalse(self.modules.exists())
                self.nv("migrate", "--rollback")

    def test_verified_preview_rejects_unreported_build_before_migration(self):
        self.fixture(extra={"binding.gyp": "{}"})
        self.nv("migrate", "--dry-run")
        self.nv("migrate", "--verify", code=1)
        self.assertFalse(self.lock.exists())
        self.assertFalse(self.modules.exists())

    def test_bun_optional_peer_can_be_absent_but_required_peer_cannot(self):
        self.fixture()
        packages = json.loads(self.source.read_text())["packages"]
        self.source.unlink()
        metadata = {"peerDependencies": {"@sample/server": "^2.4.0"}}
        bun = {
            "lockfileVersion": 2,
            "workspaces": {"": packages[""]},
            "packages": {
                "@sample/tool": [
                    "@sample/tool@1.2.3",
                    "",
                    metadata,
                    packages["node_modules/@sample/tool"]["integrity"],
                ]
            },
        }
        source = self.app / "bun.lock"
        source.write_text(json.dumps(bun))
        self.assertIn("missing @sample/server", self.nv("migrate", code=1).stderr)
        metadata["optionalPeers"] = ["@sample/server"]
        source.write_text(json.dumps(bun))
        self.nv("migrate", "--verify")
        self.nv("sync", "--offline")
        self.assertEqual(self.nv("exec", "--no-sync", "hello").stdout.strip(), "[]")
        self.nv("migrate", "--rollback")
        self.assertFalse(self.lock.exists())

    def test_verified_exports_round_trip_without_changing_source(self):
        self.fixture()
        self.nv("migrate", "--verify")
        original = self.lock.read_bytes()
        for target in ["npm", "pnpm", "yarn"]:
            with self.subTest(target=target):
                dest = self.base / target
                dest.mkdir()
                shutil.copy(self.manifest, dest)
                self.nv("export", "--manager", target, "--output-dir", dest)
                report = json.loads(
                    self.nv(
                        "migrate", "--dry-run", "--verify", "--json", cwd=dest
                    ).stdout
                )
                self.assertTrue(report["verified"])
                self.assertEqual(report["active_packages"], 1)
                self.assertFalse((dest / "nv.lock").exists())
        self.assertEqual(original, self.lock.read_bytes())
        self.nv("migrate", "--rollback")
        self.assertFalse(self.lock.exists())

    def test_native_init_script_order_export_and_no_clobber(self):
        self.nv("init", "--native")
        data = json.loads(self.manifest.read_text())
        data["scripts"] = {
            event: 'echo "$npm_lifecycle_event"'
            for event in ("precheck", "check", "postcheck")
        }
        self.manifest.write_text(json.dumps(data))
        self.assertEqual(
            self.nv("run", "check").stdout.splitlines(),
            ["precheck", "check", "postcheck"],
        )
        self.nv("export", "--manager", "npm")
        self.assertEqual(json.loads(self.source.read_text())["lockfileVersion"], 3)
        self.source.write_text("keep")
        self.nv("export", "--manager", "npm", code=1)
        self.assertEqual(self.source.read_text(), "keep")


if __name__ == "__main__":
    unittest.main(verbosity=2)
