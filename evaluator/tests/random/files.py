#!/usr/bin/env python3
"""files.py SEED COUNT BIN    damaged input files: does BIN say the same as Nix, and does it always say something?
files.py show SEED KIND NUMBER    prints one file

The kinds are JSON, TOML, the source of a program, and `flake.lock`. Each file is a good one of the tests with some bytes changed,
moved, taken out or doubled. BIN is best a program with assertions. KINDS='json lock' takes only these. $KEEP gets the files that differ.
"""
import concurrent.futures
import glob
import json
import os
import random
import shutil
import sys
import tempfile

import common

KINDS = os.environ.get("KINDS", "json toml nix lock").split()
KEEP = os.environ.get("KEEP")
ROOT = os.path.dirname(os.path.dirname(common.TESTS))
NIX_EVAL = os.path.join(os.path.dirname(common.NIX), "nix")
SHARE = {"json": 0.35, "toml": 0.35, "nix": 0.25, "lock": 0.05}
# A kind that compares fewer files than this part of its share proves nothing.
LEAST = {"json": 0.9, "toml": 0.9, "nix": 0.9, "lock": 0.3}

JSON = [
    '{"a":[1,-2,3.5e10,1e400,-0,0.0,true,false,null],"b":{"":"x"},"a":2}',
    '["\\u00e9\\ud83d\\ude00\\n\\t\\"\\\\\\/","ü€😀",9223372036854775807,9223372036854775808,-9223372036854775809]',
    ' [ { "outPath" : "/x" } , [ ] , { } , "" , 1.7976931348623157e308 , 5e-324 ] \n',
]
TOML = [
    'a = 1\nb.c = "x\\u00e9\\n"\n[t]\nd = [1, 2.5, "s", { q = 1 }]\n[[u]]\ne = 0x_f\n[[u]]\nf = 1_000\n',
    "s = '''\nraw'''\nm = \"\"\"\\\n  text\"\"\"\ni = [inf, -inf, 1e3, 0o17, 0b11, true]\n\"q u\".'k' = {}\n",
    "[a.b]\nc = 1979-05-27T07:32:00Z\n[a]\nd = 07:32:00 # why\n[a.b.e]\n",
]
TOKENS = {
    "json": ["[", "]", "{", "}", ",", ":", '"', "\\", "\\u", "\\ud800", "null", "-", "1e", "e+", ".", "//", "/*", "\x00", "\x1f"],
    "toml": ["[", "]", "[[", "]]", "{", "}", "=", ".", ",", '"', '"""', "'", "'''", "#", "\n", "\r\n", "\\", "\\U00110000", "0x", "_", "1979-05-27",
             "inf", "nan", "+", "\x00", "\x7f"],
    "nix": ["{", "}", "(", ")", "[", "]", ";", "=", "''", '"', "${", "}", "\\", "''$", "let ", " in ", "rec ", "inherit ", "with ", "or ", "assert ",
            "if ", "then ", "else ", "...", "@", ":", "?", "//", "++", "->", "|>", "<|", "<a/b>", "./a", "/*", "*/", "#", "9223372036854775808", "1.e", "\x00",
            "\r", "__curPos", "a.b", "http://x"],
}
TOKENS["lock"] = [*TOKENS["json"], '"root"', '"nodes"', '"inputs"', '"follows"', '"version"', "7", "8", '"locked"', '"original"', '"flake"', '["a"]', "[]"]

FLAKE = """{
  inputs.a.url = "github:one/two";
  inputs.b.url = "path:./b";
  inputs.b.inputs.c.follows = "a";
  inputs.d = { url = "github:one/three/main"; flake = false; };
  outputs = inputs: { x = builtins.attrNames inputs; };
}
"""


def locked(owner, repo, letter):
    node = {"type": "github", "owner": owner, "repo": repo}
    return {"locked": {**node, "rev": letter * 40, "lastModified": 1, "narHash": f"sha256-{letter.upper() * 43}="}, "original": node}


def lock_file():
    b = {"path": "./b", "type": "path"}
    nodes = {
        "a": locked("one", "two", "a"),
        "b": {"inputs": {"c": ["a"]}, "locked": b, "original": b, "parent": []},
        "d": {**locked("one", "three", "d"), "flake": False},
        "root": {"inputs": {"a": "a", "b": "b", "d": "d"}},
    }
    nodes["d"]["original"]["ref"] = "main"
    return json.dumps({"nodes": nodes, "root": "root", "version": 7}, indent=2) + "\n"


def good_files(kind):
    if kind == "lock":
        return [lock_file().encode()]
    texts = {"json": JSON, "toml": TOML}.get(kind, [])
    found = [text.encode() for text in texts]
    for pattern in [f"{common.TESTS}/**/*.{kind}", f"{ROOT}/tests/lang/**/*.{kind}"]:
        for path in sorted(glob.glob(pattern, recursive=True)):
            if os.path.isfile(path) and 0 < os.path.getsize(path) < 4000:
                with open(path, "rb") as file:
                    found.append(file.read())
    return found


GOOD = {kind: good_files(kind) for kind in KINDS if kind in SHARE}


def damaged(seed, kind, number):
    choose = random.Random(f"{seed} {kind} {number}")
    text = bytearray(choose.choice(GOOD[kind]))
    for _ in range(choose.choice([0, 1, 1, 1, 2, 3, 8])):
        start = choose.randint(0, len(text))
        end = min(len(text), start + choose.choice([1, 1, 2, 5, 20, 100]))
        other = choose.randint(0, len(text))
        part = text[start:end]
        token = choose.choice(TOKENS[kind]).encode()
        match choose.randrange(8):
            case 0:
                text[start:end] = b""
            case 1:
                text[start:start] = token
            case 2:
                text[start:end] = token
            case 3:
                text[other:other] = part
            case 4 if part:
                text[start] = choose.randrange(256)
            case 5:
                text[start:start] = part * choose.choice([1, 3, 50])
            case 6:
                text[start:end] = choose.choice(GOOD[kind])[other : other + 40]
            case 7 if choose.random() < 0.2:
                del text[start:]
    return bytes(text)


COMMANDS = {
    "json": ["--eval", "--strict", "-E", "builtins.fromJSON (builtins.readFile ./file)"],
    "toml": ["--eval", "--strict", "-E", "fromTOML (builtins.readFile ./file)"],
    "nix": ["--parse", "./file"],
    "lock": ["eval", "--extra-experimental-features", "nix-command flakes", "--json"],
}


def runs(kind, binary, folder, text):
    with open(f"{folder}/file", "wb") as file:
        file.write(text)
    if kind != "lock":
        return [common.run([program, *COMMANDS[kind]], folder) for program in (common.NIX, binary)]
    found = []
    for name, program in (("nix", ["bash", "-c", 'exec -a nix "$0" "$@"', NIX_EVAL]), ("bin", ["bash", "-c", 'exec -a nix "$0" "$@"', binary])):
        os.makedirs(f"{folder}/{name}/f/b")
        for path, content in (("f/flake.nix", FLAKE.encode()), ("f/flake.lock", text), ("f/b/flake.nix", b"{ inputs.c.url = \"x\"; outputs = _: { }; }\n")):
            with open(f"{folder}/{name}/{path}", "wb") as file:
                file.write(content)
        for path in ["f/flake.nix", "f/flake.lock", "f/b/flake.nix", "f/b", "f"]:
            os.utime(f"{folder}/{name}/{path}", (1, 1))
        store = f"{folder}/{name}/store"
        result = common.run([*program, *COMMANDS[kind], f"path:{folder}/{name}/f#x"], folder, {"NIX_REMOTE": store})
        same = lambda text, name=name, store=store: text.replace(f"{store}/nix", "/nix").replace(f"{folder}/{name}/", "/TOP/")
        found.append(result._replace(out=same(result.out), err=same(result.err)))
    return found


# The program does not do what needs a change of the lock file, or the network. It says so.
REFUSES = ("not supported yet", "is not complete", "needs the network")


def compare(work):
    seed, kind, number, binary = work
    text = damaged(seed, kind, number)
    with common.Folder() as folder:
        expected, found = runs(kind, binary, folder, text)
        name = common.state(expected, found)
        if kind == "lock" and name in ("exit", "message") and any(part in found.err for part in REFUSES):
            name = "refused"
        # Inside Nix, Nix reads the lock files. This evaluator does not say all that Nix says when it repairs one, and with two faults
        # in a file it can name the other one.
        if kind == "lock":
            name = {"stderr": "warning", "message": "other-error"}.get(name, name)
        # An assertion that fails ends a thread, and not always the program.
        if "panicked" in found.err or "fast evaluator" in found.err:
            name = "crash"
    return kind, number, text, name, expected, found


def main(args):
    if args[0] == "show":
        sys.stdout.buffer.write(damaged(args[1], args[2], int(args[3])))
        return 0
    seed, count, binary = args[0], int(args[1]), os.path.abspath(args[2])
    works = [(seed, kind, number, binary) for kind in KINDS for number in range(int(count * SHARE[kind]))]
    report, good = common.Report(), 0
    if KEEP:
        shutil.rmtree(KEEP, ignore_errors=True)
        os.makedirs(KEEP)
    with tempfile.TemporaryDirectory(prefix="files-"), concurrent.futures.ThreadPoolExecutor(common.JOBS) as pool:
        for kind, number, text, name, expected, found in pool.map(compare, works):
            report.add(name, kind, f"{seed} {kind} {number}", expected, found)
            good += expected.code == 0
            if KEEP and name in (*common.WRONG, "place", "order"):
                with open(f"{KEEP}/{name}.{number}.{kind}", "wb") as file:
                    file.write(text)
    status = report.finish(f"{len(works)} files, {good} of them without an error in Nix", [])
    for kind in KINDS:
        compared = sum(number for name, number in report.states.items() if name.split()[0] == kind and name.split()[1] not in ("unknown", "refused"))
        if compared < max(1, count * SHARE[kind] * LEAST[kind]):
            print(f"only {compared} files of the kind {kind} were compared")
            status = status or 2
    return status


common.main(main)
