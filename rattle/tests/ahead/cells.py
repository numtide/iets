#!/usr/bin/env python3
"""cells.py BIN      is a value equal to itself? With Nix beside it, with 1 and 8 threads, and with small tasks

For Nix, one cell is always equal to itself. Two cells with one function are not equal. With helpers, the main thread does not know which
names have one cell, so it needs the order of Nix. Each program has only one result: another one could ask for the order, and hide a fault.
SOME=yes takes only a function and a list with one. STATES=FILE gets a line "STATE cells/WAY/VALUE/NAMES/QUESTION" with numbers for each run.
"""

import collections
import concurrent.futures
import itertools
import os
import sys

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "../random"))
import common

WORK = """\
let
  work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 2000);
  warm = builtins.deepSeq (builtins.genList work 200) 1;
  nan = 1.0e308 * 10 - 1.0e308 * 10;
"""
VALUES = [
    "x: x", "builtins.add", "builtins.add 1", "1.0e308 * 10 - 1.0e308 * 10", "1 + 1", '"a" + "b"', '/a + "/b"', "null", 'throw "t"',
    "[ (x: x) ]", "[ nan ]", '[ (throw "t") ]', "[ [ { a = [ (x: x) ]; } ] ]", "{ y = x: x; }", "{ y = nan; }", '{ type = throw "t"; }',
    '{ type = "derivation"; outPath = x: x; }', '{ type = "derivation"; outPath = throw "t"; }',
]
# How `f` and `g` get the value.
NAMES = [
    "f = g; g = VALUE;", "g = f; f = VALUE;", "f = h; h = g; g = VALUE;", "f = VALUE; g = VALUE;", "s = { g = VALUE; }; inherit (s) g; f = s.g;",
    "s = rec { f = g; g = VALUE; }; inherit (s) f g;", "id = x: x; g = VALUE; f = id g;", "g = VALUE; f = if true then g else 1;",
]
QUESTIONS = [
    "builtins.elem f [ g ]", "builtins.elem f [ 1 g ]", "builtins.elem g [ g ]", "f == g", "[ f ] == [ g ]", "[ f ] != [ g ]", "[ f ] == [ f ]",
    "{ x = f; } == { x = g; }", "{ x = f; } // { } == { x = g; }", "[ f ] ++ [ g ] == [ g ] ++ [ f ]",
    "map (x: x) [ f ] == map (x: x) [ g ]", "let l = [ f g ]; in builtins.elemAt l 0 == builtins.elemAt l 1",
    "builtins.any (x: [ x ] == [ g ]) [ f ]", "builtins.tryEval ([ f ] == [ g ])",
]
WAYS = {
    "1": {"NIXEVAL_WORKERS": "1"},
    "8": {"NIXEVAL_WORKERS": "8"},
    "small": {"NIXEVAL_WORKERS": "8", "NIXEVAL_START": "0", "NIXEVAL_BATCH": "1"},
}


def main(args):
    if len(args) != 1:
        print(__doc__)
        return 2
    program_path = os.path.abspath(args[0])
    values = [VALUES[0], VALUES[9]] if os.environ.get("SOME") else VALUES
    lines = []

    def one(case):
        value, names, question = case
        name = f"{VALUES.index(value)}/{NAMES.index(names)}/{QUESTIONS.index(question)}"
        text = f"{WORK}  {names.replace('VALUE', f'({value})')}\nin builtins.seq warm ({question})\n"
        with common.Folder() as folder:
            with open(f"{folder}/cells.nix", "w") as file:
                file.write(text)
            options = ["--eval", "--strict", "--readonly-mode", "./cells.nix"]
            expected = common.run([common.NIX, *options], folder)
            found = {way: common.run([program_path, *options], folder, settings) for way, settings in WAYS.items()}
        return name, text, expected, found

    states, tasks, answers = collections.Counter(), collections.Counter(), collections.Counter()
    with concurrent.futures.ThreadPoolExecutor(common.JOBS) as pool:
        for name, text, expected, found in pool.map(one, itertools.product(values, NAMES, QUESTIONS)):
            answers[expected.out.strip()] += 1
            for way, result in found.items():
                state = common.state(expected, result)
                tasks[way] += result.counts["tasks"]
                states[state] += 1
                lines.append(f"{state} cells/{way}/{name}\n")
                if state in (*common.WRONG, "unknown"):
                    print(f"{state} with {way}: Nix {expected.out or expected.err[-200:]} now {result.out or result.err[-200:]}\n{text}")
    if os.environ.get("STATES"):
        with open(os.environ["STATES"], "w") as file:
            file.writelines(lines)
    print(f"cells: {sum(states.values())} cases,", *(f"{state} {count} " for state, count in sorted(states.items())))
    is_test = answers["true"] and answers["false"] and tasks["8"] and tasks["small"] and not tasks["1"]
    if not is_test:
        print("no test: Nix has only one answer, or no helper worked", dict(answers), dict(tasks))
    return 0 if is_test and not any(states[state] for state in (*common.WRONG, "unknown")) else 1


if __name__ == "__main__":
    common.main(main)
