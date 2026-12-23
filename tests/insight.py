"""Read-only dependency inspection across npm and native locks."""

import base64
import json
import unittest

from agents import ProjectCase


def record(name, **fields):
    return {
        "version": "1.0.0",
        "resolved": f"https://registry.npmjs.org/{name}/-/{name}-1.0.0.tgz",
        "integrity": "sha512-" + base64.b64encode(bytes(64)).decode(),
        **fields,
    }


class InsightTests(ProjectCase):
    def setUp(self):
        super().setUp()
        root = {
            "dependencies": {"alias": "npm:lib@1"},
            "devDependencies": {"util": "1"},
        }
        self.manifest.write_text(json.dumps(root))
        self.lock = self.app / "package-lock.json"
        packages = {
            "": root,
            "node_modules/alias": {
                **record("lib", dependencies={"util": "1"}),
                "name": "lib",
            },
            "node_modules/util": record("util", dependencies={"alias": "npm:lib@1"}),
        }
        self.lock.write_text(json.dumps({"lockfileVersion": 3, "packages": packages}))

    def test_why_chooses_shortest_path_in_selected_graph(self):
        source = self.lock.read_bytes()
        for native in (False, True):
            if native:
                self.jsl("migrate")
            prod = json.loads(self.jsl("why", "util", "--production", "--json").stdout)
            self.assertEqual(prod[0]["path"], ["lib@1.0.0", "util@1.0.0"])
            dev = json.loads(self.jsl("why", "util", "--json").stdout)
            self.assertEqual(dev[0]["path"], ["util@1.0.0"])
            alias = json.loads(self.jsl("why", "alias", "--json").stdout)
            self.assertEqual(alias[0]["name"], "lib")
            tree = json.loads(self.jsl("tree", "--json", "--production").stdout)
            self.assertEqual(
                [(e["from"], e["to"]) for e in tree["edges"]],
                [
                    ("", "node_modules/alias"),
                    ("node_modules/alias", "node_modules/util"),
                    ("node_modules/util", "node_modules/alias"),
                ],
            )
        self.assertEqual(self.lock.read_bytes(), source)
        self.assertFalse((self.app / "node_modules").exists())

    def test_audit_rejects_incomplete_graph_before_contacting_registry(self):
        data = json.loads(self.lock.read_text())
        del data["packages"]["node_modules/util"]
        self.lock.write_text(json.dumps(data))
        self.env["JSLOOM_PROXY"] = "http://127.0.0.1:1"
        result = self.jsl("audit", "--online", "--json", code=2)
        self.assertIn("missing util", json.loads(result.stdout)["error"])


if __name__ == "__main__":
    unittest.main()
