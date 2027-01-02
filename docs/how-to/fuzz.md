# Fuzz iets against Nix

You changed iets and want to know whether it still gives the answers Nix
gives. The fuzzers feed the same generated input to iets and to Nix 2.36.0
and stop when the answers differ:

```sh
nix build .#checks.x86_64-linux.fuzz-eval -L
```

[Fuzz targets](../reference/fuzz.md) lists what each target compares, its
kinds of difference and the file formats. Everything here needs Linux.

## Checks

Pick the check for the part you changed. Most take about a minute once
they're built:

| You changed | Check |
|:---|:---|
| the parser | `fuzz-parse` |
| the evaluator or a builtin | `fuzz-eval` |
| `derivation` or `.drv` files | `fuzz-drv-eval`, `fuzz-drv` |
| NAR reading or writing | `fuzz-nar` |
| the Nix daemon client | `fuzz-wire` |
| any of these | `conformance`, a fixed set of cases with Nix's answers |

A check fails on the first difference that isn't a known divergence, and
prints the input in base64. Save it to a file to replay it:

```sh
echo 'BASE64' | base64 -d > crash
```

Rebuilding a check repeats the same inputs until you change the code. To try
more of them, run a fuzzer yourself.

## Setup

To run a fuzzer or replay an input yourself, build the tools and set
the path of each oracle, the program that gives Nix's answer:

```sh
nix build .#fuzz-oracles -o oracles
nix build .#fuzzers -o fuzzers
nix build .#fuzz-diff -o fuzz-diff
export IETS_PARSE_ORACLE=$PWD/oracles/bin/parse-oracle
export IETS_EVAL_ORACLE=$PWD/oracles/bin/eval-oracle
export IETS_DRV_ORACLE=$PWD/oracles/bin/drv-oracle
export IETS_NAR_ORACLE=$PWD/oracles/bin/nar-oracle
export IETS_WIRE_ORACLE=$PWD/oracles/bin/wire-oracle
```

Without its variable, a target reports every input as a `nix-crash` with
`cannot start ...-oracle`.

## Manual runs

Give a fuzzer a directory for its corpus, the inputs that reached new code.
It runs until it finds a difference, and saves that input as `crash-<sha1>`:

```sh
mkdir -p corpus/eval corpus/parse
fuzzers/bin/fuzz-eval -max_len=4096 corpus/eval
```

For `parse`, start from real Nix files and pass the token dictionary:

```sh
cp tests/lang/*.nix corpus/parse/
fuzzers/bin/fuzz-parse -max_len=4096 -dict=fuzz/parse.dict corpus/parse
```

Add `-max_total_time=600` to stop after ten minutes, and
`-fork=8 -ignore_crashes=1` to use eight cores and keep going after a
difference.

## Replays

`fuzz-diff` runs saved inputs through a target: a crash file, a corpus, or a
tree of `.nix` files. It needs the variables from **Setup**.

```sh
fuzz-diff/bin/fuzz-diff parse crash-0123abcd
fuzz-diff/bin/fuzz-diff --nix-only parse ~/src/nixpkgs
fuzz-diff/bin/fuzz-diff --json eval corpus/eval > triage.jsonl
```

## Differences

A difference shows both answers:

```
parse divergence (position)
  nix:  error at 1:1: syntax error, unexpected end of path, expecting '${'
  iets: error at 1:4: syntax error, unexpected end of path, expecting '${'
```

1. Minimize the input:

   ```sh
   fuzzers/bin/fuzz-parse -minimize_crash=1 -runs=10000 crash-0123abcd
   ```

2. For a target that generates its input, save what it generated. Set the
   variable and replay the crash file:

   ```sh
   IETS_EVAL_SOURCE=expr.nix fuzz-diff/bin/fuzz-diff eval crash-0123abcd
   ```

   `drv-eval` uses the same variable. For `drv-gen` it's `IETS_DRV_WRITE`,
   and for `wire` it's `IETS_WIRE_SCRIPT`.

3. Confirm the difference with Nix itself:
   - an expression: `nix-instantiate --eval --strict expr.nix`
   - a parser input: `nix-instantiate --parse FILE`. Use a file, because with
     `-E` or standard input Nix reports wrong positions after a NUL byte.
   - a NAR: `nix-store --restore DIR < FILE`, then `nix-store --dump DIR`

4. Decide what to do:
   - **iets is wrong.** Fix it and add a test. If the input is Nix source or
     a NAR, also add it to
     [nix-conformance](https://github.com/numtide/nix-conformance), so that
     other Nix implementations can test it.
   - **iets differs on purpose.** Record it as a known divergence.
   - **Nix crashes.** Add the input to `nix-bugs/` in nix-conformance with a
     note.

## Known divergences

Describe the difference in
[Known divergences](../reference/divergences.md), then add an entry to
`fuzz/divergences.toml`
([format](../reference/fuzz.md#fuzzdivergencestoml)). Keep it narrow, because
a broad entry hides bugs. To try it without a rebuild, set
`IETS_FUZZ_DIVERGENCES=fuzz/divergences.toml`.

## Campaigns

A campaign fuzzes one target for an hour on every core of the builder. Run
one after a large change, on a machine with many cores:

```sh
nix build .#fuzz-parse-campaign -o campaign
```

There is also one for `nar`, `wire`, `eval`, `drv` and `drv-eval`. Start with
`campaign/triage.jsonl`, which lists the unexpected differences. The inputs
are in `campaign/artifacts/`, and the grown corpus is in `campaign/corpus/`.

## Property tests

[nix-pbt](https://github.com/yorickvP/nix-pbt) is a separate test suite that
compares evaluators on generated expressions. This runs it with iets and
Nix 2.36.0:

```sh
nix run .#nix-pbt                  # every suite
nix run .#nix-pbt -- arith lists   # some of them
```

The suites for the store, the fetchers and flakes report differences that are
not triaged yet.
