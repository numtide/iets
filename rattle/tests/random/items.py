#!/usr/bin/env python3
"""items.py SEED COUNT BIN      random programs with many items that share values, in each way of WAYS, with Nix beside them
items.py SEED COUNT          prints the programs
items.py reduce SEED WAY BIN  makes the program of a difference small

The programs are for threads, copies and a collector. Items need the same values, and those print texts, throw, or need each
other. An item can throw in front of one that never ends. Values are used again after other items: a value that was forgotten
must come back as it was. WAYS=FILE has the settings, as ../ways/ways; `{1..50}` in it is a random number. REPEAT=1 is how often
each program runs in each way, because threads do not do the same each time. WORK=N makes each piece of work a list of N
numbers: a collector with a limit in bytes needs large ones.

A difference that BIN also has in the way `plain` is no fault of the settings. The report has it only there.
"""

import os
import sys

sys.dont_write_bytecode = True
import common
import programs

TEXTS = ["one", "two", "careful", "again", "ctx"]
ENDLESS = "(builtins.length (builtins.genericClosure { startSet = [ { key = 0; } ]; operator = e: [ { key = e.key + 1; } ]; }))"
# Two lists with one value that is equal only to itself. If one of them comes back as a new value, they are not equal any more.
PAIRS = ["f = x: x + work 1; in", "big = 1.0e308 * (10 + work 0 * 0); f = big - big; in", "f = { f = x: x; n = work 3; }; in"]
# One value of each kind of object. An item at the start and one at the end use them.
KEPT = """kept = {
    applied = builtins.replaceStrings [ (toString (work 0)) ]; twice = builtins.substring (work 0 - work 0) (work 1 - work 0);
    closure = let v = work 3; in x: y: [ x v y ]; functor = { __functor = self: x: [ x self.v ]; v = work 4; };
    mapped = builtins.mapAttrs (n: v: [ n (v + 1) ]) { a = work 1; b = work 2; }; update = { a = work 1; b = 2; } // { b = [ (work 2) ]; };
    zipped = builtins.zipAttrsWith (n: v: v) [ { a = work 1; } { a = 2; b = work 3; } ]; removed = removeAttrs { a = work 1; b = 2; } [ "b" ];
    named = builtins.listToAttrs [ { name = "a"; value = work 1; } (let e = { value = 2; name = "b"; }; in e) (let name = "c"; value = 3; in { inherit name value; }) ];
    texts = map (i: "t${toString (work i)}") [ 1 2 3 ]; long = builtins.genList work 40; split = builtins.split "(1)" (toString (work 11));
    drv = derivation { name = "k"; system = "s"; builder = "/b"; n = work 5; }; json = builtins.fromJSON (builtins.toJSON { a = [ (work 6) { b = null; } ]; });
  };"""
USES = """(let at = n: s: let p = builtins.unsafeGetAttrPos n s; in if p == null then 0 else p.line * 1000 + p.column; in [
    (kept.applied [ "x" ] (toString (work 0))) (kept.twice "abc") (kept.closure 1 2) (kept.functor 1) kept.mapped kept.update kept.zipped kept.removed
    kept.named (map (n: at n kept.named) [ "a" "b" "c" "d" ]) (at "b" kept.update) (at "a" kept.removed) (at "a" kept.mapped) (at "v" kept.functor)
    kept.texts kept.long kept.split kept.drv.outPath (builtins.getContext kept.drv.drvPath) kept.json
  ])"""
TOO_BIG = "(builtins.foldl' (a: b: b) 0 (builtins.genList (x: x) 4000000000))"
WORK = "work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) %d);"


class Items(programs.Program):
    def __init__(self, seed):
        super().__init__(seed)
        self.budget = self.pick([60, 150, 300, 600])
        # Most programs have to reach their end, or the later items prove nothing.
        self.errors = self.pick([0, 0, 0.2, 1])
        self.has_json = seed % 3 == 1
        self.has_kept = self.chance(0.4)
        self.types = []
        self.texts = 0

    def expr(self, type, scope, depth):
        self.types.append(type)
        return common.mark(len(self.types) - 1, super().expr(type, scope, depth))

    def forms(self):
        return super().forms() | {
            self.effect: 14,
            self.many: 8,
            self.pair: 5,
            self.walk: 5,
            self.caught_walk: 4,
            self.needless: 2,
            self.chain: 1,
            self.builtin: 8,
        }

    # The program: shared values, and then items that use them.

    def text(self):
        count = self.random.randint(2, 9)
        shared = {f"s{i}": self.type(2) for i in range(count)}
        parts = [
            WORK % int(os.environ.get("WORK") or self.pick([1, 30, 300, 3000])),
            *self.pairs(),
            *([KEPT] if self.has_kept else []),
            *(f"o{i} = {body};" for i, body in enumerate(self.ring())),
        ]
        for i, (name, type) in enumerate(shared.items()):
            known = shared if self.chance(0.04) else dict(list(shared.items())[:i])
            parts.append(f"{name} = {self.with_effect(type, known, self.random.randint(1, 4))};")
        scope = shared | {f"o{i}": ("set", (("x", "int"),)) for i in range(2)}
        if not self.chance(0.05):
            scope = shared
        items = [self.one_item(scope) for _ in range(self.pick([2, 5, 12, 30]))]
        if self.chance(0.5):
            items = [self.halves(), *items, self.halves()]
        if self.has_kept:
            items = [USES, *items, USES]
        lines = "\n  ".join(self.shuffled(parts))
        return f"let\n  {lines}\nin\n{self.whole(items)}"

    def ring(self):
        """Two values that need each other: an endless recursion for the item that needs one of them."""
        return ["{ x = work 1 + o1.x; }", "{ x = work 2 + o0.x; }"]

    def whole(self, items):
        kind = self.random.random()
        if kind < 0.4:
            return "{\n%s\n}" % "\n".join(f"  i{i + 10} = {item};" for i, item in enumerate(items))
        text = "[\n%s\n]" % "\n".join(f"  {item}" for item in items)
        if kind < 0.6:
            return text
        if kind < 0.7:
            return f"let all = {text}; in builtins.deepSeq all [ (builtins.length all) all ]"
        if kind < 0.8:
            return (
                f"let all = {text}; in [ (builtins.tryEval (builtins.deepSeq all 1)) (work 5) (builtins.tryEval (all == all)) ]"
            )
        if kind < 0.9:
            return f"let all = x: {text}; in [ (all 1 == all 1) (all 2) ]"
        return f"builtins.seq (builtins.deepSeq (builtins.genList work 60) 1) {text}"

    def one_item(self, scope):
        type = self.data(2) if self.has_json else self.type(2)
        text = self.with_effect(type, scope, self.random.randint(1, 5))
        if self.chance(0.6):
            return f'(let v_ = {text}; in if (builtins.tryEval (builtins.deepSeq v_ 1)).success then v_ else "caught")'
        return text

    # Expressions.

    def with_effect(self, type, scope, depth):
        return self.effect(type, scope, depth) if self.chance(0.5) else self.expr(type, scope, depth)

    def new_text(self):
        self.texts += 1
        return self.pick(TEXTS) if self.chance(0.3) else f"text {self.texts}"

    def busy(self):
        return f"(work {self.random.randint(0, 9)})"

    def effect(self, type, scope, depth):
        """Work, a text on stderr, or an error, before the value."""
        text, words = self.expr(type, scope, depth), self.new_text()
        forms = {
            f"(builtins.seq {self.busy()} {text})": 10,
            f'(builtins.trace "{words}" {text})': 4,
            f'(builtins.seq {self.busy()} (builtins.warn "{words}" {text}))': 2,
            f"(builtins.trace {self.expr(self.type(2), scope, 1)} {text})": 1,
            f'(builtins.addErrorContext (builtins.trace "{words}" "c") {text})': 2,
            f'(builtins.seq {self.busy()} (throw "{words}"))': 1 * self.errors,
            f'(if {self.expr("bool", scope, 1)} then {text} else throw "{words}")': 2 * self.errors,
            f"(assert {self.expr('bool', scope, 1)}; {text})": 1 * self.errors,
        }
        return self.random.choices(list(forms), forms.values())[0]

    def many(self, type, scope, depth):
        """The value of one of many items that all have the same code."""
        count = self.pick([2, 7, 40, 150])
        body = self.expr(type, scope | {"i": "int"}, min(depth, 2))
        body = self.pick([body, f"(builtins.seq (work i) {body})"])
        items = f"(builtins.genList (i: {body}) {count})"
        if type == "int" and self.chance(0.5):
            return f"(builtins.foldl' (a: b: a + b) 0 {items})"
        return f"(let l_ = {items}; in builtins.{self.pick(['seq', 'deepSeq'])} l_ (builtins.elemAt l_ {self.random.randrange(count)}))"

    def pairs(self):
        for i, value in enumerate(PAIRS):
            yield from [f"p{i} = let {value} {{ a = [ f ]; b = [ f ]; }};", f"left{i} = p{i}.a;", f"right{i} = p{i}.b;"]

    def halves(self):
        return "[ %s ]" % " ".join(
            f"{self.pick(['(builtins.length left%d)', '(left%d == right%d)'])}".replace("%d", str(i)) for i in range(len(PAIRS))
        )

    def pair(self, type, scope, depth):
        """The use of one half of a pair, or the question if both halves are still equal. One half is in use more often."""
        i = self.random.randrange(len(PAIRS))
        use = self.pick(
            [*[f"builtins.length left{i} == 1"] * 3, f"builtins.length right{i} == 1", *[f"left{i} == right{i}"] * 2]
        )
        return (
            f"({use})"
            if type == "bool"
            else f"(if {use} then {self.expr(type, scope, depth)} else {self.smallest(type, scope)})"
        )

    def walk(self, type, scope, depth):
        items = " ".join(self.with_effect(self.type(1), scope, min(depth, 2)) for _ in range(self.random.randint(2, 6)))
        return f"(builtins.deepSeq [ {items} ] {self.expr(type, scope, depth)})"

    def caught_walk(self, type, scope, depth):
        """An error in the middle of a walk. The items after it are never needed in Nix."""
        before = [self.with_effect(self.type(1), scope, 1) for _ in range(self.random.randint(0, 4))]
        after = [self.with_effect(self.type(1), scope, 1) for _ in range(self.random.randint(0, 4))]
        if self.chance(0.1):
            after.append(self.pick([ENDLESS, TOO_BIG, '(abort "never")', "(1 + { })"]))
        failure = self.pick(['(throw "x")', f'(builtins.seq {self.busy()} (throw "x"))', "(assert false; 1)"])
        walk = f"builtins.tryEval (builtins.deepSeq [ {' '.join([*before, failure, *after])} ] 1)"
        return f"(let t_ = {walk}; in if t_.success then {self.smallest(type, scope)} else {self.expr(type, scope, depth)})"

    def needless(self, type, scope, depth):
        """An operand that Nix never looks at."""
        never = self.pick([ENDLESS, TOO_BIG, f'(builtins.seq {self.busy()} (throw "never"))'])
        condition = self.pick(
            [
                f"([ {self.busy()} 1 {never} ] == [ {self.busy()} 2 {never} ])",
                f"(builtins.all (x: x < 1) [ 0 {self.busy()} 5 {never} ])",
                f"(builtins.any (x: x > 1) [ 0 5 {never} ])",
                f"(false && {never} == 1)",
            ]
        )
        return f"(if {condition} then {self.expr(type, scope, depth)} else {self.expr(type, scope, depth)})"

    def chain(self, type, scope, depth):
        """Each value needs the one before it."""
        length = self.pick([5, 100, 2500])
        step = self.pick(["builtins.elemAt c_ (i - 1)", "builtins.seq (work 0) (builtins.elemAt c_ (i - 1))"])
        items = f"builtins.genList (i: if i == 0 then {self.expr(type, scope, min(depth, 2))} else {step}) {length}"
        order = self.pick(["", f"builtins.seq (builtins.elemAt c_ {length // 2}) "])
        return f"(let c_ = {items}; in {order}(builtins.elemAt c_ {length - 1}))"

    def builtin(self, type, scope, depth):
        """A builtin that walks a list or a set and calls functions."""
        depth = min(depth, 2)
        numbers = self.expr(("list", "int"), scope, depth)
        of_two = scope | {"i": "int", "k": "int"}
        names = '"n${toString (i - i / 5 * 5)}"'
        if type == "int":
            return self.pick(
                [
                    f"(builtins.length (builtins.sort (i: k: {self.expr('bool', of_two, depth)}) {numbers}))",
                    f"(builtins.length (builtins.attrNames (builtins.groupBy (i: {names}) (builtins.genList work 20))))",
                    f"(builtins.length (builtins.genericClosure {{ startSet = [ {{ key = 0; }} ]; operator = e: "
                    f"if e.key < 30 then [ {{ key = e.key + 1; v = {self.expr('int', scope, depth)}; }} ] else [ ]; }}))",
                    f"(builtins.length (builtins.partition (i: {self.expr('bool', scope | {'i': 'int'}, depth)}) {numbers}).right)",
                ]
            )
        if type == "bool":
            other = self.type(2)
            return self.pick(
                [
                    f"([ {self.expr(other, scope, depth)} ] == [ {self.expr(other, scope, depth)} ])",
                    f"(builtins.all (i: {self.expr('bool', scope | {'i': 'int'}, depth)}) {numbers})",
                    f"(let f_ = x: {self.expr('int', scope, 1)}; g_ = {{ a = [ f_ ]; b = [ f_ ]; }}; in g_.a == g_.b)",
                ]
            )
        if type == "str":
            derivation = f'derivation {{ name = "d"; system = "s"; builder = "/b"; a = {self.expr("str", scope, depth)}; b = {numbers}; }}'
            return self.pick(
                [
                    f"(builtins.toJSON {self.expr(self.data(2), scope, depth)})",
                    f'(builtins.concatStringsSep "," (map toString {numbers}))',
                    f'"${{{derivation}}}"',
                    f"({derivation}).drvPath",
                    f"(builtins.toJSON (builtins.getContext {self.expr('str', scope, depth)}))",
                    f'(builtins.hashString "sha256" (builtins.unsafeDiscardStringContext {self.expr("str", scope, depth)}))',
                ]
            )
        if type[0] == "list":
            item = self.expr(type[1], scope | {"i": "int"}, depth)
            return self.pick(
                [
                    f"(builtins.concatMap (i: [ {item} ]) {numbers})",
                    f"(builtins.attrValues (builtins.listToAttrs (map (i: {{ name = {names}; value = {item}; }}) (builtins.genList (i: i) 12))))",
                    f"(builtins.sort (i: k: false) {self.expr(type, scope, depth)})",
                ]
            )
        return self.effect(type, scope, depth)

    def data(self, depth):
        """A type without a function, for JSON."""
        type = self.type(depth)
        return self.data(depth) if "function" in str(type) or "pattern" in str(type) else type


def simple(seed, types):
    """For common.reduce: the type of an expression, and texts that can stand for it."""

    def texts(number):
        type = types[number]
        return type, [common.strip(programs.Program(seed).smallest(type, {}))]

    return texts


def evaluate(seed, text, binary, used, repeat):
    """(result of Nix, [(way, result), ..])"""
    flags = [["--strict"], ["--strict", "--json"], ["--strict", "--xml"]][seed % 3]  # as `has_json`
    if seed % 2:
        flags = [*flags, "--show-trace"]
    with common.Folder() as folder:
        with open(f"{folder}/program.nix", "w") as file:
            file.write(text)
        run = lambda program, variables: common.run([program, "--eval", *flags, "program.nix"], folder, variables)
        expected = run(common.NIX, {})
        return expected, [(way, run(binary, way.variables(f"{seed} {i}"))) for way in used for i in range(repeat)]


def add(report, seed, expected, found):
    # A helper finds this error while the program runs, so a text can come before it.
    if "error: undefined variable" in expected.err:
        return
    plain = next((result for way, result in found if way.name == "plain"), None)
    for way, result in found:
        name = common.state(expected, result)
        if result.counts["again"] and name == "ok" and expected.code == 0:
            name = "again"
        if name not in ("ok", "again") and way.name != "plain" and plain and result[:3] == plain[:3]:
            name = "as-plain"
        report.add(name, way.name, seed, expected, result)


def reduce(seed, way, binary):
    program = Items(seed)
    text = program.text()
    used = [other for other in common.ways() if other.name in ("plain", way)]

    def is_bad(candidate):
        report = common.Report(most=0)
        add(report, seed, *evaluate(seed, candidate, binary, used, int(os.environ.get("REPEAT", "5"))))
        return any(name.split()[1] in kinds and name.split()[0] == way for name in report.states)

    kinds = os.environ.get("KINDS", "crash exit value message stderr").split()
    if not is_bad(common.strip(text)):
        print("no difference now; try a larger REPEAT")
        return 1
    print(common.reduce(text, simple(seed, program.types), is_bad))
    return 0


def main(arguments):
    if arguments[0] == "reduce":
        return reduce(int(arguments[1]), arguments[2], arguments[3])
    first, count = int(arguments[0]) * 1_000_000, int(arguments[1])
    seeds = range(first, first + count)
    if len(arguments) == 2:
        print("\n\n".join(common.strip(Items(seed).text()) for seed in seeds))
        return 0
    used = common.ways()
    report, values, unknown = common.Report(), 0, 0
    one = lambda seed: (
        seed,
        *evaluate(seed, common.strip(Items(seed).text()), arguments[2], used, int(os.environ.get("REPEAT", "1"))),
    )
    for seed, expected, found in common.in_parallel(one, seeds):
        values += expected.code == 0
        unknown += expected.code >= 124
        add(report, seed, expected, found)
    return report.finish(f"{count} programs, {values} give a value, {unknown} without an end in Nix", used)


if __name__ == "__main__":
    common.main(main)
