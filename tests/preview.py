"""Verify setup predictions without executing a script or its installation hooks."""

import json
import unittest

from agents import ProjectCase


class PreviewTests(ProjectCase):
    def setUp(self):
        super().setUp()
        self.marker = self.app / "executed"
        self.manifest.write_text(
            json.dumps(
                {
                    "name": "preview",
                    "private": True,
                    "scripts": {
                        "postinstall": "node -e \"require('fs').writeFileSync('executed','install')\"",
                        "example": 'node -e "console.log(process.argv[1]); process.exit(1)" --',
                    },
                }
            )
        )
        self.lock = self.app / "package-lock.json"
        self.lock.write_text('{"lockfileVersion":3,"packages":{"":{}}}')

    def test_npm_consent_and_prepare_refusal(self):
        before = {file.name: file.read_bytes() for file in self.app.iterdir()}
        args = ("run", "--dry-run", "--json")
        plan = json.loads(self.jsl(*args, "example").stdout)
        self.assertEqual(plan["setup"]["expected"], "npm ci")
        self.assertTrue(plan["setup"]["manager_hooks_allowed"])
        self.assertFalse(plan["setup"]["may_change_lock"])
        for option in ["--no-sync", "--prepare"]:
            blocked = json.loads(self.jsl(*args, option, "example", code=1).stdout)
            self.assertEqual(blocked["state"], "blocked")
        self.assertEqual(
            before, {file.name: file.read_bytes() for file in self.app.iterdir()}
        )
        self.assertFalse((self.home / "runtimes").exists())
        (self.app / "node_modules").mkdir()
        setup = json.loads(self.jsl("exec", "--dry-run", "--json", "tsc").stdout)[
            "setup"
        ]
        self.assertEqual(setup["expected"], "npm install")
        self.assertTrue(setup["may_change_lock"])

    def test_tool_and_child_exit_one_are_distinct(self):
        error = self.base / "error.json"
        child = self.base / "child.json"
        self.jsl("run", "--report", error, "missing", code=1)
        self.assertEqual(json.loads(error.read_text())["phase"], "jsloom")
        self.jsl("run", "--report", self.manifest, "example", code=1)
        self.assertFalse(self.marker.exists())
        result = self.jsl("run", "--report", child, "example", "--", "--json", code=1)
        self.assertIn("--json", result.stdout.splitlines())
        self.assertEqual(
            json.loads(child.read_text()), {"phase": "child", "exit_code": 1}
        )
        self.assertEqual(self.marker.read_text(), "install")
        plan = self.jsl("run", "--no-sync", "--dry-run", "--json", "example")
        self.assertFalse(json.loads(plan.stdout)["setup"]["may_download"])


if __name__ == "__main__":
    unittest.main()
