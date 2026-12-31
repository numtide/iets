#!/usr/bin/env python3
"""outside.py PACKAGE    a restricted or pure evaluation looks at no file outside, against Nix 2.36.0

The helpers of the evaluator begin with values that Nix never comes to. The first value of each program here takes long and ends the
command with an error, and the others need a file that the evaluation may not see. So Nix never looks at it. A system call of a helper
shows that the file exists, how large it is, or waits for a server that is away.

`strace` comes from NIXPKGS=FOLDER. It is good only if no command looks at more than Nix does, and if a control does: the same
programs without a restriction. JOBS=N (default 4) is for this script."""

import concurrent.futures
import os
import re
import subprocess
import sys
import tempfile

NIX = os.path.dirname(os.environ.get("NIX_ORACLE", "/nix/store/2k0k60h2bzva1ic8smphmppq7d5fi5s3-nix-2.36.0/bin/nix-instantiate"))
JOBS = int(os.environ.get("JOBS", "4"))
USES = {
    "readFile": "builtins.readFile PATH",
    "import": "import PATH",
    "readDir": 'builtins.readDir (PATH + "/..")',
    "exists": "builtins.pathExists PATH",
    "type": "builtins.readFileType PATH",
    "hash": 'builtins.hashFile "sha256" PATH',
    "source": 'builtins.path { path = PATH; name = "s"; }',
    "text": '"${PATH}"',
    "link": "builtins.readFile ./link",
}
PROGRAM = """let
  work = i: builtins.foldl' (a: b: a + builtins.foldl' (c: d: c + d * i) b (builtins.genList (x: x) 1000)) 0 (builtins.genList (x: x) 2000);
in { a = builtins.seq (work 1) (throw "the end"); b = map (i: builtins.seq (builtins.toString i) (USE)) (builtins.genList (i: i) 200); }
// builtins.listToAttrs (builtins.genList (i: { name = "c${toString i}"; value = [ i (USE) ]; }) 100)"""
# In "stored", the folder that restricted mode allows is a store path, and the other one is a store path beside it.
MODES = {
    "stored": ["nix-instantiate", "--eval", "--strict", "--json", "--option", "restrict-eval", "true", "-I", "x=IN", "-E", "import IN/values.nix"],
    "restricted": ["nix-instantiate", "--eval", "--strict", "--json", "--option", "restrict-eval", "true", "-I", "x=IN", "-E", "import IN/values.nix"],
    "pure": ["nix", "eval", "--json", "path:IN#values"],
    "free": ["nix-instantiate", "--eval", "--strict", "--json", "-E", "import IN/values.nix"],
}
# With `strace -y`: the call, the folder of a file number, and the path.
CALL = re.compile(r'^\d+ +(\w+)\((?:\w+<([^>]*)>, )?"((?:[^"\\]|\\.)*)"', re.M)


def run(strace, programs, folder, use, mode, side):
    place = f"{folder}/{use}-{mode}-{side}"
    os.makedirs(f"{place}/in")
    os.makedirs(f"{place}/out")
    env = {
        "PATH": os.environ["PATH"],
        "HOME": place,
        "NIX_REMOTE": f"local?root={place}/store",
        "NIX_CONFIG": "experimental-features = nix-command flakes\nbuild-users-group =\neval-cache = false",
        "_NIX_EVAL_CORE_LOG": f"{place}/log",
        "_NIX_EVAL_CORE_THREADS": "8",
    }
    add = lambda path: subprocess.run([f"{NIX}/nix-store", "--add", path], capture_output=True, text=True, env=env, check=True).stdout.strip()
    with open(f"{place}/out/file.nix", "w") as file:
        file.write("5")
    outside = add(f"{place}/out") if mode == "stored" else f"{place}/out"
    os.symlink(f"{outside}/file.nix", f"{place}/in/link")
    with open(f"{place}/in/values.nix", "w") as file:
        file.write(PROGRAM.replace("USE", USES[use].replace("PATH", f"{outside}/file.nix")))
    with open(f"{place}/in/flake.nix", "w") as file:
        file.write("{ outputs = _: { values = import ./values.nix; }; }")
    inside = add(f"{place}/in") if mode == "stored" else f"{place}/in"
    command = [word.replace("IN", inside) for word in MODES[mode]]
    traced = [strace, "-f", "-y", "-s", "300", "-e", "trace=%file", "-o", f"{place}/trace", f"{programs}/{command[0]}", *command[1:]]
    done = subprocess.run(traced, capture_output=True, env=env, timeout=300)
    with open(f"{place}/trace", errors="replace") as file:
        calls = [(call, os.path.normpath(os.path.join(folder or "/", path))) for call, folder, path in CALL.findall(file.read())]
    looks = {f"{call} {path.removeprefix(place)}" for call, path in calls if path.startswith(f"{place}/out") or f"{outside}/" in f"{path}/"}
    log = ""
    if os.path.exists(f"{place}/log"):
        with open(f"{place}/log") as file:
            log = file.read()
    subprocess.run(["chmod", "-R", "u+w", place], check=True)
    subprocess.run(["rm", "-rf", place], check=True)
    # A flake lies in the store, and its place there comes from the folder.
    clean = re.sub(rb"/nix/store/\w{32}-", b"STORE-", done.stderr.replace(place.encode(), b"PLACE"))
    return (done.returncode, done.stdout, clean), looks, log


def main():
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    package = os.path.abspath(sys.argv[1]) + "/bin"
    build = subprocess.run([f"{NIX}/nix-build", os.environ["NIXPKGS"], "-A", "strace", "--no-out-link"], capture_output=True, text=True, check=True)
    strace = build.stdout.split()[-1] + "/bin/strace"
    wrong = off = 0
    controls = set()
    with tempfile.TemporaryDirectory(prefix="outside-") as folder, concurrent.futures.ThreadPoolExecutor(JOBS) as pool:
        folder = os.path.realpath(folder)
        jobs = [(use, mode, [pool.submit(run, strace, programs, folder, use, mode, side) for side, programs in (("nix", NIX), ("core", package))]) for use in USES for mode in MODES]
        for use, mode, results in jobs:
            (want, may, _), (got, looks, log) = [result.result() for result in results]
            off += "on" not in log.split()
            more = sorted(looks - may)
            if mode == "free" and more:
                controls.add(use)
            if got != want or mode != "free" and more:
                wrong += 1
                print(f"WRONG {use} {mode}: it looks at {more[:4]}\n  is   {got}\n  want {want}"[:2000])
    is_good = not wrong and not off and len(controls) > len(USES) // 2
    print(f"{len(jobs)} commands, {wrong} wrong, {off} without the evaluator. Without a restriction, helpers look at the file of {len(controls)} of {len(USES)} programs: {'good' if is_good else 'BAD'}")
    sys.exit(not is_good)


main()
