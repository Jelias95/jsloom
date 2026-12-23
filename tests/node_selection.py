"""A separate checkout installing Node must not downgrade an unpinned one."""

import json
import subprocess as sp
import unittest
from pathlib import Path

from agents import ProjectCase


class NodeSelection(ProjectCase):
    def test_borrowed_lts_survives_managed_install_and_health_tracks_drift(self):
        (self.app / ".node-version").unlink()
        self.manifest.write_text(
            json.dumps({"private": True, "scripts": {"show": "node -v"}})
        )
        self.jsl("sync")
        first = json.loads(self.jsl("info", "--json").stdout)["selected_node"]
        self.assertEqual(first["source"], "fnm")
        self.assertEqual(first["version"], self.version)
        self.jsl("install", "node@22.14.0", cwd=self.base)
        ready = json.loads(self.jsl("doctor", "--json").stdout)
        self.assertEqual(ready["selected_node"], first)
        self.assertIn(
            f"v{self.version}", self.jsl("run", "--no-sync", "show").stdout.splitlines()
        )

        self.env["JSLOOM_MANAGED_ONLY"] = "1"
        stale = json.loads(self.jsl("doctor", "--json", code=1).stdout)
        self.assertEqual(stale["installed_node"], self.version)
        self.assertEqual(stale["selected_node"]["version"], "22.14.0")
        self.assertEqual(stale["selected_node"]["source"], "managed")
        self.assertEqual(stale["status"], "inputs changed")
        self.jsl("doctor", "--all", code=1)
        self.jsl("run", "--no-sync", "show", code=1)
        self.assertIn("v22.14.0", self.jsl("run", "show").stdout.splitlines())
        self.assertEqual(
            json.loads(self.jsl("doctor", "--json").stdout)["installed_node"],
            "22.14.0",
        )

    def test_which_node_agrees_with_info_and_runs_as_subprocess(self):
        self.manifest.write_text(json.dumps({"private": True}))
        info = json.loads(self.jsl("info", "--json").stdout)["selected_node"]
        data = json.loads(self.jsl("which", "node", "--json").stdout)
        self.assertEqual(data["spec"], self.version)
        self.assertEqual(data["selected_node"], info)
        self.assertEqual(info["source"], "fnm")
        executable = Path(data["executable"])
        self.assertTrue(executable.is_absolute())
        self.assertEqual(executable, Path(info["path"]) / "node")
        self.assertEqual(self.jsl("which", "node").stdout, f"{executable}\n")
        self.assertEqual(
            sp.check_output([executable, "-p", "process.version"], text=True).strip(),
            f"v{self.version}",
        )
        explicit = json.loads(
            self.jsl("which", f"node@{self.version}", "--json").stdout
        )
        self.assertEqual(explicit["spec"], self.version)
        self.assertEqual(explicit["selected_node"], info)
        self.assertEqual(explicit["executable"], data["executable"])
        self.assertFalse((self.home / "runtimes").exists())
        self.assertFalse((self.home / "shims").exists())

    def test_which_uses_ancestor_selection_and_reports_missing_managed_node(self):
        (self.app / ".node-version").unlink()
        (self.base / ".git").mkdir()
        (self.base / ".node-version").write_text(self.version)
        nested = self.app / "src" / "deep"
        nested.mkdir(parents=True)
        data = json.loads(self.jsl("which", "node", "--json", cwd=nested).stdout)
        self.assertFalse(self.home.exists(), "which must not initialize the store")
        self.assertEqual(data["spec"], self.version)
        self.assertEqual(data["selected_node"]["source"], "fnm")
        self.assertEqual(data["selected_node"]["version"], self.version)
        self.assertEqual(
            self.jsl("which", "node", cwd=nested).stdout,
            f"{data['executable']}\n",
        )

        self.manifest.write_text(json.dumps({"private": True}))
        info = json.loads(self.jsl("info", "--json", cwd=nested).stdout)
        self.assertEqual(info["selected_node"], data["selected_node"])

        self.env["JSLOOM_MANAGED_ONLY"] = "1"
        missing = self.jsl("which", "node", "--json", cwd=nested, code=1)
        payload = json.loads(missing.stdout)
        self.assertEqual(
            payload,
            {"spec": self.version, "selected_node": None, "executable": None},
        )
        self.assertIn("jsl install", missing.stderr)
        self.assertIn("JSLOOM_MANAGED_ONLY", missing.stderr)
        plain = self.jsl("which", "node", cwd=nested, code=1)
        self.assertEqual(plain.stdout, "")
        self.assertIn("no local Node matches", plain.stderr)

        absent = self.jsl("which", "node@999", "--json", cwd=nested, code=1)
        self.assertEqual(
            json.loads(absent.stdout),
            {"spec": "999", "selected_node": None, "executable": None},
        )
        invalid = self.jsl("which", "bun", cwd=nested, code=1)
        self.assertIn("expected node or node@SPEC", invalid.stderr)


if __name__ == "__main__":
    unittest.main()
