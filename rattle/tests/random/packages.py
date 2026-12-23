#!/usr/bin/env python3
"""packages.py SEED COUNT BIN    errors and texts in real packages of nixpkgs, in each way of WAYS, with Nix beside them
packages.py SEED COUNT        prints the expressions

An error in the middle of a package has a long trace, and the functions of nixpkgs are in it. Threads and a collector have to
show the same trace. The names come from the results of ../nixpkgs.sh.
"""

import os
import random
import sys

sys.dont_write_bytecode = True
import common
import items

FORMS = [
    # {0} is a package or, for `fails`, one that Nix cannot evaluate. {1} and {2} are packages.
    ("fails", "{0}.drvPath"),
    ("fails", "(builtins.tryEval {0}.drvPath).success"),
    ("fails", "[ {1}.drvPath (builtins.tryEval {0}.drvPath).success {2}.outPath {0}.name ]"),
    ("good", "builtins.seq {0}.drvPath ({0}.passthru.nothing + 1)"),
    (
        "good",
        '({0}.overrideAttrs (o: {{ buildInputs = o.buildInputs or [ ] ++ [ (throw "deep") ]; name = "x${{toString {{ }}}}"; }})).drvPath',
    ),
    ("good", '({0}.overrideAttrs (o: {{ nativeBuildInputs = [ (throw "deep") ] ++ o.nativeBuildInputs or [ ]; }})).outPath'),
    (
        "good",
        '({0}.overrideAttrs (o: {{ a = builtins.trace "a" 1; b = builtins.warn "b" 2; c = builtins.trace "c" (throw "c"); }})).drvPath',
    ),
    ("good", '({0}.overrideAttrs (o: {{ a = builtins.trace "a" {1}; b = builtins.warn "b" {2}; }})).drvPath'),
    ("good", '[ {0}.drvPath (builtins.trace "two" {1}).drvPath (assert {2}.drvPath == ""; 1) {0}.outPath ]'),
    (
        "good",
        "{{ a = {0}.drvPath; b = {1}.drvPath; c = {2}.drvPath; d = (import <nixpkgs> {{ overlays = [ (f: p: {{ x = f.y; y = f.x; }}) ]; }}).x; }}",
    ),
    ("good", "map (p: p.drvPath) [ {0} {1} {2} ({0} // {{ drvPath = {1}.nothing; }}) ]"),
    ("good", "builtins.attrNames {0}.meta ++ [ ({1}.override {{ nothing = 1; }}).drvPath ]"),
]


def names():
    """(names of packages, names that fail in Nix)"""
    path = f"{references()}/{os.path.basename(nixpkgs())}.tsv"
    if not os.path.exists(path):
        sys.exit(f"there is no {path}: run nixpkgs.sh first")
    lines = [line.rstrip("\n").split("\t") for line in open(path)]
    good = [name for name, value in lines if value.startswith("/nix/store/") and value.endswith(".drv")]
    return good, [name for name, value in lines if value == "throw" or value.startswith("error:")]


def home():
    return os.environ.get("RATTLE_HOME", os.path.expanduser("~/tmp/rattle"))


def references():
    return os.environ.get("REFS", f"{home()}/refs")


def nixpkgs():
    return os.environ.get("NIXPKGS") or open(f"{home()}/base/nixpkgs-path").read().strip()


def expression(seed, good, failing):
    choice = random.Random(seed)
    kind, form = choice.choice(FORMS)
    chosen = [choice.choice(failing if kind == "fails" else good), choice.choice(good), choice.choice(good)]
    return "let p = import <nixpkgs> { }; in " + form.format(*(f'p."{name}"' for name in chosen))


def evaluate(seed, text, binary, used):
    flags = ["--eval", "--strict", "--json", *(["--show-trace"] if seed % 2 else []), "-E", text]
    variables = {"NIX_PATH": f"nixpkgs={nixpkgs()}"}
    with common.Folder() as folder:
        expected = common.run([common.NIX, *flags], folder, variables)
        return expected, [(way, common.run([binary, *flags], folder, variables | way.variables(seed))) for way in used]


def main(arguments):
    first, count = int(arguments[0]) * 1_000_000, int(arguments[1])
    good, failing = names()
    seeds = range(first, first + count)
    if len(arguments) == 2:
        print("\n".join(expression(seed, good, failing) for seed in seeds))
        return 0
    used, report, values = common.ways(), common.Report(), 0
    one = lambda seed: (seed, *evaluate(seed, expression(seed, good, failing), arguments[2], used))
    for seed, expected, found in common.in_parallel(one, seeds):
        values += expected.code == 0
        items.add(report, seed, expected, found)
    return report.finish(f"{count} expressions, {values} give a value", used)


if __name__ == "__main__":
    common.main(main)
