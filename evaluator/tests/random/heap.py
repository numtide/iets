#!/usr/bin/env python3
"""heap.py SEED COUNT BIN    random programs for the collector, in each way of heap.ways, with Nix beside them
heap.py SEED COUNT        prints the programs

There are three kinds: many values that need each other, a loop whose state goes through random steps, and a list of many results. Each
one has all kinds of objects: views, buffers, overlays, late names, derivations, positions, aliases and errors that something catches.
Pieces of work between them make garbage, so a collection comes in many places. Give it a debug build, too: that one checks each word
of the heap and of the tables after each collection, and so it finds faults that do not change a value. `gate.sh heap` does this.
"""

import random
import re

import common

NAMES = "a b c qzw nm1 nm2 out name key value x1 x2 x3 outPath type zeta alpha".split()
# If the program gets too large.
SMALLEST = {
    "S": '"d"', "I": "7", "B": "true", "LS": '[ "d" ]', "LI": "[ 7 ]", "LL": '[ [ "d" ] ]', "LD": '[ (mk "d" "x" { }) ]',
    "AS": '{ a = "d"; }', "AI": "{ a = 7; }", "D": '(mk "d" "x" { })', "F": "(x: x)",
}  # fmt: skip
HEAD = """  inherit (builtins) concatStringsSep foldl' genList length substring;
  g = k: foldl' (a: i: a + i) k (genList (i: i - i) %d);
  gt = k: builtins.stringLength (concatStringsSep "," (genList (i: "g${toString (i + k)}") %d));
  long = k: concatStringsSep "" (genList (i: "${toString (i * k)}-") %d);
  lst = k: genList (i: "e${toString (i + k)}") %d;
  ints = k: genList (i: i * k) %d;
  mk = n: s: a: derivation ({ name = n; system = "s"; builder = "/b"; script = s; } // a);
  try = x: builtins.tryEval x;
  force = x: builtins.deepSeq x x;
  place = p: if p == null then 0 else p.line * 1000 + p.column;
  spell = a: b: substring 0 100 (a + b);
  ud = builtins.unsafeDiscardStringContext;
  tl = l: if l == [ ] then l else builtins.tail l;
  nt = n: l: if n == 0 then l else nt (n - 1) (tl l);
  last = l: d: if l == [ ] then d else builtins.elemAt l (length l - 1);
  id = y: y;
  f0 = x: x;
"""

# `<S>` is an expression of the type S, and `<S 2>` one that is two levels smaller. `<S|LS>` is one of these types. A number in front of a
# rule is its weight. The types: S text, I number, B boolean, D derivation, F function, L. list of, A. set of.
LEAVES = {
    "S": ['3 "<name>"', "(long <0..3>)", "<spelled>", '"e<0..11>"'],
    "I": ["<0..11>"],
    "B": ["true", "false"],
    "LS": ["3 (lst <0..3>)", '2 [ "a" "qzw" "e3" ]'],
    "LI": ["3 (ints <0..3>)", "2 [ 1 2 3 ]"],
    "LL": ['[ (lst 1) (lst 2) [ "a" ] ]'],
    "LD": ['[ (mk "d" (long 1) { }) ]'],
    "AS": ['{ p<name> = "<name>"; <name> = "z"; }'],
    "AI": ["{ p<name> = <0..8>; <name> = 2; }"],
    "D": ['(mk "<drv>" (long <0..3>) { })'],
    "F": ["2 (id f0)", "(x: x)"],
    "P": ['(builtins.unsafeGetAttrPos "<name>" { <name> = 1; })'],
}
# Around a value of any type, `@`. In the rules for a list or a set, `@` is one of its values, and `L` or `A` is its own type.
AROUND = [
        "6 (builtins.seq <garbage> <@>)", "3 (if <B> then <@> else <@>)", "2 (force <@>)", "2 (let q = <@>; in builtins.seq <garbage> q)",
        "2 (builtins.elemAt [ <@> <@> ] <0..1>)", "2 (let t = try <@>; in if t.success then t.value else <@>)",
        "(builtins.addErrorContext <S> <@>)",
]  # fmt: skip
ERRORS = [
    "3 (throw <S>)", "(assert <B> == null; 1)", "(<AS>).missing", "(<S> + 1)", "(builtins.head [ ])",
    "(toString { __toString = self: throw <S>; })", "(substring 0 3 { a = 1; })",
]  # fmt: skip
OF_ITEMS = [
    "2 [ <items> ]", "2 (tl <L>)", "2 (<L> ++ <L>)", "(tl <L> ++ [ <@> ])", "([ <@> ] ++ <L>)", "(map (x: builtins.seq <garbage> x) <L>)",
    "(builtins.filter (x: x != <@ 2>) <L>)", "(builtins.concatLists [ <L> <L> ])", "(builtins.concatMap (x: [ x <@ 2> ]) <L>)",
    "(builtins.partition (x: x == <@ 2>) <L>).<side>", "(map (i: <@ 2>) (ints 2))", "(foldl' (a: b: a ++ [ b ]) <L> <L>)",
    "(map (x: x.key) (builtins.genericClosure { startSet = map (key: { inherit key; }) <LS>; "
    "operator = x: if length <LS 2> > 9 then [ ] else [ { key = <S 2>; } ]; }))",
]  # fmt: skip
OF_NAMES = [
    "3 { <binds> }", "4 (<A> // <A>)", "(removeAttrs <A> <LS>)", "(builtins.intersectAttrs <AS|AI> <A>)",
    "(builtins.listToAttrs (map (n: { name = ud n; value = <@ 2>; }) <LS>))",
    '(builtins.listToAttrs [ { name = "<name>"; value = <@>; } ({ name = "<name>"; } // { value = <@>; }) ])',
    "(builtins.mapAttrs (n: v: builtins.seq <garbage> v) <A>)", "(rec { a = <@>; b = a; c = b; })", "(foldl' (a: b: a // b) <A> [ <A> <A> ])",
    "(let s = <A>; in s // { new = <@>; } // s)", "(builtins.zipAttrsWith (n: v: builtins.head v) [ <A> <A> ])",
    "(foldl' (a: n: a // { ${ud n} = <@ 2>; }) <A> <LS>)",
]  # fmt: skip
RULES = {
    "S": [
        '"${<S>}${<S>}"', "2 (<S> + <S>)", "2 (substring <0..39> <size> <S>)", "2 (concatStringsSep <S 2> <LS>)",
        '(builtins.replaceStrings [ "-" <S 2> ] [ <S 2> "y" ] <S>)', '(concatStringsSep "/" (map toString (builtins.split "<regex>" <S>)))',
        '(let m = builtins.match "(.{0,<regex size>})(.*)" <S>; in if m == null then "none" else builtins.elemAt m <0..1>)',
        '2 (builtins.head (builtins.attrNames <AS|AI> ++ [ "none" ]))', "2 (toString <LS|LI|I|S|B|LL|D>)", "(toString { __toString = self: <S>; })",
        '"${{ __toString = self: "${self.n}${toString <I>}"; n = <S>; }}"', "(toString { outPath = <S>; })", "3 (<D>).<of drv>", "(ud <D>.drvPath)",
        '"${<D>}/bin"', "(builtins.toJSON <LS|AS|AI|LI|S|LL>)", '(builtins.hashString "sha256" <S>)', "(ud <S>)",
        "(builtins.fromJSON (ud (builtins.toJSON <S>)))", "(baseNameOf <S>)", '2 (last <LS> "none")', "(<AS>.<name> or <S>)",
        "(foldl' (a: b: a + b) <S> <LS>)", "(builtins.typeOf <LS|AI|B|S>)", "(toString (map (x: { __toString = self: x + <S 2>; }) <LS>))",
        '(concatStringsSep "," (map (n: n + toString (g 1)) (builtins.attrNames <AI>)))', "2 (builtins.toXML <LS|AI|LI>)",
    ],
    "I": [
        "2 (length <LS|LI|LL|LD>)", "(place <P>)", "2 (let p = <P>; in builtins.seq p (builtins.seq <garbage> (place p)))", "(builtins.stringLength <S>)", "(<I> + <I>)", "(<I> - <I>)", "2 (foldl' (a: b: a + b) <I> <LI>)",
        "(<AI>.<name> or <I>)", "(last <LI> 0)", "(builtins.compareVersions (ud <S>) (ud <S>))",
        "(length (builtins.attrValues <AS>))", "(foldl' (a: b: if builtins.elem b <LS> then a + 1 else a + (g 0)) 0 <LS>)", "(let z = <I>; in z * z)",
    ],
    "B": [
        "4 (builtins.elem <S> <LS>)", "(builtins.elem <I> <LI>)", "(builtins.elem <LS> <LL>)", "(builtins.elem <D> <LD>)", "3 (<same>)", "(<less>)",
        "(let l = <LS>; in l == l)", "(<AS|AI> ? ${<key>})", "(builtins.all (x: x != <S>) <LS>)", "(builtins.any (x: builtins.elem x <LS>) <LS>)",
        "(try <S|LS|AS|D|B>).success", "(try (force <LS|AS|LD>)).success", "(let l = <LS|LL|LI>; in tl l == tl (l ++ [ ]))",
        "(let f = <F>; h = <F>; in [ f h ] == [ f <one of h f> ])", "(builtins.elem <F> [ <F> <F> ])",
    ],
    "LS": [
        "16 <list>", "2 (builtins.attrNames <AS|AI>)", "(builtins.attrValues <AS>)", '(builtins.catAttrs "<name>" [ <AS> <AS> ])',
        "(builtins.sort builtins.lessThan <LS>)", "(builtins.sort (a: b: builtins.stringLength a < builtins.stringLength b) <LS>)",
        "(builtins.splitVersion (ud <S>))", "(map (x: x + <S 2>) <LS>)", '(builtins.filter builtins.isString (builtins.split "<regex>" <S>))',
        "(map (x: x.outPath) <LD>)", "(builtins.fromJSON (ud (builtins.toJSON <LS>)))",
    ],
    "LI": [
        "15 <list>", "(builtins.attrValues <AI>)", "(map builtins.stringLength <LS>)", "(builtins.sort (a: b: a > b) <LI>)",
        "2 (map (x: x + <I 2>) <LI>)",
    ],
    "LL": ["15 <list>", "3 (map (x: [ x <S 2> ]) <LS>)", "2 (builtins.attrValues (builtins.groupBy (x: substring 0 <1..3> x) <LS>))"],
    "LD": ["8 <list>", '12 (map (x: mk "<drv>" x { }) <LS>)'],
    "AS": ["13 <set>", "(builtins.mapAttrs (n: v: n + v) <AS>)"],
    "AI": ["13 <set>", "(builtins.mapAttrs (n: v: length v) (builtins.groupBy (x: ud x) <LS>))"],
    "D": [
        '3 (mk "<drv>" <S> { })', '(mk "<drv>" <S> { args = <LS>; })', '(mk "<drv>" <S> { __structuredAttrs = true; v = <LS|AS|AI|LL|S|I>; })',
        '(mk "<drv>" <S> { <one of v qzw> = <LS|D|LD|I|B|S>; })', '(mk "<drv>" <S> { __ignoreNulls = true; v = null; w = <S>; outputs = [ "out" "dev" ]; })',
        "(let d1 = <D>; in d1 // { extra = 1; })",
    ],
    "P": [
        '2 (builtins.unsafeGetAttrPos "a" (builtins.listToAttrs [ { name = "a"; value = <I>; } { name = "<name>"; value = 1; } ]))',
        '(builtins.unsafeGetAttrPos "<name>" (builtins.listToAttrs (map (i: { name = "<name>"; value = i; }) <LI>)))',
        '(builtins.unsafeGetAttrPos "<name>" <AS|AI>)',
    ],
    "F": ["9 (id f0)", "(x: x)", "(x: [ x ])", "builtins.add", "(builtins.add 1)", "{ __functor = self: x: x; }", "f0", "(id f0)"],
}  # fmt: skip
HOLE = re.compile(r"<([^<>]+)>")
# The state of a loop: a field, its type, and what keeps it small.
FIELDS = [
    ("s", "S", "cut"), ("l", "LS", "cutl"), ("a", "AS", "cuts"), ("n", "I", "id"), ("d", "D", "id"), ("m", "AI", "cuta"), ("q", "LL", "cutt"),
    ("b", "B", "id"),
]  # fmt: skip
CUTS = """  gg = k: foldl' (a: i: a + g i - i) k (genList (i: i) %d);
  first = n: l: genList (builtins.elemAt l) n;
  cut = s: if builtins.stringLength s > 4000 then substring 1700 1500 s else s;
  cutl = l: map cut (if length l > 90 then nt 40 (first 80 l) else l);
  cuta = a: if length (builtins.attrNames a) > 40 then removeAttrs a (nt 9 (builtins.attrNames a)) else a;
  cuts = a: builtins.mapAttrs (_: cut) (cuta a);
  cutt = l: map (map cut) (if length l > 30 then nt 20 (first 30 l) else l);
"""


def part(type):
    """The type of the values in a list or a set"""
    return "LS" if type == "LL" else type[1]


def shown(name, type):
    """JSON has no functions, and Nix prints a position as a set."""
    return {"F": "(builtins.typeOf %s)", "P": "(place %s)"}.get(type, "%s") % name


class Program:
    def __init__(self, seed):
        self.random = random.Random(seed)
        self.scope = []
        self.budget = self.pick([40, 80, 160, 260])
        self.depth = self.pick([3, 4, 5])
        self.errors = self.pick([0, 0, 0.02, 0.06])
        self.has_drvs = self.chance(0.6)
        self.kind = [self.values, self.loop, self.results][seed % 3]

    def pick(self, choices):
        return self.random.choice(choices)

    def chance(self, part):
        return self.random.random() < part

    def rule(self, rules):
        weights = [int(match[0]) if (match := re.match(r"\d+(?= \S)", rule)) else 1 for rule in rules]
        return re.sub(r"^\d+ (?=\S)", "", self.random.choices(rules, weights)[0])

    def expr(self, type, depth, budget=None):
        """An expression. `budget` is how many parts it can have, about."""
        if budget:
            self.budget = budget
        self.budget -= 1
        known = [name for name, other in self.scope if other == type]
        is_leaf = depth <= 0 or self.budget <= 0 or type == "D" and not self.has_drvs
        if known and self.chance(0.7 if is_leaf else 0.35):
            return self.pick(known)
        if is_leaf:
            return self.filled(self.rule(LEAVES[type]), type, 0)
        if self.budget < -200:
            return SMALLEST[type]
        if self.chance(self.errors):
            return self.filled(self.rule(ERRORS), type, depth)
        rules = AROUND if self.chance(0.17) else RULES[type]
        return self.filled(self.rule(rules).replace("<@>", f"<{type}>"), type, depth)

    def filled(self, rule, type, depth):
        return HOLE.sub(lambda match: self.hole(match[1], type, depth), rule)

    def hole(self, what, type, depth):
        if match := re.fullmatch(r"(\d+)\.\.(\d+)", what):
            return str(self.random.randint(int(match[1]), int(match[2])))
        if match := re.fullmatch(r"([A-Z|]+)(?: (\d))?", what):
            return self.expr(self.pick(match[1].split("|")), depth - int(match[2] or 1))
        if what.startswith("one of "):
            return self.pick(what.split()[2:])
        return getattr(self, "hole_" + what.replace(" ", "_"))(type, depth)

    def of_parts(self, rules, type, depth):
        rule = self.rule(rules).replace("<L>", f"<{type}>").replace("<A>", f"<{type}>").replace("<@", f"<{part(type)}")
        return self.filled(rule, type, depth)

    def hole_list(self, type, depth):
        return self.of_parts(OF_ITEMS, type, depth)

    def hole_set(self, type, depth):
        return self.of_parts(OF_NAMES, type, depth)

    def hole_items(self, type, depth):
        return " ".join(self.expr(part(type), depth - 1) for _ in range(self.random.randrange(5)))

    def hole_binds(self, type, depth):
        binds = {}
        for i in range(self.random.randint(1, 4)):
            name = self.hole_name(type, depth)
            if self.chance(0.25):
                late = self.expr("S", depth - 2) if self.chance(0.3) else f'(spell "dy" "{i}{self.random.randrange(3)}")'
                name = "${ud %s}" % late
            elif name in ("outPath", "type") and self.chance(0.8):
                continue
            binds[name] = self.expr(part(type), depth - 1)
        return " ".join(f"{name} = {value};" for name, value in binds.items())

    def hole_name(self, *_):
        return self.pick(NAMES) if self.chance(0.8) else f"u{self.random.randrange(6)}"

    def hole_key(self, type, depth):
        return self.expr("S", depth - 1) if self.chance(0.3) else f'"{self.hole_name()}"'

    def hole_spelled(self, *_):
        name = self.hole_name()
        cut = self.random.randint(0, len(name))
        return f'(spell "{name[:cut]}" "{name[cut:]}")'

    def hole_garbage(self, *_):
        return self.pick(
            ["(g %d)", "(gt %d)", "(length (lst %d))", "(builtins.stringLength (long %d))"]
        ) % self.random.randrange(9)

    def hole_same(self, type, depth):
        of = self.pick("LS LI LL AS AI D S LD".split())
        return f"{self.expr(of, depth - 1)} {self.pick(['==', '!='])} {self.expr(of, depth - 1)}"

    def hole_less(self, type, depth):
        of = self.pick(["LS", "LI", "S", "I"])
        return f"{self.expr(of, depth - 1)} < {self.expr(of, depth - 1)}"

    hole_drv = lambda self, *_: self.pick("d d d e qzw".split())
    hole_side = lambda self, *_: self.pick(["right", "wrong"])
    hole_size = lambda self, *_: self.pick("3 40 130 200 400 (-1)".split())
    hole_regex = lambda self, *_: self.pick(["-", "e", "(e)", "[0-9]+", "(1)(2)?"])
    hole_regex_size = lambda self, *_: self.pick(["1", "5", "140"])
    hole_of_drv = lambda self, *_: self.pick("outPath outPath name script".split())

    # The three kinds of programs.

    def text(self):
        return "let\n" + self.kind()

    def head(self, work):
        """How much garbage a piece of work makes, and how long the texts and the lists are."""
        return HEAD % (work, work, self.pick([3, 30, 90]), self.pick([2, 14, 20, 40]), self.pick([3, 17, 33]))

    def define(self, count, types, depth, budget):
        lines = ""
        for i in range(count):
            type = self.pick(types.split())
            lines += f"  v{i} = {self.expr(type, depth, budget)};\n"
            self.scope.append((f"v{i}", type))
        return lines

    def values(self):
        text = self.head(self.pick([5, 30, 200]))
        text += self.define(self.random.randint(3, 11), "S S LS LS LS AS AS AI LI LL D D LD B I P F", self.depth, 60)
        names = [shown(name, type) for name, type in self.scope]
        self.random.shuffle(names)
        items = names[: self.random.randint(2, 8)]
        items += [self.expr(self.pick("B B S I LS AS D LI".split()), self.depth, 25) for _ in range(self.random.randint(2, 6))]
        return text + "in [\n  %s\n]" % "\n  ".join(items)

    def loop(self):
        self.errors = self.pick([0, 0, 0, 0.01])
        text = self.head(self.pick([30, 200])) + CUTS % self.pick([2, 10, 25])
        text += self.define(self.random.randint(2, 4), "S LS AS LL D B I", self.depth, 60)
        fields = self.random.sample(FIELDS, self.random.randint(2, 6))
        start = " ".join(f"{name} = {self.expr(type, 2, 20)};" for name, type, _ in fields)
        outer = list(self.scope)
        some_name = '(builtins.elemAt [ "a" "qzw" "e5" "x1" ] (i - i / 4 * 4))'
        self.scope += [(f"st.{name}", type) for name, type, _ in fields] * 2 + [(some_name, "S"), ("i", "I")]
        step = " ".join(f"{name} = {cut} {self.expr(type, 3, self.pick([10, 25, 50]))};" for name, type, cut in fields)
        order = self.pick(
            [
                "builtins.deepSeq nx (builtins.seq (gg i) nx)",
                f"builtins.seq nx.{fields[0][0]} (builtins.seq (gg i) nx)",
                "builtins.seq (gg i) nx",
            ]
        )
        text += f"  start = {{ {start} }};\n  step = st: i: let nx = {{ {step} }}; in {order};\n"
        count = self.pick([4, 12, 30, 60])
        text += "  end = %s;\n" % self.pick([
            f"foldl' step start (genList (i: i) {count})",
            f"let all = genList (i: if i == 0 then start else step (builtins.elemAt all (i - 1)) i) {count}; in builtins.elemAt all {count - 1}",
            f"let go = st: i: if i == {count} then st else go (step st i) (i + 1); in go start 0",
        ])  # fmt: skip
        self.scope = outer + [(f"end.{name}", type) for name, type, _ in fields] * 2
        items = [f"end.{name}" for name, _, _ in fields]
        items += [self.expr(self.pick("B B S I LS AS D".split()), self.depth, 25) for _ in range(self.random.randint(1, 4))]
        return text + "in [\n  %s\n]" % "\n  ".join(items)

    def results(self):
        """The evaluator can go back to an older heap between two of them."""
        self.errors = self.pick([0, 0, 0, 0, 0.005])
        text = self.head(self.pick([5, 40]))
        text += self.define(self.random.randint(0, 2), "S LS AS D", 3, 20)
        self.scope += [("i", "I"), ("i", "I"), ('("k" + toString i)', "S")]
        text += f"  cells = genList (i: {self.expr(self.pick(['S', 'LS', 'AS']), 3, 15)}) 20;\n"
        base, kinds = self.scope, self.random.randint(2, 4)
        cells = self.random.randint(2, 5) if self.chance(0.3) else 0
        for k in range(kinds):
            self.scope = list(base)
            text += f"  k{k} = i: {self.same_cells(cells) if cells else self.one_result()};\n"
        all_kinds = " ".join(f"k{k}" for k in range(kinds))
        count = self.pick([20, 40, 90])
        one = self.pick([
            f"builtins.elemAt [ {all_kinds} ] (i - i / {kinds} * {kinds}) i",
            f"if i < {count // 2} then k0 i else k1 i",
            f"let k = i * i / 3; in builtins.elemAt [ {all_kinds} ] (k - k / {kinds} * {kinds}) i",
            "if i / 9 * 9 == i then k0 i else k1 i",
            "if i / 2 * 2 == i then k0 i else k1 i",
            "if i / 3 / 2 * 2 == i / 3 then k0 i else k1 i",
        ])  # fmt: skip
        if self.chance(0.75):
            return text + f"in genList (i: {one}) {count}"
        return text + f'in builtins.listToAttrs (genList (i: {{ name = "r${{toString i}}"; value = {one}; }}) {count})'

    def same_cells(self, count):
        """Each result has its cells in the same places, and others of them are the same. Some results have no question."""
        cell = lambda: f"[ c{self.random.randrange(count)} ]"
        value = f"[ i ({cell()} == {cell()}) ({cell()} == {cell()}) ]" if self.chance(0.5) else "i"
        binds = ""
        for i in range(count):
            binds += f"c{i} = {f'c{self.random.randrange(i)}' if i and self.chance(0.5) else 'id f0'}; "
        for i in reversed(range(self.random.randrange(2), count)):
            value = f"builtins.seq c{i} ({value})"
        return f"let {binds}in {value}"

    def one_result(self):
        """Local values, some of them other names of the same cell. A question if two are the same shows if one took the place of another."""
        own, binds = [], ""
        for i in range(self.random.randint(1, 4)):
            type = self.pick("S LS AS LL D B I P P F F F F".split())
            same = [name for name, other in own if other == type]
            value = (
                self.pick(same) if same and self.chance(0.6) else self.expr(type, self.random.randint(1, 3), self.pick([8, 20]))
            )
            names = [f"w{i}"] + [f"w{i}x{k}" for k in range(self.pick([0, 0, 1, 2]))]
            for k, name in enumerate(names):
                binds += f"{name} = {self.pick(names[:k]) if k else value}; "
            own += [(name, type) for name in names]
            self.scope.append((names[0], type))
        outputs = []
        for _ in range(self.random.randint(1, 3)):
            one, other = self.pick(own), self.pick(own)
            functions = [name for name, type in own if type == "F"] or [one[0]]
            outputs.append(self.pick([
                f"([ {self.pick(functions)} ] == [ {self.pick(functions)} ])",
                f"([ {one[0]} ] == [ {other[0]} ])",
                shown(*one),
                self.expr(self.pick(["S", "B", "I", "LS"]), 2, 10),
                "(builtins.elemAt cells (i - i / 20 * 20))",
            ]))  # fmt: skip
        value = f"(builtins.seq {self.hole_garbage()} [ {' '.join(outputs)} ])"
        for name, _ in own:
            if self.chance(0.5):
                value = f"(builtins.seq {name} {value})"
        return f"let {binds}in {value}"


def evaluate(seed, text, binary, used):
    """(result of Nix, [(way, result), ..])"""
    with common.Folder() as folder:
        with open(f"{folder}/program.nix", "w") as file:
            file.write(text)
        # Only this form has the way back to an older heap.
        json = ["--json"] if seed % 3 == 2 or seed % 2 else []
        run = lambda program, settings: common.run(
            [program, "--eval", "--readonly-mode", "--strict", *json, "program.nix"], folder, settings
        )
        expected = run(common.NIX, {})
        return expected, [(way, run(binary, way.variables(seed))) for way in used]


def main(arguments):
    first, count = int(arguments[0]) * 1_000_000, int(arguments[1])
    seeds = range(first, first + count)
    if len(arguments) == 2:
        print("\n\n".join(Program(seed).text() for seed in seeds))
        return 0
    used = common.ways(f"{common.TESTS}/random/heap.ways")
    report, values = common.Report(), 0
    one = lambda seed: (seed, *evaluate(seed, Program(seed).text(), arguments[2], used))
    for seed, expected, found in common.in_parallel(one, seeds):
        values += expected.code == 0
        for way, result in found:
            report.add(common.state(expected, result), way.name, seed, expected, result)
    return report.finish(f"{count} programs, {values} give a value", used)


if __name__ == "__main__":
    common.main(main)
