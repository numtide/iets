#!/usr/bin/env python3
"""dense.py SEED NUMBER    prints a small random program and its flags. `threads.py` uses these programs.

Small programs with many errors, texts, dynamic names and comparisons: what several threads can get into a wrong order.

Each `<x>` in a rule becomes one of the rules for `x`. Most programs have an error, so a program is small, and there are many.
"""
import random
import sys

NAMES = ["a", "b", "c", "zz", "q1", "name", "path", "outPath", "type"]
VARIABLES = ["x", "y", "s", "t", "u"]

# Without a value below.
LEAVES = {
    "any": ["0", "1", "2", '"<name>"', '(throw "e#")', '(throw "e#")', '(builtins.trace "t#" <plain>)', "null", "<var>", "<var>",
            "<var>", '(abort "f#")', "[ ]", "{ }"],
    "plain": ["1", "2", '"a"', "{ }", "[ 1 ]"],
    "set": ["{ }", "<var>", "{ <name> = <any>; }"],
    "list": ["[ ]", "<var>", "[ <any> <any> ]"],
    "function": ["(<var>: true)", "builtins.toString", "(<var>: <any>)"],
    "function2": ["(x: y: <any>)", "(s: u: s)"],
    "field": ["<name>", '${builtins.trace "n#" "<name>"}', '${"<name>"}'],
    "derivation": ['(derivation { name = "n"; builder = "b"; system = "s"; <name> = <any>; })'],
}

RULES = {
    "any": [
        "<set>", "<set>", "<set>", "<list>", "<selection>", "<selection>", "<call>", "<call>", "<call>", "<call>", "<control>",
        "<control>", "(<any> <operator> <any>)", "(<any> == <any>)", "(<set> == <set>)", "(<cycle>)",
    ],
    "operator": ["==", "!=", "<", "+", "//", "++", "&&", "->"],
    "set": ["{ <fields> }", "{ <fields> }", "{ <fields> }", "rec { <fields> }", "<call>"],
    "fields": ["", "<bind>", "<bind> <bind>", "<bind> <bind> <bind>"],
    "bind": ["<name> = <any>;", "<name> = <any>;", '${builtins.trace "d#" "<name>"} = <any>;'],
    "list": ["[ <any> ]", "[ <any> <any> ]", "[ <any> <any> <any> ]", "(builtins.attrValues <set>)", "(builtins.genList <function> 4)"],
    "selection": ["(<set>.<field>)", "(<set>.<field>.<field>)", "(<set>.<field> or <any>)", "(<set> ? <field>)"],
    "field": ["<name>", '${builtins.trace "n#" "<name>"}', "${<any>}"],
    "control": [
        "(assert <any> == <any>; <any>)", "(builtins.tryEval <any>)", "(with <set>; <name>)", "(with <set>; <any>)",
        "(if <any> == <any> then <any> else <any>)", "(<function> <any>)", "(<function2> <any> <any>)",
        '(builtins.addErrorContext "c${toString <any>}" <any>)', "(builtins.seq <any> <any>)", "(builtins.deepSeq <any> <any>)",
    ],
    "function": [
        "(<var>: <any>)", "(i: i == <any>)", '(i: builtins.trace "i#" i)', "({ <name> ? 1, ... }@s: <any>)", "builtins.typeOf",
        "builtins.attrNames", "builtins.head", "builtins.tryEval",
    ],
    "function2": ["(<var>: i: <any>)", "(i: j: <any> == j)"],
    "derivation": [
        '(derivation { name = "n"; builder = <any>; system = "s"; <fields> })',
        '(derivation { name = builtins.trace "dn#" "m"; builder = "b"; system = "s"; args = <list>; <name> = <any>; })',
    ],
    "cycle": [
        "let r = { a = r; b = <any>; }; in r", "let r = { a = r; b = <any>; }; in r == r.a", "let r = [ r <any> ]; in r",
        "let r = [ r <any> ]; in builtins.deepSeq r 1", "let r = { outPath = r; }; in <call>",
    ],
    "call": [
        "(map <function> <list>)", "(builtins.filter <function> <list>)", "(builtins.all <function> <list>)",
        "(builtins.elem <any> <list>)", "(builtins.concatMap (x: [ x <any> ]) <list>)", "(builtins.foldl' <function2> <any> <list>)",
        "(builtins.partition <function> <list>)", "(builtins.groupBy (x: toString x) <list>)", "(builtins.mapAttrs <function2> <set>)",
        "(builtins.zipAttrsWith <function2> [ <set> <set> ])", "(builtins.intersectAttrs <set> <set>)", "(<set> // <set>)",
        '(builtins.listToAttrs [ { name = "a"; value = <any>; } { value = <any>; name = <any>; } ])',
        '(builtins.removeAttrs <set> [ "a" <any> ])', "(builtins.catAttrs \"a\" [ <set> <set> ])", "(builtins.elemAt <list> 1)",
        "(builtins.length <list>)", '(builtins.concatStringsSep "," <list>)', "(builtins.toJSON <any>)", "(builtins.toXML <any>)",
        "(builtins.trace <set> <any>)", "(builtins.warn <any> <any>)", "(<derivation>.drvPath)", "(<derivation>.<name> or <any>)",
        '"${<derivation>}"', "(<derivation> == <derivation>)", '"${<any>}${toString <any>}"', "(builtins.functionArgs <function>)",
        "(builtins.getAttr <any> <set>)", "(builtins.compareVersions <any> <any>)", "(builtins.sort (p: q: <any> == p) <list>)",
        "(builtins.path { name = <any>; path = <any>; recursive = <any>; })", "(builtins.fromJSON (builtins.toJSON <set>))",
        "(builtins.genericClosure { startSet = [ { key = <any>; } { key = <any>; } ]; operator = i: [ { key = <any>; } ]; })",
        '(import (builtins.toFile "f.nix" "{ a = 1; b = throw \\"file\\"; }"))', '(import (builtins.toFile "f.nix" "{ a = "))',
    ],
}
FORMATS = [["--strict"], ["--strict"], ["--strict", "--show-trace"], ["--strict", "--json"], ["--strict", "--xml"], []]


def program(seed, number):
    """The flags and the text."""
    choice = random.Random(f"{seed} {number}")
    marks = iter(range(1, 1 << 30))

    def expand(kind, depth):
        if kind in ("name", "var"):
            return choice.choice(NAMES if kind == "name" else VARIABLES)
        rules = LEAVES.get(kind) if depth <= 0 else None
        text = choice.choice(rules or RULES.get(kind) or LEAVES[kind])
        parts = text.split("<")
        # `<` is an operator, too.
        if len(parts) == 1 or text == "<":
            return text.replace("#", str(next(marks)))
        out = [parts[0]]
        for part in parts[1:]:
            inner, more = part.split(">", 1)
            out += [expand(inner, depth - (kind not in ("fields", "bind", "selection", "control", "call"))), more]
        return "".join(out).replace("#", str(next(marks)))

    values = " ".join(f"{name} = {expand('any', 1)};" for name in VARIABLES)
    body = expand("any", choice.choice([2, 3, 3, 4]))
    return choice.choice(FORMATS), f"let {values} in {body}"


if __name__ == "__main__":
    print(*program(*sys.argv[1:3]), sep="\n")
