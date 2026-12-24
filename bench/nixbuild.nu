#!/usr/bin/env nu
# Usage: bench/nixbuild.nu
# nix build --store ssh-ng:// against iets build --builder ssh-ng:// on
# STORE (default eu.nixbuild.net, billed per CPU-second). One hyperfine JSON
# per case, in the shape bench/chart.nu reads:
#   dispatch          small.nix, a new marker each run
#   cachehit          small.nix, a marker built before
#   closure           closure.nix (python3's drv closure, 16 MiB output)
#   *-fetch           into the local store: nix copy --from / iets -o
#   *-fetchto         iets --fetch-to DIR only; nix has no equivalent
# nixbuild-phases.json: PHASE_RUNS (default 3) runs per case and client.
# nix's eval ends at its first copy, so it includes the ssh connect; compare
# totals across clients. RUNS (default 10); nixbuild-env.txt has the load
# and account usage before and after.
use ../scripts/lib.nu [require-real-nix]

def usage [host: string]: nothing -> string {
  let r = ("usage\nexit\n" | ^ssh -T $host | complete)
  let found = ([$r.stdout $r.stderr] | str join "\n" | lines | where $it =~ 'Free build time left|Build count|CPU time' | uniq)
  if ($found | is-empty) { $"unknown, ssh exit ($r.exit_code)" } else { $found | str join "; " }
}

def ver [cmd: string]: nothing -> string {
  try { ^$cmd --version | lines | first } catch { "not found" }
}

# every stderr and stdout line with its arrival time, then EXIT
def stamped [cmd: string]: nothing -> table {
  let sh = "set -o pipefail; t0=$EPOCHREALTIME; { " + $cmd + "; } 2>&1 | while IFS= read -r l; do printf '%s\\t%s\\n' \"$EPOCHREALTIME\" \"$l\"; done; rc=$?; printf '%s\\tEXIT\\n' \"$EPOCHREALTIME\"; printf '%s\\tSTART\\n' \"$t0\"; exit $rc"
  let out = (^bash -c $sh)
  $out | lines | parse "{t}\t{l}" | update t { into float }
}

def nix-phases [rows: table, fetch_s: float]: nothing -> record {
  let t0 = ($rows | where l == START | first | get t)
  let end = ($rows | where l == EXIT | first | get t)
  let recs: table<action: string, t: float> = ($rows | where l starts-with "@nix " | each {|r| ($r.l | str substring 5.. | from json) | insert t $r.t })
  let copy = ($recs | where action == start and type? == 103 | get -o 0.t)
  let builds = ($recs | where action == start and type? == 105)
  let b0 = ($builds | get -o 0.t | default $end)
  let bids = ($builds | get id)
  let stops = ($recs | where action == stop and id in $bids | get t)
  let b1 = if ($stops | is-empty) { $b0 } else { $stops | math max }
  let e = ($copy | default $b0)
  { eval: ($e - $t0), upload: ($b0 - $e), build: ($b1 - $b0), fetch: (($end - $b1) + $fetch_s), total: ($end - $t0 + $fetch_s) }
}

def iets-phases [rows: table]: nothing -> record {
  let t0 = ($rows | where l == START | first | get t)
  let end = ($rows | where l == EXIT | first | get t)
  let ph = ($rows | get l | parse -r '^(?<k>eval|plan|connect|query|resolve|substitute|add|build|outputs|fetch|link): .*?(?<s>[0-9.]+)s$' | update s { into float } | reduce -f {} {|it, acc| $acc | upsert $it.k (($acc | get -o $it.k | default 0.0) + $it.s) })
  let g = {|k| $ph | get -o $k | default 0.0 }
  { eval: (do $g eval), upload: ((do $g plan) + (do $g connect) + (do $g query) + (do $g resolve) + (do $g substitute) + (do $g add)), build: (do $g build), fetch: ((do $g outputs) + (do $g fetch) + (do $g link)), total: ($end - $t0) }
}

def main [] {
  require-real-nix nix
  cd ($env.FILE_PWD | path join "..")
  let np = ($env.NIXPKGS? | default "/nix/store/ah3pxz4xa52hd6vhbx17vcsci0b8bmbr-source")
  let iets = ($env.IETS? | default "./target/release/iets" | path expand)
  let store = ($env.STORE? | default "ssh-ng://eu.nixbuild.net")
  let host = ($store | str replace -r '^ssh-ng://' '' | str replace -r '\?.*$' '')
  let runs = ($env.RUNS? | default "10")
  let wd = $"($env.PWD)/bench/nixbuild"
  mkdir bench/results
  let before = (usage $host)
  let load0 = (open --raw /proc/loadavg | str trim)

  let nixb = $"nix build --eval-store auto --store ($store) --no-link --print-out-paths --impure -I nixpkgs=($np)"
  let ietsb = $"($iets) build --builder ($store) --no-cache --workers 4 --impure -I nixpkgs=($np)"
  let m = "--argstr marker \"$(date +%s%N)-$$\""
  # fetch: none, store (into the local store) or dir (--fetch-to, iets only)
  let iets_out = {|fetch, d|
    match $fetch { store => $"-o ($d)/result", dir => $"--fetch-to ($d)/out", _ => "" }
  }
  let cmds = {|f, marker, fetch|
    let nix = if $fetch == store {
      $"p=$\(($nixb) -f ($wd)/($f) ($marker)) && nix copy --no-check-sigs --from ($store) $p"
    } else { $"($nixb) -f ($wd)/($f) ($marker)" }
    let ie = if $fetch == none { $"($ietsb) ($wd)/($f) ($marker)" } else {
      $"d=$\(mktemp -d) && ($ietsb) (do $iets_out $fetch '$d') ($wd)/($f) ($marker); s=$?; rm -rf $d; exit $s"
    }
    if $fetch == dir { [-n "iets w4" $ie] } else { [-n nix $nix -n "iets w4" $ie] }
  }
  let shared = "--argstr marker shared"
  ^bash -c $"($nixb) -f ($wd)/small.nix ($shared)"
  let cases = [
    [name file marker fetch];
    [nixbuild-dispatch small.nix $m none]
    [nixbuild-dispatch-fetch small.nix $m store]
    [nixbuild-dispatch-fetchto small.nix $m dir]
    [nixbuild-cachehit small.nix $shared none]
    [nixbuild-closure closure.nix $m none]
    [nixbuild-closure-fetch closure.nix $m store]
    [nixbuild-closure-fetchto closure.nix $m dir]
  ]
  for c in $cases {
    let out = $"bench/results/($c.name)"
    (^hyperfine --shell=bash --warmup 1 --runs $runs
      --export-markdown $"($out).md" --export-json $"($out).json"
      ...(do $cmds $c.file $c.marker $c.fetch))
  }

  let pr = ($env.PHASE_RUNS? | default "3" | into int)
  let phases = ($cases | each {|c|
    1..$pr | each {|i|
      let marker = $c.marker
      let nix = if $c.fetch == dir { [] } else {
        let n = (stamped $"($nixb) --log-format internal-json -f ($wd)/($c.file) ($marker)")
        let fetch_s = if $c.fetch == store {
          let p = ($n | where l starts-with "/nix/store/" | last | get l)
          let t = (date now)
          ^nix copy --no-check-sigs --from $store $p
          ((date now) - $t | into int) / 1e9
        } else { 0.0 }
        [({ case: $c.name, client: nix, run: $i } | merge (nix-phases $n $fetch_s))]
      }
      let d = (mktemp -d)
      let ie = (try {
        stamped $"($ietsb) --timings (do $iets_out $c.fetch $d) ($wd)/($c.file) ($marker)"
      } finally { rm -rf $d })
      $nix | append ({ case: $c.name, client: "iets w4", run: $i } | merge (iets-phases $ie))
    } | flatten
  } | flatten)
  $phases | save -f bench/results/nixbuild-phases.json

  let after = (usage $host)
  [
    $"date: (date now | date to-timezone UTC | format date '%Y-%m-%dT%H:%M:%SZ')"
    $"host: (sys host | get hostname), (sys cpu | length) cores, (sys cpu | first | get brand), kernel (sys host | get kernel_version)"
    $"builder: ($store)"
    $"nix: (ver nix)"
    $"iets: ($env.IETS_COMMIT? | default 'commit unknown'), sha256 (open --raw $iets | hash sha256 | str substring 0..15)"
    $"nixpkgs: (open --raw ([$np .git-revision] | path join) | str trim)"
    $"hyperfine: (ver hyperfine), ($runs) runs, ($pr) phase runs"
    $"load before: ($load0)"
    $"load after: (open --raw /proc/loadavg | str trim)"
    $"account before: ($before)"
    $"account after: ($after)"
  ] | str join "\n" | save -f bench/results/nixbuild-env.txt
  print (open bench/results/nixbuild-env.txt)
}
