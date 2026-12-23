#!/usr/bin/env python3
"""programs.py SEED COUNT BIN..    random programs, with Nix beside each BIN
programs.py SEED COUNT           prints the programs

The programs are about scopes and frames: `let`, `rec`, `with`, `inherit`, set patterns with defaults, `__overrides`,
closures, and calls with too few or too many arguments. Their types are right, so about 80 % of them give a value.
BIN:all runs `--check all`, where the order of names is that of Nix. Only there does a program with two errors have to give
the same one.
"""

import random
import sys

sys.dont_write_bytecode = True
import common

VARIABLES = ["a", "b", "c", "d", "e", "x", "y", "z", "f", "g", "h", "p", "q", "aa", "self", "or1"]
FORMALS = VARIABLES[:12]
ATTRS = ["a", "b", "c", "d", "k", "m", "n"]

# A type is "int", "bool", "str", ("list", item), ("set", ((name, type), ..)), ("function", argument, result) or
# ("pattern", ((name, type, has_default), ..), has_ellipsis, result).


def set_of(types):
    return "set", tuple(sorted(types.items()))


class Program:
    def __init__(self, seed):
        self.random = random.Random(seed)
        self.budget = self.pick([15, 40, 90, 160])

    def chance(self, probability):
        return self.random.random() < probability

    def pick(self, items):
        return self.random.choice(items)

    def some(self, names, least, most):
        return self.random.sample(names, self.random.randint(least, most))

    def shuffled(self, items):
        return self.random.sample(list(items), len(items))

    def text(self):
        return self.expr(self.type(3) if self.chance(0.6) else "int", {}, self.random.randint(3, 8))

    # Types.

    def type(self, depth):
        kind = self.random.random()
        if depth <= 0 or kind < 0.45:
            return self.pick(["int", "int", "int", "str", "bool"])
        if kind < 0.6:
            return "list", self.type(depth - 1)
        return self.set_type(depth) if kind < 0.82 else self.function_type(self.type(depth - 1), depth)

    def set_type(self, depth, **more):
        return set_of({name: self.type(depth - 1) for name in self.some(ATTRS, 0, 4)} | more)

    def function_type(self, result, depth):
        if self.chance(0.5):
            return "function", self.type(depth - 1), result
        formals = tuple((name, self.type(depth - 1), self.chance(0.5)) for name in sorted(self.some(FORMALS, 0, 4)))
        return "pattern", formals, self.chance(0.4), result

    # Expressions. `scope` has the type of each variable.

    def expr(self, type, scope, depth):
        self.budget -= 1
        if self.chance(0.006):
            type = self.pick(["int", "str", "bool", ("list", "int")])
        variables = [name for name, other in scope.items() if other == type]
        is_end = depth <= 0 or self.budget <= 0
        if variables and self.chance(0.85 if is_end else 0.22):
            return self.pick(variables)
        if is_end:
            return self.smallest(type, scope)
        forms = self.forms()
        form = self.random.choices(list(forms), forms.values())[0]
        return form(type, scope, depth - 1)

    def forms(self):
        """How often each form of an expression comes."""
        return {
            self.let: 13,
            self.condition: 6,
            self.call: 14,
            self.selection: 7,
            self.scope_of_set: 4,
            self.strict: 6,
            self.fold: 2,
            self.caught: 2,
            self.item: 4,
            self.value: 42,
        }

    def smallest(self, type, scope):
        if type == "int":
            return str(self.pick([0, 1, 2, 3, 7, 268435455, 268435456, "(-1)", "(-268435457)"]))
        if type == "bool":
            return self.pick(["true", "false"])
        if type == "str":
            return self.pick(['""', '"a"', '"k"', '"xyz"'])
        if type[0] == "list":
            return "[ ]" if self.chance(0.3) else f"[ {self.expr(type[1], scope, 0)} ]"
        if type[0] == "set":
            return "{ %s }" % " ".join(f"{name} = {self.expr(other, scope, 0)};" for name, other in type[1])
        return self.function(type, scope, 0)

    def value(self, type, scope, depth):
        make = getattr(self, type if isinstance(type, str) else type[0], self.function)
        return make(type, scope, depth)

    def int(self, _, scope, depth):
        kind = self.random.random()
        if kind < 0.5:
            return self.binary("int", "+-*", scope, depth)
        if kind < 0.65:
            return f"(builtins.length {self.expr(('list', self.type(1)), scope, depth)})"
        if kind < 0.8:
            return f"(builtins.stringLength {self.expr('str', scope, depth)})"
        return self.smallest("int", scope)

    def bool(self, _, scope, depth):
        kind = self.random.random()
        if kind < 0.4:
            return self.binary("int", ["<", "<=", ">", ">=", "==", "!="], scope, depth)
        if kind < 0.6:
            return self.binary("bool", ["&&", "||", "->"], scope, depth)
        if kind < 0.7:
            return f"(!{self.expr('bool', scope, depth)})"
        if kind < 0.85:
            return self.binary(self.type(2), ["==", "!="], scope, depth)
        return f"({self.expr(self.set_type(2), scope, depth)} ? {self.pick(ATTRS)}{self.pick(['', '', '.a'])})"

    def str(self, _, scope, depth):
        kind = self.random.random()
        if kind < 0.5:
            return '"%s${%s}%s"' % (self.pick(["", "a "]), self.expr("str", scope, depth), self.pick(["", "$", " b"]))
        if kind < 0.7:
            return self.binary("str", "+", scope, depth)
        return f"(toString {self.expr('int', scope, depth)})"

    def list(self, type, scope, depth):
        item = type[1]
        kind = self.random.random()
        if kind < 0.45:
            return "[ %s ]" % " ".join(self.expr(item, scope, depth) for _ in range(self.random.randint(0, 4)))
        if kind < 0.6:
            return self.binary(type, ["++"], scope, depth)
        if kind < 0.8:
            source = self.type(1)
            function = self.expr(("function", source, item), scope, depth)
            return f"(map {function} {self.expr(('list', source), scope, depth)})"
        if kind < 0.9:
            return f"(builtins.genList {self.expr(('function', 'int', item), scope, depth)} {self.random.randint(0, 4)})"
        return f"(builtins.filter {self.expr(('function', item, 'bool'), scope, depth)} {self.expr(type, scope, depth)})"

    def binary(self, type, operators, scope, depth):
        return f"({self.expr(type, scope, depth)} {self.pick(operators)} {self.expr(type, scope, depth)})"

    def set(self, type, scope, depth):
        attrs = dict(type[1])
        if attrs and self.chance(0.2):
            return self.update(attrs, scope, depth)
        if len(set(attrs.values())) == 1 and self.chance(0.3):
            return self.mapped(attrs, scope, depth)
        is_rec = self.chance(0.35)
        inner = scope | attrs if is_rec else scope
        parts = [part for name in self.shuffled(attrs) for part in self.attr(name, attrs[name], scope, inner, depth)]
        if self.chance(0.04):
            parts.append("${null} = 1;")
        if is_rec and attrs and self.chance(0.25):
            name = self.pick(list(attrs))
            parts.append(f"__overrides = {{ {name} = {self.expr(attrs[name], inner, depth)}; }};")
        return "(rec { %s })" % " ".join(parts) if is_rec else "{ %s }" % " ".join(parts)

    def attr(self, name, type, scope, inner, depth):
        kind = self.random.random()
        if kind < 0.15 and scope.get(name) == type:
            return [f"inherit {name};"]
        if kind < 0.25:
            return [f"inherit ({self.expr(set_of({name: type}), inner, depth)}) {name};"]
        if kind < 0.35:
            computed = self.pick([f'"{name}"', f'("{name}" + "")', f'(let q_ = "{name}"; in q_)'])
            return [f"${{{computed}}} = {self.expr(type, inner, depth)};"]
        if kind < 0.45 and type[0] == "set" and type[1]:
            return [f"{name}.{attr} = {self.expr(other, inner, depth)};" for attr, other in type[1]]
        return [f"{name} = {self.expr(type, inner, depth)};"]

    def update(self, attrs, scope, depth):
        left, right = {}, {}
        for name, type in attrs.items():
            self.pick([left, right])[name] = type
        left |= {name: self.type(1) for name in right if self.chance(0.3)}
        return f"({self.expr(set_of(left), scope, depth)} // {self.expr(set_of(right), scope, depth)})"

    def mapped(self, attrs, scope, depth):
        source, (name, value) = self.type(1), self.some(FORMALS, 2, 2)
        body = self.expr(next(iter(attrs.values())), scope | {name: "str", value: source}, depth)
        return f"(builtins.mapAttrs ({name}: {value}: {body}) {self.expr(set_of(dict.fromkeys(attrs, source)), scope, depth)})"

    def function(self, type, scope, depth):
        if type[0] == "function":
            name = self.pick(FORMALS)
            return f"({name}: {self.expr(type[2], scope | {name: type[1]}, depth)})"
        _, formals, has_ellipsis, result = type
        inner = scope | {name: other for name, other, _ in formals}
        parts = [self.formal(*formal, inner, depth) for formal in self.shuffled(formals)] + ["..."] * has_ellipsis
        pattern = "{ %s }" % ", ".join(parts)
        if self.chance(0.4):
            inner["args"] = set_of({name: other for name, other, has_default in formals if not has_default})
            pattern = self.pick([f"args @ {pattern}", f"{pattern} @ args"])
        return f"({pattern}: {self.expr(result, inner, depth)})"

    def formal(self, name, type, has_default, scope, depth):
        others = {other: scope[other] for other in scope if other != name or self.chance(0.05)}
        return f"{name} ? {self.expr(type, others, depth)}" if has_default else name

    # Expressions that can have each type.

    def let(self, type, scope, depth):
        new = {name: self.type(2) for name in self.some(VARIABLES, 1, 4)}
        inner, ready, parts = scope | new, dict(scope), []
        for name in new:
            ready.pop(name, None)
        for name, other in new.items():
            if scope.get(name) == other and self.chance(0.3):
                parts.append(f"inherit {name};")
            else:
                parts.append(f"{name} = {self.expr(other, inner if self.chance(0.3) else ready, depth)};")
            ready[name] = other
        return f"(let {' '.join(self.shuffled(parts))} in {self.expr(type, inner, depth)})"

    def condition(self, type, scope, depth):
        parts = [self.expr(part, scope, depth) for part in ("bool", type, type)]
        return "(if %s then %s else %s)" % tuple(parts)

    def call(self, type, scope, depth):
        known = [name for name, other in scope.items() if other[0] in ("function", "pattern") and other[-1] == type]
        if known and self.chance(0.7):
            name = self.pick(known)
            return f"({name} {self.argument(scope[name], scope, depth)})"
        function = self.function_type(type, 2)
        argument = self.argument(function, scope, depth)
        if self.chance(0.2):
            first = self.type(1)
            outer = self.expr(("function", first, function), scope, depth)
            return f"({outer} {self.expr(first, scope, depth)} {argument})"
        text = self.expr(function, scope, depth)
        return f"({{ __functor = self_: {text}; }} {argument})" if self.chance(0.12) else f"({text} {argument})"

    def argument(self, function, scope, depth):
        if function[0] == "function":
            return self.expr(function[1], scope, depth)
        attrs = {name: type for name, type, has_default in function[1] if not has_default or self.chance(0.5)}
        if function[2] and self.chance(0.5):
            attrs.setdefault(self.pick(ATTRS), "int")
        return self.expr(set_of(attrs), scope, depth)

    def selection(self, type, scope, depth):
        known = [
            f"{name}.{attr}" for name, other in scope.items() if other[0] == "set" for attr, item in other[1] if item == type
        ]
        if known and self.chance(0.75):
            return self.pick(known)
        name = self.pick(ATTRS)
        text = self.expr(self.set_type(1, **{name: type}), scope, depth)
        if self.chance(0.2):
            return (
                f'({text}.${{"{self.pick(ATTRS)}"}} or {self.smallest(type, scope)})'
                if type == "int"
                else f'{text}.${{"{name}"}}'
            )
        return f"{text}.{name}"

    def scope_of_set(self, type, scope, depth):
        names = self.set_type(2, **{self.pick(ATTRS): type})
        return f"(with {self.expr(names, scope, depth)}; {self.expr(type, dict(names[1]) | scope, depth)})"

    def strict(self, type, scope, depth):
        text = self.expr(type, scope, depth)
        if self.chance(0.3):
            return f"(assert {self.pick(['true', self.expr('bool', scope, depth)])}; {text})"
        return f"(builtins.{self.pick(['seq', 'deepSeq'])} {self.expr(self.type(1), scope, depth)} {text})"

    def fold(self, type, scope, depth):
        state, item = self.some(FORMALS, 2, 2)
        function = f"({state}: {item}: {self.expr(type, scope | {state: type, item: 'int'}, depth)})"
        return f"(builtins.foldl' {function} {self.expr(type, scope, depth)} {self.expr(('list', 'int'), scope, depth)})"

    def caught(self, type, scope, depth):
        text, other = self.expr(type, scope, depth), self.expr(type, scope, depth)
        tried = self.pick([text, '(throw "x")', f"(assert false; {text})"])
        return f"(let t_ = builtins.tryEval {tried}; in if t_.success then t_.value else {other})"

    def item(self, type, scope, depth):
        text = self.expr(type, scope, depth)
        return self.pick([f"(builtins.head [ {text} ])", f'(builtins.addErrorContext "context" {text})'])


def compare(seed, binaries):
    text = Program(seed).text().encode()
    with common.Folder() as folder:
        run = lambda *command: common.run([*command, "--eval", "--strict", "-"], folder, text=text)
        expected = run(common.NIX)
        return (
            seed,
            expected,
            [run(path, *(["--check", mode] if mode else [])) for path, _, mode in (b.partition(":") for b in binaries)],
        )


def main(arguments):
    first, count, binaries = int(arguments[0]) * 1_000_000, int(arguments[1]), arguments[2:]
    seeds = range(first, first + count)
    if not binaries:
        print("\n\n".join(Program(seed).text() for seed in seeds))
        return 0
    report = common.Report()
    values = 0
    for seed, expected, found in common.in_parallel(lambda seed: compare(seed, binaries), seeds):
        values += expected.code == 0
        for binary, result in zip(binaries, found):
            name = common.state(expected, result)
            # Without `all`, the first of two errors can be another one.
            is_allowed = not binary.endswith(":all") and name in ("message", "place", "order", "stderr")
            report.add("allowed" if is_allowed else name, binary.rsplit("/")[-1], seed, expected, result)
    return report.finish(f"{count} programs, {values} give a value", [])


if __name__ == "__main__":
    common.main(main)
