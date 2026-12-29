#!/usr/bin/env python3
"""settings.py SEED COUNT PACKAGE    one cache of compiled code for commands with many different settings, against Nix 2.36.0

Each file is evaluated again and again with other settings and with another `$HOME`, so the code of other settings would show. The
values, the messages and the exit status have to be those of Nix. JOBS=N (default 5) is for this script."""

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
FILES = {
    "pipe": "let f = x: x + 1; in 3 |> f |> f",
    "home": "[ (toString ~/a) (builtins.typeOf ~/b) ]",
    "url": "[ http://example.org/a ]",
    "short": "[ (toString foo/bar) (toString ./x) ]",
    "abs": "[ (toString /etc/x) ]",
    "system": "[ builtins.currentSystem (builtins ? currentSystem) builtins.storeDir builtins.nixVersion builtins.langVersion ]",
    "time": "builtins ? currentTime",
    "deep": "let f = n: if n == 0 then 0 else 1 + f (n - 1); in f 400",
    "deeplist": "[ " * 300 + "1" + " ]" * 300,
    "deepparen": "(" * 900 + "1" + ")" * 900,
    "trace": 'builtins.traceVerbose "v" 1',
    "warn": 'builtins.warn "w" 2',
    "names": "builtins.attrNames builtins",
    "native": "builtins ? exec || builtins ? importNative",
    "search": "[ (builtins.tryEval <zz>).success builtins.nixPath ]",
    "curpos": 'let a.b = 1; in [ __curPos (builtins.unsafeGetAttrPos "b" a) ]',
    "drv": '(derivation { name = "n"; system = builtins.currentSystem; builder = "/b"; }).drvPath',
    "fetch": "builtins ? fetchClosure",
    "env": 'builtins.getEnv "HOME"',
    "import": "[ (import ./deep.nix) (import ./system.nix) (import ./drv.nix) ]",
    "path": "builtins.substring 0 9999 (toString ./.)",
    "dyn": 'let x = "a b"; in { ${x} = 1; a.${x}.c = 2; }',
    "or": "let or = 1; in [ (x: x) or ]",
    "float": "[ 1.0e3 .5 1. 100000000000000000.0 ]",
    # The names of an image have an order, too.
    "order1": 'builtins.deepSeq { bb = throw "bb"; zz = throw "zz"; mm = throw "mm"; } 1',
    "order2": 'builtins.deepSeq { zz = throw "zz"; mm = throw "mm"; bb = throw "bb"; } 1',
    "order3": 'builtins.deepSeq { mm = throw "mm"; zz = throw "zz"; bb = throw "bb"; } 1',
    "rec": "rec { a = b; b = a; c = 1; }.c",
    "div": "let a = 1; in [ (__div a 1) (__sub 3 a) (a < 2) ]",
    "shadow": "let __sub = a: b: 77; __lessThan = a: b: true; true = 0; in [ (3 - 1) (5 < 1) (-3) true ]",
    "bad": "{ a = 1; a = 2; }",
    "bad2": "let x = 1; in y",
    "abort": 'abort "x"',
    "archive": '"${./tree}"',
}
OPTIONS = """
max-call-depth 100|max-call-depth 300|max-call-depth 350|pure-eval true|restrict-eval true|eval-system zz-linux|system i686-linux
trace-verbose true|lint-url-literals warn|lint-url-literals fatal|lint-short-path-literals warn|lint-short-path-literals fatal
lint-absolute-path-literals warn|lint-absolute-path-literals fatal|abort-on-warn true|allow-unsafe-native-code-during-evaluation true
warn-short-path-literals true|use-case-hack true|use-case-hack false
"""
FEATURES = ("pipe-operators", "no-url-literals", "fetch-closure", "ca-derivations")
OTHERS = (["-I", "zz=."], ["--show-trace"], ["--store", "dummy://?store=/other/store"], ["--readonly-mode"], ["--quiet", "--quiet"])
SETTINGS = [
    [],
    *(["--option", *option.split()] for option in re.split(r"[|\n]", OPTIONS.strip())),
    *(["--extra-experimental-features", feature] for feature in FEATURES),
    *OTHERS,
]


def main(seed, count, package):
    folder = tempfile.mkdtemp(prefix="settings-")
    homes = [f"{folder}/home{i}" for i in (1, 2)]
    for home in homes:
        os.mkdir(home)
    for name, text in FILES.items():
        with open(f"{folder}/{name}.nix", "w") as file:
            file.write(text)
    os.mkdir(f"{folder}/tree")
    for name in ("a", "B~nix~case~hack~1", "b"):
        with open(f"{folder}/tree/{name}", "w") as file:
            file.write(name)

    def run(program, name, settings, home, **more):
        env = {"PATH": "/none", "HOME": home, "XDG_CACHE_HOME": f"{folder}/cache", "NIX_CONF_DIR": "/var/empty", "NIX_REMOTE": "dummy://", "NIX_PATH": ""}
        command = [f"{program}/nix-instantiate", "--eval", "--strict", *settings, "-E", f"import {folder}/{name}.nix"]
        result = subprocess.run(command, env=env | more, cwd=folder, capture_output=True, timeout=120)
        return result.returncode, result.stdout, result.stderr

    def compare(i):
        choice = random.Random(f"{seed} {i}")
        name, home = choice.choice(list(FILES)), choice.choice(homes)
        settings = [word for part in choice.sample(SETTINGS, choice.choice([1, 1, 1, 2, 3])) for word in part]
        log = f"{folder}/log{i}"
        # With it, an image also gets a small file.
        stress = {"_NIX_EVAL_CORE_STRESS": "9"} if i % 3 else {}
        same = run(NIX, name, settings, home), run(f"{package}/bin", name, settings, home, _NIX_EVAL_CORE_LOG=log, **stress)
        # Some settings are an error before there is an evaluator.
        text = ""
        if os.path.exists(log):
            with open(log) as file:
                text = file.read()
        return name, settings, *same, text

    counts, shown = collections.Counter(), collections.Counter()
    with concurrent.futures.ThreadPoolExecutor(int(os.environ.get("JOBS", "5"))) as pool:
        for name, settings, want, got, log in pool.map(compare, range(count)):
            counts["worked"] += log.startswith("on")
            counts["loaded"] += int((re.search(r"loaded (\d+)", log) or [0, 0])[1])
            if want != got:
                counts["different"] += 1
                shown[name] += 1
                if shown[name] <= 2:
                    print(f"{name} {settings}\n  Nix:  {want}\n  here: {got}"[:1500])
    shutil.rmtree(folder)
    print(f"{count} commands, {counts['different']} different. The evaluator worked in {counts['worked']}, with {counts['loaded']} files of the cache")
    return counts["different"] != 0 or counts["loaded"] < count // 5


sys.exit(main(int(sys.argv[1]), int(sys.argv[2]), os.path.realpath(sys.argv[3])))
