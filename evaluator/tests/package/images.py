#!/usr/bin/env python3
"""images.py PACKAGE [PART..]    the cache of compiled code of PACKAGE, a Nix with the evaluator

private  the text of a file that only its owner can read is never in the cache, and others cannot read the cache
wrong    an image with changed code and right hashes: it can end the evaluator one time, and the next command does not have it
names    the order of the names of attributes, which the cache also has: after edits, at another place, and with two commands at once
again    a command that fills an image alone does not write it again. It needs NIXPKGS

SEED and COUNT (default 1 and 300) are for the changed images."""

import concurrent.futures
import contextlib
import fcntl
import os
import random
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import time

MASK = (1 << 64) - 1
ENTRY = 10
TEXT = r"""
let
  even = n: if n == 0 then true else odd (n - 1);
  odd = n: if n == 0 then false else even (n - 1);
  pattern = { a, b ? a + 1, c ? { inherit b; }, ... }@all: [ a b c.b (all.d or 7) (all ? d) ];
  numbers = { big = 123456789012; float = 1.5; path = /a/b; text = "a text without an end, and no name"; };
  over = rec { x = 1; y = x + 1; __overrides = { x = 5; }; };
  name = "dynamic";
  pad = [ %s ];
in
with numbers;
[
  (even 11) (pattern { a = 1; }) (pattern { a = 1; d = 2; }) big float path text over.y (builtins.length (map (f: f 3) pad))
  (map (x: { ${name} = x; other = (y: y + x) 4; }) [ 1 2 ]) ((x: { ${x} = 1; "${x}2" = x; ${null} = 2; "${x}3" = 3; "${x}4" = { }; }) "n") ({ a = 1; } // { b = 2; }) (1 < 2 && 2 <= 3 || !false) (rec { a.b = 1; c = a.b; })
  (assert builtins.length [ ] == 0; "good") (builtins.tryEval (assert false; 1)) (builtins.functionArgs pattern) (builtins.sort (a: b: a > b) [ 1 3 2 ])
]
""" % " ".join(f"(x: x * {i} + (y: [ x y {i} ]) == x)" for i in range(60))


def mixed(a, b):
    product = a * b
    return (product & MASK) ^ (product >> 64)


def hash_of(keys, parts):
    """`Keys::hash` of image.rs."""
    first, second = keys[2], keys[3]
    for part in parts:
        first ^= len(part)
        count = len(part) // 32 + 1
        words = struct.unpack(f"<{4 * count}Q", part + bytes(32 * count - len(part)))
        for i in range(0, len(words), 4):
            a = mixed(words[i] ^ keys[0], words[i + 1] ^ first)
            b = mixed(words[i + 2] ^ keys[1], words[i + 3] ^ second)
            first, second = (a + ((b << 32 | b >> 32) & MASK)) & MASK, b ^ a
    return struct.pack("<2Q", mixed(first ^ keys[0], second ^ keys[2]), mixed(second ^ keys[1], first ^ keys[3]))


class Image:
    def __init__(self, data):
        self.words = list(struct.unpack(f"<{len(data) // 4}I", data))
        first, count, self.text_bytes, self.count = self.words[2:6]
        self.head = {1: 20, 2: 28, 3: 28, 4: 28}[self.words[1]]
        self.table = self.head + count
        for slots in (1 << i for i in range(4, 26)):
            self.text = self.table + 2 * slots
            self.entries = self.text + (self.text_bytes + 3) // 4
            self.tapes = self.entries + self.count * ENTRY
            if self.tapes <= len(self.words) and min(self.words[self.entries + 8 : self.tapes : ENTRY]) == self.tapes:
                return
        raise ValueError("not the form of image.rs")

    def bytes_of(self, start, end):
        return struct.pack(f"<{end - start}I", *self.words[start:end])

    def sealed(self):
        keys = struct.unpack("<4Q", self.bytes_of(8, 16))
        for entry in range(self.entries, self.tapes, ENTRY):
            at, size = self.words[entry + 8 : entry + 10]
            self.words[entry + 4 : entry + 8] = struct.unpack("<4I", hash_of(keys, [self.bytes_of(at, at + size)]))
        self.words[16:20] = [0] * 4
        parts = [(0, self.head), (self.head, self.table), (self.table, self.text), (self.text, self.entries), (self.entries, self.tapes)]
        parts = [self.bytes_of(*part) for part in parts]
        parts[3] = parts[3][: self.text_bytes]
        self.words[16:20] = struct.unpack("<4I", hash_of(keys, parts))
        return self.bytes_of(0, len(self.words))


class Place:
    """A cache folder. All of them have the same `$HOME`, which is a part of the name of an image."""

    def __init__(self, package, folder, name):
        self.package, self.folder, self.path = package, folder, f"{folder}/{name}"
        self.cache = f"{self.path}/nix/eval-core"
        os.makedirs(self.cache)
        os.chmod(self.cache, 0o700)

    def run(self, *command, log="log", **more):
        log = f"{self.path}/{log}"
        if os.path.exists(log):
            os.remove(log)
        env = {"PATH": "/none", "HOME": self.folder, "XDG_CACHE_HOME": self.path, "NIX_REMOTE": "dummy://", "NIX_PATH": "", "_NIX_EVAL_CORE_LOG": log, **more}
        result = subprocess.run([f"{self.package}/{command[0]}", *command[1:]], capture_output=True, env=env, cwd=self.folder, timeout=300)
        if not os.path.exists(log):
            return result, ""
        with open(log) as file:
            return result, file.read()

    def value(self, file, *options, **more):
        return self.run("nix-instantiate", "--eval", "--strict", *options, "-E", f"import ./{file}", **more)

    def image(self):
        """The image, when its writer is ready."""
        for _ in range(200):
            files = os.listdir(self.cache)
            if len(files) == 1 and files[0].startswith("code-"):
                # The next command writes no image while the writer has this lock.
                with open_folder(self.cache) as folder:
                    fcntl.flock(folder, fcntl.LOCK_EX)
                return f"{self.cache}/{files[0]}"
            time.sleep(0.05)
        raise TimeoutError("no image")


@contextlib.contextmanager
def open_folder(path):
    number = os.open(path, os.O_RDONLY | os.O_DIRECTORY)
    try:
        yield number
    finally:
        os.close(number)


def write(path, text, mode=0o644):
    with open(path, "w") as file:
        file.write(text)
    os.chmod(path, mode)


def remove(path):
    """The writer of the last command can still make a file there."""
    for _ in range(200):
        try:
            return shutil.rmtree(path)
        except OSError:
            time.sleep(0.05)
    raise TimeoutError(path)


def private(package, folder):
    write(f"{folder}/code.nix", TEXT)
    write(f"{folder}/secret.nix", TEXT.replace("a text without an end", "the secret of a private file"), 0o600)
    place = Place(package, folder, "private")
    place.value("secret.nix")
    place.image()
    place.value("code.nix")
    image = place.image()
    with open(image, "rb") as file:
        text = file.read()
    yield "the text of a public file is in the cache", b"a text without an end" in text
    yield "that of a private file is not", b"the secret" not in text
    os.chmod(image, 0o644)
    os.chmod(os.path.dirname(image), 0o755)
    _, log = place.value("code.nix")
    modes = [os.stat(path).st_mode & 0o777 for path in (image, os.path.dirname(image))]
    yield "the cache of a copied folder works, and is only for its owner", "loaded 1" in log and modes == [0o600, 0o700]


def wrong(package, folder):
    write(f"{folder}/code.nix", TEXT)
    good = Place(package, folder, "good")
    value = good.value("code.nix")[0].stdout
    name = os.path.basename(good.image())
    with open(good.image(), "rb") as file:
        data = file.read()
    yield "the hashes of this script are right", Image(data).sealed() == data
    _, log = good.value("code.nix")
    yield "a second command uses the image", "loaded 1" in log
    choice = random.Random(int(os.environ.get("SEED", "1")))
    used, ends, stays, others = 0, 0, 0, 0
    for i in range(int(os.environ.get("COUNT", "300"))):
        image = Image(data)
        at = choice.randrange(image.tapes, len(image.words))
        image.words[at] = (image.words[at] + choice.choice([-2, -1, 1, 2, 256, -256])) & 0xFFFFFFFF
        place = Place(package, folder, f"wrong{i}")
        with open(f"{place.cache}/{name}", "wb") as file:
            file.write(image.sealed())
        # With collections, a literal with several dynamic names is an open set for some time.
        _, log = place.value("code.nix", _NIX_EVAL_CORE_STRESS=str(i % 2))
        used += "loaded 1" in log
        if "again without the core" in log:
            ends += 1
            stays += os.path.exists(f"{place.cache}/{name}")
            result, log = place.value("code.nix")
            others += result.stdout != value or "again" in log
        remove(place.path)
    yield f"{used} changed images were used and {ends} ended the evaluator, {stays} of them stayed, and {others} next commands were wrong", ends > 0 and stays + others == 0
    # The same bytes at the place of an evaluator with other settings.
    options = ("--extra-experimental-features", "pipe-operators")
    place = Place(package, folder, "other")
    place.value("code.nix", *options)
    other = place.image()
    with open(other, "wb") as file:
        file.write(data)
    result, log = place.value("code.nix", *options)
    yield "an image is good only at its own place", other != good.image() and result.stdout == value and "loaded 0" in log


def names(package, folder):
    choice = random.Random(int(os.environ.get("SEED", "1")))
    pool = [f"name{i}" for i in range(60)]
    # A new image needs enough new code.
    pad = " ".join(f"(x: x * {i} + (y: [ x y {i} ]) == x)" for i in range(200))

    def edit(file):
        parts = choice.sample(pool, choice.randrange(8, 30))
        names = " ".join(f"{part} = {{ {part}x = y: y.{choice.choice(pool)}; }};" for part in parts)
        write(f"{folder}/{file}", f"let pad = [ {pad} ]; in builtins.seq (map (f: f 1) pad) {{ {names} }}")

    def program(at):
        files = " ".join(f"(import {at}/part{i}.nix)" for i in range(6))
        return f"""let all = builtins.foldl' (a: b: a // b) {{ }} [ {files} ]; seen = builtins.mapAttrs (name: _: builtins.trace name 1) all;
in builtins.deepSeq seen (seen == seen // {{ }} && builtins.mapAttrs (name: _: throw name) all == builtins.mapAttrs (name: _: 1) all)"""

    write(f"{folder}/order.nix", program("."))
    for i in range(6):
        edit(f"part{i}.nix")
    place = Place(package, folder, "names")
    one = {"_NIX_EVAL_CORE_THREADS": "1"}
    wrong, loaded, read_again, orders = 0, 0, 0, set()
    text = lambda result: (result.returncode, result.stdout, result.stderr)
    for turn in range(int(os.environ.get("TURNS", "12"))):
        edit(f"part{choice.randrange(6)}.nix")
        plain = Place(package, folder, f"plain{turn}")
        want = text(plain.value("order.nix", NIX_EVAL_CORE="off")[0])
        orders.add(want[2])
        with concurrent.futures.ThreadPoolExecutor(3) as threads:
            both = [threads.submit(place.value, "order.nix", log=f"log{i}", **one) for i in (1, 2)]
            both.append(threads.submit(plain.value, "order.nix", **one))
            wrong += sum(text(done.result()[0]) != want for done in both)
        # The writer of the commands above can need some more time.
        for _ in range(20):
            result, log = place.value("order.nix", **one)
            wrong += text(result) != want
            if "names-read 0" in log:
                break
            time.sleep(0.1)
        loaded += "names-loaded 0" not in log
        read_again += "names-read 0" not in log
        remove(plain.path)
    yield f"{len(orders)} orders, {wrong} answers are wrong. {loaded} commands had names from the cache, {read_again} read a file again for them each time", len(orders) > 8 and not wrong and loaded > 8 and not read_again
    os.makedirs(f"{folder}/moved")
    for i in range(6):
        os.rename(f"{folder}/part{i}.nix", f"{folder}/moved/part{i}.nix")
    write(f"{folder}/order.nix", program("./moved"))
    want = text(place.value("order.nix", NIX_EVAL_CORE="off")[0])
    result, log = place.value("order.nix", **one)
    yield "the names are good for the same files at another place", text(result) == want and "names-loaded 0" not in log and "names-read 0" in log


def again(package, folder):
    place = Place(package, folder, "again")
    command = ("nix-env", "-f", os.environ["NIXPKGS"], "-qaP")
    _, log = place.run(*command)
    before = os.stat(place.image())
    _, log = place.run(*command)
    time.sleep(3)
    loaded = int(re.search(r"loaded (\d+)", log)[1])
    yield f"the second command used {loaded} files of the image and did not write it again", loaded > 1000 and os.stat(place.image()).st_ino == before.st_ino


def main(arguments):
    package = f"{os.path.realpath(arguments[0])}/bin"
    folder = tempfile.mkdtemp(prefix="images-")
    bad = 0
    for part in arguments[1:] or ["private", "wrong", "names", "again"]:
        for name, is_good in {"private": private, "wrong": wrong, "names": names, "again": again}[part](package, folder):
            bad += not is_good
            print("good" if is_good else "BAD", f"{part}: {name}", flush=True)
    shutil.rmtree(folder)
    return bad != 0


sys.exit(main(sys.argv[1:]))
