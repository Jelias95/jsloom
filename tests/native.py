"""Offline end-to-end tests using local npm-format tarballs and real Node."""

import base64
import concurrent.futures
import hashlib
import io
import json
import selectors
import shutil
import sqlite3
import subprocess
import tarfile
import unittest

from agents import JSL, ProjectCase


class NativeTests(ProjectCase):
    def setUp(self):
        super().setUp()
        self.lock = self.app / "jsloom.lock"
        self.source = self.app / "package-lock.json"
        self.modules = self.app / "node_modules"
        self.env["HTTPS_PROXY"] = "http://127.0.0.1:1"
        self.env["NO_PROXY"] = ""
        self.env["npm_config_cache"] = str(self.base / "external npm")

    def fixture(self, *, extra=None, link=False, scripts=None, pax=None):
        metadata = {
            "name": "@sample/tool",
            "version": "1.2.3",
            "bin": {"hello": "cli.cjs"},
        }
        if scripts:
            metadata["scripts"] = scripts
        files = {
            "package.json": json.dumps(metadata),
            "cli.cjs": "#!/usr/bin/env node\nconsole.log(JSON.stringify(process.argv.slice(2)))\n",
        }
        files.update(extra or {})
        stream = io.BytesIO()
        with tarfile.open(fileobj=stream, mode="w:gz", pax_headers=pax) as tar:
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

    def test_prepare_preview_without_tools_archives_or_writes(self):
        self.fixture().unlink()
        self.env["JSLOOM_MANAGED_ONLY"] = "1"
        preview = ("prepare", "--dry-run", "--json")
        result = json.loads(self.jsl(*preview).stdout)
        self.assertEqual((result["state"], result["packages"]), ("compatible", 1))
        self.assertFalse((self.home / "runtimes").exists())
        self.assertFalse(self.modules.exists())
        self.jsl("doctor", code=1)
        data = json.loads(self.manifest.read_text())
        data["scripts"]["install"] = "touch ran"
        self.manifest.write_text(json.dumps(data))
        blocked = json.loads(self.jsl(*preview, code=1).stdout)
        self.assertEqual(blocked["state"], "blocked")
        self.assertIn("install scripts", blocked["reason"])
        self.assertFalse((self.app / "ran").exists())
        self.assertFalse(self.lock.exists())

    def test_prepare_and_launch_never_falls_back_to_install_scripts(self):
        self.fixture()
        args = ["two words", "$(echo hi)"]
        run = self.jsl("run", "--prepare", "--direct", "test", *args)
        self.assertEqual(json.loads(run.stdout), args)
        original = self.modules.stat().st_ino
        self.assertEqual(
            json.loads(self.jsl("exec", "--prepare", "hello", "x").stdout), ["x"]
        )
        self.assertEqual(self.modules.stat().st_ino, original)
        self.assertFalse(self.lock.exists())
        data = json.loads(self.manifest.read_text())
        data["scripts"]["install"] = "touch ran"
        self.manifest.write_text(json.dumps(data))
        self.jsl("run", "--prepare", "--direct", "test", code=1)
        self.assertFalse((self.app / "ran").exists())
        self.assertEqual(self.modules.stat().st_ino, original)

    def test_cold_checkouts_share_only_trusted_inodes_across_lock_formats(self):
        self.fixture(extra={f"lib/{i}": str(i) for i in range(150)})
        self.jsl("migrate")
        roots = [self.base / f"agent-{i}" for i in range(8)]
        for i, root in enumerate(roots):
            shutil.copytree(self.app, root)
            if i % 2:
                (root / "jsloom.lock").unlink()

        def prepare(i):
            flags = ["--hardlink"] if i < 4 else []
            self.jsl("prepare", "--offline", *flags, cwd=roots[i])
            package = roots[i] / "node_modules/@sample/tool"
            self.assertEqual((package / "lib/149").read_text(), "149")
            self.assertTrue(
                (roots[i] / "node_modules/.bin/hello").samefile(package / "cli.cjs")
            )
            return (package / "cli.cjs").stat().st_ino

        with concurrent.futures.ThreadPoolExecutor(max_workers=len(roots)) as pool:
            inodes = list(pool.map(prepare, range(len(roots))))
        self.assertEqual(len(set(inodes[:4])), 1)
        self.assertEqual(len(set(inodes[3:])), 5)

    def test_parallel_prepare_reuses_verified_files_not_checkout_mutations(self):
        archive = self.fixture()
        other = self.base / "second"
        shutil.copytree(self.app, other)

        def prepare(path):
            return json.loads(
                self.jsl("prepare", "--offline", "--json", cwd=path).stdout
            )

        with concurrent.futures.ThreadPoolExecutor(max_workers=6) as pool:
            reports = list(pool.map(prepare, [self.app] * 6))
        self.assertEqual(sum(r["state"] == "prepared" for r in reports), 1)
        self.assertFalse(self.lock.exists())
        tool = self.modules / "@sample/tool/cli.cjs"
        tool.write_text("broken")
        archive.unlink()
        self.assertEqual(prepare(other)["key"], reports[0]["key"])
        self.assertFalse(tool.samefile(other / "node_modules/@sample/tool/cli.cjs"))
        self.assertEqual(
            self.jsl("exec", "--no-sync", "hello", cwd=other).stdout.strip(), "[]"
        )
        self.jsl("prepare", "--offline", "--hardlink")
        self.assertFalse(tool.stat().st_mode & 0o222)
        self.assertEqual(prepare(self.app)["state"], "prepared")
        self.assertTrue(tool.stat().st_mode & 0o200)

    def test_prepare_rechecks_ownership_and_non_content_inputs_on_cache_hit(self):
        self.fixture()
        self.jsl("prepare", "--offline")
        original = self.source.rename(self.app / "original")
        self.source.symlink_to(original)
        self.jsl("prepare", "--offline", code=1)
        self.source.unlink()
        original.rename(self.source)
        config = self.app / "binding.gyp"
        config.touch()
        self.jsl("prepare", "--offline", code=1)
        config.unlink()
        self.modules.rename(self.app / "backup")
        self.modules.mkdir()
        sentinel = self.modules / "keep"
        sentinel.write_text("unmanaged")
        self.jsl("prepare", "--offline", code=1)
        self.assertEqual(sentinel.read_text(), "unmanaged")

    def test_process_death_during_root_hook_recovers_previous_tree_and_lock(self):
        self.fixture()
        self.jsl("migrate")
        self.jsl("sync", "--offline")
        data = json.loads(self.manifest.read_text())
        data["scripts"]["postinstall"] = "echo published; read -r answer"
        self.manifest.write_text(json.dumps(data))
        inputs = {p: p.read_bytes() for p in (self.manifest, self.source, self.lock)}
        original = self.modules.stat().st_ino
        with subprocess.Popen(
            [JSL, "remove", "--allow-build", "root", "@sample/tool"],
            cwd=self.app,
            env=self.env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
        ) as child:
            try:
                with selectors.DefaultSelector() as ready:
                    ready.register(child.stdout, selectors.EVENT_READ)
                    self.assertTrue(ready.select(timeout=15))
                self.assertEqual(child.stdout.readline(), b"published\n")
                self.assertNotEqual(self.modules.stat().st_ino, original)
            finally:
                child.kill()
                child.stdin.close()
                child.wait(timeout=10)
        self.assertEqual(
            json.loads(self.jsl("info", "--json").stdout)["status"], "interrupted"
        )
        self.jsl("run", "--no-sync", "test", code=1)
        self.jsl("sync", "--offline", code=1)
        self.assertEqual(inputs, {p: p.read_bytes() for p in inputs})
        self.assertEqual(self.modules.stat().st_ino, original)
        self.assertTrue((self.modules / ".bin/hello").exists())
        self.assertFalse(list(self.app.glob(".jsloom-stage-*")))

    def test_large_package_detects_changed_cache_before_replacing_tree(self):
        self.fixture(extra={f"dir/{i}": str(i) for i in range(300)})
        self.jsl("prepare", "--offline", "--hardlink")
        target = self.modules / "@sample/tool/dir/299"
        target.chmod(0o644)
        target.write_text("damaged")
        target.chmod(0o444)
        self.assertIn(
            "integrity mismatch", self.jsl("prepare", "--offline", code=1).stderr
        )
        self.assertEqual(target.read_text(), "damaged")

    def test_prepare_keeps_script_only_branch_and_rejects_stale_or_unsafe_inputs(self):
        self.fixture()
        self.jsl("prepare", "--offline")
        identity = self.modules.stat().st_ino
        data = json.loads(self.manifest.read_text())
        data["scripts"]["check"] = "hello branch"
        self.manifest.write_text(json.dumps(data))
        self.jsl("prepare", "--offline")
        self.assertEqual(identity, self.modules.stat().st_ino)
        self.assertIn("branch", self.jsl("run", "--no-sync", "check").stdout)
        data["dependencies"]["@sample/tool"] = "^2"
        self.manifest.write_text(json.dumps(data))
        self.jsl("prepare", "--offline", code=1)
        self.fixture(scripts={"postinstall": "touch bad"})
        self.jsl("prepare", "--offline", code=1)
        self.assertEqual(identity, self.modules.stat().st_ino)
        self.assertFalse((self.app / "bad").exists())

    def test_isolate_runs_only_committed_files_and_cleans_failed_sessions(self):
        self.fixture()
        self.jsl("migrate")
        data = json.loads(self.manifest.read_text())
        data["scripts"]["fail"] = "touch result; exit 19"
        self.manifest.write_text(json.dumps(data))

        def git(*args, body=b""):
            return subprocess.check_output(
                ["git", *args], cwd=self.app, input=body
            ).strip()

        git("init", "-q")
        tree = b""
        for path in self.app.iterdir():
            if path.is_file():
                oid = git("hash-object", "-w", "--stdin", body=path.read_bytes())
                tree += b"100644 blob " + oid + b"\t" + path.name.encode() + b"\n"
        revision = git(
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=test@example.invalid",
            "commit-tree",
            git("mktree", body=tree),
            "-m",
            "snapshot",
        )
        git("update-ref", "HEAD", revision)
        self.manifest.write_text("invalid uncommitted change")
        self.assertEqual(
            json.loads(self.jsl("isolate", "--offline", "test", "--", "a b").stdout),
            ["a b"],
        )
        self.jsl("isolate", "--offline", "--ref", revision.decode(), "fail", code=19)
        self.assertFalse((self.app / "result").exists())
        self.assertFalse(self.modules.exists())
        self.assertEqual(list((self.home / "sessions").iterdir()), [])

    def test_yarn_classic_cache_borrows_only_verified_archives(self):
        tarball = self.fixture()
        root = self.base / "yarn cache"
        self.env["YARN_CACHE_FOLDER"] = str(root)
        data = tarball.read_bytes()
        slug = "npm-@sample-tool-1.2.3-" + hashlib.sha1(data).hexdigest() + "-integrity"
        archive = root / "v6" / slug / "node_modules/@sample/tool/.yarn-tarball.tgz"
        archive.parent.mkdir(parents=True)
        tarball.rename(archive)
        self.jsl("migrate")
        self.jsl("sync", "--locked", "--offline")
        self.assertEqual(
            json.loads(self.jsl("exec", "hello", "verified").stdout), ["verified"]
        )
        self.assertEqual(archive.read_bytes(), data)
        self.assertFalse(tarball.exists())
        archive.write_bytes(b"broken")
        self.assertIn(
            "integrity mismatch",
            self.jsl("sync", "--locked", "--offline", code=1).stderr,
        )
        self.assertEqual(archive.read_bytes(), b"broken")
        self.assertEqual(json.loads(self.jsl("exec", "--no-sync", "hello").stdout), [])

    def test_scoped_directory_link_tracks_source_and_manifest_drift(self):
        target = self.base / "local lib"
        target.mkdir()
        manifest = target / "package.json"
        data = {"name": "@sample/lib", "version": "1.0.0"}
        manifest.write_text(json.dumps(data))
        code = target / "index.js"
        code.write_text("module.exports = 'first'")
        self.jsl("init", "--native")
        self.jsl("add", "../local lib")
        installed = self.modules / "@sample/lib"
        self.assertTrue(installed.is_symlink() and installed.samefile(target))
        self.jsl("doctor")
        installed.unlink()
        installed.symlink_to(self.base)
        self.jsl("doctor", code=1)
        self.jsl("sync", "--locked")
        self.assertTrue(installed.samefile(target))
        code.write_text("module.exports = 'second'")
        self.assertEqual(
            self.jsl("node", "-p", "require('@sample/lib')").stdout.strip(), "second"
        )
        self.jsl("export", "--manager", "npm")
        self.assertEqual(
            json.loads(self.source.read_text())["packages"]["node_modules/@sample/lib"],
            {"link": True, "resolved": "../local lib"},
        )
        data["version"] = "1.0.1"
        manifest.write_text(json.dumps(data))
        self.jsl("doctor", code=1)
        before = self.lock.read_bytes()
        self.jsl("sync", "--locked", code=1)
        self.assertEqual(before, self.lock.read_bytes())
        self.jsl("sync")
        self.jsl("sync", "--offline")
        self.jsl("remove", "@sample/lib")
        self.assertFalse(installed.exists())
        self.assertEqual(code.read_text(), "module.exports = 'second'")

    def test_import_local_link_and_rollback_leave_original_target_intact(self):
        lib = self.base / "lib"
        lib.mkdir()
        contents = {"name": "lib", "version": "1.2.3"}
        (lib / "package.json").write_text(json.dumps(contents))
        manifest = {"dependencies": {"lib": "file:../lib"}}
        self.manifest.write_text(json.dumps(manifest))
        packages = {
            "": manifest,
            "../lib": contents,
            "node_modules/lib": {"link": True, "resolved": "../lib"},
        }
        self.source.write_text(json.dumps({"lockfileVersion": 3, "packages": packages}))
        self.jsl("migrate", "--verify")
        self.jsl("sync", "--offline")
        self.assertTrue((self.modules / "lib").samefile(lib))
        self.jsl("migrate", "--rollback")
        self.assertFalse(self.lock.exists())
        self.assertEqual(json.loads((lib / "package.json").read_text()), contents)

    def test_local_link_cannot_redirect_installer_into_other_tree(self):
        target = self.base / "lib"
        target.mkdir()
        (target / "package.json").write_text('{"name":"local","version":"1.0.0"}')
        (self.app / "redirect").symlink_to(target)
        self.jsl("init", "--native")
        self.jsl("add", "./redirect", code=1)
        self.jsl("add", "../lib")
        lock = json.loads(self.lock.read_text())
        lock["packages"]["node_modules/local/node_modules/injected"] = {
            "version": "1.0.0"
        }
        self.lock.write_text(json.dumps(lock))
        self.assertIn(
            "inside a linked package", self.jsl("sync", "--locked", code=1).stderr
        )
        self.assertFalse((target / "node_modules").exists())

    def test_build_approval_is_exact_one_shot_and_checks_archive(self):
        marker = self.base / "ran"
        self.env["RESULT"] = str(marker)
        self.fixture(
            scripts={
                event: 'echo "$npm_package_name:$npm_lifecycle_event" >> "$RESULT"'
                for event in ("preinstall", "install", "postinstall")
            },
            pax={"comment": "git archive"},
        )
        report = json.loads(self.jsl("migrate", "--verify", "--json").stdout)
        self.assertEqual(report["requires_build"], ["@sample/tool@1.2.3"])
        allow = ["--allow-build", "@sample/tool@1.2.3"]
        for flags in (
            [],
            ["--allow-build", "@sample/tool@1.2.2"],
            ["--offline", *allow],
            ["--hardlink", *allow],
        ):
            self.jsl("sync", *flags, code=1)
        self.assertFalse(marker.exists())
        self.jsl("sync", "--locked", *allow)
        self.jsl("sync", code=1)
        self.assertEqual(
            marker.read_text().splitlines(),
            [
                "@sample/tool:preinstall",
                "@sample/tool:install",
                "@sample/tool:postinstall",
            ],
        )
        self.assertEqual(self.jsl("exec", "--no-sync", "hello").stdout.strip(), "[]")

    def test_root_script_requires_approval_and_rolls_back_on_failure(self):
        self.fixture()
        data = json.loads(self.manifest.read_text())
        data["scripts"]["postinstall"] = "hello > built && test ! -f fail"
        self.manifest.write_text(json.dumps(data))
        self.jsl("migrate", "--verify")
        self.jsl("sync", code=1)
        self.assertFalse((self.app / "built").exists())
        self.jsl("sync", "--allow-build", "root")
        self.assertEqual((self.app / "built").read_text().strip(), "[]")
        old = self.modules.stat().st_ino
        (self.app / "fail").touch()
        self.jsl("sync", "--allow-build", "root", code=1)
        self.assertEqual(self.modules.stat().st_ino, old)
        self.jsl("doctor")

    def test_external_npm_cache_is_verified_read_only_and_optional(self):
        archive = self.fixture()
        key = archive.stem
        entry = (
            self.base
            / "external npm/_cacache/content-v2/sha512"
            / key[:2]
            / key[2:4]
            / key[4:]
        )
        entry.parent.mkdir(parents=True)
        archive.rename(entry)
        original = entry.read_bytes()
        self.jsl("prepare", "--offline")
        self.assertEqual(self.jsl("exec", "--no-sync", "hello").stdout.strip(), "[]")
        self.jsl("migrate")
        self.jsl("sync", "--locked", "--offline")
        self.assertEqual(entry.read_bytes(), original)
        self.assertFalse(archive.exists())
        entry.write_bytes(b"damaged")
        failure = self.jsl("sync", "--locked", "--offline", code=1)
        self.assertIn("integrity mismatch", failure.stderr)
        self.assertEqual(entry.read_bytes(), b"damaged")
        self.assertEqual(self.jsl("exec", "--no-sync", "hello").stdout.strip(), "[]")
        self.env["npm_config_cache"] = str(self.base / "empty")
        self.assertIn("not cached", self.jsl("sync", "--offline", code=1).stderr)

    def test_alias_build_approval_uses_actual_name_and_cached_bytes(self):
        cached = self.fixture(scripts={"install": "echo ok > built"})
        key = cached.stem
        entry = (
            self.home
            / "cache/npm/_cacache/content-v2/sha512"
            / key[:2]
            / key[2:4]
            / key[4:]
        )
        entry.parent.mkdir(parents=True)
        cached.rename(entry)
        lock = json.loads(self.source.read_text())
        root = {"dependencies": {"cli": "npm:@sample/tool@^1"}}
        lock["packages"][""] = root
        tool = lock["packages"].pop("node_modules/@sample/tool")
        lock["packages"]["node_modules/cli"] = {**tool, "name": "@sample/tool"}
        self.manifest.write_text(json.dumps(root))
        self.source.write_text(json.dumps(lock))
        self.jsl("migrate", "--verify")
        self.jsl("sync", "--allow-build", "cli@1.2.3", code=1)
        self.jsl("sync", "--allow-build", "@sample/tool@1.2.3")
        self.assertEqual((self.modules / "cli/built").read_text().strip(), "ok")
        entry.write_bytes(b"damaged")
        self.assertIn(
            "integrity",
            self.jsl("sync", "--allow-build", "@sample/tool@1.2.3", code=1).stderr,
        )

    def test_preview_migrate_launch_sleep_restore_and_rollback(self):
        cache = self.fixture()
        before = {f: f.read_bytes() for f in self.app.iterdir()}
        plan = json.loads(self.jsl("migrate", "--dry-run", "--json").stdout)
        self.assertEqual(plan["packages"], 1)
        self.assertEqual(before, {f: f.read_bytes() for f in self.app.iterdir()})
        self.jsl("migrate")
        self.assertEqual(
            json.loads(self.jsl("info", "--json").stdout)["manager"], "jsloom"
        )
        args = ["a b", "--flag", "$(echo nope)", "it's fine"]
        self.assertEqual(json.loads(self.jsl("run", "test", "--", *args).stdout), args)
        self.assertEqual(
            json.loads(self.jsl("exec", "--no-sync", "hello", *args).stdout), args
        )
        (self.modules / "@sample/tool/cli.cjs").write_text("broken")
        self.jsl("sleep", "--apply")
        self.assertFalse(self.modules.exists())
        self.assertTrue(cache.is_file())
        self.assertEqual(json.loads(self.jsl("run", "test", "ok").stdout), ["ok"])
        self.jsl("migrate", "--rollback", "--dry-run")
        self.assertTrue(self.lock.exists())
        self.jsl("migrate", "--rollback")
        self.assertFalse(self.lock.exists())
        self.assertEqual(
            json.loads(self.jsl("info", "--json").stdout)["manager"], "npm"
        )
        self.assertEqual(before, {f: f.read_bytes() for f in before})

    def test_worktrees_share_only_on_request_and_reject_damaged_content(self):
        self.fixture()
        self.jsl("migrate")
        other = self.base / "second"
        shutil.copytree(self.app, other)
        self.jsl("sync", "--offline", "--hardlink")
        self.jsl("sync", "--offline", "--hardlink", cwd=other)
        a = self.modules / "@sample/tool/cli.cjs"
        b = other / "node_modules/@sample/tool/cli.cjs"
        self.assertTrue(a.samefile(b))
        self.assertEqual(a.stat().st_mode & 0o222, 0)
        self.assertEqual(self.jsl("exec", "--no-sync", "hello").stdout.strip(), "[]")
        self.jsl("sync", "--offline", cwd=other)
        self.assertFalse(a.samefile(b))
        a.chmod(0o755)
        a.write_text("damaged")
        a.chmod(0o555)
        self.jsl("sync", "--hardlink", "--offline", cwd=other, code=1)
        self.assertEqual(
            self.jsl("exec", "--no-sync", "hello", cwd=other).stdout.strip(), "[]"
        )

    def test_registry_failure_restores_files_and_last_working_install(self):
        self.fixture()
        self.jsl("migrate")
        self.jsl("sync", "--offline")
        before = {file: file.read_bytes() for file in (self.manifest, self.lock)}
        with sqlite3.connect(self.home / "registry.db") as db:
            db.execute(
                "CREATE TRIGGER fail_record BEFORE UPDATE OF stamp ON projects "
                "BEGIN SELECT RAISE(ABORT, 'cannot commit'); END"
            )
        db.close()
        self.assertIn(
            "cannot commit", self.jsl("remove", "@sample/tool", code=1).stderr
        )
        self.assertEqual(before, {file: file.read_bytes() for file in before})
        self.assertEqual(self.jsl("exec", "--no-sync", "hello").stdout.strip(), "[]")

    def test_locked_drift_and_offline_miss_do_not_publish(self):
        archive = self.fixture()
        self.jsl("migrate")
        lock = self.lock.read_bytes()
        archive.unlink()
        self.assertIn("not cached", self.jsl("sync", "--offline", code=1).stderr)
        self.manifest.write_text("{}")
        self.jsl("sync", "--locked", code=1)
        self.assertEqual(self.lock.read_bytes(), lock)
        self.assertFalse(self.modules.exists())

    def test_stale_migration_does_not_touch_unmanaged_install(self):
        self.fixture()
        self.modules.mkdir()
        sentinel = self.modules / "unsaved"
        sentinel.write_text("keep")
        original = self.manifest.read_bytes()
        self.manifest.write_text("{}")
        self.jsl("migrate", code=1)
        self.assertFalse(self.lock.exists())
        self.manifest.write_bytes(original)
        plan = json.loads(self.jsl("migrate", "--dry-run", "--json").stdout)
        self.assertTrue(plan["move_node_modules"])
        self.jsl("migrate")
        self.jsl("sync", code=1)
        self.assertEqual(sentinel.read_text(), "keep")
        self.source.write_bytes(self.source.read_bytes() + b"\n")
        self.jsl("migrate", "--rollback", code=1)
        self.assertTrue(self.lock.exists())

    def test_forged_marker_cannot_authorize_replacement(self):
        self.fixture()
        self.jsl("migrate")
        self.jsl("sync")
        self.modules.rename(self.app / "original")
        self.modules.mkdir()
        (self.modules / ".jsloom-installed").touch()
        sentinel = self.modules / "local"
        sentinel.write_text("unsaved")
        self.jsl("sync", code=1)
        self.assertEqual(sentinel.read_text(), "unsaved")

    def test_dependency_removal_blocks_lossy_rollback(self):
        self.fixture()
        self.jsl("migrate")
        self.jsl("sync")
        self.jsl("remove", "@sample/tool")
        self.assertFalse((self.modules / ".bin/hello").exists())
        self.jsl("migrate", "--rollback", code=1)
        self.assertTrue(self.lock.exists())

    def test_refuses_unsupported_sources_without_writing_a_lock(self):
        self.fixture()
        lock = json.loads(self.source.read_text())
        package = lock["packages"]["node_modules/@sample/tool"]
        package["resolved"] = (
            "https://registry.npmjs.org/different/-/different-1.2.3.tgz"
        )
        self.source.write_text(json.dumps(lock))
        self.jsl("migrate", code=1)
        self.assertFalse(self.lock.exists())
        self.assertFalse(self.modules.exists())

    def test_integrity_failure_preserves_ready_install(self):
        cache = self.fixture()
        self.jsl("migrate")
        self.jsl("sync")
        cache.write_bytes(b"corrupted")
        self.assertIn("integrity", self.jsl("sync", code=1).stderr)
        self.assertEqual(self.jsl("exec", "--no-sync", "hello").stdout.strip(), "[]")

    def test_identical_dot_aliases_install_in_copy_and_hardlink_modes(self):
        body = "module.exports = 42;\n"
        self.fixture(extra={"./dist/index.js": body, "dist/index.js": body})
        self.jsl("migrate", "--verify")
        for flags in [(), ("--hardlink",)]:
            with self.subTest(flags=flags):
                self.jsl("sync", "--offline", *flags)
                self.assertEqual(
                    self.jsl(
                        "node", "-p", "require('@sample/tool/dist')"
                    ).stdout.strip(),
                    "42",
                )

    def test_conflicting_dot_aliases_do_not_publish(self):
        prefix = "x" * 8192
        self.fixture(
            extra={"dist/index.js": prefix + "a", "./dist/index.js": prefix + "b"}
        )
        result = self.jsl("migrate", "--verify", code=1)
        self.assertIn("conflicting archive entry", result.stderr)
        self.assertFalse(self.lock.exists())
        self.assertFalse(self.modules.exists())

    def test_rejects_builds_and_links_discovered_in_archive(self):
        for files, link in [({"binding.gyp": "{}"}, False), ({}, True)]:
            with self.subTest(files=files, link=link):
                self.fixture(extra=files, link=link)
                self.jsl("migrate")
                self.jsl("sync", code=1)
                self.assertFalse(self.modules.exists())
                self.jsl("migrate", "--rollback")

    def test_verified_preview_rejects_unreported_build_before_migration(self):
        self.fixture(extra={"binding.gyp": "{}"})
        self.jsl("migrate", "--dry-run")
        self.jsl("migrate", "--verify", code=1)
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
        self.assertIn("missing @sample/server", self.jsl("migrate", code=1).stderr)
        metadata["optionalPeers"] = ["@sample/server"]
        source.write_text(json.dumps(bun))
        self.jsl("migrate", "--verify")
        self.jsl("sync", "--offline")
        self.assertEqual(self.jsl("exec", "--no-sync", "hello").stdout.strip(), "[]")
        self.jsl("migrate", "--rollback")
        self.assertFalse(self.lock.exists())

    def test_verified_exports_round_trip_without_changing_source(self):
        self.fixture()
        self.jsl("migrate", "--verify")
        original = self.lock.read_bytes()
        for target in ["npm", "pnpm", "yarn"]:
            with self.subTest(target=target):
                dest = self.base / target
                dest.mkdir()
                shutil.copy(self.manifest, dest)
                self.jsl("export", "--manager", target, "--output-dir", dest)
                report = json.loads(
                    self.jsl(
                        "migrate", "--dry-run", "--verify", "--json", cwd=dest
                    ).stdout
                )
                self.assertTrue(report["verified"])
                self.assertEqual(report["active_packages"], 1)
                self.assertFalse((dest / "jsloom.lock").exists())
        self.assertEqual(original, self.lock.read_bytes())
        self.jsl("migrate", "--rollback")
        self.assertFalse(self.lock.exists())

    def test_native_init_script_order_export_and_no_clobber(self):
        self.jsl("init", "--native")
        data = json.loads(self.manifest.read_text())
        data["scripts"] = {
            event: 'echo "$npm_lifecycle_event"'
            for event in ("precheck", "check", "postcheck")
        }
        self.manifest.write_text(json.dumps(data))
        self.assertEqual(
            self.jsl("run", "check").stdout.splitlines(),
            ["precheck", "check", "postcheck"],
        )
        self.jsl("export", "--manager", "npm")
        self.assertEqual(json.loads(self.source.read_text())["lockfileVersion"], 3)
        self.source.write_text("keep")
        self.jsl("export", "--manager", "npm", code=1)
        self.assertEqual(self.source.read_text(), "keep")


if __name__ == "__main__":
    unittest.main(verbosity=2)
