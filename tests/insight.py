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

    def test_sbom_production_edges_checksums_and_determinism(self):
        expected = {
            "bomFormat": "CycloneDX",
            "specVersion": "1.6",
            "version": 1,
        }
        prod = self.jsl("sbom", "--production")
        self.assertEqual(prod.stderr, "")
        data = json.loads(prod.stdout)
        self.assertEqual({k: data[k] for k in expected}, expected)
        self.assertNotIn(str(self.base), prod.stdout)
        self.assertEqual(data["metadata"]["component"]["type"], "application")
        self.assertEqual(data["metadata"]["component"]["bom-ref"], "root")
        self.assertEqual(
            [(c["bom-ref"], c["purl"]) for c in data["components"]],
            [
                ("node_modules/alias", "pkg:npm/lib@1.0.0"),
                ("node_modules/util", "pkg:npm/util@1.0.0"),
            ],
        )
        self.assertEqual(
            [(d["ref"], d["dependsOn"]) for d in data["dependencies"]],
            [
                ("node_modules/alias", ["node_modules/util"]),
                ("node_modules/util", ["node_modules/alias"]),
                ("root", ["node_modules/alias"]),
            ],
        )
        self.assertEqual(
            data["components"][0]["hashes"],
            [{"alg": "SHA-512", "content": bytes(64).hex()}],
        )
        self.assertEqual(self.jsl("sbom", "--production").stdout, prod.stdout)
        full = json.loads(self.jsl("sbom").stdout)
        self.assertEqual(
            [(d["ref"], d["dependsOn"]) for d in full["dependencies"]],
            [
                ("node_modules/alias", ["node_modules/util"]),
                ("node_modules/util", ["node_modules/alias"]),
                ("root", ["node_modules/alias", "node_modules/util"]),
            ],
        )
        self.assertEqual(
            [(c["bom-ref"], c["purl"]) for c in full["components"]],
            [
                ("node_modules/alias", "pkg:npm/lib@1.0.0"),
                ("node_modules/util", "pkg:npm/util@1.0.0"),
            ],
        )
        self.assertEqual(
            [(d["ref"], d["dependsOn"]) for d in data["dependencies"]],
            [
                ("node_modules/alias", ["node_modules/util"]),
                ("node_modules/util", ["node_modules/alias"]),
                ("root", ["node_modules/alias"]),
            ],
        )
        self.assertEqual(data["components"][0]["purl"], "pkg:npm/lib@1.0.0")

    def test_sbom_scoped_alias_cycles_and_sha256(self):
        root = {
            "name": "@scope/project",
            "version": "2.0.0",
            "dependencies": {"alias": "npm:@scope/lib@1"},
        }
        self.manifest.write_text(json.dumps(root))
        digest = bytes(range(32))
        lib = {
            **record("@scope/lib"),
            "name": "@scope/lib",
            "resolved": "https://registry.npmjs.org/@scope/lib/-/lib-1.0.0.tgz",
            "integrity": "sha256-" + base64.b64encode(digest).decode(),
            "dependencies": {"consumer": "1", "@scope/lib": "2"},
        }
        packages = {
            "": root,
            "node_modules/alias": lib,
            "node_modules/consumer": record(
                "consumer", dependencies={"alias": "npm:@scope/lib@1"}
            ),
            "node_modules/alias/node_modules/@scope/lib": {
                **record("@scope/lib", version="2.0.0"),
                "resolved": "https://registry.npmjs.org/@scope/lib/-/lib-2.0.0.tgz",
            },
        }
        self.lock.write_text(
            json.dumps(
                {
                    "lockfileVersion": 3,
                    "packages": {
                        **packages,
                        "node_modules/extra": record("unused"),
                    },
                }
            )
        )
        self.jsl("sbom", code=1)
        self.lock.write_text(json.dumps({"lockfileVersion": 3, "packages": packages}))
        first = self.jsl("sbom").stdout
        self.assertEqual(self.jsl("sbom").stdout, first)
        data = json.loads(first)
        self.assertEqual(data["metadata"]["component"]["name"], "@scope/project")
        self.assertEqual(
            data["metadata"]["component"]["purl"], "pkg:npm/%40scope/project@2.0.0"
        )
        self.assertEqual(
            [(c["bom-ref"], c["purl"]) for c in data["components"]],
            [
                ("node_modules/alias", "pkg:npm/%40scope/lib@1.0.0"),
                (
                    "node_modules/alias/node_modules/@scope/lib",
                    "pkg:npm/%40scope/lib@2.0.0",
                ),
                ("node_modules/consumer", "pkg:npm/consumer@1.0.0"),
            ],
        )
        self.assertEqual(
            data["components"][0]["hashes"],
            [{"alg": "SHA-256", "content": digest.hex()}],
        )
        self.assertEqual(
            [(d["ref"], d["dependsOn"]) for d in data["dependencies"]],
            [
                (
                    "node_modules/alias",
                    [
                        "node_modules/alias/node_modules/@scope/lib",
                        "node_modules/consumer",
                    ],
                ),
                ("node_modules/alias/node_modules/@scope/lib", []),
                ("node_modules/consumer", ["node_modules/alias"]),
                ("root", ["node_modules/alias"]),
            ],
        )
        packages["node_modules/consumer"]["integrity"] = "md5-AAAA"
        self.lock.write_text(json.dumps({"lockfileVersion": 3, "packages": packages}))
        self.jsl("sbom", code=1)


if __name__ == "__main__":
    unittest.main()
