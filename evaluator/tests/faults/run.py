#!/usr/bin/env python3
"""run.py [NAME..]        puts each fault of faults_list.py into a copy of the source, and looks if the test in the list finds it
run.py find [NAME..]   looks which of the cheap tests find a fault, for a new line of the list

JOBS=2 copies work at the same time, with THREADS=5 threads for each build. A fault is found if its test gives a state that it does
not give without the fault. Only a wrong result counts, and not a state such as `again` or `memory`. A fault with the test `none`
is not tried, but its text has to be in the source.
"""

import collections
import concurrent.futures
import os
import queue
import sys
import tempfile

TESTS = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, f"{TESTS}/random")
import faults  # noqa: E402
from faults_list import FAULTS  # noqa: E402

LIMIT = int(os.environ.get("TIME", "300"))
JOBS = int(os.environ.get("JOBS", "2"))
THREADS = os.environ.get("THREADS", "5")
SETTINGS = {
    "quick": {},
    "stress": {"NIXEVAL_WORKERS": "1", "NIXEVAL_COLLECT_STRESS": "1", "SLOWER": "4"},
    "threads": {"NIXEVAL_WORKERS": "8", "NIXEVAL_START": "0", "NIXEVAL_BATCH": "1", "NIXEVAL_COLLECT_STRESS": "3", "SLOWER": "4"},
}
CHEAP = [
    "quick ways",
    "stress semantics builtins review lang-iets",
    "threads semantics builtins review lang-iets",
    "random regexes 300",
]
NONE = "none"


def test(words, folder, usual=frozenset()):
    """The bad states of a test that are not `usual`. `words` is a text as in faults_list.py."""
    first, *rest = words.split()
    kind, _, times = first.partition("*")
    for _ in range(int(times or 1)):
        new = one_test(kind, rest, folder) - usual
        # A program that needs too much time looks as a crash, and other programs use the computer, too.
        if new and all(line.split()[0] == "crash" for line in new):
            new &= one_test(kind, rest, folder)
        if new:
            break
    return new


def one_test(kind, rest, folder):
    out, binary = f"{folder}.out", f"{folder}.out/quick/nixeval"
    if kind == "checked":
        variables = {"CARGO_TARGET_DIR": f"{out}/checked", "CARGO_PROFILE_QUICK_DEBUG_ASSERTIONS": "true"}
        command = ["nix", "develop", faults.FLAKE, "-c", "cargo", "build", "--profile", "quick", "-p", "nixeval"]
        code, text = faults.run(command, folder, LIMIT, **variables)
        if code != 0:
            return {f"exit {code}"}
        kind, binary = "ways", f"{out}/checked/quick/nixeval"
    states = f"{out}/states"
    variables = {"OUT": out, "STATES": states, "THREADS": THREADS, "JOBS": THREADS, "QUICK": f"{out}/quick.states"}
    if os.path.exists(states):
        os.remove(states)
    if kind == "unit":
        command = ["nix", "develop", faults.FLAKE, "-c", "cargo", "test", "--profile", "quick", "-p", *rest]
        code, text = faults.run(command, folder, LIMIT, CARGO_TARGET_DIR=out)
        return {f"exit {code}"} if code != 0 else set()
    if kind == "order":
        code, text = faults.run([f"{folder}/tests/sanitize.sh", kind, *rest], folder, LIMIT, OUT=out, FLAKE=faults.FLAKE)
        return {f"exit {code}"} if code != 0 else set()
    if kind == "random":
        code, text = faults.run([f"{TESTS}/random/{rest[0]}.py", "7", rest[1], binary], TESTS, LIMIT, **variables)
        return {f"exit {code}"} if code != 0 else set()
    if kind == "names":
        code, text = faults.run([f"{TESTS}/names.sh", binary], TESTS, LIMIT, **variables)
        return {f"exit {code}"} if code != 0 else set()
    if kind == "ahead":
        code, text = faults.run([sys.executable, f"{TESTS}/ahead/table.py", rest[0], binary, *rest[1:]], TESTS, LIMIT, **variables)
        return {f"exit {code}"} if code != 0 else set()
    if kind == "host":
        command = ["nix", "develop", faults.FLAKE, "-c", "cargo", "build", "--profile", "quick", "-p", "embed"]
        code, text = faults.run(command, folder, LIMIT, CARGO_TARGET_DIR=out)
        if code != 0:
            return {f"exit {code}"}
        variables |= {"HOST": f"{out}/host", "_NIX_EVAL_CORE_STRESS": "1", "SLOWER": "2"}
        code, text = faults.run([f"{TESTS}/host/run.sh", f"{out}/quick/libnixcore.a", *rest], TESTS, LIMIT, **variables)
        bad = {f"wrong {line.split()[0]}" for line in text.splitlines() if line.split()[1:2] == ["BAD"]}
        return bad if code in (0, 1) else {f"exit {code}"}
    if kind in ("ways", "garbage"):
        code, text = faults.run([f"{TESTS}/{kind}/run.sh", "check", binary, *rest], TESTS, LIMIT, SLOW="1", **variables)
        found = open(states).read().splitlines() if os.path.exists(states) else []
    else:
        variables |= {"PARTS": " ".join(rest)} | SETTINGS[kind]
        code, text = faults.run([f"{TESTS}/quick.sh", binary], TESTS, LIMIT, **variables)
        found = []
        for name in rest:
            path = f"{out}/quick.states/{name}.states"
            found += open(path).read().splitlines() if os.path.exists(path) else [f"empty {name}"]
    bad = {line for line in found if line.split()[0] not in ("ok", "again", "memory", "unused", "idle")}
    return bad if code in (0, 1) and found else bad | {f"exit {code}"}


def main(arguments):
    is_search = arguments[:1] == ["find"]
    names = arguments[is_search:] or list(FAULTS)
    unknown = [name for name in names if name not in FAULTS]
    if unknown:
        print("not in the list:", *unknown)
        return 2
    with tempfile.TemporaryDirectory(prefix="faults-") as root:
        folders = queue.Queue()
        copies = [f"{root}/{number}" for number in range(JOBS)]

        def prepare(folder):
            faults.copy_source(folder)
            return faults.build(folder)

        has_no_test = lambda name: not is_search and FAULTS[name].test == NONE
        tests_of = lambda name: CHEAP if is_search else [] if has_no_test(name) else [FAULTS[name].test]
        with concurrent.futures.ThreadPoolExecutor(JOBS) as pool:
            for good, output in pool.map(prepare, copies):
                if not good:
                    print(f"the source without a fault does not build\n{output[-2000:]}")
                    return 2
            for folder in copies:
                folders.put(folder)

            def in_a_copy(work):
                folder = folders.get()
                try:
                    return work(folder)
                finally:
                    folders.put(folder)

            needed = sorted({words for name in names for words in tests_of(name)})
            usual = dict(zip(needed, pool.map(lambda words: in_a_copy(lambda folder: test(words, folder)), needed)))

            for words, states in usual.items():
                if any(state.split()[0] in ("exit", "empty") and state.count("/") == 0 for state in states):
                    print(f"the test '{words}' is bad without a fault: {', '.join(sorted(states))}")
                    return 2

            def one(name):
                def work(folder):
                    before = {}
                    try:
                        for path, old, new in FAULTS[name].edits:
                            with open(f"{folder}/crates/{path}") as file:
                                text = file.read()
                            before.setdefault(path, text)
                            if text.count(old) != 1:
                                return "BAD", f"{path} has the text {text.count(old)} times: {old[:60]!r}"
                            with open(f"{folder}/crates/{path}", "w") as file:
                                file.write(text.replace(old, new))
                        if has_no_test(name):
                            return "not tried", ""
                        good, output = faults.build(folder)
                        if not good:
                            return "BAD", "it does not build: " + next((line for line in output.splitlines() if line.startswith("error")), "")
                        for words in tests_of(name):
                            new = sorted(test(words, folder, usual[words]))
                            if new:
                                return "found", f"{words}: {len(new)} new, such as {', '.join(new[:3])}"
                        return "missed", ""
                    finally:
                        for path, text in before.items():
                            with open(f"{folder}/crates/{path}", "w") as file:
                                file.write(text)

                return in_a_copy(work)

            states = collections.Counter()
            for name, (state, why) in zip(names, pool.map(one, names)):
                states[state] += 1
                print(f"{'ok ' if state in ('found', 'not tried') else 'BAD'} {name}: {state}. {why}", flush=True)
    print(f"{len(names)} faults. " + ", ".join(f"{state}: {number}" for state, number in sorted(states.items())))
    return int(states["missed"] + states["BAD"] > 0 or not states["found"])


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
