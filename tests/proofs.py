"""Symbolic publication and migration invariants with differential CLI oracles."""

import base64
import hashlib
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


def migration_oracle(root):
    """Enumerate the complete finite product of request, source, manifest and lock states."""
    original = {"dependencies": {"a": "1"}}
    packages = {"": original, "node_modules/a": record("a", 1)}
    raw = json.dumps({"lockfileVersion": 3, "packages": packages}).encode()
    origin = {"file": "package-lock.json", "sha256": hashlib.sha256(raw).hexdigest()}
    imported = {"format": 1, "origin": origin, "packages": packages}
    sources = [
        {},
        {"package-lock.json": raw},
        {"package-lock.json": raw + b"\n"},
        {"npm-shrinkwrap.json": raw},
        {"package-lock.json": raw, "npm-shrinkwrap.json": raw},
    ]
    manifests = [
        original,
        {**original, "description": "cosmetic"},
        {"dependencies": {"a": "^1"}},
    ]
    locks = [
        None,
        imported,
        {**imported, "origin": {**origin, "file": "npm-shrinkwrap.json"}},
        {
            **imported,
            "origin": {**origin, "sha256": hashlib.sha256(raw + b"\n").hexdigest()},
        },
        {**imported, "packages": {**packages, "node_modules/a": record("a", 2)}},
        {**imported, "origin": {**origin, "file": "../outside"}},
    ]

    src, manifest, lock = (Int(k) for k in ("src", "manifest", "lock"))
    undo, preview = Bool("undo"), Bool("preview")
    bounds = And(
        src >= 0,
        src < len(sources),
        manifest >= 0,
        manifest < len(manifests),
        lock >= 0,
        lock < len(locks),
    )
    # Specification by matching pairs, independent of the implementation's guard ordering.
    intact = Or(
        And(src == 1, lock == 1), And(src == 2, lock == 3), And(src == 3, lock == 2)
    )
    expected = And(manifest != 2, If(undo, intact, And(lock == 0, src >= 1, src <= 3)))
    guards = [
        And(src != 0, src != 4),
        manifest != 2,
        If(undo, lock != 0, lock == 0),
        Or(Not(undo), And(lock != 5, (lock == 2) == (src == 3))),
        Or(Not(undo), (lock == 3) == (src == 2)),
        Or(Not(undo), lock != 4),
    ]
    for omitted in [None, *range(len(guards))]:
        enabled = And(*(g for i, g in enumerate(guards) if i != omitted))
        solver = Solver()
        solver.add(bounds, enabled != expected)
        if solver.check() != (unsat if omitted is None else sat):
            raise AssertionError(("ineffective migration guard", omitted))

    solver = Solver()
    solver.add(bounds)
    checked = 0
    env = dict(os.environ, JSLOOM_HOME=str(root / "home"))
    app = root / "app"
    app.mkdir()
    outside = root / "outside"
    outside.write_bytes(raw)
    terms = (src, manifest, lock, undo, preview)
    while solver.check() == sat:
        model = solver.model()
        values = [model.eval(t, model_completion=True) for t in terms]
        solver.add(Or(*(term != value for term, value in zip(terms, values))))
        s, m, n = [v.as_long() for v in values[:3]]
        rollback, dry = map(bool, values[3:])
        ok = bool(model.eval(expected))
        before = {**sources[s], "package.json": json.dumps(manifests[m]).encode()}
        if n:
            before["jsloom.lock"] = json.dumps(locks[n]).encode()
        for name, data in before.items():
            (app / name).write_bytes(data)
        args = [JSL, "migrate", "--json"]
        if rollback:
            args.append("--rollback")
        if dry:
            args.append("--dry-run")
        result = subprocess.run(
            args, env=env, cwd=app, capture_output=True, check=False, timeout=10
        )
        if result.returncode != (0 if ok else 1):
            raise AssertionError((values, result.stderr))
        after = {p.name: p.read_bytes() for p in app.iterdir()}
        if ok and not dry:
            if rollback:
                del before["jsloom.lock"]
            else:
                if json.loads(after.pop("jsloom.lock")) != locks[{1: 1, 2: 3, 3: 2}[s]]:
                    raise AssertionError(("incorrect origin or graph", values))
        if before != after or outside.read_bytes() != raw:
            raise AssertionError(("unexpected filesystem change", values))
        for path in app.iterdir():
            path.unlink()
        checked += 1
    if checked != len(sources) * len(manifests) * len(locks) * 4:
        raise AssertionError(("incomplete migration state space", checked))
    print(
        f"{checked} migration states matched Z3; {len(guards)} missing-guard mutants rejected"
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


def runtime_oracle(root):
    """A tool-free inspection must respect each authoritative manager signal."""
    app = root / "selection"
    app.mkdir()
    env = dict(os.environ, JSLOOM_HOME=str(root / "selection-home"))
    names = ["npm", "pnpm", "yarn", "bun"]
    locks = ["package-lock.json", "pnpm-lock.yaml", "yarn.lock", "bun.lock"]
    manager = Int("manager")
    choices = [None, *range(len(names))]
    checked = 0
    for pin, lock, request in itertools.product(choices, repeat=3):
        solver = Solver()
        signals = [s for s in (pin, lock, request) if s is not None]
        solver.add(*(manager == s for s in signals or [0]))
        data = {} if pin is None else {"packageManager": names[pin] + "@1.0.0"}
        (app / "package.json").write_text(json.dumps(data))
        if lock is not None:
            (app / locks[lock]).touch()
        cmd = [JSL, "info", "--json"]
        if request is not None:
            cmd.extend(["--manager", names[request]])
        result = subprocess.run(cmd, check=False, env=env, cwd=app, capture_output=True)
        if lock is not None:
            (app / locks[lock]).unlink()
        if solver.check() == sat:
            expected = names[solver.model()[manager].as_long()]
            result.check_returncode()
            actual = json.loads(result.stdout)["manager"].split("@")[0]
            if actual != expected:
                raise AssertionError((signals, actual, expected))
        elif result.returncode != 1:
            raise AssertionError((signals, result))
        checked += 1
    print(f"{checked} manager selections matched Z3")


def node_oracle(root):
    repo = root / "repo"
    package = repo / "app"
    package.mkdir(parents=True)
    (repo / ".git").mkdir()
    (root / ".node-version").write_text("12")
    env = dict(os.environ, JSLOOM_HOME=str(root / "pin-home"))
    choices = ["24", "22", "20", "18", "16", "14", "lts/*"]
    files = [package / ".node-version", package / ".nvmrc", repo / ".node-version"]
    for flags in itertools.product((True, False), repeat=6):
        manifest = {}
        if flags[0]:
            manifest["devEngines"] = {"runtime": {"name": "node", "version": "24"}}
        if flags[3]:
            manifest["volta"] = {"node": "18"}
        if flags[5]:
            manifest["engines"] = {"node": "14"}
        for index, file in zip((1, 2, 4), files, strict=True):
            if flags[index]:
                file.write_text(choices[index])
            else:
                file.unlink(missing_ok=True)
        (package / "package.json").write_text(json.dumps(manifest))
        result = subprocess.check_output([JSL, "info", "--json"], cwd=package, env=env)
        actual = json.loads(result)["node"]
        expected = choices[(*flags, True).index(True)]
        if actual != expected:
            raise AssertionError((flags, actual, expected))
    print("64 Node precedence and Git boundary cases matched")


def deno_workspace_oracle(root):
    workspace = root / "deno"
    member = workspace / "packages/app"
    member.mkdir(parents=True)
    (workspace / ".git").mkdir()
    (workspace / ".deno-version").write_text("2.9.9")
    (member / "package.json").write_text('{"scripts":{"local":"echo local"}}')
    env = dict(os.environ, JSLOOM_HOME=str(root / "deno-home"))
    for listed, excluded, checkout, lock, hybrid in itertools.product(
        (False, True), repeat=5
    ):
        patterns = ["packages/*"] if listed else ["examples/*"]
        if excluded:
            patterns.append("!packages/app")
        config = {"workspace": patterns, "tasks": {"shared": "echo shared"}}
        (workspace / "deno.json").write_text(json.dumps(config))
        for present, filename in [
            (checkout, ".git"),
            (lock, "package-lock.json"),
            (hybrid, "deno.json"),
        ]:
            path = member / filename
            if present:
                path.write_text("{}")
            else:
                path.unlink(missing_ok=True)
        result = subprocess.check_output([JSL, "info", "--json"], cwd=member, env=env)
        data = json.loads(result)
        actual = Path(data["root"]), data["manager"], sorted(data["scripts"])
        expected = (
            (workspace, "deno@2.9.9", ["local", "shared"])
            if listed and not (excluded or checkout or lock)
            else (member, "npm", ["local"])
        )
        if actual != expected:
            raise AssertionError((patterns, checkout, lock, hybrid, actual, expected))
    print("32 Deno workspace ownership and task inheritance cases matched")


if __name__ == "__main__":
    publication()
    with tempfile.TemporaryDirectory() as tmp:
        migration_oracle(Path(tmp))
        peer_oracle(Path(tmp))
        runtime_oracle(Path(tmp))
        node_oracle(Path(tmp))
        deno_workspace_oracle(Path(tmp))
