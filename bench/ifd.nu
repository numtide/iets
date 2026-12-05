#!/usr/bin/env nu
# Usage: bench/ifd.nu [workload...]   (default: every one in bench/workloads/ifd)
# Times import-from-derivation workloads on the local daemon, for
# nix-instantiate and for iets at 1 and 4 workers. Every run is cold: a nonce
# goes into each derivation. JOBS is max-jobs for both (default 8), RUNS the
# runs per cell (default 3), IETS the binary (default ./target/release/iets).

use ../scripts/lib.nu [require-real-nix]

const sizes = {
  wide: [--argstr n '200' --argstr sleep '0.5']
  deps: [--argstr n '200' --argstr sleep '0.5']
  tree: [--argstr n '40' --argstr sleep '0.2']
  seq: [--argstr n '30' --argstr sleep '0.2']
  chain: [--argstr n 30 --argstr sleep '0']
}

def tool [name: string]: nothing -> string {
  ^nix build --no-link --print-out-paths $"nixpkgs#($name)^out" | lines | last
}

def median []: list<duration> -> duration {
  let s = ($in | sort)
  let n = ($s | length)
  (($s | get (($n - 1) // 2)) + ($s | get ($n // 2))) / 2
}

def main [...workloads: string] {
  cd ($env.FILE_PWD | path join "..")
  require-real-nix nix-instantiate
  let iets = ($env.IETS? | default "./target/release/iets")
  let jobs = ($env.JOBS? | default "8")
  let runs = ($env.RUNS? | default "3" | into int)
  let common = [--argstr bash (tool bash) --argstr coreutils (tool coreutils) --option max-jobs $jobs]
  let ws = if ($workloads | is-empty) { $sizes | columns } else { $workloads }
  $ws | each {|w|
    let f = $"bench/workloads/ifd/($w).nix"
    let args = ($common | append ($sizes | get $w))
    let time = {|cmd: list|
      1..$runs | each {|_|
        let all = ($cmd | append $args | append [--argstr nonce (random uuid) $f])
        timeit {
          let r = (run-external ...$all | complete)
          if $r.exit_code != 0 {
            print -e $r.stderr
            error make {msg: $"($cmd | first) failed on ($w)"}
          }
        }
      } | median | ($in | into int) / 1e9 | math round --precision 2
    }
    {
      workload: $w
      nix: (do $time [nix-instantiate --eval --read-write-mode --strict --json])
      "iets w1": (do $time [$iets eval --builder daemon --impure --strict --json --no-cache --workers 1])
      "iets w4": (do $time [$iets eval --builder daemon --impure --strict --json --no-cache --workers 4])
    }
  }
}
