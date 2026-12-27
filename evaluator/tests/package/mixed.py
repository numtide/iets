#!/usr/bin/env python3
"""mixed.py SEED COUNT PACKAGE    random programs with one half in Nix and the other half in the evaluator, against Nix 2.36.0

Two programs of `random/programs.py`, or sometimes of `random/dense.py`, use each other: one is a file, which the evaluator gets, and one is a text, which stays in Nix. PACKAGE runs
with a collection at each safe point and a look for dead numbers at each question, with 1 and with 8 threads.
A difference that a run without stress has, too, is `plain`. The known one: the evaluator says that two names of one function are not equal."""

import collections
import concurrent.futures
import os
import subprocess
import sys

sys.dont_write_bytecode = True
sys.path.insert(1, os.path.dirname(os.path.abspath(__file__)) + "/../random")
import common
import dense
import programs

NIX = os.path.dirname(os.environ.get("NIX_ORACLE", "/nix/store/2k0k60h2bzva1ic8smphmppq7d5fi5s3-nix-2.36.0/bin/nix-instantiate"))
LIBRARY = """{ pass = x: x; hold = x: { get = x; list = [ x x ]; }; same = x: y: x == y; call = f: x: f x; force = x: builtins.deepSeq x x; names = s: builtins.attrNames s;
  try = x: builtins.tryEval (builtins.deepSeq x x); json = x: builtins.toJSON x; map = f: l: map f l; sort = l: builtins.sort (a: b: builtins.typeOf a < builtins.typeOf b) l;
  noise = n: builtins.length (builtins.filter (x: x ? a) (builtins.genList (i: { a = i; }) n)); each = f: s: builtins.mapAttrs (n: v: f v) s; }"""
MIXED = """let l = import ./library.nix; a = import ./%d.nix; b = (%s); t = x: let r = builtins.tryEval x; in if r.success then r.value else "failed"; n = builtins.seq (l.noise 5) 0;
  kinds = v: if builtins.isAttrs v then builtins.mapAttrs (n: v: t (builtins.typeOf v)) v else if builtins.isList v then map (v: t (builtins.typeOf v)) v else builtins.typeOf v;
  ha = l.hold a; hb = l.hold b; in builtins.seq n [
  (t (kinds a)) (t (kinds b)) (t (kinds (l.pass a))) (t (kinds (l.pass b))) (t (l.same a a)) (t (l.same b b)) (t (a == ha.get)) (t (b == hb.get)) (t (l.same [ a b ] [ (l.pass a) (l.pass b) ]))
  (t (hb.list == [ b b ])) (t (ha.list == [ a a ])) (t (l.try b).success) (t (l.try a).success) (t (l.json (kinds b))) (t (builtins.toJSON (l.hold (kinds a)))) (t (l.map (x: [ x (l.pass x) ]) [ a b 1 ] == [ [ a a ] [ b b ] [ 1 1 ] ]))
  (t (kinds (l.call (x: { inherit x; y = l.hold x; }) b).y)) (t (kinds (l.each (x: [ x ]) { p = a; q = b; }))) (t (builtins.seq (l.noise 9) (b == hb.get))) (t (builtins.seq (l.noise 9) (ha.list == [ a a ])))
  (t (map builtins.typeOf (l.sort [ a b 1 "x" l.pass ]))) (t (l.each (x: x == b) { p = a; q = b; })) (t (l.force b == b)) (t (l.names { inherit a b; })) ]"""


def half(seed, number):
    return dense.program(seed, number)[1] if number % 7 == 0 else programs.Program(f"{seed}/{number}").text()


def main(arguments):
    seed, count, package = arguments[0], int(arguments[1]), os.path.realpath(arguments[2])
    states, on, values, collected = collections.Counter(), 0, 0, 0
    with common.Folder() as folder:
        with open(f"{folder}/library.nix", "w") as file:
            file.write(LIBRARY)

        def run(program, text, number="", **more):
            log = f"{folder}/log{number}"
            env = common.environment(folder) | {"NIX_REMOTE": "dummy://", "_NIX_EVAL_CORE_LOG": log, **more}
            command = [f"{program}/nix-instantiate", "--eval", "--strict", "--option", "max-call-depth", "1000", "-E", text]
            try:
                result = subprocess.run(command, capture_output=True, stdin=subprocess.DEVNULL, cwd=folder, env=env, timeout=120)
            except subprocess.TimeoutExpired:
                return ("no end",), ""
            lines = ""
            if number and os.path.exists(log):
                with open(log) as file:
                    lines = file.read()
                os.remove(log)
            return (result.returncode, result.stdout, result.stderr), lines

        def one(number):
            with open(f"{folder}/{number}.nix", "w") as file:
                file.write(half(seed, number))
            text = MIXED % (number, half(seed, count + number))
            want, _ = run(NIX, text)
            found = []
            for threads in ("1", "8"):
                got, lines = run(f"{package}/bin", text, f"{number}-{threads}", _NIX_EVAL_CORE_STRESS="1", _NIX_EVAL_CORE_THREADS=threads)
                state = "same"
                if got != want:
                    state = "plain" if run(f"{package}/bin", text, _NIX_EVAL_CORE_THREADS=threads)[0] == got else "different"
                found.append((state, threads, got, lines))
            return number, want, found

        with concurrent.futures.ThreadPoolExecutor(common.JOBS) as pool:
            for number, want, found in pool.map(one, range(count)):
                values += want[0] == 0
                for state, threads, got, lines in found:
                    states[state] += 1
                    on += lines.startswith("on")
                    collected += " collections 0 " not in lines
                    if state == "different" and states[state] <= 5:
                        print(f"program {number} with {threads} threads\n  Nix: {str(want)[:300]}\n  now: {str(got)[-300:]}")
    print(f"{count} programs, {values} give a value: {states['same']} runs are the same, {states['plain']} plain, {states['different']} different. The evaluator worked in {on} and freed memory in {collected}")
    return bool(states["different"] or on < count or collected < count)


if __name__ == "__main__":
    common.main(main)
