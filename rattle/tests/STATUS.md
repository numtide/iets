# Status

This is the state of branch `rattle-team-G`: the first version of the evaluator, plus the work of team G. The work of the
other teams is not in it. After a merge, make the list again:

    ./quick.sh; ./status.sh $OUT/quick/*.states

`README.md` explains the states. `owners` says which team gets a case.

- The hashes of store paths are not real here, so `nixpkgs` ran with `LOOSE=1`. `workloads` has no such option.
- All 28,967 names of nixpkgs, without the hashes: 4 differ. `botanEsdm`, `esdm` and `sapling` need TOML (team E).
  `nixpkgs-manual` needs positions (team C).
- The unit tests are good with both compilers.
- No failing case has its cause in the code of team G, as far as we know. To check this, we made a test copy with the first
  commits of teams C and D. 80 of the 94 `cli` cases for JSON, XML, `--raw`, `-A` and `--arg` were good there. The other 14
  need real hashes and copies to the store (7, team F), errors of `Vm::json` (6, team E), or a message of the parser (1, team B).
- `owners` gives a case to a team by its name and state. Nobody looked at each case, so the cause can be in another module.

## Work for a merge

| Team | What |
|---|---|
| B | `--parse`: call the tree printer in `cli/evaluation.rs`, function `input` |
| B | `Options::lint_urls`, `lint_short_paths`, `lint_absolute_paths` have the settings of the user. The parser does not read them |
| B | `Evaluation::has_wrong_code` must say if `check` found a wrong end of a skipped value. The program then runs again |
| C | `print.rs` has three stand-ins: `attribute_place`, `printed_value`, `function_place`. Each one names the real function |
| D | `Options::max_call_depth` replaces the constant `MAX_CALLS` |
| E | `Options::abort_on_warn` is for `builtins.warn` |
| E | `Vm::xml` can be `self.print_xml(v, Xml { strict: true, location: false }, out, c)` |
| E | An error of `Vm::json` needs the traces "while evaluating attribute" and "while evaluating list element" |
| F | `nixeval eval FLAKE#ATTRIBUTE`: the function `flake` in `cli/evaluation.rs` must call `eval_installable`. The options are ready |
| F | An entry of the search path such as `-I a=dir` is relative to the current folder |
| F | `<nix/x>` is a path in a tree of its own: `toString` gives `/x`, and `readDir`, `readFile` and `pathExists` work on it |

| Suite | Cases | Good | Different |
|---|---|---|---|
| semantics | 246 | 191 | 55 |
| iets | 364 | 134 | 230 |
| cli | 274 | 175 | 99 |
| nix | 493 | 120 | 373 |
| workloads | 11 | 4 | 7 |
| nixpkgs | 725 | 725 | 0 |

## Team B: 159

- **exit**, iets, 18: eval-fail-abs-path-fatal eval-fail-home-path-fatal eval-fail-short-path-literal
  eval-fail-url-literal eval-okay-dynamic-binding-scope parse-okay-1 parse-okay-crlf parse-okay-dup-attrs-5
  parse-okay-dup-attrs-6 parse-okay-ind-string parse-okay-inherits parse-okay-mixed-nested-attrs-1
  parse-okay-mixed-nested-attrs-2 parse-okay-mixed-nested-attrs-3 parse-okay-regression-20041027
  parse-okay-regression-751 parse-okay-subversion parse-okay-url

- **exit**, cli, 4:
  - `nix --eval -E '1 |> (x: x)' --extra-experimental-features pipe-operators`
  - `nix --eval --lint-absolute-path-literals fatal -E /a/b`
  - `nix --eval --lint-short-path-literals fatal -E a/b`
  - `nix --eval --lint-url-literals fatal -E http://foo.bar`

- **exit**, nix, 17: eval-fail-abs-path-fatal eval-fail-home-path-fatal eval-fail-short-path-literal
  eval-fail-url-literal parse-okay-1 parse-okay-crlf parse-okay-dup-attrs-5 parse-okay-dup-attrs-6
  parse-okay-ind-string parse-okay-inherits parse-okay-mixed-nested-attrs-1 parse-okay-mixed-nested-attrs-2
  parse-okay-mixed-nested-attrs-3 parse-okay-regression-20041027 parse-okay-regression-751 parse-okay-subversion
  parse-okay-url

- **bad**, semantics, 3: eq-function-formals2 import-bad-dup import-bad-syntax

- **message**, iets, 39: eval-fail-pipe-operators eval-fail-string-nul-1 eval-fail-string-nul-2
  parse-fail-dup-attrs-1 parse-fail-dup-attrs-2 parse-fail-dup-attrs-3 parse-fail-dup-attrs-4 parse-fail-dup-attrs-7
  parse-fail-eof-pos parse-fail-mixed-nested-attrs1 parse-fail-mixed-nested-attrs2 parse-fail-path-empty-component
  parse-fail-path-empty-component-2 parse-fail-undef-var-2 parse-fail-unexpected-and parse-fail-unexpected-assert
  parse-fail-unexpected-concat parse-fail-unexpected-eq parse-fail-unexpected-float parse-fail-unexpected-geq
  parse-fail-unexpected-hpath parse-fail-unexpected-if parse-fail-unexpected-impl parse-fail-unexpected-in
  parse-fail-unexpected-ind-string parse-fail-unexpected-inherit parse-fail-unexpected-int parse-fail-unexpected-leq
  parse-fail-unexpected-let parse-fail-unexpected-neq parse-fail-unexpected-or parse-fail-unexpected-path
  parse-fail-unexpected-rec parse-fail-unexpected-spath parse-fail-unexpected-then parse-fail-unexpected-update
  parse-fail-unexpected-uri parse-fail-unexpected-with parse-fail-utf8

- **message**, cli, 7:
  - `echo '1 +' | nix --eval -`
  - `nix --eval bad.nix`
  - `nix --eval -E ''`
  - `nix --eval -E 1 +`
  - `nix --eval -E 1 --arg x '1 +'`
  - `nix --eval -E '1 |> (x: x)'`
  - `nix --eval -E '{ a = 1; a = 2; }'`

- **message**, nix, 37: eval-fail-pipe-operators eval-fail-string-nul-1 eval-fail-string-nul-2 parse-fail-dup-attrs-1
  parse-fail-dup-attrs-2 parse-fail-dup-attrs-3 parse-fail-dup-attrs-4 parse-fail-dup-attrs-7 parse-fail-eof-pos
  parse-fail-mixed-nested-attrs1 parse-fail-mixed-nested-attrs2 parse-fail-undef-var-2 parse-fail-unexpected-and
  parse-fail-unexpected-assert parse-fail-unexpected-concat parse-fail-unexpected-eq parse-fail-unexpected-float
  parse-fail-unexpected-geq parse-fail-unexpected-hpath parse-fail-unexpected-if parse-fail-unexpected-impl
  parse-fail-unexpected-in parse-fail-unexpected-ind-string parse-fail-unexpected-inherit parse-fail-unexpected-int
  parse-fail-unexpected-leq parse-fail-unexpected-let parse-fail-unexpected-neq parse-fail-unexpected-or
  parse-fail-unexpected-path parse-fail-unexpected-rec parse-fail-unexpected-spath parse-fail-unexpected-then
  parse-fail-unexpected-update parse-fail-unexpected-uri parse-fail-unexpected-with parse-fail-utf8

- **stderr**, iets, 6: eval-okay-abs-path-warn eval-okay-deprecate-cursed-or eval-okay-home-path-warn
  eval-okay-short-path-literal-warn eval-okay-short-path-variation eval-okay-url-literal-warn

- **stderr**, cli, 4:
  - `nix --eval --lint-absolute-path-literals warn -E /a/b`
  - `nix --eval --lint-short-path-literals warn -E a/b`
  - `nix --eval --lint-url-literals warn -E http://foo.bar`
  - `nix --eval --warn-short-path-literals -E a/b`

- **stderr**, nix, 6: eval-okay-abs-path-warn eval-okay-deprecate-cursed-or eval-okay-home-path-warn
  eval-okay-short-path-literal-warn eval-okay-short-path-variation eval-okay-url-literal-warn

- **place**, iets, 10: parse-fail-dup-formals parse-fail-eof-in-string parse-fail-float-overflow
  parse-fail-float-subnormal parse-fail-float-underflow parse-fail-patterns-1 parse-fail-regression-20060610
  parse-fail-undef-var parse-fail-unexpected-ellipsis parse-fail-unexpected-else

- **place**, nix, 8: parse-fail-dup-formals parse-fail-eof-in-string parse-fail-home-path-trailing-slash
  parse-fail-patterns-1 parse-fail-regression-20060610 parse-fail-undef-var parse-fail-unexpected-ellipsis
  parse-fail-unexpected-else

## Team C: 40

- **exit**, iets, 4: eval-okay-curpos eval-okay-getattrpos eval-okay-getattrpos-functionargs
  eval-okay-getattrpos-mapattrs

- **exit**, nix, 3: eval-okay-curpos eval-okay-getattrpos eval-okay-getattrpos-functionargs

- **value**, iets, 2: eval-okay-compare-operand-order eval-okay-inherit-attr-pos

- **value**, cli, 12:
  - `nix --eval -E 'let l = [ l ]; in l'`
  - `nix --eval -E 'let x = { y = x; }; in x'`
  - `nix --eval -E 'let x = { y = { z = x; }; }; in builtins.seq x.y x'`
  - `nix --eval --strict -E 'let l = [ l ]; in [ l l ]'`
  - `nix --eval --strict -E 'let x = { y = x; }; l = [ l ]; in [ x x l ]'`
  - `nix --eval --xml ./default.nix --arg x 2`
  - `nix --eval --xml -E '{ a = 1 + 1; b = ./x; c = x: x; }'`
  - `nix --eval --xml --strict -E '{ a = 1; b = [ 1 (throw "x") ]; c = 2; }'`
  - `nix --eval --xml --strict -E '{ a = "<\"&\n\t\r>'"'"'é"; b = 1.5; c = null; d = true; e = builtins.add; f = builtins.add 1; h = { }: 1; i = x: 1; }'`
  - `nix --eval --xml --strict -E '{ g = { x, y ? 1, ... }@z: 1; h = z@{ b, a }: 1; i = z: y: 1; j = (a: b: 1) 2; }'`
  - `nix --eval --xml --strict -E 'let d = derivation { name = "x"; system = "y"; builder = "z"; }; in [ d d { type = "derivation"; } { type = "derivation"; drvPath = "a"; outPath = 1; } ]'`
  - `nix --eval --xml --strict -E 'rec { a = b; b = a; }'`

- **value**, nix, 1: eval-okay-inherit-attr-pos

- **bad**, semantics, 8: drv-coerce-fail dyn-dup overrides-dynamic-dup pos-basic pos-curpos pos-dyn-merge trace-lazy
  trace-nested-string

- **message**, iets, 4: eval-fail-bad-string-interpolation-1 eval-fail-bad-string-interpolation-3
  eval-fail-dup-dynamic-attrs eval-fail-eq-slot-lessthan

- **message**, nix, 3: eval-fail-bad-string-interpolation-1 eval-fail-bad-string-interpolation-3
  eval-fail-dup-dynamic-attrs

- **stderr**, cli, 3:
  - `nix --eval -E 'let x = builtins.trace { x = x; } true; in x'`
  - `nix --eval -E 'let x = { y = x; }; in builtins.seq x (builtins.trace x 1)'`
  - `nix --eval -E 'let x = { y = x; z = builtins.trace x true; }; in x.z'`

## Team D: 368

- **exit**, cli, 2:
  - `NIX_CONF_DIR=$PWD/conf nix --eval -E 'let f = n: if n == 0 then 0 else 1 + f (n - 1); in f 200'`
  - `nix --eval --max-call-depth 50 -E 'let f = n: if n == 0 then 0 else 1 + f (n - 1); in f 60'`

- **exit**, nix, 4: eval-fail-tryEval-addErrorContext-abort eval-fail-tryEval-addErrorContext-infinite-recursion
  eval-fail-tryEval-addErrorContext-type-error eval-okay-tryEval-addErrorContext-abort-in-message

- **bad**, semantics, 1: order-assert-eq-trace

- **message**, iets, 18: eval-fail-assert eval-fail-assert-equal-attrs-names eval-fail-assert-equal-attrs-names-2
  eval-fail-assert-equal-derivations eval-fail-assert-equal-derivations-extra eval-fail-assert-equal-floats
  eval-fail-assert-equal-function-direct eval-fail-assert-equal-int-float eval-fail-assert-equal-ints
  eval-fail-assert-equal-list-length eval-fail-assert-equal-paths eval-fail-assert-equal-type
  eval-fail-assert-equal-type-nested eval-fail-assert-nested-bool eval-fail-deepseq-stack-overflow
  eval-fail-derivation-structuredAttrs-stack-overflow eval-fail-functor-loop eval-fail-toJSON-stack-overflow

- **message**, cli, 1:
  - `nix --eval -E 'assert 1 == 2; 1'`

- **message**, nix, 18: eval-fail-addErrorContext-message-throws eval-fail-assert eval-fail-assert-equal-attrs-names
  eval-fail-assert-equal-attrs-names-2 eval-fail-assert-equal-derivations eval-fail-assert-equal-derivations-extra
  eval-fail-assert-equal-floats eval-fail-assert-equal-function-direct eval-fail-assert-equal-int-float
  eval-fail-assert-equal-ints eval-fail-assert-equal-list-length eval-fail-assert-equal-paths
  eval-fail-assert-equal-type eval-fail-assert-equal-type-nested eval-fail-assert-nested-bool
  eval-fail-deepseq-stack-overflow eval-fail-derivation-structuredAttrs-stack-overflow
  eval-fail-toJSON-stack-overflow

- **place**, iets, 64: eval-fail-abort eval-fail-addDrvOutputDependencies-empty-context
  eval-fail-addDrvOutputDependencies-wrong-element-kind eval-fail-addErrorContext-example eval-fail-attr-name-type
  eval-fail-attrset-merge-drops-later-rec eval-fail-bad-string-interpolation-4 eval-fail-blackhole
  eval-fail-call-primop eval-fail-deepseq eval-fail-deepseq-list-attr eval-fail-derivation-name
  eval-fail-duplicate-traces eval-fail-dynamic-attrs-inherit eval-fail-dynamic-attrs-inherit-2
  eval-fail-dynamic-attrs-let eval-fail-dynamic-attrs-let-2 eval-fail-dynamic-attrs-let-3
  eval-fail-elem-derivation-type-throws eval-fail-empty-formals eval-fail-eol-1 eval-fail-eol-2 eval-fail-eol-3
  eval-fail-eq-derivation-type-throws eval-fail-foldlStrict-strict-op-application
  eval-fail-genericClosure-deeply-nested-element eval-fail-genericClosure-element-missing-key
  eval-fail-genericClosure-element-not-attrset eval-fail-genericClosure-keys-incompatible-types
  eval-fail-genericClosure-keys-uncomparable eval-fail-genericClosure-missing-operator
  eval-fail-genericClosure-missing-startSet eval-fail-genericClosure-not-attrset
  eval-fail-genericClosure-operator-not-function eval-fail-genericClosure-operator-not-list
  eval-fail-genericClosure-startSet-not-list eval-fail-infinite-recursion-lambda eval-fail-list
  eval-fail-memoised-error-trace-not-mutated eval-fail-missing-arg eval-fail-missing-arg-import
  eval-fail-mutual-recursion eval-fail-nested-list-items eval-fail-not-throws eval-fail-overflowing-add
  eval-fail-overflowing-div eval-fail-overflowing-mul eval-fail-overflowing-sub eval-fail-path-slash
  eval-fail-readDir-nonexistent-1 eval-fail-readDir-nonexistent-2 eval-fail-recursion eval-fail-remove
  eval-fail-scope-5 eval-fail-seq eval-fail-set eval-fail-set-override eval-fail-sort-comparator-throws
  eval-fail-substring eval-fail-toJSON eval-fail-to-path eval-fail-undeclared-arg eval-fail-undeclared-arg-import
  eval-fail-using-set-as-attr-name

- **place**, cli, 38:
  - `echo 'throw "x"' | nix --eval --show-trace -`
  - `nix --eval -E 1 'throw "x"' 3`
  - `nix --eval -E '1 + "x"'`
  - `nix --eval -E 'a'`
  - `nix --eval -E '{ a = 1; }.b'`
  - `nix --eval -E '{ a.b = 1; abc = 1; abcd = 2; xbd = 3; }' -A abd`
  - `nix --eval -E '{ a.b = 1; abc = [ 5 6 ]; }' -A abd`
  - `nix --eval -E '{ a.b = 1; c = [ 5 6 ]; }' -A a.x`
  - `nix --eval -E 'abort "x"'`
  - `nix --eval -E '{ a = throw "x"; }' -A a`
  - `nix --eval -E '{ a = throw "x"; }' -A a.b`
  - `nix --eval -E '{ a = { x }: { b = x; }; }' -A a.b`
  - `nix --eval -E 'builtins.addErrorContext "ctx" (throw "x")'`
  - `nix --eval -E 'builtins.currentSystem' --pure-eval`
  - `nix --eval -E 'let a = a; in a'`
  - `nix --eval -E 'let f = x: x.a; in f { }'`
  - `nix --eval -E 'throw "x\ny"'`
  - `nix --eval -E '"x" + { }'`
  - `nix --eval -E '{ x = 1; }' -Ax`
  - `nix --eval -E '[ { } (x: x) "1234" ] + 1'`
  - `nix --eval -E '{ x }: x' --argstr y 2`
  - `nix --eval --json -E '{ a = 1 + 1; }'`
  - `nix --eval --json -E '{ a = [ 1 (1 + 1) ]; }'`
  - `nix --eval --json -E '{ a = 1; b = [ 1.5 null true "x\n\"é" ]; }'`
  - `nix --eval --json -E '{ a = 1; b = [ 1 (x: x) ]; }'`
  - `nix --eval --json -E '{ a = [ ]; b = { }; }'`
  - `nix --eval --json -E 'let a = { outPath = { b = 1 + 1; }; }; in builtins.seq a.outPath { inherit a; }'`
  - `nix --eval --json -E 'let y = throw "a"; r = builtins.tryEval y; in builtins.seq r { inherit y; }'`
  - `nix --eval --json -E '{ outPath = { a = 1 + 1; }; }'`
  - `nix --eval --raw -E 1`
  - `nix --eval --raw -E '[ "a" ]'`
  - `nix --eval --raw -E '{ a = 1; }'`
  - `nix --eval --raw -E 'throw "x"'`
  - `nix --eval --show-trace -E 'builtins.addErrorContext "ctx" (throw "x")'`
  - `nix --eval --show-trace -E 'let f = x: throw "x"; in f 1'`
  - `nix --eval --strict -E '[ 1 (abort "x") ]'`
  - `nix --eval --strict -E '{ a = 1; b = throw "x"; }'`
  - `NIX_PATH=a=dir nix --eval --pure-eval -E '<a>'`

- **place**, nix, 222: eval-fail-abort eval-fail-add-1 eval-fail-add-2
  eval-fail-addDrvOutputDependencies-empty-context eval-fail-addDrvOutputDependencies-wrong-element-kind
  eval-fail-addErrorContext-example eval-fail-all-1 eval-fail-all-2 eval-fail-all-3 eval-fail-any-1 eval-fail-any-2
  eval-fail-any-3 eval-fail-attrNames-1 eval-fail-attr-name-type eval-fail-attrset-merge-drops-later-rec
  eval-fail-attrValues-1 eval-fail-bad-string-interpolation-4 eval-fail-baseNameOf-1 eval-fail-bitAnd-1
  eval-fail-bitAnd-2 eval-fail-bitOr-1 eval-fail-bitOr-2 eval-fail-bitXor-1 eval-fail-bitXor-2 eval-fail-blackhole
  eval-fail-call-primop eval-fail-catAttrs-1 eval-fail-catAttrs-2 eval-fail-catAttrs-3 eval-fail-catAttrs-4
  eval-fail-ceil-1 eval-fail-compareVersions-1 eval-fail-compareVersions-2 eval-fail-concatLists-1
  eval-fail-concatLists-2 eval-fail-concatLists-3 eval-fail-concatMap-1 eval-fail-concatMap-2 eval-fail-concatMap-3
  eval-fail-concatMap-4 eval-fail-concatStringsSep-1 eval-fail-concatStringsSep-2 eval-fail-concatStringsSep-3
  eval-fail-deepseq eval-fail-deepseq-list-attr eval-fail-derivation-name eval-fail-derivation-stack-trace
  eval-fail-derivationStrict-1 eval-fail-derivationStrict-12 eval-fail-derivationStrict-13
  eval-fail-derivationStrict-19 eval-fail-derivationStrict-2 eval-fail-derivationStrict-20
  eval-fail-derivationStrict-21 eval-fail-derivationStrict-22 eval-fail-derivationStrict-3
  eval-fail-derivationStrict-5 eval-fail-derivationStrict-6 eval-fail-derivationStrict-9 eval-fail-div-1
  eval-fail-div-2 eval-fail-div-3 eval-fail-duplicate-traces eval-fail-dynamic-attrs-inherit
  eval-fail-dynamic-attrs-inherit-2 eval-fail-dynamic-attrs-let eval-fail-dynamic-attrs-let-2
  eval-fail-dynamic-attrs-let-3 eval-fail-elem-1 eval-fail-elemAt-1 eval-fail-elemAt-2 eval-fail-elemAt-3
  eval-fail-empty-formals eval-fail-eol-1 eval-fail-eol-2 eval-fail-eol-3 eval-fail-filter-1 eval-fail-filter-2
  eval-fail-filter-3 eval-fail-filterSource-1 eval-fail-filterSource-2 eval-fail-filterSource-3 eval-fail-floor-1
  eval-fail-foldlPrime-1 eval-fail-foldlPrime-2 eval-fail-foldlPrime-3 eval-fail-foldlPrime-4
  eval-fail-foldlStrict-strict-op-application eval-fail-functionArgs-1 eval-fail-genericClosure-deeply-nested-element
  eval-fail-genericClosure-element-missing-key eval-fail-genericClosure-element-not-attrset
  eval-fail-genericClosure-keys-incompatible-types eval-fail-genericClosure-keys-uncomparable
  eval-fail-genericClosure-missing-operator eval-fail-genericClosure-missing-startSet
  eval-fail-genericClosure-not-attrset eval-fail-genericClosure-operator-not-function
  eval-fail-genericClosure-operator-not-list eval-fail-genericClosure-startSet-not-list ...

## Team E: 46

- **crash**, iets, 1: eval-fail-regex-backtracking

- **exit**, iets, 11: eval-fail-fromJSON-keyWithNullByte eval-fail-fromJSON-overflowing
  eval-fail-fromJSON-valueWithNullByte eval-fail-fromTOML-keyWithNullByte eval-fail-fromTOML-overflow
  eval-fail-fromTOML-underflow eval-fail-fromTOML-valueWithNullByte eval-fail-toJSON-non-utf-8 eval-okay-fromTOML
  eval-okay-toxml eval-okay-toxml2

- **exit**, cli, 2:
  - `NIX_ABORT_ON_WARN=1 nix --eval -E 'builtins.warn "x" 1'`
  - `nix --eval -E 'builtins.warn "x" 1' --abort-on-warn`

- **exit**, nix, 12: eval-fail-fromJSON-keyWithNullByte eval-fail-fromJSON-overflowing
  eval-fail-fromJSON-valueWithNullByte eval-fail-fromTOML-keyWithNullByte eval-fail-fromTOML-overflow
  eval-fail-fromTOML-underflow eval-fail-fromTOML-valueWithNullByte eval-fail-toJSON-non-utf-8 eval-okay-fromTOML
  eval-okay-fromTOML-timestamps eval-okay-toxml eval-okay-toxml2

- **value**, nix, 1: eval-okay-xml

- **bad**, semantics, 7: float-json-in-big float-print misc-json-in-nul misc-toml misc-toml-date misc-xml
  str-bytes-bad

- **message**, iets, 2: eval-fail-fromTOML-timestamps eval-okay-fromTOML-datetime-field

- **message**, cli, 1:
  - `nix --eval --json -E '{ __toString = s: { a = 1 + 1; }; }'`

- **message**, nix, 2: eval-fail-fromTOML-timestamps eval-fail-toJSON-toString-returns-attrs

- **stderr**, nix, 2: eval-okay-warn-indentation eval-okay-warn-indentation2

- **place**, cli, 5:
  - `nix --eval --json -E 'let y = builtins.add 1; in builtins.seq y { inherit y; }'`
  - `nix --eval --json -E '{ __toString = 1; }'`
  - `nix --eval --json --strict`
  - `nix --eval --json --strict -E '{ a = 1; b = [ 1 (throw "x") ]; }'`
  - `nix --eval --json --strict -E '{ a = 1; b = [ 1 (x: x) ]; }'`

## Team F: 151

- **exit**, iets, 22: eval-fail-bad-string-interpolation-2 eval-fail-hashfile-missing eval-fail-json-attr-not-json
  eval-fail-nonexist-path eval-okay-context eval-okay-context-introspection eval-okay-convertHash
  eval-okay-flake-ref-round-trip eval-okay-flake-ref-to-string eval-okay-flake-ref-to-string-schemes
  eval-okay-import-follows-symlink eval-okay-parse-flake-ref eval-okay-parse-flake-ref-git
  eval-okay-parse-flake-ref-github eval-okay-parse-flake-ref-indirect eval-okay-parse-flake-ref-path
  eval-okay-parse-flake-ref-sourcehut eval-okay-parse-flake-ref-tarball eval-okay-readfile-context
  eval-okay-search-path eval-okay-search-path-prefix-slash eval-okay-virtual-mem

- **exit**, cli, 9:
  - `nix --eval '<a/default.nix>' -I a=dir`
  - `nix --eval '<a>' -I a=dir`
  - `nix --eval -E 'builtins.readDir (dirOf <nix/fetchurl.nix>)'`
  - `nix --eval -E 'builtins.stringLength (builtins.readFile <nix/fetchurl.nix>)'`
  - `nix --eval --json --strict -E ./absent`
  - `nix --eval --raw -E ./absent`
  - `nix --find-file a a/default.nix -I a=dir`
  - `nix --find-file dir -I .`
  - `NIX_PATH=a=dir nix --eval -E '<a>'`

- **exit**, nix, 15: eval-fail-bad-string-interpolation-2 eval-fail-derivationStrict-14 eval-fail-derivationStrict-15
  eval-fail-derivationStrict-4 eval-fail-derivationStrict-7 eval-fail-derivationStrict-8 eval-fail-filterSource-4
  eval-fail-filterSource-5 eval-fail-hashfile-missing eval-fail-nonexist-path eval-okay-context eval-okay-convertHash
  eval-okay-flake-ref-to-string eval-okay-parse-flake-ref eval-okay-search-path

- **exit**, workloads, 1: synthetic/derivations

- **value**, iets, 11: eval-fail-derivation-system-escape eval-okay-derivation-legacy eval-okay-groupBy
  eval-okay-hash-blake3 eval-okay-hashfile eval-okay-hashfile-stat-size eval-okay-hashstring
  eval-okay-json-attr-verbatim eval-okay-nan-to-string eval-okay-path eval-okay-zipAttrsWith

- **value**, cli, 10:
  - `nix --eval -E '"${<nix/fetchurl.nix>}"'`
  - `nix --eval -E 'map builtins.pathExists [ <nix/fetchurl.nix> <nix/x> ]' --strict`
  - `nix --eval -E '<nix/../a>'`
  - `nix --eval -E '<nix/fetchurl.nix> + "/x"'`
  - `nix --eval -E 'toString <nix/fetchurl.nix>'`
  - `nix --eval --json -E 'derivation { name = "x"; system = "y"; builder = "z"; }'`
  - `nix --eval --json --strict -E '[ "${./text}" ./dir ./link ]'`
  - `nix --eval --json --strict -E ./text`
  - `nix --eval --raw -E ./text`
  - `nix --eval --strict -E 'derivation { name = "x"; system = "y"; builder = "z"; }'`

- **value**, nix, 8: eval-okay-derivation-legacy eval-okay-groupBy eval-okay-hashfile eval-okay-hashstring
  eval-okay-path eval-okay-toJSON-peel eval-okay-toString-peel eval-okay-zipAttrsWith

- **value**, workloads, 6: nixos-minimal nixos-plasma nixos-server nixpkgs-hello synthetic/fixed-derivations
  synthetic/producer-inputs

- **bad**, semantics, 36: ctx-builtins ctx-drv drv-basic drv-ca drv-coerce drv-deep-context drv-fixed drv-fixed-empty
  drv-fixed-multi drv-fixed-null drv-fixed-same-modulo drv-fixed-structured drv-ignorenulls drv-inputs-order drv-json
  drv-json-bad drv-missing drv-name-drv drv-order drv-outputs drv-outputs-dup drv-outputs-string drv-placeholder
  drv-structured drv-structured-null drv-structured-warn drv-tofile drv-tofile-drv misc-hash order-other-builtins
  path-import-tofile path-order path-readdir path-readfile-context path-store str-plus-path-right

- **message**, iets, 18: eval-fail-addDrvOutputDependencies-multi-elem-context eval-fail-fetchTree-negative
  eval-fail-fetchTree-relative-path eval-fail-fetchurl-baseName eval-fail-fetchurl-baseName-attrs
  eval-fail-fetchurl-baseName-attrs-name eval-fail-flake-ref-to-string-negative-integer eval-fail-getflake-fragment
  eval-fail-getflake-relative eval-fail-parse-flake-ref-fragment eval-fail-parse-flake-ref-github-unknown-param
  eval-fail-parse-flake-ref-gitlab-unknown-param eval-fail-parse-flake-ref-relative
  eval-fail-parse-flake-ref-sourcehut-unknown-param eval-fail-readDir-not-a-directory-1
  eval-fail-readDir-not-a-directory-2 eval-okay-getflake eval-okay-virtual-copy

- **message**, cli, 1:
  - `nix --eval -E 'import <nix/foo>'`

- **message**, nix, 14: eval-fail-addDrvOutputDependencies-multi-elem-context eval-fail-derivationStrict-10
  eval-fail-derivationStrict-11 eval-fail-derivationStrict-16 eval-fail-derivationStrict-17
  eval-fail-fetchTree-negative eval-fail-fetchTree-relative-path eval-fail-fetchurl-baseName
  eval-fail-fetchurl-baseName-attrs eval-fail-fetchurl-baseName-attrs-name
  eval-fail-flake-ref-to-string-negative-integer eval-fail-hashString-2 eval-fail-readDir-not-a-directory-1
  eval-fail-readDir-not-a-directory-2

## Speed

`bench.sh`, 6 rounds, against the baseline binary. The machine had load, so there are no cycles and no times.
The results of the two programs differ: this version has stand-ins for SHA-256 and for copies to the store. The final numbers
will be higher. Measure again after the merge.

| Workload | Instructions, old | new | new / old | Peak RSS, old | new |
|---|---|---|---|---|---|
| nixpkgs-hello | 462 M | 306 M | 0.663 | 93 MB | 33 MB |
| nixos-minimal | 6,145 M | 3,297 M | 0.537 | 572 MB | 251 MB |
| nixos-server | 7,565 M | 4,241 M | 0.561 | 600 MB | 315 MB |
| nixos-plasma | 10,918 M | 6,250 M | 0.572 | 789 MB | 445 MB |

The first version needed fewer instructions: 0.5 % (hello) and 0.8 % (server). In the profile, the compiler inlines other
functions now, such as `remove_attrs`. That is the probable cause, but we did not prove it.
