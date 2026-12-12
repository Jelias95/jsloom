"""Symbolic publication invariants and a differential oracle for lock validation."""

import base64
import itertools
import json
import os
import subprocess
import tempfile
from pathlib import Path

from z3 import And, Bool, If, Int, Not, Or, Solver, sat, unsat

JSL = Path(os.environ.get("JSLOOM_BIN", "target/debug/jsl")).resolve()


def publication():
    n, done, index = (Int(k) for k in ("count", "done", "index"))
    live, backup = Bool("live_is_new"), Bool("backup_is_new")
    domain = And(n > 0, index >= 0, index < n, done >= 0, done <= n)

    def invariant(count, current, staged):
        return And(current == (index < count), staged == (index >= count))

    def check(label, assumptions, condition, expected=unsat):
        solver = Solver()
        solver.add(domain, assumptions)
        if solver.check() != sat:
            raise AssertionError(f"{label}: vacuous premise")
        solver.add(Not(condition))
        result = solver.check()
        if result != expected:
            raise AssertionError(
                (label, result, solver.model() if result == sat else None)
            )
        print(label, result)

    check("initial", done == 0, invariant(done, False, True))
    inv = invariant(done, live, backup)
    for label, delta, target in [
        ("exchange", 1, done),
        ("restore", -1, done - 1),
        ("wrong reverse order", -1, 0),
    ]:
        enabled = done < n if delta > 0 else done > 0
        current = If(index == target, backup, live)
        staged = If(index == target, live, backup)
        check(
            label,
            And(inv, enabled),
            invariant(done + delta, current, staged),
            sat if label == "wrong reverse order" else unsat,
        )
    check("rollback completed", And(inv, done == 0), And(Not(live), backup))
    check("all files published", And(inv, done == n), And(live, Not(backup)))

    recovered, undone = Int("recovered"), Int("undone")
    remaining = done - undone
    # Scan until the first old entry; a new entry after that boundary is invalid.
    bounds = And(undone >= 0, undone <= done, recovered >= 0, recovered <= n)
    boundary = And(
        Or(recovered == 0, recovered - 1 < remaining),
        Or(recovered == n, recovered >= remaining),
    )
    check(
        "restart determines unique prefix",
        And(bounds, boundary),
        recovered == remaining,
    )
    check("replay original prefix after interruption", bounds, done == remaining, sat)
    recorded, pending = Bool("recorded"), Bool("pending")

    def durable(k, journal, committed):
        return Or(
            And(journal, Not(committed)),
            And(Not(journal), Not(committed), k == 0),
            And(Not(journal), committed, k == n),
        )

    state = durable(done, pending, recorded)
    for name, guard, after, journal, committed in [
        ("prepare", And(Not(pending), Not(recorded)), done, True, False),
        ("publish one", And(pending, done < n), done + 1, pending, recorded),
        ("undo one", And(pending, done > 0), done - 1, pending, recorded),
        ("abort", And(pending, done == 0), done, False, False),
        ("record and clear", And(pending, done == n), done, False, True),
    ]:
        check(name, And(state, guard), durable(after, journal, committed))
    check(
        "clear before recording",
        And(state, pending, done == n),
        durable(done, False, recorded),
        sat,
    )


def record(name, major):
    version = f"{major}.0.0"
    return {
        "version": version,
        "resolved": f"https://registry.npmjs.org/{name}/-/{name}-{version}.tgz",
        "integrity": "sha256-" + base64.b64encode(bytes(32)).decode(),
    }


def peer_oracle(root):
    host = Int("host_major")
    ranges = {
        "^1": host == 1,
        ">=2 <4": And(host >= 2, host < 4),
        "1 || 3": Or(host == 1, host == 3),
    }
    env = dict(os.environ, JSLOOM_HOME=str(root / "home"))
    checked = 0
    for left, right, major, optional, private in itertools.product(
        ranges, ranges, range(4), (False, True), (False, True)
    ):
        solver = Solver()
        solver.add(
            host == major,
            Or(
                And(optional, host == 0),
                And(Not(private), host > 0, ranges[left], ranges[right]),
            ),
        )
        allowed = solver.check() == sat
        manifest = {"dependencies": {"one": "1", "two": "1"}}
        packages = {"": manifest}
        for key, spec in [("one", left), ("two", right)]:
            packages["node_modules/" + key] = {
                **record(key, 1),
                "peerDependencies": {"host": spec},
                "peerDependenciesMeta": {"host": {"optional": optional}},
            }
        if major:
            if private:
                for key in ("one", "two"):
                    packages[f"node_modules/{key}/node_modules/host"] = record(
                        "host", major
                    )
            else:
                packages["node_modules/host"] = record("host", major)
        (root / "package.json").write_text(json.dumps(manifest))
        (root / "package-lock.json").write_text(
            json.dumps({"lockfileVersion": 3, "packages": packages})
        )
        result = subprocess.run(
            [JSL, "migrate", "--dry-run", "--json"],
            env=env,
            cwd=root,
            capture_output=True,
            check=False,
        )
        if result.returncode != (0 if allowed else 1):
            raise AssertionError((left, right, major, optional, private, result.stderr))
        checked += 1
    print(f"{checked} peer graphs matched Z3")


if __name__ == "__main__":
    publication()
    with tempfile.TemporaryDirectory() as tmp:
        peer_oracle(Path(tmp))
