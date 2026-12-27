#!/usr/bin/env python3
"""texts.py PACKAGE    JSON texts of PACKAGE, a Nix with the evaluator, against Nix 2.36.0

closed pipes and Ctrl-C while a long text is made or written; bytes that are not UTF-8; floats, contexts and copies to the store;
long literals and second names in a printed value; and the places of errors, which are complete only with `--log-format internal-json`."""

import concurrent.futures
import os
import re
import signal
import subprocess
import sys
import tempfile
import time

NIX = os.path.dirname(os.environ.get("NIX_ORACLE", "/nix/store/2k0k60h2bzva1ic8smphmppq7d5fi5s3-nix-2.36.0/bin/nix-instantiate"))
JOBS = int(os.environ.get("JOBS", "5"))
FLAKE = ["nix", "eval", "--impure", "--json", "--expr"]
OLD = ["nix-instantiate", "--eval", "--strict", "--json", "-E"]
SHOWN = ["--log-format", "internal-json"]

LONG = "n: builtins.genList (i: { a = i; b = [ i (toString i) ]; }) n"
ENDLESS = "builtins.genList (i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 1000)) 20000000"
MIXED = r"""{ path = ./file.txt; text = "${./file.txt}"; drv = derivation { name = "d"; builder = "b"; system = "s"; src = ./file.txt; };
  floats = [ 1.0 0.1 1.0e300 1.0e-300 (0.1 + 0.2) 100000000000000000000.0 (-0.0) 1.5e10 3.0e15 1.0e16 ];
  ints = [ (-9223372036854775807) 9223372036854775807 ]; function = { __toString = self: "a${./file.txt}"; }; empty = { l = [ ]; };
  nested = { outPath = { outPath = [ 1 { outPath = ./file.txt; } ]; }; }; escapes = "\t\"\\é\n"; made = builtins.toFile "x" "y"; }"""
WRONG_BYTES = [b'"\xff"', b'[ 1 { a = "x\xc3"; } ]', b'{ "\xff" = 1; }', b'"\xed\xa0\x80"', b'"\xf4\x90\x80\x80"', b'{ a = throw "x"; b = "\xff"; }', b'{ a = "\xff"; b = throw "x"; }',
    b'{ a = 1; b = [ { } [ ] "x\\"]" { c = 2; d = "y\\\\\xff"; } ]; c = "\xff"; }', b'[ 1 { a = [ { } ]; "z\xff" = 1; } ]', b'[ 1 [ { "\xff" = "x"; } ] ]',
    b'[ { a = "%b\xff"; } ]' % (b"0\\n" * 900), b'[ [ 1 ] { __toString = self: builtins.trace "one time" "a\xff"; } (builtins.trace "after it" 2) ]',
    b'let x = [ 1 "\xff" ]; in { a = [ x [ 2 { __toString = self: builtins.trace "one time" "a\xff"; } ] ]; b = { a = x; }; }',
]
ERRORS = [
    '[ (1 + "a") ]', '[ [ (throw "x") ] ]', '{ a = throw "x"; }', '{ outPath = [ (throw "x") ]; }', "{ __toString = 1; }", "{ __toString = x: 1; }",
    'builtins.fromJSON "tru"', '[ (builtins.fromJSON "tru") ]', "let x = [ x ]; in x", "let x = { a = x; }; in x", "let x = x; in x", "[ (let x = x; in x) ]",
    "[ (x: x) ]", "x: x", "{ a = [ builtins.map ]; }", '[ (abort "x") ]', '[ ("${{ }}") ]', "[ ({ }.b) ]", "[ (assert false; 1) ]", "[ /missing ]", '{ a = "${./missing}"; }',
    "[ [ [ (import ./missing.nix) ] ] ]", 'builtins.genList (i: throw "x") 100', '{ __toString = self: throw "y"; }', '{ outPath = { outPath = throw "x"; }; }',
]
# The evaluator reads a long literal only if somebody needs it, and `b = a` waits. For Nix, both are values.
LITERALS = [
    '{ a = "LONG"; b = "LONG${"x"}"; c = "LONG" + "x"; d = ("LONG"); }', '{ a = https://LONG.org/LONG; b = ./LONG; c = x: "LONG"; d = [ ]; LONG = { }; }',
    '[ [ "LONG" ] { a = "LONG"; } "LONG" ]', 'let x = "LONG"; in { a = x; b = [ x ]; c = with { }; x; }', '{ __toString = 1; a = "LONG"; b = { outPath = "LONG"; }; }',
    'rec { a = "LONG"; b = a; c = b; d = 1 + 1; e = d; f = "${"LONG"}"; }', "let v = rec { a = 1 + 1; b = a; c = b; d = [ a ]; }; in builtins.seq v.b v",
]
PRINT = [["nix-instantiate", "--eval", "-E"], ["nix-instantiate", "--eval", "--xml", "-E"], ["nix", "eval", "--impure", "--expr"]]
AROUND_LITERALS = ["V", "[ V ]", 'V // { z = "own"; }', "toString V", "V + 1", "builtins.trace V 1", "builtins.elemAt V 0", "builtins.seq V.a V"]
AROUND = ["V", "[ V ]", "{ a = V; }", "{ outPath = V; }", "{ __toString = self: V; }", "V.a", 'removeAttrs V [ "a" ]', "map (x: x) V", "builtins.toJSON V", '"${V}"']


class Test:
    def __init__(self, folder, package):
        self.folder, self.package = folder, package
        self.problems = self.count = self.worked = 0
        os.makedirs(f"{folder}/home")

    def start(self, program, command, store):
        config = "experimental-features = nix-command flakes\nsubstituters =\nbuild-users-group ="
        env = {"PATH": "/none", "HOME": f"{self.folder}/home", "NIX_REMOTE": store, "NIX_CONFIG": config, "NIX_PATH": "", "_NIX_EVAL_CORE_LOG": f"{self.folder}/log"}
        pipe = subprocess.PIPE
        return subprocess.Popen([f"{program}/{command[0]}", *command[1:]], stdin=subprocess.DEVNULL, stdout=pipe, stderr=pipe, env=env, cwd=self.folder)

    def both(self, name, work, stores=("dummy://", "dummy://")):
        results = [work(program, store) for program, store in zip((NIX, self.package), stores)]
        self.count += 1
        if results[0] != results[1]:
            self.problems += 1
            print(f"BAD {name}\n  Nix: {results[0]!r:.700}\n  now: {results[1]!r:.700}")

    def whole(self, command, stores=("dummy://", "dummy://")):
        def work(program, store):
            process = self.start(program, command, store)
            out, err = process.communicate(timeout=100)
            return process.returncode, out, re.sub(rb'"id":\d+', b"", err)
        self.both(" ".join(command), work, stores)

    def closed(self, command, size):
        def work(program, store):
            process = self.start(program, command, store)
            out = process.stdout.read(size)
            process.stdout.close()
            # How much is in the pipe before it closes is luck.
            return out, re.sub(rb"write of \d+ bytes", b"", process.stderr.read()), process.wait()
        self.both(f"the pipe closes after {size} bytes: {' '.join(command)}", work)

    def interrupted(self, command, size, seconds):
        def work(program, store):
            process = self.start(program, command, store)
            process.stdout.read(size)
            time.sleep(seconds)
            process.send_signal(signal.SIGINT)
            start = time.monotonic()
            _, err = process.communicate(timeout=100)
            return process.returncode, err, time.monotonic() - start < 5
        self.both(f"Ctrl-C {seconds} s after {size} bytes: {' '.join(command)}", work)


def main(package):
    with tempfile.TemporaryDirectory(prefix="texts-", ignore_cleanup_errors=True) as folder:
        test = Test(folder, f"{os.path.realpath(package)}/bin")
        files = {"long.nix": LONG, "endless.nix": ENDLESS, "mixed.nix": MIXED, "file.txt": "text\n"}
        files |= {f"error{i}.nix": text for i, text in enumerate(ERRORS)} | {f"bytes{i}.nix": text for i, text in enumerate(WRONG_BYTES)}
        files |= {f"literal{i}.nix": text.replace("LONG", "l" * 80) for i, text in enumerate(LITERALS)}
        for name, text in files.items():
            with open(f"{folder}/{name}", "wb") as file:
                file.write(text if isinstance(text, bytes) else text.encode())
        for command in (FLAKE, OLD):
            for size in (0, 1, 4096, 100000):
                test.closed([*command, "import ./long.nix 200000"], size)
            test.interrupted([*command, "import ./endless.nix"], 0, 0.7)
            # Nix has the text, so it writes all of it.
            test.interrupted([*command, "import ./long.nix 600000"], 1000, 0.5)
        stores = [f"local?root={folder}/{name}" for name in ("one", "two")]
        for program, store in zip((NIX, test.package), stores):
            test.start(program, ["nix-instantiate", "-E", 'derivation { name = "n"; builder = "b"; system = "s"; }'], store).communicate()
        for command in (FLAKE, FLAKE[:-1] + ["--pretty", "--expr"], OLD):
            for part in ["", *(f".{name}" for name in "path text drv floats ints function empty nested escapes made".split())]:
                for places in (stores, ("dummy://", "dummy://")):
                    test.whole([*command, f"(import ./mixed.nix){part}"], places)
        commands = [[*command, around.replace("V", f"(import ./{name})")] for name in files if name.startswith(("error", "bytes")) for around in AROUND
                    for command in ([*FLAKE[:2], *SHOWN, *FLAKE[2:]], [*FLAKE[:2], "--show-trace", *FLAKE[2:]], OLD, [OLD[0], *SHOWN, *OLD[1:]], [OLD[0], *SHOWN, "--eval", "--strict", "--xml", "-E"])]
        commands += [[*command, around.replace("V", f"(import ./literal{i}.nix)")] for i in range(len(LITERALS)) for around in AROUND_LITERALS for command in PRINT]
        with concurrent.futures.ThreadPoolExecutor(JOBS) as pool:
            list(pool.map(test.whole, commands))
        with open(f"{folder}/log") as file:
            worked = sum(line == "on\n" for line in file)
        subprocess.run(["chmod", "-R", "u+w", folder], check=True)
    print(f"{test.count} commands, {test.problems} different. The evaluator worked in {worked}")
    return bool(test.problems) or worked < test.count * 0.9


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    sys.exit(main(sys.argv[1]))
