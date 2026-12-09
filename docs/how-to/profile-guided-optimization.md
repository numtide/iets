# Profile-guided optimization experiments

Build the matched baseline, profile-guided (PGO), and BOLT-rewritten executables
on x86-64 Linux. All three retain symbols and relocations and use the release
profile. AArch64 Linux also provides the baseline and PGO. The locked BOLT
cannot rewrite the Cortex-A53 erratum veneers in the generic AArch64 executable.

```sh
nix build .#experiments.x86_64-linux.baseline -o result-baseline
nix build .#experiments.x86_64-linux.pgo -o result-pgo
nix build .#experiments.x86_64-linux.pgoBolt -o result-pgo-bolt
```

Each profiling stage runs nine commands against the locked Nixpkgs and merges
their raw counts without extra weighting.

| Workload | Workers | Evaluator cache |
|---|---:|---|
| NixOS server | 1 and 4 | Disabled |
| NixOS server, three successive runs | 1 | Fill, hit, then warm IR with tracing disabled |
| Calls, strings, attributes, derivations | 1 | Disabled |

Each stage uses a private cache and compares all nine outputs with the ordinary
package. The finished PGO and BOLT executables also evaluate the attributes
workload during the build. Raw profile filenames include process IDs, and
parallel execution can change the counts. Use the merged profile to inspect
coverage and `result-pgo-bolt/bolt.log` to inspect rewrite warnings.

```sh
nix build .#experiments.x86_64-linux.profile -o result-profile
nix shell .#experiments.x86_64-linux.tools --command \
  llvm-profdata show --topn=20 result-profile/merged.profdata
```

For a held-out run of the whole Nixpkgs jobset at eight workers, compare the
matched baseline with PGO. Repeat with PGO and PGO+BOLT to measure the rewrite.
Use the same CPU set for each run and check output parity.

```sh
nix run .#bench-ab -- "$PWD/result-baseline/bin/iets" "$PWD/result-pgo/bin/iets" \
  --full --only nixpkgs/outpaths-w8 --rounds 10 --max-rounds 10 --json pgo-outpaths.json
```
