#!/usr/bin/env python3
"""names.py PACKAGE    names of files that a file system can change or find in another form, against Nix 2.36.0

On macOS, `a` and `A` can be one file, `é` has two forms, and Nix adds a suffix to a name that it cannot write. An evaluation copies such
sources to the store and reads the copies. A folder that can be read but not searched is a case, too. So is a source whose hash is in the
cache of Nix: here it is a wrong one, and Nix believes it.
JOBS=N (default 5) is for this script. IN=FOLDER is on the file system to test."""

import collections
import concurrent.futures
import os
import re
import shutil
import sqlite3
import subprocess
import sys
import tempfile

NIX = os.path.dirname(os.environ.get("NIX_ORACLE", "/nix/store/2k0k60h2bzva1ic8smphmppq7d5fi5s3-nix-2.36.0/bin/nix-instantiate"))
JOBS = int(os.environ.get("JOBS", "5"))
MARK = "~nix~case~hack~"
WRONG = "sha256-" + "A" * 43 + "="
FLAKE = """{ outputs = { self }: let copy = "${./.}"; part = builtins.path { path = ./.; name = "m"; filter = p: t: t != "directory"; }; in { a = builtins.pathExists "${copy}/README.nix"; b = import "${copy}/README.nix"; c = builtins.pathExists "${self}/README.nix";
  d = import "${self}/Readme.nix"; e = builtins.pathExists ./README.nix; f = builtins.readDir "${self}/dir"; g = builtins.readDir "${./Dir}"; h = builtins.pathExists "${./Dir}/X";
  i = builtins.hashFile "md5" "${copy}/README.nix"; j = builtins.readDir copy; k = builtins.path { path = ./.; name = "k"; filter = p: t: builtins.trace "${baseNameOf p} ${t}" true; }; l = "${./.} ${./Dir}";
  m = import (part + "/README.nix"); n = builtins.readFile "${part}/README.nix" + builtins.toJSON (builtins.readDir part); }; }"""


def write(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as file:
        file.write(text)


def make(folder):
    for name, text in {"Readme.nix": '"readme"', "Dir/x": "x", "caf\u00e9.nix": '"one form"', "cafe\u0301b.nix": '"the other form"', "stra\u00dfe": "s", "K\u212a": "kelvin", "Dir/\u00c9": "e"}.items():
        write(f"{folder}/s/{name}", text)
    # A file and one that has the name of it without the mark: of the same kind, and of each other one.
    for name in ("A", f"a{MARK}7", "B/x", f"b{MARK}3/x"):
        write(f"{folder}/c/{name}", name)
    write(f"{folder}/m1/A", "f"), write(f"{folder}/m1/a{MARK}1/x", "x")
    write(f"{folder}/m2/A/y", "y"), write(f"{folder}/m2/a{MARK}1", "f")
    write(f"{folder}/m3/A", "f"), os.symlink("A", f"{folder}/m3/a{MARK}1")
    write(f"{folder}/m4/B", "f"), write(f"{folder}/m4/a{MARK}1", "f")
    write(f"{folder}/m5/sub/{MARK}1", "f"), write(f"{folder}/m5/{MARK}1", "f")
    write(f"{folder}/closed/x.nix", "1"), write(f"{folder}/closed/y", "2")
    os.chmod(f"{folder}/closed", 0o644)
    shutil.copytree(f"{folder}/s", f"{folder}/g")
    write(f"{folder}/g/flake.nix", FLAKE)
    git = {"PATH": os.environ["PATH"], "HOME": folder, "GIT_CONFIG_NOSYSTEM": "1"} | {f"GIT_{who}_{what}": "2026-01-01T00:00:00Z" if what == "DATE" else "a" for who in ("AUTHOR", "COMMITTER") for what in ("NAME", "EMAIL", "DATE")}
    for command in (["init", "-q", "."], ["add", "-A"], ["commit", "-qm", "x"]):
        subprocess.run(["git", *command], cwd=f"{folder}/g", env=git, check=True)


def commands(folder):
    let = 'let kept = builtins.path { path = ./s; name = "n"; filter = p: t: true; }; part = builtins.filterSource (p: t: baseNameOf p != "x") ./s; d = derivation { name = "d"; builder = "b"; system = "s"; src = kept; }; in '
    forms = {
        "kept": 'import {}/README.nix"|import {}/Readme.nix"|builtins.pathExists {}/README.nix"|builtins.readDir {}/dir"|builtins.readFile {}/DIR/X"|builtins.readFileType {}/README.nix"|builtins.hashFile "md5" {}/README.nix"|'
        'builtins.path {{ path = {}/dir"; name = "z"; }}|builtins.path {{ path = {}/README.nix"; name = "z"; }}|builtins.readDir {}"|builtins.readFile {}/kk"|builtins.pathExists {}/STRASSE"|builtins.pathExists {}/strasse"|'
        'import {}/caf\u00e9.nix"|import {}/cafe\u0301.nix"|import {}/caf\u00e9b.nix"|import {}/cafe\u0301b.nix"|builtins.pathExists {}/dir/e\u0301"',
        "part": 'builtins.readDir {}/dir"|builtins.readDir {}/Dir"|builtins.pathExists {}/dir/x"|builtins.pathExists {}/Dir/x"',
        "./s": 'builtins.readFile {}/README.nix"|import {}/README.nix"|builtins.readDir {}"|builtins.readDir {}/dir"|import {}/cafe\u0301.nix"|import {}/caf\u00e9b.nix"',
        "./c": f'builtins.readDir {{}}"|builtins.readFile {{}}/a"|builtins.readFile {{}}/a{MARK}7"|builtins.readFile {{}}/a{MARK}1"|builtins.readFile {{}}/b/x"|builtins.readFileType {{}}/b"|builtins.pathExists {{}}/a{MARK}7"|'
        'builtins.path {{ path = {}"; name = "again"; }}|builtins.filterSource (p: t: builtins.trace (baseNameOf p) true) {}"',
    }
    for place, texts in forms.items():
        yield from (let + text.format('"${' + place + "}") for text in texts.split("|"))
    yield from (let + text for text in (
        'builtins.path { path = kept; name = "z"; }', '"${/. + "${kept}/dir"}"', "d.drvPath", '(import "${kept}/README.nix") + (import ./s/README.nix)',
        'builtins.pathExists (builtins.replaceStrings [ "-n" ] [ "-N" ] "${kept}")', 'import (builtins.replaceStrings [ "-n" ] [ "-N" ] "${kept}/Readme.nix")',
        'builtins.readFile (builtins.replaceStrings [ "abc" ] [ "ABC" ] (builtins.toFile "abc" "t"))', 'builtins.pathExists (builtins.replaceStrings [ "-d.drv" ] [ "-D.drv" ] d.drvPath)',
        'builtins.readDir (builtins.path { path = ./c; name = "n"; filter = p: t: true; })',
        # Helpers read the copies.
        'builtins.map (i: import (builtins.path { path = ./s; name = "n${toString i}"; filter = p: t: true; } + "/README.nix")) (builtins.genList (i: i) 40)'))
    for name in ("m1", "m2", "m3", "m4", "closed"):
        yield f'builtins.filterSource (p: t: t != "directory") ./{name}'
        yield f'builtins.path {{ path = ./{name}; name = "n"; filter = p: t: builtins.trace "${{baseNameOf p}} ${{t}}" true; }}'
        yield f'"${{./{name}}}"'
    yield "builtins.filterSource (p: t: builtins.trace p true) ./m5"
    yield from (f"git+file://{folder}/g#{letter}" for letter in "abcdefghijklmn")
    yield f"--read-only git+file://{folder}/g#l"


def run(program, text, folder, number, threads):
    place = f"{folder}/run{number}-{threads}"
    os.mkdir(place)
    config = "experimental-features = nix-command flakes\nfsync-metadata = false\nbuild-users-group =\nsubstituters =\nsandbox = false\nflake-registry ="
    env = {"PATH": os.environ["PATH"], "HOME": place, "NIX_REMOTE": f"local?root={place}/root", "NIX_CONF_DIR": place, "NIX_CONFIG": config, "NIX_PATH": "", "_NIX_EVAL_CORE_LOG": f"{place}/log", "_NIX_EVAL_CORE_THREADS": threads}
    if text.startswith("--"):
        shutil.copytree(f"{folder}/cached/.cache", f"{place}/.cache")
    if "git+" in text:
        command = [f"{program}/nix", "eval", "--json", *text.split()]
    else:
        # Two runs of the evaluator read it at the same time.
        if threads == "0":
            write(f"{folder}/t{number}.nix", text)
        command = [f"{program}/nix-instantiate", "--eval", "--strict", "--read-write-mode", "-E", f"import {folder}/t{number}.nix"]
    result = subprocess.run(command, capture_output=True, cwd=place, env=env, timeout=120, stdin=subprocess.DEVNULL)
    works = os.path.exists(f"{place}/log") and re.search("^on$", open(f"{place}/log").read(), re.M) is not None
    return (result.returncode, result.stdout, result.stderr.replace(place.encode(), b"PLACE")), works


def main(package):
    package = f"{os.path.realpath(package)}/bin"
    folder = os.path.realpath(tempfile.mkdtemp(prefix="names-", dir=os.environ.get("IN")))
    counts = collections.Counter()
    try:
        make(folder)
        texts = list(commands(folder))
        run(NIX, f"git+file://{folder}/g#l", folder, "", "0")
        os.rename(f"{folder}/run-0", f"{folder}/cached")
        with sqlite3.connect(f"{folder}/cached/.cache/nix/fetcher-cache-v4.sqlite") as cache:
            changed = cache.execute("update Cache set value = json_object('hash', ?) where domain = 'sourcePathToHash'", (WRONG,)).rowcount
        cache.close()
        assert changed == 2, changed
        with concurrent.futures.ThreadPoolExecutor(JOBS) as pool:
            wanted = [pool.submit(run, NIX, text, folder, i, "0") for i, text in enumerate(texts)]
            concurrent.futures.wait(wanted)
            found = [(i, threads, pool.submit(run, package, text, folder, i, threads)) for i, text in enumerate(texts) for threads in ("1", "4")]
            for i, threads, result in found:
                want, (got, works) = wanted[i].result()[0], result.result()
                counts["runs"] += 1
                counts["worked"] += works
                counts["errors"] += want[0] != 0
                if got != want:
                    counts["different"] += 1
                    print(f"BAD with {threads} threads: {texts[i].split(' in ')[-1]}\n  Nix: {str(want)[:400]}\n  now: {str(got)[:400]}")
    finally:
        subprocess.run(["chmod", "-R", "u+rwx", folder])
        shutil.rmtree(folder)
    print(f"{len(texts)} commands, {counts['runs']} runs, {counts['different']} different. {counts['errors']} runs have an error in Nix. The evaluator worked in {counts['worked']}")
    return bool(counts["different"] or counts["worked"] < counts["runs"])


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    sys.exit(main(sys.argv[1]))
