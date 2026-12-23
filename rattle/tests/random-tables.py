#!/usr/bin/env python3
"""random-tables.py SEED COUNT BIN    random TOML documents: do their names have the same order in Nix and in BIN?

`review/files/show-order.nix` prints each name when `==` takes it. BIG=1 makes few tables with up to 11,000 names.
"""
import concurrent.futures
import json
import os
import random
import subprocess
import sys
import tempfile

NIX = os.environ.get("NIX_ORACLE", "/nix/store/2k0k60h2bzva1ic8smphmppq7d5fi5s3-nix-2.36.0/bin/nix-instantiate")
JOBS = int(os.environ.get("JOBS", "5"))
BIG = bool(os.environ.get("BIG"))
SHOW_ORDER = os.path.join(os.path.dirname(os.path.abspath(__file__)), "review/files/show-order.nix")
BARE = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-_"
COMMON = ["name", "version", "type", "a", "b", "dependencies", "package", "source", "url", "x y", "ü", ""]
SCALARS = ["1", "true", '"s"', "2.5", "[1, 2]", "[ { q = 1, w = 2, e = 3 }, { zz9 = 1, e = 2 } ]"]
# Near the sizes at which the hash table of the C++ library grows.
LARGE = [13, 14, 29, 30, 59, 60, 127, 128, 257, 258, 541, 542, 1109, 1110, 2357, 2358, 5087, 5088, 11000]


class Document:
    def __init__(self, seed):
        self.random = random.Random(seed)
        self.lines = []
        used = set()
        self.body(used, self.random.choice(LARGE) if BIG else self.size())
        reopened = []
        for name in [] if BIG else self.keys(self.random.choice([0, 0, 1, 3, 8, 16, 40]), used):
            kind = self.random.random()
            if kind < 0.4:
                self.lines.append(f"[{name}]")
                self.body(set(), self.size() // 2)
            elif kind < 0.7:
                for _ in range(self.random.randint(1, 5)):
                    self.lines.append(f"[[{name}]]")
                    own = set()
                    self.body(own, self.random.randint(0, 8))
                    if self.random.random() < 0.3:
                        self.inner_tables(name, own, 15)
            else:
                own = set()
                self.inner_tables(name, own, 20)
                reopened.append((name, own))
        for name, own in reopened:
            if self.random.random() < 0.6:
                self.lines.append(f"[{name}]")
                self.body(own, self.random.randint(0, 30))

    def size(self):
        kind = self.random.random()
        if kind < 0.6:
            return self.random.randint(0, 12)
        return self.random.randint(10, 32) if kind < 0.9 else self.random.randint(30, 150 if kind < 0.99 else 700)

    def key(self):
        kind = self.random.random()
        if kind < 0.12:
            text = self.random.choice(COMMON)
        else:
            # The hash takes 8 bytes at once.
            size = self.random.choice([1, 2, 3, 5, 7, 8, 9, 15, 16, 17, 24, 40]) if kind < 0.6 else 0
            letters = BARE if kind < 0.95 else BARE + ' .äß漢"\\'
            text = "".join(self.random.choice(letters) for _ in range(size or self.random.randint(1, 12)))
        return text if text and all(c in BARE for c in text) else json.dumps(text, ensure_ascii=False)

    def keys(self, count, used):
        for _ in range(count):
            key = self.key()
            if key not in used:
                used.add(key)
                yield key

    def value(self, depth):
        if depth and self.random.random() < 0.3:
            keys = self.keys(self.random.randint(0, 18), set())
            return "{ " + ", ".join(f"{key} = {self.value(depth - 1)}" for key in keys) + " }"
        return self.random.choice(SCALARS)

    def body(self, used, count):
        for key in self.keys(count, used):
            if self.random.random() < 0.12:
                inner = self.keys(self.random.randint(1, 16), set())
                self.lines.extend(f"{key}.{name} = {self.value(0)}" for name in inner)
            else:
                self.lines.append(f"{key} = {self.value(1)}")

    def inner_tables(self, name, used, count):
        for inner in self.keys(self.random.randint(1, count), used):
            self.lines.append(f"[{name}.{inner}]")
            self.body(set(), self.random.randint(0, 4))


def compare(binary, folder, seeds):
    file = os.path.join(folder, f"{seeds[0]}.json")
    with open(file, "w") as out:
        json.dump(["\n".join(Document(seed).lines) for seed in seeds], out)
    program = f"map (text: import {SHOW_ORDER} (builtins.fromTOML text)) (builtins.fromJSON (builtins.readFile {file}))"
    results = [
        subprocess.run([nix, "--eval", "--strict", "-E", program], capture_output=True) for nix in [NIX, binary]
    ]
    outputs = [(result.returncode, result.stdout, result.stderr) for result in results]
    if outputs[0][0] != 0:
        sys.exit(f"Nix fails with the documents {seeds}: {outputs[0][2].decode()[-500:]}")
    return outputs[0] == outputs[1], outputs[0][2].count(b"\n")


def main():
    seed, count, binary = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3]
    seeds = [f"{seed}-{i}" for i in range(count)]
    size = 1 if BIG else 20
    groups = [seeds[i : i + size] for i in range(0, count, size)]
    with tempfile.TemporaryDirectory() as folder, concurrent.futures.ThreadPoolExecutor(JOBS) as pool:
        results = list(pool.map(lambda group: compare(binary, folder, group), groups))
    bad = [group for group, (same, _) in zip(groups, results) if not same]
    for group in bad[:10]:
        print("different:", group[0], "to", group[-1])
    names = sum(names for _, names in results)
    print(f"{count} documents with {names} names, {len(bad)} of {len(groups)} groups different")
    sys.exit(bool(bad))


main()
