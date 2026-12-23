#!/usr/bin/env python3
"""threads.py SEED COUNT BIN    random programs with one thread and with several: the same result, texts and traces?

The programs come from `dense.py`. FUZZ=PROGRAM takes those of `fuzz` (../../target/debug/fuzz), which has right types.
WORKERS=8 threads, and each cell with work goes to a helper. Nix does not run here: `run.sh hunt` compares one thread with
Nix. The exit code is not 0 if there is a difference.
"""
import collections
import concurrent.futures
import os
import pathlib
import subprocess
import sys

import dense

HERE = pathlib.Path(__file__).resolve().parent
FUZZ = os.environ.get("FUZZ")
FORMATS = {"s": ["--strict"], "l": [], "j": ["--strict", "--json"], "x": ["--strict", "--xml"]}
ONE = {
    "PATH": os.environ["PATH"], "HOME": os.environ["HOME"], "NIX_REMOTE": "dummy://", "NIX_STATE_DIR": "/var/empty",
    "NIX_CONF_DIR": "/var/empty", "NIX_USER_CONF_FILES": "/dev/null", "NIX_PATH": "", "NO_COLOR": "1", "LC_ALL": "C",
    "NIXEVAL_WORKERS": "1",
}
MANY = {**ONE, "NIXEVAL_WORKERS": os.environ.get("WORKERS", "8"), "NIXEVAL_START": "0", "NIXEVAL_BATCH": "1"}


def run(binary, environment, flags, text):
    command = [binary, "--eval", "--readonly-mode", "--option", "max-call-depth", "1000", *flags, "-"]
    try:
        result = subprocess.run(command, input=text, env=environment, cwd=HERE / "files", capture_output=True, timeout=60)
    except subprocess.TimeoutExpired:
        return "time limit", b"", b""
    return result.returncode, result.stdout, result.stderr


def program_of(seed, number):
    if not FUZZ:
        flags, text = dense.program(seed, number)
        return flags, text.encode()
    program = subprocess.run([FUZZ, "show", seed, str(number), "1"], capture_output=True, check=True).stdout
    return FORMATS[chr(program[0])], program[1:]


def compare(seed, number, binary):
    flags, text = program_of(seed, number)
    return number, run(binary, ONE, flags, text), run(binary, MANY, flags, text)


def main():
    if len(sys.argv) != 4:
        sys.exit(__doc__)
    seed, count, binary = sys.argv[1], int(sys.argv[2]), os.path.realpath(sys.argv[3])
    states = collections.Counter()
    with concurrent.futures.ThreadPoolExecutor(int(os.environ.get("JOBS", "6"))) as pool:
        for number, one, many in pool.map(lambda i: compare(seed, i, binary), range(count)):
            state = "same" if one == many else "exit" if one[0] != many[0] else "value" if one[1] != many[1] else "stderr"
            states[state] += 1
            if state != "same":
                print(f"{state}: {'fuzz show' if FUZZ else 'dense.py'} {seed} {number}", flush=True)
    print(f"{count} programs:", ", ".join(f"{state} {n}" for state, n in states.items()))
    sys.exit(states["same"] != count)


if __name__ == "__main__":
    main()
