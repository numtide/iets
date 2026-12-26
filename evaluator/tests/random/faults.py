#!/usr/bin/env python3
"""faults.py SEED COUNT [COMMAND..]   puts random faults into copies of the source and looks if the tests find them
faults.py again FILE [COMMAND..]   only the missed faults of an earlier output, for new tests and the same source
faults.py show SEED                prints one fault

COMMAND is a test; BIN in it stands for the program with the fault. The default is ../quick.sh BIN, with its cheapest part first. FILES=PATTERN,.. chooses the
source files, SOURCE=FOLDER another folder of the workspace, TIME=180 is the limit of a test, and JOBS=2 tests run at the same time.
`missed` faults are the result: read each one. Some of them change only the speed or the memory, and the others are holes in
the tests.
"""

import collections
import concurrent.futures
import contextlib
import glob
import os
import queue
import random
import re
import shutil
import signal
import subprocess
import sys
import tempfile

TESTS = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
SOURCE = os.path.abspath(os.environ.get("SOURCE", os.path.dirname(TESTS)))
FLAKE = os.path.dirname(os.path.dirname(TESTS))
FILES = os.environ.get("FILES", "crates/eval/src/**/*.rs,crates/native/src/**/*.rs")
# These are tools for unit tests.
NOT_THE_PROGRAM = ("testing.rs", "fronttest.rs", "verify.rs")

OTHER_PARTS = "semantics lang-nix lang-iets cli builtins ways edits nixpkgs"

SWAPS = [
    (" < ", " <= "),
    (" <= ", " < "),
    (" > ", " >= "),
    (" >= ", " > "),
    (" == ", " != "),
    (" != ", " == "),
    (" && ", " || "),
    (" || ", " && "),
    (" + ", " - "),
    (" - ", " + "),
    ("true", "false"),
    ("false", "true"),
    (".min(", ".max("),
    (".max(", ".min("),
    ("if !", "if "),
    (" += ", " -= "),
    (" | ", " & "),
    (" & ", " | "),
]
NUMBER = re.compile(r"(?<![\w.\"'#])\d+(?![\w.\"'x])")
CALL = re.compile(r"^\s+[\w.:]+\([^{}]*\)\??;$")


def code_lines(text):
    """(number, line) for each line that can have a fault. The unit tests of a file are at its end."""
    lines = text.split("\n")
    for number, line in enumerate(lines):
        if line.startswith("#[cfg(test)]"):
            return
        words = line.strip()
        if words and not words.startswith(("//", "#", "use ", "debug_assert", "mod ", "pub mod ", "const ")):
            yield number, line


def faults_of(line):
    """All texts that can stand for this line."""
    code = line.split(" // ")[0]
    for old, new in SWAPS:
        for match in re.finditer(re.escape(old), code):
            yield line[: match.start()] + new + line[match.end() :]
    for match in NUMBER.finditer(code):
        yield line[: match.start()] + str(int(match[0]) + 1) + line[match.end() :]
    if CALL.match(code):
        yield ""


def fault(seed):
    """(file, line number, old line, new line)"""
    choice = random.Random(seed)
    files = [path for pattern in FILES.split(",") for path in glob.glob(f"{SOURCE}/{pattern}", recursive=True)]
    files = sorted({os.path.relpath(path, SOURCE) for path in files})
    files = [path for path in files if os.path.basename(path) not in NOT_THE_PROGRAM]
    texts = {path: open(f"{SOURCE}/{path}").read() for path in files}
    # A file has faults in proportion to its size.
    lines = [(path, number, line) for path in files for number, line in code_lines(texts[path]) if any(faults_of(line))]
    path, number, line = choice.choice(lines)
    return path, number, line, choice.choice(list(faults_of(line)))


def end_session(leader):
    """Many tools give each program a process group of its own, but the session stays the same."""
    found = True
    while found:
        found = False
        for number in filter(str.isdigit, os.listdir("/proc")):
            with contextlib.suppress(OSError):
                state, _, _, session = open(f"/proc/{number}/stat").read().rpartition(")")[2].split()[:4]
                if int(session) == leader and state != "Z":
                    os.kill(int(number), signal.SIGKILL)
                    found = True


def run(command, folder, seconds, **variables):
    """(exit status, output). A test that starts programs ends with all of them."""
    with tempfile.TemporaryFile() as output:
        process = subprocess.Popen(
            command, cwd=folder, env=os.environ | variables, stdout=output, stderr=output, start_new_session=True
        )
        try:
            code = process.wait(seconds)
        except subprocess.TimeoutExpired:
            code = "time"
        end_session(process.pid)
        process.wait()
        output.seek(0)
        return code, output.read().decode(errors="replace")


def copy_source(folder):
    shutil.copytree(SOURCE, folder, symlinks=True, ignore=shutil.ignore_patterns(".build", "target"))


def build(folder):
    """(is good, output)"""
    cargo = ["cargo", "build", "--profile", "quick", "-p", "nixeval"]
    code, output = run(["nix", "develop", FLAKE, "-c", *cargo], folder, 300, CARGO_TARGET_DIR=f"{folder}.out")
    return code == 0, output


def suites_that_fail(text):
    """The names of the parts of quick.sh that found the fault, or its first line for another test."""
    names = [line.split()[0] for line in text.splitlines() if re.match(r"\S+ +BAD\b", line)]
    return " ".join(names) or next((line for line in text.splitlines() if line.strip()), "")[:100]


def try_fault(seed, folder, tests):
    path, number, old, new = fault(seed)
    target = f"{folder}/{path}"
    text = open(target).read()
    lines = text.split("\n")
    lines[number] = new
    try:
        with open(target, "w") as file:
            file.write("\n".join(lines))
        where = f"{path}:{number + 1}\n    - {old.strip()}\n    + {new.strip()}"
        if not build(folder)[0]:
            return "not-built", where, ""
        binary = f"{folder}.out/quick/nixeval"
        limit = int(os.environ.get("TIME", "180"))
        for words, variables in tests:
            code, output = run([word.replace("BIN", binary) for word in words], TESTS, limit, OUT=f"{folder}.out", **variables)
            if code != 0:
                return "found", where, "time" if code == "time" else suites_that_fail(output)
        return "missed", where, ""
    finally:
        with open(target, "w") as file:
            file.write(text)


def main(arguments):
    if arguments[0] == "show":
        print(*fault(int(arguments[1])), sep="\n")
        return 0
    if arguments[0] == "again":
        seeds = [int(line.split()[1]) for line in open(arguments[1]) if line.startswith("missed ")]
    else:
        seeds = range(int(arguments[0]) * 1_000_000, int(arguments[0]) * 1_000_000 + int(arguments[1]))
    quick = [f"{TESTS}/quick.sh", "BIN"]
    tests = [(arguments[2:], {})] if arguments[2:] else [(quick, {"PARTS": "workloads"}), (quick, {"PARTS": OTHER_PARTS})]
    jobs = int(os.environ.get("JOBS", "2"))
    states = collections.Counter()
    with tempfile.TemporaryDirectory(prefix="faults-") as root:
        folders = queue.Queue()
        for i in range(jobs):
            copy_source(f"{root}/{i}")
            is_good, output = build(f"{root}/{i}")
            if not is_good:
                print(f"the source without a fault does not build\n{output[-2000:]}")
                return 2
            folders.put(f"{root}/{i}")
        # Without a fault the test has to be good, or it finds everything.
        for words, variables in tests:
            code, output = run(
                [word.replace("BIN", f"{root}/0.out/quick/nixeval") for word in words],
                TESTS,
                600,
                OUT=f"{root}/0.out",
                **variables,
            )
            if code != 0:
                print(f"the test is bad without a fault\n{output[-2000:]}")
                return 2

        def one(seed):
            folder = folders.get()
            try:
                return seed, *try_fault(seed, folder, tests)
            finally:
                folders.put(folder)

        with concurrent.futures.ThreadPoolExecutor(jobs) as pool:
            for seed, state, where, by in pool.map(one, seeds):
                states[state] += 1
                print(
                    f"{state} {seed} {where}" if state == "missed" else f"{state} {seed} {where.splitlines()[0]} {by}",
                    flush=True,
                )
    print(f"{len(seeds)} faults. " + ", ".join(f"{state}: {number}" for state, number in sorted(states.items())))
    return int(states["missed"] > 0)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
