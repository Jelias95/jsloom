"""Loopback HTTPS and CONNECT tests. No public registry or system trust changes."""

import base64
import hashlib
import io
import json
import select
import socket
import ssl
import subprocess
import tarfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from agents import JSL, REPO, ProjectCase


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def record(self):
        self.server.requests.append(
            (self.path, self.headers.get("Proxy-Authorization"))
        )

    def do_POST(self):
        data = self.rfile.read(int(self.headers["Content-Length"]))
        self.server.posts.append((self.path, json.loads(data)))
        self.do_GET()

    def do_GET(self):
        self.record()
        payload = self.server.routes.get(self.path)
        if payload is None:
            self.send_error(404)
            return
        self.send_response(200)
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def do_CONNECT(self):
        self.record()
        if self.path != f"127.0.0.1:{self.server.target}":
            self.send_error(403)
            return
        with socket.create_connection(("127.0.0.1", self.server.target)) as upstream:
            self.send_response(200)
            self.end_headers()
            peers = {upstream: self.connection, self.connection: upstream}
            while ready := select.select(list(peers), [], [], 5)[0]:
                for source in ready:
                    data = source.recv(65536)
                    if not data:
                        return
                    peers[source].sendall(data)


def certificate(base):
    def openssl(command):
        subprocess.run(
            ["openssl", *command.split()], cwd=base, capture_output=True, check=True
        )

    openssl(
        "req -x509 -newkey rsa:2048 -nodes -days 1 -subj /CN=test-ca "
        "-addext basicConstraints=critical,CA:TRUE -keyout ca.key -out ca.pem"
    )
    openssl("req -new -newkey rsa:2048 -nodes -subj /CN=test -keyout key -out csr")
    (base / "ext").write_text(
        "subjectAltName=IP:127.0.0.1\nbasicConstraints=CA:FALSE\n"
    )
    openssl(
        "x509 -req -in csr -CA ca.pem -CAkey ca.key -CAcreateserial "
        "-extfile ext -days 1 -out cert"
    )
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.minimum_version = ssl.TLSVersion.TLSv1_2
    context.load_cert_chain(base / "cert", base / "key")
    return context


def package():
    stream = io.BytesIO()
    with tarfile.open(fileobj=stream, mode="w:gz") as archive:
        data = b'{"name":"tiny","version":"1.0.0"}'
        entry = tarfile.TarInfo("package/package.json")
        entry.size = len(data)
        archive.addfile(entry, io.BytesIO(data))
    return stream.getvalue()


class NetworkTests(ProjectCase):
    def server(self, context=None):
        server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        server.routes = {}
        server.requests = []
        server.posts = []
        if context:
            server.socket = context.wrap_socket(server.socket, server_side=True)
        thread = threading.Thread(target=server.serve_forever, args=(0.02,))
        thread.start()
        self.addCleanup(server.server_close)
        self.addCleanup(thread.join)
        self.addCleanup(server.shutdown)
        return server

    def setUp(self):
        super().setUp()
        for key in list(self.env):
            if key.lower().endswith(("_proxy", "_mirror", "_registry")):
                del self.env[key]
        self.mirror = self.server(certificate(self.base))
        self.host = f"127.0.0.1:{self.mirror.server_port}"
        self.root = f"https://{self.host}/repo"
        self.env.update(
            JSLOOM_CA_BUNDLE=str(self.base / "ca.pem"), JSLOOM_MIRROR=self.root + "/"
        )

    def test_registry_through_authenticated_proxy(self):
        proxy = self.server()
        proxy.target = self.mirror.server_port
        self.env.update(
            JSLOOM_PROXY=f"http://user:secret@127.0.0.1:{proxy.server_port}",
            HTTPS_PROXY="http://127.0.0.1:1",
            NO_PROXY="unrelated.example",
            JSLOOM_REGISTRY=self.root + "/npm",
        )
        archive = package()
        path = "/npm/tiny/-/tiny-1.0.0.tgz"
        dist = {
            "tarball": self.root + path,
            "integrity": "sha512-"
            + base64.b64encode(hashlib.sha512(archive).digest()).decode(),
        }
        version = {"name": "tiny", "version": "1.0.0", "dist": dist}
        self.mirror.routes["/repo/npm/tiny"] = json.dumps(
            {"versions": {"1.0.0": version}}
        ).encode()
        self.mirror.routes["/repo" + path] = archive
        self.jsl("init")
        self.jsl("add", "tiny@1.0.0")
        self.assertEqual(
            self.mirror.requests, [("/repo/npm/tiny", None), ("/repo" + path, None)]
        )
        self.assertTrue(proxy.requests)
        self.assertEqual(set(proxy.requests), {(self.host, "Basic dXNlcjpzZWNyZXQ=")})
        lock = (self.app / "jsloom.lock").read_text()
        self.assertIn("https://registry.npmjs.org/tiny/-/tiny-1.0.0.tgz", lock)
        self.assertNotIn(self.host, lock)
        self.assertTrue((self.app / "node_modules/tiny/package.json").is_file())

    def test_npm_sync_then_verified_migration(self):
        archive = package()
        path = "/tiny/-/tiny-1.0.0.tgz"
        self.env.update(JSLOOM_REGISTRY=self.root, npm_config_offline="false")
        self.mirror.routes["/repo" + path] = archive
        manifest = {"name": "demo", "dependencies": {"tiny": "1.0.0"}}
        self.manifest.write_text(json.dumps(manifest))
        record = {
            "version": "1.0.0",
            "resolved": self.root + path,
            "integrity": "sha512-"
            + base64.b64encode(hashlib.sha512(archive).digest()).decode(),
        }
        lock = {
            "lockfileVersion": 3,
            "packages": {"": manifest, "node_modules/tiny": record},
        }
        source = self.app / "package-lock.json"
        source.write_text(json.dumps(lock))
        self.jsl("sync")
        self.assertIn(("/repo" + path, None), self.mirror.requests)
        self.jsl("migrate", "--verify")
        self.assertEqual(json.loads(source.read_text()), lock)
        native = json.loads((self.app / "jsloom.lock").read_text())
        self.assertEqual(
            native["packages"]["node_modules/tiny"]["resolved"],
            "https://registry.npmjs.org" + path,
        )

    def test_audit_snapshot_freshness_never_falls_back_to_network(self):
        self.manifest.write_text('{"name":"audit-test"}')
        (self.app / "package-lock.json").write_text(
            '{"lockfileVersion":3,"packages":{"":{}}}'
        )
        path = self.base / "snapshot.json"
        audit = ("audit", "--json")
        offline = (*audit, "--offline", path)
        error = self.jsl(*audit, "--online", "--max-age", "3600", code=2)
        self.assertIn("--offline", json.loads(error.stdout)["error"])
        snapshot = {"format": 1, "checked_at": 1, "packages": {}, "advisories": {}}
        path.write_text(json.dumps(snapshot))
        replay = json.loads(self.jsl(*offline).stdout)
        self.assertGreater(replay["snapshot_age_seconds"], 3600)
        stale = self.jsl(*offline, "--max-age", "3600", code=2)
        self.assertEqual(json.loads(stale.stdout)["status"], "error")
        self.assertIn("--max-age", json.loads(stale.stdout)["error"])
        snapshot["checked_at"] = 2**64 - 1
        path.write_text(json.dumps(snapshot))
        future = self.jsl(*offline, "--max-age", "3600", code=2)
        self.assertIn("future", json.loads(future.stdout)["error"])
        self.assertFalse(self.mirror.requests)

    def test_audit_consent_thresholds_and_snapshot_coverage(self):
        manifest = {"name": "private-app", "devDependencies": {"tiny": "1.0.0"}}
        self.manifest.write_text(json.dumps(manifest))
        record = {
            "version": "1.0.0",
            "resolved": "https://registry.npmjs.org/tiny/-/tiny-1.0.0.tgz",
            "integrity": "sha512-" + base64.b64encode(bytes(64)).decode(),
        }
        lock = {
            "lockfileVersion": 3,
            "packages": {"": manifest, "node_modules/tiny": record},
        }
        original = self.app / "package-lock.json"
        original.write_text(json.dumps(lock))
        api = "/repo/registry.npmjs.org/-/npm/v1/security/advisories/bulk"
        advisory = {
            "id": 1,
            "title": "Example",
            "url": "https://example.org/advisory",
            "severity": "high",
            "vulnerable_versions": ">=0.5.0 <1.2.3",
        }
        self.mirror.routes[api] = json.dumps({"tiny": [advisory]}).encode()
        audit = ("audit", "--json")
        self.assertEqual(json.loads(self.jsl(*audit, code=2).stdout)["status"], "error")
        self.assertFalse(self.mirror.requests)
        snapshot = self.base / "snapshot.json"
        result = self.jsl(*audit, "--online", "--save", snapshot, code=1)
        self.assertEqual(self.mirror.posts, [(api, {"tiny": ["1.0.0"]})])
        finding = json.loads(result.stdout)["projects"][0]["findings"][0]
        self.assertEqual((finding["name"], finding["severity"]), ("tiny", "high"))
        self.assertFalse((self.app / "node_modules").exists())
        self.jsl("migrate")
        offline = (*audit, "--offline", snapshot)
        report = json.loads(
            self.jsl(*offline, "--max-age", "3600", "--severity", "critical").stdout
        )
        self.assertEqual(report["projects"][0]["findings"], [finding])
        self.assertEqual(
            json.loads(self.jsl(*offline, "--production").stdout)["projects"][0][
                "packages"
            ],
            0,
        )
        data = json.loads(snapshot.read_text())
        data["packages"]["tiny"] = ["1.0.1"]
        snapshot.write_text(json.dumps(data))
        self.assertIn("does not cover", self.jsl(*offline, code=2).stdout)
        self.assertEqual(self.mirror.requests, [(api, None)])
        self.mirror.routes[api] = b'{"error":"access denied"}'
        self.assertEqual(
            json.loads(self.jsl(*audit, "--online", code=2).stdout)["status"], "error"
        )
        self.assertEqual(json.loads(original.read_text()), lock)

    def test_node_bypass_and_index_isolation(self):
        self.env.update(HTTPS_PROXY="http://127.0.0.1:1", NO_PROXY="other, 127.0.0.1")
        for prefix in ["/repo/nodejs.org/dist", "/internal"]:
            if prefix == "/internal":
                self.env["JSLOOM_NODE_MIRROR"] = "https://" + self.host + prefix
            file = "node-v24.14.0-linux-x64.tar.gz"
            paths = [
                prefix + "/index.json",
                prefix + "/v24.14.0/" + file,
                prefix + "/v24.14.0/SHASUMS256.txt",
            ]
            self.mirror.routes[paths[0]] = (
                b'[{"version":"v24.14.0","files":["linux-x64"]}]'
            )
            self.mirror.routes[paths[1]] = b"tampered"
            self.mirror.routes[paths[2]] = ("0" * 64 + "  " + file + "\n").encode()
            result = self.jsl("install", "node@24.14.0", code=1)
            self.assertIn("SHA-256 mismatch", result.stderr)
            self.assertEqual(self.mirror.requests, [(path, None) for path in paths])
            self.mirror.requests.clear()

    def test_runtime_integrity_and_origin(self):
        package = "@deno/linux-x64-glibc"
        path = f"/{package}/-/linux-x64-glibc-2.9.9.tgz"
        prefix = "/repo/registry.npmjs.org"
        key = f"{prefix}/{package}/2.9.9"
        self.mirror.routes[prefix + path] = b"tampered"
        for host, error in [
            ("https://registry.npmjs.org", "runtime archive checksum mismatch"),
            (self.root + "/registry.npmjs.org.evil", "unexpected runtime release"),
        ]:
            dist = {
                "tarball": host + path,
                "integrity": "sha512-" + base64.b64encode(bytes(64)).decode(),
            }
            self.mirror.routes[key] = json.dumps(
                {"version": "2.9.9", "dist": dist}
            ).encode()
            result = self.jsl("install", "deno@2.9.9", code=1)
            self.assertIn(error, result.stderr)
        self.assertEqual(
            self.mirror.requests, [(key, None), (prefix + path, None), (key, None)]
        )

    def test_reject_untrusted_ca_and_unsafe_settings(self):
        del self.env["JSLOOM_CA_BUNDLE"]
        self.env.pop("SSL_CERT_FILE", None)
        result = self.jsl("install", "deno@2.9.9", code=1)
        self.assertIn("certificate", result.stderr.lower())
        for key, value in [
            ("JSLOOM_REGISTRY", "http://127.0.0.1:1"),
            ("JSLOOM_REGISTRY", "https://user:secret@127.0.0.1:1"),
            ("JSLOOM_PROXY", "invalid://user:secret@127.0.0.1:1"),
        ]:
            self.env[key] = value
            result = self.jsl("install", "deno@2.9.9", code=1)
            self.assertNotIn("secret", result.stderr)
            self.assertNotIn("downloading", result.stderr)
            del self.env[key]
        self.assertFalse(self.mirror.requests)

    def test_release_mirror(self):
        prefix = "/repo/github.com/Jelias95/jsloom/releases/latest/download/"
        asset = "jsl-linux-x86_64"
        binary = JSL.read_bytes()
        self.mirror.routes[prefix + asset] = binary
        self.mirror.routes[prefix + "SHA256SUMS"] = (
            f"{hashlib.sha256(binary).hexdigest()}  {asset}\n".encode()
        )
        dest = self.base / "bin"
        self.env.pop("JSLOOM_VERSION", None)
        subprocess.run(
            ["sh", REPO / "install.sh"],
            env=dict(self.env, JSLOOM_INSTALL_DIR=str(dest)),
            check=True,
            capture_output=True,
            timeout=30,
        )
        self.assertEqual((dest / "jsl").read_bytes(), binary)


if __name__ == "__main__":
    unittest.main()
