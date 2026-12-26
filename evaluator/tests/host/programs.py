#!/usr/bin/env python3
"""programs.py FOLDER SEED COUNT    random programs of all tools, one file each, for the mode `session` of host.cc

Programs that do not end in Nix are left out."""

import os
import subprocess
import sys

sys.dont_write_bytecode = True
sys.path.insert(0, f"{os.path.dirname(os.path.abspath(__file__))}/../random")
import common
import dense
import heap
import items
import programs

SECONDS = 2
# After this, the helpers work, so they also get the cells of a small program.
WARM = "builtins.seq (builtins.deepSeq (builtins.genList (i: builtins.stringLength (toString i)) 300) 0)"


def program(seed, i):
    number = seed * 100_000 + i
    tools = [
        lambda: dense.program(str(seed), i)[1],
        lambda: heap.Program(number).text(),
        lambda: common.strip(items.Items(number).text()),
        lambda: programs.Program(number).text(),
    ]
    return tools[i % 4]()


def main(folder, seed, count):
    def write(i):
        path = f"{folder}/{i:05}.nix"
        with open(path, "w") as file:
            file.write(f"{WARM} (\n{program(seed, i)}\n)")
        try:
            subprocess.run([common.NIX, "--eval", "--strict", "--json", path], capture_output=True, timeout=SECONDS)
        except subprocess.TimeoutExpired:
            os.remove(path)

    list(common.in_parallel(write, range(count)))


main(sys.argv[1], int(sys.argv[2]), int(sys.argv[3]))
