"""A separate checkout installing Node must not downgrade an unpinned one."""

import json
import unittest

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


if __name__ == "__main__":
    unittest.main()
