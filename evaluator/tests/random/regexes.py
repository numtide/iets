#!/usr/bin/env python3
"""regexes.py SEED COUNT [BIN]    regular expressions with repetitions inside of repetitions, on texts where they nearly match

Each program needs only a short time, also where Nix needs very much. The first program is SEED * 1000000. Without BIN, it prints them.
"""

import random
import sys

import common

TEXTS = 6


def expression(rng, depth):
    """A sequence of parts with repetitions."""

    def atom():
        kind = rng.randrange(8)
        if kind < 3 or depth == 0:
            return rng.choice(["a", "b", "[ab]", ".", "a", "ab"])
        if kind < 6:
            return f"({'|'.join(expression(rng, depth - 1) for _ in range(rng.choice([1, 1, 2, 2, 3])))})"
        return rng.choice(["a", "b"])

    return "".join(atom() + rng.choice(["", "*", "+", "?", "*", "{1,3}", "{0,2}"]) for _ in range(rng.randrange(1, 5)))


def program(seed):
    rng = random.Random(seed)
    lines = []
    for _ in range(TEXTS):
        text = "".join(rng.choice("aaab") for _ in range(rng.randrange(18, 34))) + rng.choice(["", "c", "ccaab", "c" + "a" * 20])
        lines.append(f'(builtins.{rng.choice(["split", "match"])} "{expression(rng, 2)}{rng.choice(["", "c?", "(c|b)"])}" "{text}")')
    return "[\n" + "\n".join(lines) + "\n]\n"


def main(arguments):
    first, count = int(arguments[0]) * 1_000_000, int(arguments[1])
    seeds = range(first, first + count)
    if len(arguments) == 2:
        print("\n".join(program(seed) for seed in seeds))
        return 0

    def one(seed):
        with common.Folder() as folder:
            with open(f"{folder}/program.nix", "w") as file:
                file.write(program(seed))
            run = lambda *program: common.run([*program, "--eval", "--strict", "--json", "program.nix"], folder, {})
            return seed, run("timeout", "-s", "KILL", "1", common.NIX), run(arguments[2])

    report, unknown = common.Report(), 0
    for seed, expected, found in common.in_parallel(one, seeds):
        unknown += expected.code >= 124
        report.add(common.state(expected, found), "plain", seed, expected, found)
    return report.finish(f"{count} programs, {unknown} without an end in Nix", [])


if __name__ == "__main__":
    common.main(main)
