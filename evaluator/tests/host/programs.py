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

# An error of each class, for `Class` in error.rs: which exceptions of Nix are an EvalError, and which are not.
ERRORS = r"""
builtins.fromJSON "{"
builtins.fromJSON "18446744073709551615"
builtins.fromJSON "\"\\u0000\""
builtins.fromTOML "a = "
builtins.convertHash { hash = "x"; toHashFormat = "sri"; hashAlgo = "sha256"; }
builtins.convertHash { hash = "x"; toHashFormat = "sri"; }
builtins.hashString "md6" "x"
builtins.toFile "x/y" "z"
builtins.toFile "x" "${derivation { name = "x"; system = "s"; builder = "b"; }}"
builtins.storePath "/x"
builtins.readFile (builtins.appendContext "/a" { "/nix/store/00000000000000000000000000000000-a" = { path = true; }; })
builtins.outputOf "/x" "out"
builtins.elemAt [ ] 1
1 / 0
{ }.x
x: x.y
(x: x.y) 1
(import ./absent.nix)
builtins.readDir ./absent
abort "x"
throw "x"
assert false; 1
let x = x; in x
({ a }: a) { }
(derivation { name = "x/y"; system = "s"; builder = "b"; }).outPath
(derivation { name = "x"; system = "s"; builder = "b"; __json = "{"; }).outPath
(derivation { name = "x"; system = "s"; builder = "b"; __contentAddressed = true; }).outPath
(derivation { name = "x"; system = "s"; builder = "b"; outputHash = "zz"; outputHashAlgo = "sha256"; }).outPath
(derivation { name = "x"; system = "s"; builder = "b"; outputs = [ "drvPath" ]; }).outPath
(derivation { name = "x"; system = "s"; builder = "b"; exportReferencesGraph = "x"; }).outPath
(derivation { name = "x"; system = "s"; builder = "b"; __structuredAttrs = true; allowedReferences = 1; }).outPath
"""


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
    for i, text in enumerate(ERRORS.strip().split("\n")):
        with open(f"{folder}/error{i:02}.nix", "w") as file:
            file.write(text)


main(sys.argv[1], int(sys.argv[2]), int(sys.argv[3]))
