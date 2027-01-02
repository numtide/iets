# Fuzz targets

Each fuzz target gives one input to iets and to Nix 2.36.0 and reports where
the answers differ. `docs/how-to/fuzz.md` shows how to run them.

| Target | The input | Compared |
|:---|:---|:---|
| `parse` | Nix source | accept or refuse, the position of a refusal, the syntax tree |
| `eval` | a generated expression | the value as `nix-instantiate --eval --strict` prints it |
| `drv-eval` | generated `derivation` calls | the drvPath and outPaths of each |
| `drv-read` | a `.drv` file | accept or refuse, the file written again, the drvPath |
| `drv-gen` | a generated `.drv` file | as `drv-read` |
| `nar-read` | a NAR | accept or refuse, the bytes read, the unpacked tree |
| `nar-gen` | a generated NAR | as `nar-read` |
| `nar-tree` | a generated file tree | its NAR, then as `nar-read` |
| `wire` | the generated replies of a Nix daemon | the answer of the daemon client |

Some generated inputs are invalid on purpose, to check that both sides refuse
them.

## Kinds of difference

Every target reports these:

| Kind | Meaning |
|:---|:---|
| `nix-only` | Nix accepts the input, iets refuses it |
| `iets-only` | iets accepts the input, Nix refuses it |
| `iets-panic` | iets panicked |
| `nix-crash` | Nix crashed on the input, or its oracle did not start |

For `eval` and `drv-eval`, "refuses" means that the evaluation fails.

## parse

| Kind | Meaning |
|:---|:---|
| `position` | both refuse the input, at different places |
| `tree` | both parse it, to different trees. `at` is the path to the first part that differs, such as `attrs[3]/bind[2]/call[1]/` |

Not compared: the text of an error, warnings, lints, doc comments, and
undefined variables, which iets finds after parsing.

## eval

The expressions use numbers, strings, lists, sets, functions, `let`, `with`,
`assert`, `tryEval` and the builtins that need no files or network. Both
sides evaluate in pure mode.

| Kind | Meaning |
|:---|:---|
| `value` | both give a value, and the values differ |
| `eq-rule` | the answers differ only because of how iets compares with `==` (`docs/reference/divergences.md`, section "Unforced values in lazy positions") |

Not compared: the text of an error.

## drv-eval

An expression has one to three `derivation` calls that can refer to each
other. They cover fixed outputs, several outputs, `__structuredAttrs`,
`__ignoreNulls`, `passAsFile`, `__contentAddressed` and attributes of every
type. The kinds are those of `eval`.

## drv-read, drv-gen

| Kind | Meaning |
|:---|:---|
| `aterm-FIELD` | both read the file and write it differently. FIELD is the first part that differs: `outputs`, `inputs`, `sources`, `system`, `builder`, `args`, `env` or `json` (`__json`). `at` is the first byte that differs |
| `aterm` | both read the file and write it differently, but the fields are equal or cannot be compared |
| `path` | both write the same file, with different drvPaths |

## nar-read, nar-gen, nar-tree

A NAR is shown as its length and its first 64 bytes in hexadecimal.

| Kind | Meaning |
|:---|:---|
| `tree` | both unpack the NAR, to different trees |
| `consumed` | both read the NAR, but stop at different bytes |
| `parse-length` | iets's length check accepts a NAR that Nix refuses, or the reverse |
| `dump` | the NARs of one file tree differ, or only one side can make it |
| `hash` | the hash or size that iets computes does not match the NAR |

## wire

A scripted daemon speaks protocol 1.35 to 1.40 and answers one operation:
`connect`, `path-info`, `valid-paths`, `substitute`, `missing`,
`output-map`, `substitutable`, `build`, `indirect-root`, `nar` or
`add-multiple`. The connection can also drop at any byte.

| Kind | Meaning |
|:---|:---|
| `answer` | both clients accept the reply, with different answers |

Not covered: replies that are known to crash Nix's own client.

## Environment variables

| Variable | Effect |
|:---|:---|
| `IETS_PARSE_ORACLE` | the path of `parse-oracle`, for `parse` |
| `IETS_EVAL_ORACLE` | the path of `eval-oracle`, for `eval` and `drv-eval` |
| `IETS_DRV_ORACLE` | the path of `drv-oracle`, for `drv-read` and `drv-gen` |
| `IETS_NAR_ORACLE` | the path of `nar-oracle`, for the `nar-*` targets |
| `IETS_WIRE_ORACLE` | the path of `wire-oracle`, for `wire` |
| `IETS_EVAL_SOURCE` | `eval` and `drv-eval` write the expression of the last input to this file |
| `IETS_DRV_WRITE` | `drv-gen` writes the `.drv` of the last input to this file |
| `IETS_WIRE_SCRIPT` | `wire` writes the daemon's replies for the last input to this file |
| `IETS_FUZZ_DIVERGENCES` | read the known divergences from this file instead of the built-in list |

A target looks for an oracle on `PATH` when its variable is not set.

## `fuzz-diff`

`fuzz-diff [--json] [--nix-only] TARGET PATH...` runs saved inputs through a
target. A PATH is a file or a directory. With `--nix-only`, only the `*.nix`
files of a directory are read.

| Exit code | Meaning |
|:---|:---|
| 0 | no unexpected difference |
| 1 | at least one difference is unexpected |
| 2 | wrong arguments, or an invalid list of known divergences |

With `--json`, each unexpected difference is one line
`{"file", "kind", "at", "nix", "iets"}`, and the last line is
`{"summary": {"inputs", "same", "expected", "bugs", "seconds"}}`.
`expected` counts the hits of each known divergence.

## `fuzz/divergences.toml`

The differences that are not bugs, in one array of tables per family:
`[[parse]]`, `[[eval]]`, `[[drv-eval]]`, `[[drv]]` for `drv-read` and
`drv-gen`, `[[nar]]` for the `nar-*` targets, and `[[wire]]`.

```toml
[[parse]]
id = "nul-outside-a-string"
doc = "docs/reference/divergences.md#a-nul-byte-outside-a-string"
input = "\u0000"
iets = "unexpected invalid token"
```

| Field | Matches when |
|:---|:---|
| `id` | (required) the name the reports count hits under |
| `doc` | (required) the section that explains the divergence |
| `kind` | the difference has this kind |
| `input` | the input contains this text (for `eval` and `drv-eval`, the generated expression) |
| `nix` | Nix's answer contains this text |
| `iets` | iets's answer contains this text |
| `names_differ` | `true`: the first `'...'` of the two messages differ |
| `float_digits` | `true`: the two sides differ only in how they write numbers that are equal |

An entry matches when every field it gives matches.

## Checks

Each check runs a fixed number of inputs. `fuzz-parse` also parses every
`.nix` file of nixpkgs. `conformance` runs the cases of
[nix-conformance](https://github.com/numtide/nix-conformance), except those
that need `--xml` output. `fuzz/conformance-known` lists the cases iets fails
on purpose.
