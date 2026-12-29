#!/usr/bin/env python3
"""soon.py PACKAGE [PART]    many results in one command of PACKAGE, a Nix with the evaluator, against Nix 2.36.0

Nix tells the evaluator which values it needs (`soon` in `eval_core.h`), and helpers begin with them. The output, the messages, the
exit status and the paths have to be those of Nix, also with an error, a trace or another kind of value in the middle.

derivations  `nix-instantiate`, `nix-build` and `nix build` of sets, lists and several attributes
values       `--json`, `--strict` and `nix eval` of sets and lists that Nix has, not the evaluator
flakes       `nix flake check` with many systems and checks

Each command runs with 1 and 8 threads. It is good only if the evaluator worked, and if it got such values with 8 threads.
JOBS=N (default 5) is for this script."""

import concurrent.futures
import os
import re
import subprocess
import sys
import tempfile

NIX = os.path.dirname(os.environ.get("NIX_ORACLE", "/nix/store/2k0k60h2bzva1ic8smphmppq7d5fi5s3-nix-2.36.0/bin/nix-instantiate"))
JOBS = int(os.environ.get("JOBS", "5"))
WAYS = {"1": {}, "8": {}, "8 often": {"_NIX_EVAL_CORE_STRESS": "40"}}

LIB = """rec {
  t = builtins.toString;
  work = n: builtins.foldl' (a: b: a + builtins.stringLength (t (a * b))) n (builtins.genList (x: x) 40000);
  drv = name: more: derivation ({ inherit name; system = "x86_64-linux"; builder = "/b"; args = [ (t (work (builtins.stringLength name))) ]; } // more);
  many = f: builtins.listToAttrs (builtins.genList (i: { name = "a${t i}"; value = f i; }) 24);
  list = f: builtins.genList f 24;
  system = x: { config.system.build.toplevel = x; };
}"""

DERIVATIONS = {
    "plain": 'many (i: drv "x${t i}" { outputs = [ "out" "dev" ]; })',
    "throw": 'many (i: if i == 13 then throw "bad ${t (work i)}" else drv "x${t i}" { })',
    "throw-inside": 'many (i: drv "x${t i}" (if i == 5 || i == 17 then { a = throw "bad ${t i}"; } else { }))',
    "assert": 'many (i: assert i != 7; drv "x${t i}" { })',
    "trace": 'many (i: builtins.trace "at ${t i}" (drv "x${t i}" { a = builtins.trace "in ${t i}" i; }))',
    "endless": 'let s = many (i: if i == 11 then s.a11 else drv "x${t i}" { }); in s',
    "each-other": 'let s = many (i: drv "x${t i}" (if i == 11 then { a = s.a12; } else if i == 12 then { a = s.a11; } else { })); in s',
    "nested": 'many (i: { recurseForDerivations = i != 3; } // many (j: if j < 3 then drv "x${t i}-${t j}" { } else j))',
    "nested-throw": 'many (i: { recurseForDerivations = if i == 6 then throw "r" else true; x = drv "x${t i}" { }; })',
    "other-kinds": 'many (i: if i == 2 then 5 else if i == 3 then x: x else if i == 4 then "s" else drv "x${t i}" { })',
    "same": 'let d = drv "x" { }; in many (i: if i / 2 * 2 == i then d else drv "x${t i}" { })',
    "list": 'list (i: drv "x${t i}" { i = work i; })',
    "output-name": 'many (i: drv "x${t i}" { } // { outputName = if i == 6 then throw "o" else "out"; })',
    "deep": 'let deep = n: if n == 0 then 0 else 1 + deep (n - 1); in many (i: drv "x${t i}" { a = deep (if i == 8 then 30000 else 100); })',
    "to-file": 'let p = drv "p" { }; in many (i: drv "x${t i}" { inherit p; f = builtins.toFile "f${t i}" (t i); })',
    "no-file": 'many (i: if i == 3 then builtins.readFile /no/such/file else drv "x${t i}" { })',
    "bad-name": 'many (i: drv (if i == 3 then "a b" else "x${t i}") { })',
}
PLACES = """{ a = many (i: drv "x${t i}" { }); b = list (i: drv "y${t i}" { }); c.d = many (i: if i == 5 then throw "five" else drv "z${t i}" { });
  f = { x ? 1 }: many (i: drv "f${t (x + i)}" { }); "q.r" = drv "q" { }; g = builtins.trace "g" (drv "g" { }); }"""
PATHS = (
    "a.a1 a.a2 a.a3 a.a4", "b.1 b.2 b.7", "a.a1 a.nope a.a3", "a.a1 nope.x a.a3", "c.d.a1 c.d.a5 c.d.a7", "f.a1 f.a2 a.a1", "g a.a1 g",
    '"q.r" a.a1 "q.r"', 'a.a1 "q', "b.1 b.99 b.2", "a c.d", "a b", "a.a1.outPath a.a2.name",
)  # fmt: skip
VALUES = {
    "numbers": "list (i: t (work i))",
    "trace": 'list (i: builtins.trace "at ${t i}" (work i))',
    "throw": 'list (i: if i == 9 then throw "s ${t (work 1)}" else work i)',
    "sets": "list (i: { a = work i; b = { c = [ (work (i + 1)) ]; }; })",
    "throw-inside": 'many (i: { a = work i; b = if i == 15 then throw "z" else [ (work i) ]; })',
    "function": "many (i: if i == 15 then (x: x) else { v = work i; })",
    "out-path": 'many (i: { outPath = "o${t (work i)}"; other = throw "never"; })',
    "to-string": 'many (i: { __toString = s: "o${t (work i)}"; other = throw "never"; })',
    "half-a-letter": 'many (i: if i == 3 then builtins.substring 0 1 "ä" else work i)',
    "derivations": 'many (i: drv "x${t i}" { b = [ i ]; })',
}
FLAKES = {
    "good": 'nixosConfigurations = many (i: system (drv "x${t i}" { })); checks.x86_64-linux = many (i: drv "c${t i}" { }); packages.x86_64-linux = many (i: drv "p${t i}" { });',
    "throw": 'nixosConfigurations = many (i: system (if i == 13 || i == 4 then throw "bad ${t (work i)}" else drv "x${t i}" { }));',
    "nothing": 'nixosConfigurations = many (i: if i == 13 then { config.system.build = { }; } else system (drv "x${t i}" { }));',
    "type": 'nixosConfigurations = many (i: system (if i == 13 then { type = throw "t"; } else if i == 14 then 5 else drv "x${t i}" { }));',
    "function": 'nixosConfigurations = many (i: if i == 3 then ({ }: system (drv "f" { })) else system (drv "x${t i}" { }));',
    "trace": 'nixosConfigurations = many (i: builtins.trace "at ${t i}" (system (builtins.trace "in ${t i}" (drv "x${t i}" { }))));',
    "check": 'checks.x86_64-linux = many (i: drv "c${t i}" (if i == 6 then { a = throw "six"; } else { })); packages.x86_64-linux = many (i: if i == 5 then 7 else drv "p${t i}" { });',
}


def write(folder, name, text):
    path = f"{folder}/{name}"
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as file:
        file.write(text)
    return path


def commands(folder):
    """The commands of each part, and whether the evaluator gets such values in all of them."""
    write(folder, "lib.nix", LIB)
    parts = {"derivations": [], "values": [], "flakes": []}
    for name, text in DERIVATIONS.items():
        file = write(folder, f"d/{name}.nix", f"with import ../lib.nix; {text}")
        parts["derivations"] += [
            ["nix-instantiate", "-E", f"import {file}"],
            ["nix-build", "--dry-run", "-E", f"import {file}"],
            ["nix", "build", "--dry-run", "--impure", "-f", file],
            ["nix", "build", "--dry-run", "--impure", "-f", file, "a1", "a3", "a13", "a5"],
        ]
    file = write(folder, "d/places.nix", f"with import ../lib.nix; {PLACES}")
    for paths in map(str.split, PATHS):
        attributes = [word for path in paths for word in ("-A", path)]
        parts["derivations"] += [
            ["nix-instantiate", "-E", f"import {file}", *attributes],
            ["nix-build", "--dry-run", "-E", f"import {file}", *attributes],
            ["nix", "build", "--dry-run", "--impure", "-f", file, *paths],
        ]
    for name, text in VALUES.items():
        file = write(folder, f"v/{name}.nix", f"with import ../lib.nix; {text}")
        parts["values"] += [
            ["nix-instantiate", "--eval", "--strict", "--json", "-E", f"import {file}"],
            ["nix-instantiate", "--eval", "--strict", "-E", f"import {file}"],
            ["nix-instantiate", "--eval", "-E", f"let a = import {file}; in builtins.toJSON [ a a 1 a ]"],
            ["nix", "eval", "--impure", "-f", file],
            ["nix", "eval", "--json", "--impure", "--expr", f"let a = import {file}; in {{ x = a; y = [ a ]; }}"],
        ]
    for name, text in FLAKES.items():
        write(folder, f"f/{name}/lib.nix", LIB)
        write(folder, f"f/{name}/flake.nix", f"{{ outputs = {{ self }}: with import ./lib.nix; {{ {text} }}; }}")
        for flags in ([], ["--keep-going"]):
            parts["flakes"].append(["nix", "flake", "check", "--no-build", *flags, f"path:{folder}/f/{name}"])
    return parts


def run(folder, number, command, programs, way):
    own = f"{folder}/runs/{number}-{way.replace(' ', '-')}"
    os.makedirs(own)
    env = {
        "PATH": os.environ["PATH"],
        "HOME": own,
        "NIX_REMOTE": f"local?root={own}/store",
        "NIX_CONFIG": "experimental-features = nix-command flakes\neval-cache = false",
        "_NIX_EVAL_CORE_LOG": f"{own}/log",
        "_NIX_EVAL_CORE_THREADS": way[0],
        **WAYS.get(way, {}),
    }
    done = subprocess.run([f"{programs}/{command[0]}", *command[1:]], capture_output=True, env=env, timeout=300)
    try:
        with open(f"{own}/log") as file:
            log = file.read()
    except FileNotFoundError:
        log = ""
    subprocess.run(["chmod", "-R", "u+w", own], check=True)
    subprocess.run(["rm", "-rf", own], check=True)
    return (done.returncode, done.stdout, done.stderr.replace(own.encode(), b"OWN")), log


def main():
    if len(sys.argv) < 2:
        sys.exit(__doc__)
    package = os.path.abspath(sys.argv[1]) + "/bin"
    bad = 0
    with tempfile.TemporaryDirectory(prefix="soon-") as folder, concurrent.futures.ThreadPoolExecutor(JOBS) as pool:
        for part, all_of_part in commands(folder).items():
            if sys.argv[2:] and part not in sys.argv[2:]:
                continue
            jobs = []
            for command in all_of_part:
                number = f"{part}-{len(jobs)}"
                runs = [(NIX, "0"), *((package, way) for way in WAYS)]
                jobs.append((command, [pool.submit(run, folder, number, command, *each) for each in runs]))
            wrong = off = got = 0
            for command, results in jobs:
                (want, _), *others = [result.result() for result in results]
                for way, (is_, log) in zip(WAYS, others):
                    if is_ != want:
                        wrong += 1
                        print(f"WRONG with {way}: {' '.join(command)}\n  is   {is_}\n  want {want}"[:3000])
                    off += "on" not in log.split()
                    got += way == "8" and any(int(count) for count in re.findall(r"\bsoon (\d+)", log))
            is_good = not wrong and not off and got > len(jobs) // 3
            bad += not is_good
            print(f"{part}: {len(jobs)} commands, {wrong} wrong, {off} without the evaluator, {got} told what they need: {'good' if is_good else 'BAD'}")
    sys.exit(bool(bad))


main()
