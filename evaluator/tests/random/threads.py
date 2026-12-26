#!/usr/bin/env python3
"""threads.py SEED COUNT BIN    random programs with one thread and with several: the same result, texts and traces?

The programs come from `dense.py`. FUZZ=PROGRAM takes those of `fuzz` ($CARGO_TARGET_DIR/debug/fuzz), which has right types.
WORKERS=8 threads, and each cell with work goes to a helper. Nix does not run here: the other tools compare one thread with Nix.
"""

import os
import shutil
import subprocess
import sys

sys.dont_write_bytecode = True
import common
import dense

FUZZ = os.environ.get("FUZZ")
FORMATS = {"s": ["--strict"], "l": [], "j": ["--strict", "--json"], "x": ["--strict", "--xml"], "n": ["--json"], "y": ["--xml"]}
ONE = {"NIXEVAL_WORKERS": "1"}
MANY = common.Way(f"many NIXEVAL_WORKERS={os.environ.get('WORKERS', '8')} NIXEVAL_START=0 NIXEVAL_BATCH=1 tasks>100")


def program(seed, number):
    if not FUZZ:
        flags, text = dense.program(seed, number)
        return flags, text.encode()
    text = subprocess.run([FUZZ, "show", seed, str(number), "1"], capture_output=True, check=True).stdout
    return FORMATS[chr(text[0])], text[1:]


def main(arguments):
    seed, count, binary = arguments[0], int(arguments[1]), arguments[2]
    report = common.Report()
    with common.Folder() as folder:
        # The programs of `fuzz` read these.
        shutil.copytree(f"{common.TESTS}/fuzz/files", folder, dirs_exist_ok=True)

        def both(number):
            flags, text = program(seed, number)
            command = [binary, "--eval", "--readonly-mode", "--option", "max-call-depth", "1000", *flags, "-"]
            return number, *(common.run(command, folder, variables, text) for variables in (ONE, MANY.variables(seed)))

        for number, one, many in common.in_parallel(both, range(count)):
            report.add(common.state(one, many), MANY.name, f"{seed} {number}", one, many)
    return report.finish(f"{count} programs, {report.sums[MANY.name]['again']} started again", [MANY])


if __name__ == "__main__":
    common.main(main)
