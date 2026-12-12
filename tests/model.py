"""Exhaust the session protocol for two launchers, one editor and GC."""

from collections import deque
from dataclasses import dataclass, replace
from enum import IntEnum, auto


class Phase(IntEnum):
    IDLE = auto()
    LEASED = auto()
    PREPARE = auto()
    INSTALL = auto()
    DOWNGRADE = auto()
    RUN = auto()
    MUTATE = auto()


P = Phase
GATE = {P.PREPARE, P.INSTALL, P.DOWNGRADE, P.MUTATE}
WRITE = {P.INSTALL, P.MUTATE}


@dataclass(frozen=True)
class State:
    actors: tuple = (P.IDLE,) * 3
    ready: bool = False
    gc: bool = False

    def steps(self, hold_gate, inherit):
        if self.gc:
            yield "GC exit", replace(self, gc=False)
            return
        if all(p == P.IDLE or (not inherit and p == P.RUN) for p in self.actors):
            yield "GC begin", replace(self, gc=True)
        for i, phase in enumerate(self.actors):
            others = set(self.actors[:i] + self.actors[i + 1 :])
            exclusive = not others.intersection(WRITE | {P.RUN})

            def move(target, ready=self.ready, i=i):
                actors = list(self.actors)
                actors[i] = target
                return f"{i}:{target.name}", State(tuple(actors), ready)

            if phase != P.IDLE:
                yield move(P.IDLE)
            if phase == P.IDLE:
                yield move(P.LEASED)
            elif phase == P.LEASED:
                if not others.intersection(GATE if hold_gate else GATE - {P.DOWNGRADE}):
                    yield move(P.PREPARE)
            elif phase == P.PREPARE:
                if i == 2:
                    if exclusive:
                        yield move(P.MUTATE, False)
                elif self.ready:
                    yield move(P.DOWNGRADE)
                elif exclusive:
                    yield move(P.INSTALL)
            elif phase == P.INSTALL:
                # flock's exclusive-to-shared conversion may release before reacquiring.
                yield move(P.DOWNGRADE, True)
            elif phase == P.DOWNGRADE and not others.intersection(WRITE):
                yield move(P.RUN)

    def violation(self):
        writes = sum(p in WRITE for p in self.actors)
        if self.gc and any(p != P.IDLE for p in self.actors):
            return "collection during use"
        if writes > 1 or (writes and P.RUN in self.actors):
            return "conflicting writes"
        if P.RUN in self.actors and not self.ready:
            return "launched after invalidation"
        return None


def explore(hold_gate=True, inherit=True):
    queue = deque([(State(), ())])
    seen = {State()}
    while queue:
        state, path = queue.popleft()
        if error := state.violation():
            return seen, error, path
        for action, successor in state.steps(hold_gate, inherit):
            if successor not in seen:
                seen.add(successor)
                queue.append((successor, (*path, action)))
    return seen, None, ()


if __name__ == "__main__":
    states, problem, trace = explore()
    if problem:
        raise AssertionError((problem, trace))
    if not any(s.actors.count(P.RUN) == 2 for s in states):
        raise AssertionError("parallel readers unreachable")
    print(f"{len(states)} reachable states, no safety violations")
    for options, expected in [
        ({"hold_gate": False}, "launched after invalidation"),
        ({"inherit": False}, "collection during use"),
    ]:
        _, problem, trace = explore(**options)
        if problem != expected:
            raise AssertionError((options, problem, trace))
        print(f"negative control: {problem}: {' -> '.join(trace)}")
