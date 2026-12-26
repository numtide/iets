#!/usr/bin/env python3
"""growth.py SEED COUNT BIN    random programs that make texts and lists longer and shorter, in loops and from older values

Each value of a program is compared with Nix, also the older ones that `../../crates/eval/src/heap/views.rs` shares with later ones.
"""
import random
import sys

import common

FLAGS = ["--eval", "--strict", "--readonly-mode", "--json"]
WAYS = [
    common.Way("plain NIXEVAL_WORKERS=1"),
    common.Way("threads"),
    common.Way("race NIXEVAL_WORKERS=8 NIXEVAL_START=0 NIXEVAL_BATCH=1 tasks>50"),
]
HEAD = """let
inherit (builtins) concatStringsSep foldl' genList getContext hashString length map stringLength substring tail toJSON;
show = text: [ (hashString "sha256" text) (stringLength text) (getContext text) ];
drv = "${derivation { name = "d"; system = "x"; builder = "b"; }}";
"""
TEXT_STEPS = [
    "a + b",
    "b + a",
    "concatStringsSep b [ a b ]",
    'concatStringsSep "" [ b a b ]',
    '"${a}${b}"',
    '"${b}-${a}-${b}"',
    "substring 1 (stringLength a) a + b",
]
LIST_STEPS = ["a ++ [ b ]", "[ b ] ++ a", "[ b ] ++ a ++ [ b b ]", "tail a ++ [ b b ]"]


class Program:
    def __init__(self, seed):
        self.random = random.Random(seed)
        self.counts = {"text": 0, "list": 0}
        self.lines = []
        start = self.pick(['""', "drv"])
        self.define("text", f"foldl' (a: b: a + b) {start} {self.numbers(300)}")
        self.define("list", f"foldl' (a: b: a ++ [ b ]) [ ] {self.numbers(200)}")
        for _ in range(self.random.randint(4, 14)):
            if self.random.random() < 0.6:
                self.define("text", self.pick(self.texts()))
            else:
                self.define("list", self.pick(self.lists()))

    def pick(self, choices):
        return self.random.choice(choices)

    def define(self, kind, value):
        self.lines.append(f"{kind}{self.counts[kind]} = {value};")
        self.counts[kind] += 1

    def value(self, kind):
        """Mostly the last one, as in a loop."""
        last = self.counts[kind] - 1
        return f"{kind}{last if self.random.random() < 0.6 else self.random.randint(0, last)}"

    def numbers(self, most):
        text = self.pick(["${toString i}", "<${toString i}>", "line ${toString i}\\n", "é${toString i}"])
        return f'(genList (i: "{text}") {self.random.randint(1, most)})'

    def short(self):
        part = f"(substring {self.random.randint(0, 90)} {self.random.randint(0, 200)} {self.value('text')})"
        return self.pick([f'"{"z" * self.random.randint(0, 60)}"', "drv", part])

    def texts(self):
        text, other, short = self.value("text"), self.value("text"), self.short()
        return [
            f"{text} + {short}",
            f"{short} + {text}",
            f'"${{{short}}}-${{{text}}}${{{self.short()}}}"',
            f"concatStringsSep {short} [ {self.short()} {text} {other} {self.short()} ]",
            f"foldl' (a: b: {self.pick(TEXT_STEPS)}) {text} {self.numbers(60)}",
            f"foldl' (a: b: a + b) {text} (map (x: x + {other}) {self.numbers(7)})",
        ]

    def lists(self):
        items, other, text = self.value("list"), self.value("list"), self.value("text")
        return [
            f"{items} ++ [ {text} {self.random.randint(0, 99)} ]",
            f"[ (length {items}) ] ++ {other} ++ {items}",
            f"tail {items}",
            f"foldl' (a: b: {self.pick(LIST_STEPS)}) {items} {self.numbers(60)}",
            f'genList (i: hashString "md5" ({text} + toString i)) {self.random.randint(2, 50)} ++ {items}',
        ]

    def source(self):
        shown = [f"(show text{i})" for i in range(self.counts["text"])]
        shown += [f"(show (toJSON list{i}))" for i in range(self.counts["list"])]
        # The first use of a value can come after that of a later one.
        self.random.shuffle(shown)
        return HEAD + "\n".join(self.lines) + "\nin [\n" + "\n".join(shown) + "\n]\n"


def main(arguments):
    seed, count, binary = int(arguments[0]), int(arguments[1]), arguments[2]

    def compare(number):
        with common.Folder() as folder:
            with open(f"{folder}/program.nix", "w") as file:
                file.write(Program(number).source())
            command = [*FLAGS, "./program.nix"]
            expected = common.run([common.NIX, *command], folder)
            return number, expected, [common.run([binary, *command], folder, way.variables(number)) for way in WAYS]

    report = common.Report()
    failed = 0
    for number, expected, results in common.in_parallel(compare, range(seed, seed + count)):
        failed += expected.code != 0
        for way, found in zip(WAYS, results):
            report.add(common.state(expected, found), way.name, number, expected, found)
    return report.finish(f"{count} programs, {failed} with an error in Nix", WAYS)


common.main(main)
