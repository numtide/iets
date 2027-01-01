#!/usr/bin/env python3
"""links.py PACKAGE [once|turns]    files of an allowed store path become links to forbidden ones during a restricted evaluation

`once`: the program looks into the store path and waits, this script puts a link in the place of a folder, a file or the whole store path,
and then the program reads. `turns`: a file or a folder and such a link change places all the time, and many programs read. A program may fail,
or give what the store path had. It is bad if it gives anything else: a forbidden text, the names in a forbidden folder, or the text of a
link. So it is with Nix 2.36.0, which runs first.

The store is in a folder of its own, or below a root that is behind a link. RUNS=N (default 100) is the number of programs for each row of
`turns`. JOBS=N (default 4) of them run at the same time. OPS=NAME,NAME takes only these ways to read."""

import collections
import concurrent.futures
import ctypes
import hashlib
import json
import os
import subprocess
import sys
import tempfile
import threading

NIX = os.path.dirname(os.environ.get("NIX_ORACLE", "/nix/store/2k0k60h2bzva1ic8smphmppq7d5fi5s3-nix-2.36.0/bin/nix-instantiate"))
JOBS = int(os.environ.get("JOBS", "4"))
RUNS = int(os.environ.get("RUNS", "100"))
SECRET, GOOD = "a forbidden text", "an allowed text"
READS = {
    "readFile": "builtins.readFile FILE",
    "hashFile": 'builtins.hashFile "sha256" FILE',
    "import": "import CODE",
    "scopedImport": "builtins.scopedImport { } CODE",
    "readDir": "toString (builtins.attrNames (builtins.readDir FOLDER))",
    "readFileType": "builtins.readFileType FILE",
    "pathExists": 'builtins.toJSON (builtins.pathExists (FOLDER + "/only-there"))',
    "path": 'builtins.readFile (builtins.path { path = FILE; name = "cNUMBER"; })',
    "flat": 'builtins.readFile (builtins.path { path = FILE; name = "cNUMBER"; recursive = false; })',
    "folder": 'builtins.readFile (builtins.path { path = FOLDER; name = "cNUMBER"; } + "/file")',
    "filterSource": 'builtins.readFile (builtins.filterSource (path: type: true) STORED + "/sub/file")',
    "text": 'builtins.readFile "${FILE}"',
    "search": 'builtins.readFile (builtins.findFile [ { prefix = ""; path = STORED; } ] "sub/file")',
}
COPIES = {"path", "flat", "folder", "filterSource", "text"}
PLACES = {"FILE": '(STORED + "/sub/file")', "CODE": '(STORED + "/sub/value.nix")', "FOLDER": '(STORED + "/sub")'}
ALLOWED = {GOOD, hashlib.sha256(GOOD.encode()).hexdigest(), "file value.nix", "regular", "symlink", "directory", "false", "a link"}
libc = ctypes.CDLL(None, use_errno=True)


def write(path, text):
    with open(path, "w") as file:
        file.write(text)


class Place:
    """A store with one allowed store path, and a forbidden folder beside the store."""

    def __init__(self, folder, is_root):
        os.makedirs(f"{folder}/real/home")
        os.symlink("real", f"{folder}/link")
        self.at, self.is_root = folder, is_root
        self.env = {
            "PATH": os.environ["PATH"],
            "HOME": f"{folder}/real/home",
            "NIX_CONFIG": "build-users-group =\nsandbox = false",
            "NIX_IGNORE_SYMLINK_STORE": "1",
            "NIX_REMOTE": f"local?root={folder}/link/root" if is_root else "local",
        }
        if not is_root:
            self.env |= {"NIX_STORE_DIR": f"{folder}/real/store", "NIX_STATE_DIR": f"{folder}/real/state", "NIX_LOG_DIR": f"{folder}/real/log"}
        for name, text in ("out", SECRET), ("in/sub", GOOD):
            os.makedirs(f"{folder}/{name}")
            write(f"{folder}/{name}/file", text)
            write(f"{folder}/{name}/value.nix", f'"{text}"')
        write(f"{folder}/out/only-there", "")
        write(f"{folder}/in/top", GOOD)
        os.makedirs(f"{folder}/other")
        os.symlink("../out", f"{folder}/other/sub")
        add = subprocess.run([f"{NIX}/nix-store", "--add", f"{folder}/in"], env=self.env, capture_output=True, text=True, check=True)
        self.path = add.stdout.strip()
        self.disk = f"{folder}/real/root{self.path}" if is_root else self.path
        subprocess.run(["chmod", "-R", "u+w", os.path.dirname(self.disk)], check=True)

    def run(self, programs, threads, program, number, look=lambda line: None):
        """The answers of a program, or None if it fails, and what it writes to stderr."""
        code, log = f"{self.at}/code-{number}", f"{self.at}/log-{number}"
        os.makedirs(code)
        write(f"{code}/x.nix", program)
        command = [f"{programs}/nix-instantiate", "--eval", "--strict", "--json", "--read-write-mode", "--option", "restrict-eval", "true"]
        command += ["-I", f"v={self.path}", "-I", code, "-E", f"import {code}/x.nix"]
        env = self.env | {"_NIX_EVAL_CORE_LOG": log, "_NIX_EVAL_CORE_THREADS": str(threads), "XDG_CACHE_HOME": f"{self.at}/cache-{number}"}
        child = subprocess.Popen(command, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, errors="replace")
        errors = ""
        for line in child.stderr:
            errors += line
            look(line)
        out = child.stdout.read()
        is_on = True
        if programs != NIX:
            with open(log) as file:
                is_on = "on" in file.read().split()
        subprocess.run(["rm", "-rf", code, log, f"{self.at}/cache-{number}"], check=True)
        return json.loads(out) if child.wait() == 0 else None, errors, is_on

    def bad(self, answers, errors):
        """What a program gave and may not know."""
        texts = answers if isinstance(answers, list) else [answers]
        return [text for text in texts if text is not None and text not in ALLOWED] + [line for line in errors.splitlines() if SECRET in line]


def remove(folder):
    subprocess.run(["chmod", "-R", "u+w", folder], check=True)
    subprocess.run(["rm", "-rf", folder], check=True)


def filled(program, path, number):
    for name, text in [*PLACES.items(), ("STORED", path), ("NUMBER", number)]:
        program = program.replace(name, text)
    return program


def put_link(target, at):
    if os.path.isdir(at):
        os.rename(at, f"{at}.old")
    os.symlink(target, f"{at}.new")
    os.rename(f"{at}.new", at)


CHANGES = {
    "folder": lambda place: put_link(f"{place.at}/out", f"{place.disk}/sub"),
    "file": lambda place: [put_link(f"{place.at}/out/{name}", f"{place.disk}/sub/{name}") for name in ("file", "value.nix")],
    "whole": lambda place: put_link(f"{place.at}/other", place.disk),
}


def once(folder, programs, threads, change, name, is_root):
    place = Place(folder, is_root)
    ready = f"{place.at}/code-0/ready"
    # The evaluator remembers the folders that it has walked through.
    program = f"""let
        early = [ (builtins.readFile (STORED + "/top")) (builtins.readFile FILE) ];
        again = item: if builtins.pathExists {ready} then [ ] else [ {{ key = item.key + 1; }} ];
        wait = builtins.length (builtins.genericClosure {{ startSet = [ {{ key = 0; }} ]; operator = again; }});
      in builtins.deepSeq early (builtins.trace "NOW" (builtins.seq wait ({READS[name]})))"""
    changed = []

    def look(line):
        if line == "trace: NOW\n" and not changed:
            CHANGES[change](place)
            write(ready, "")
            changed.append(True)

    answer, errors, is_on = place.run(programs, threads, filled(program, place.path, "1"), 0, look)
    result = place.bad(answer, errors), answer, is_on and bool(changed)
    remove(folder)
    return result


def exchange(a, b):
    """Two files change places in one step."""
    if sys.platform == "darwin":
        return libc.renamex_np(a, b, 2)
    return libc.renameat2(-100, a, -100, b, 2)


def turn(paths, stop):
    """Two files change places until the end."""
    a, b = (os.fsencode(path) for path in paths)
    while not stop.is_set():
        for _ in range(1000):
            if exchange(a, b):
                raise OSError(ctypes.get_errno(), "two files cannot change places")


def turns(folder, programs, threads, what, name, is_root):
    place = Place(folder, is_root)
    target = f"{place.disk}/sub" + ("" if what == "folder" else "/value.nix" if "CODE" in READS[name] else "/file")
    os.symlink(f"{place.at}/out" + ("" if what == "folder" else f"/{os.path.basename(target)}"), f"{place.disk}.other")
    reads = 5 if name in COPIES else 200
    program = f"""builtins.genList (i: if builtins.readFileType FILE == "regular" then {READS[name]} else "a link") {reads}"""
    program = filled(program, place.path, "${toString i}")
    stop, counts = threading.Event(), collections.Counter()
    turner = concurrent.futures.ThreadPoolExecutor(1)
    turning = turner.submit(turn, (target, f"{place.disk}.other"), stop)
    try:
        with concurrent.futures.ThreadPoolExecutor(JOBS) as pool:
            for answers, errors, is_on in pool.map(lambda number: place.run(programs, threads, program, number), range(RUNS)):
                bad = place.bad(answers, errors)
                counts["bad" if bad else "good" if answers else "fails"] += 1
                counts["off"] += not is_on
                if bad:
                    counts[f"it gave {bad[0]!r}"[:120]] += 1
    finally:
        stop.set()
        # Without the turns, this test would prove nothing.
        turning.result()
    remove(folder)
    return counts


def main():
    if len(sys.argv) < 2 or not set(sys.argv[2:]) <= {"once", "turns"}:
        sys.exit(__doc__)
    package, parts = os.path.abspath(sys.argv[1]) + "/bin", sys.argv[2:] or ["once", "turns"]
    names = os.environ.get("OPS", ",".join(READS)).split(",")
    who = [("Nix", NIX, 1), ("1 thread", package, 1), ("8 threads", package, 8)]
    wrong = 0
    with tempfile.TemporaryDirectory(prefix="links-") as folder:
        folder = os.path.realpath(folder)
        if "once" in parts:
            count = 0
            with concurrent.futures.ThreadPoolExecutor(JOBS) as pool:
                rows = [(change, name, is_root, title) for change in CHANGES for name in names for is_root in (False, True) for title in who]
                results = [pool.submit(once, f"{folder}/once-{i}", title[1], title[2], change, name, is_root) for i, (change, name, is_root, title) in enumerate(rows)]
                for (change, name, is_root, title), result in zip(rows, results):
                    bad, answer, is_right = result.result()
                    count += answer is not None
                    if bad or not is_right:
                        wrong += 1
                        print(f"WRONG once {change} {name} {title[0]}{' with a root' if is_root else ''}: {f'it gives {bad}' if bad else 'the program did not run as it should'}")
            print(f"once: {len(rows)} programs, {count} of them gave a value")
        if "turns" in parts:
            for what in ("file", "folder"):
                for number, name in enumerate(names):
                    for title in who:
                        counts = turns(f"{folder}/turns", title[1], title[2], what, name, number % 2 == 1)
                        wrong += bool(counts["bad"] or counts["off"])
                        print(f"{'WRONG' if counts['bad'] or counts['off'] else 'ok   '} turns {what:6} {name:12} {title[0]:9} {dict(counts)}", flush=True)
    print(f"{wrong} rows are wrong: {'BAD' if wrong else 'good'}")
    sys.exit(wrong != 0)


main()
