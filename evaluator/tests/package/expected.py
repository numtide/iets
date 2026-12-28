#!/usr/bin/env python3
"""expected.py SEED COUNT PACKAGE    commands that ask for many packages, one after the other, against Nix 2.36.0

PACKAGE is a Nix with the evaluator. For such commands its threads work ahead (`expect` in eval_core.h), and an error that Nix ignores
is not looked for again (`EC_TRY`). Each program is a random set of packages: good ones, some that fail in each way, with a trace or a warning,
some that share a value that fails, and some that never end after an error that ends the command.

Each command runs with 1 and 8 threads, and with a collection at many places. The output, the messages, the exit status and the paths
in the store have to be those of Nix. It is good only if the evaluator worked, and if no error that Nix ignores made a new start.
JOBS=N (default 5) is for this script. KEEP=FOLDER keeps the programs."""

import collections
import concurrent.futures
import os
import random
import re
import shutil
import subprocess
import sys
import tempfile

NIX = os.path.dirname(os.environ.get("NIX_ORACLE", "/nix/store/2k0k60h2bzva1ic8smphmppq7d5fi5s3-nix-2.36.0/bin/nix-instantiate"))
JOBS = int(os.environ.get("JOBS", "5"))
WAYS = {"1": {}, "8": {}, "8 often": {"_NIX_EVAL_CORE_STRESS": "40"}}
SYSTEM = "x86_64-linux"

HEAD = """{ system ? "x86_64-linux" }: let
  drv = name: more: derivation ({ inherit name system; builder = "/bin/sh"; } // more);
  work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 400);
  endless = i: let l = builtins.genList (x: x) 10000; f = builtins.foldl'; in f (a: b: f (a: b: f (a: b: a + b) a l) a l) i l;
  pkg = name: more: { meta = { description = "what ${name} does"; n = work 3; }; } // drv name more;
  options = import ./options.nix work;
  bad = throw "a shared value fails"; loud = builtins.trace "a loud value" (assert false; 1);
"""


def package(rng, i, is_open, names):
    """One attribute: its name and its text. With `is_open`, an error that Nix ignores can be there, and no other one."""
    name = f"p{rng.randrange(1000)}x{i}"
    good = f'pkg "{name}-{rng.randrange(9)}.{i}"'
    use = " ".join(f"${{s.{other}}}" for other in rng.sample(names, min(len(names), rng.randrange(3))))
    more = rng.choice(["{ }", f'{{ n = work {i}; }}', f'{{ out2 = "{use}"; }}', '{ outputs = [ "out" "dev" ]; }', f'{{ text = builtins.toFile "t{i}" "text {i}"; }}', f"(if options {i} == options {i + rng.randrange(2)} then {{ same = true; }} else {{ }})"])
    calm = [f"{good} {more}"] * 8 + [f'builtins.trace "{name} is here" ({good} {more})', f'{good} (builtins.trace "attributes of {name}" {more})', f'builtins.warn "{name} is old" ({good} {more})', f'({good} {more}) // {{ meta.description = builtins.trace "read {name}" "d"; }}', f"{i}", f'"{name}"', "x: x", "[ ]", "{ a = 1; }"]
    fails = ["bad", "loud", 'throw "no"', f"assert work {i} < 0; {good} {more}", f"assert (options {i} == options {i + 1}) || false; {good} {more}", f"assert [ {i} ] == [ 0 ]; {good} {more}", f"{good} {{ a = bad; }}", f"{good} {{ a = loud; }}", f'builtins.trace "{name} fails" (throw "no")', f'({good} {more}) // {{ meta = bad; }}', f'({good} {more}) // {{ meta.description = loud; }}', f'({good} {more}) // {{ name = bad; }}', f'({good} {more}) // {{ type = throw "no"; }}']
    text = rng.choice(fails if is_open and rng.random() < 0.3 else calm)
    is_plain = text.startswith("pkg")
    if is_plain and "bad" not in text and "loud" not in text:
        names.append(name)
    return name, text


def program(rng, is_open, ends):
    names, lines = [], []
    count = rng.choice([3, 30, 150, 400])
    for i in range(count):
        name, text = package(rng, i, is_open, names)
        lines.append(f"    {name} = {text};")
    if is_open and rng.random() < 0.6:
        inner = [package(rng, 1000 + i, True, []) for i in range(rng.choice([2, 40]))]
        lines.append("    sub = { recurseForDerivations = " + rng.choice(["true", 'builtins.trace "asked" true', "bad", "false"]) + "; " + " ".join(f"{name} = {text};" for name, text in inner) + " };")
    if ends:
        # Nix comes to `a` first in each order of the names, and it ends there.
        fatal = rng.choice(['abort "the end"', '1 + "a"', "{ }.missing", 'builtins.trace "last" (abort "the end")'])
        lines = [f"    a = {fatal};"] + [f'    z{i} = pkg "z{i}" {{ n = endless {i}; }};' for i in range(20)] + lines
    return HEAD + "  s = {\n" + "\n".join(lines) + "\n  };\nin s\n"


# Its names come after the start of the helpers, so nobody knows the order that they have in Nix.
OPTIONS = 'work: i: { zeta = work i; alpha = [ (work i) ]; mu = "text${toString (work 1)}"; beta = { inner = work 1; }; }'
FLAKE = """{ outputs = { self }: let s = import ./default.nix { system = "x86_64-linux"; }; in { %s }; }"""


def commands(rng, folder, is_open, ends):
    """The commands that ignore errors, or those that do not. With `ends`, only those that end at the first fatal error."""
    query = ["nix-env", "-f", "default.nix", "-qaP"]
    flake = f"path:{folder}"
    if is_open:
        forms = [[], ["--drv-path"], ["--out-path"], ["--json"], ["--json", "--meta", "--drv-path"], ["--xml", "--meta"], ["--description"], ["--system"], ["--drv-path", "p1*"]]
        yield from ([*query, *form] for form in rng.sample(forms, 4))
        if ends:
            return
        yield from (["nix", "search", *form, flake, "^"] for form in ([], ["--json"]))
        yield from (["nix", "flake", "show", "--legacy", *form, flake] for form in ([], ["--json"]))
    else:
        yield [*query, "--drv-path"]
        yield ["nix", "flake", "check", *([] if ends else rng.choice([[], ["--keep-going"]])), "--no-build", flake]
        yield ["nix", "flake", "show", *rng.choice([[], ["--json"]]), flake]
        yield ["nix-instantiate", "-E", "import ./default.nix { }"]
        yield ["nix", "build", "--dry-run", f"{flake}#packages.{SYSTEM}.a"]


def run(bin_folder, command, folder, place, way=None):
    """The status, the output, the messages and the names in the store. A store has another place for each run."""
    os.makedirs(f"{place}/home")
    env = {"PATH": "/none", "HOME": f"{place}/home", "NIX_PATH": "", "TERM": "dumb", "GC_MARKERS": "1", "NIX_CONFIG": "experimental-features = nix-command flakes\nfsync-metadata = false\nbuild-users-group =\nsandbox = false\nsubstituters ="}
    if way is not None:
        env |= {"_NIX_EVAL_CORE_THREADS": way[0], "_NIX_EVAL_CORE_LOG": f"{place}/log"} | WAYS[way]
    try:
        result = subprocess.run([f"{bin_folder}/{command[0]}", "--store", f"{place}/store", *command[1:]], capture_output=True, cwd=folder, env=env, timeout=120, stdin=subprocess.DEVNULL)
    except subprocess.TimeoutExpired:
        return ("no end",), ""
    paths = f"{place}/store/nix/store"
    names = sorted(name for name in os.listdir(paths) if not name.startswith(".")) if os.path.isdir(paths) else []
    log = ""
    if way is not None and os.path.exists(f"{place}/log"):
        with open(f"{place}/log") as file:
            log = file.read()
    clean = lambda text: text.replace(place.encode(), b"PLACE")
    subprocess.run(["chmod", "-R", "u+w", place], check=False)
    shutil.rmtree(place, ignore_errors=True)
    return (result.returncode, clean(result.stdout), clean(result.stderr), names), log


def main(arguments):
    seed, count, package_bin = int(arguments[0]), int(arguments[1]), f"{os.path.realpath(arguments[2])}"
    if os.path.isdir(f"{package_bin}/bin"):
        package_bin += "/bin"
    top = os.environ.get("KEEP") or tempfile.mkdtemp(prefix="expected-")
    counts, different = collections.Counter(), 0
    with concurrent.futures.ThreadPoolExecutor(JOBS) as pool:
        cases = []
        for number in range(seed, seed + count):
            rng = random.Random(number)
            is_open = rng.random() < 0.6
            ends = rng.random() < (0.2 if is_open else 0.5)
            folder = f"{top}/{number}"
            os.makedirs(folder, exist_ok=True)
            with open(f"{folder}/default.nix", "w") as file:
                file.write(program(rng, is_open, ends))
            with open(f"{folder}/options.nix", "w") as file:
                file.write(OPTIONS)
            output = "legacyPackages" if is_open else "packages"
            with open(f"{folder}/flake.nix", "w") as file:
                file.write(FLAKE % f"{output}.{SYSTEM} = s;")
            for k, command in enumerate(commands(rng, folder, is_open, ends)):
                place = f"{top}/run-{number}-{k}"
                want = pool.submit(run, NIX, command, folder, f"{place}-nix")
                found = [(way, pool.submit(run, package_bin, command, folder, f"{place}-{way.replace(' ', '-')}", way)) for way in WAYS]
                cases.append((number, command, is_open and not ends, want, found))
        for number, command, is_calm, want, found in cases:
            want, _ = want.result()
            counts["status " + str(want[0])] += 1
            for way, result in found:
                got, log = result.result()
                counts["runs"] += 1
                counts["worked"] += bool(re.search("^on$", log, re.M))
                again = re.findall("^again.*", log, re.M)
                counts["again"] += bool(again)
                counts["again for an ignored error"] += bool(again) and is_calm and want[0] == 0
                if got != want:
                    different += 1
                    parts = [name for name, a, b in zip(("status", "output", "messages", "store"), want, got) if a != b]
                    print(f"BAD {number} with {way}: {' '.join(command)}: {' '.join(parts) or got[0]}\n  Nix: {str(want)[:200]} .. {str(want[2] if len(want) > 2 else '')[-300:]}\n  now: {str(got)[:200]} .. {str(got[2] if len(got) > 2 else '')[-300:]}"[:1500])
    if not os.environ.get("KEEP"):
        shutil.rmtree(top)
    print(f"{counts['runs']} runs, {different} different. The evaluator worked in {counts['worked']}. {dict(counts)}")
    return bool(different or counts["status no end"] or not counts["runs"] or counts["worked"] < counts["runs"] or counts["again for an ignored error"])


if __name__ == "__main__":
    if len(sys.argv) != 4:
        sys.exit(__doc__)
    sys.exit(main(sys.argv[1:]))
