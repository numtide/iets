//! Shows that each part of `native` works, and what it costs.

mod files;
mod pool;

use native::{fault, sha256, stack, vm};
use std::hint::black_box;
use std::ptr::without_provenance_mut;
use std::time::Instant;

/// Fills the stack as C code does: without a look at each page before its use.
#[unsafe(naked)]
extern "C" fn fill_stack() {
    #[cfg(target_arch = "x86_64")]
    std::arch::naked_asm!("2:", "sub rsp, 4000", "mov byte ptr [rsp], 1", "jmp 2b");
    #[cfg(target_arch = "aarch64")]
    std::arch::naked_asm!("2:", "sub sp, sp, 4000", "strb wzr, [sp]", "b 2b");
}

const HEAP: usize = 0x6000_0000;
const HEAP_BYTES: usize = 24 << 30;

const USAGE: &str = "usage: nativeprobe hash FILE.. | hash-speed | heap PAGES(huge|small) MIB | map
       | fault heap|stack|big-stack|c-stack|c-big-stack|wild|panic | stack MIB | pool THREADS | files WAY ROOT LIST";

fn main() {
    let words: Vec<String> = std::env::args().skip(1).collect();
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    match words[..] {
        ["hash", ..] => words[1..].iter().for_each(|path| hash_file(path)),
        ["hash-speed"] => hash_speed(),
        ["heap", pages, mib] => heap(pages == "huge", mib.parse().unwrap()),
        ["map"] => {
            vm::reserve(HEAP, HEAP_BYTES, 0).unwrap();
            print!("{}", std::fs::read_to_string("/proc/self/maps").unwrap());
        }
        ["fault", kind] => fail(kind),
        ["stack", mib] => big_stack(mib.parse().unwrap()),
        ["pool", threads] => pool::measure(threads.parse().unwrap()),
        ["files", way, root, list] => files::measure(way, root, list),
        _ => eprintln!("{USAGE}"),
    }
}

fn hash_file(path: &str) {
    let digest = sha256::sha256(&std::fs::read(path).unwrap());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    println!("{hex}  {path}");
}

/// Nanoseconds for one call: the best of 7 rounds, each of about 2 ms or more.
pub fn time(mut call: impl FnMut()) -> f64 {
    let mut count = 1;
    let mut best = f64::MAX;
    let mut round = 0;
    while round < 7 {
        let start = Instant::now();
        for _ in 0..count {
            call();
        }
        let nanos = start.elapsed().as_nanos() as f64;
        if nanos < 2e6 {
            count *= 2;
            continue;
        }
        best = best.min(nanos / count as f64);
        round += 1;
    }
    best
}

fn hash_speed() {
    let all: Vec<u8> = (0..1 << 20).map(|i: u32| (i * 7) as u8).collect();
    println!("SHA instructions: {}", sha256::is_fast());
    println!("{:>8} {:>10} {:>10}  ns for one message, alone and as one of a pair", "bytes", "alone", "pair");
    for size in [0, 55, 200, 1500, 4096, 65536, 1 << 20] {
        let (a, b) = (&all[..size], &all[all.len() - size..]);
        let alone = time(|| _ = black_box(sha256::sha256(black_box(a))));
        let pair = time(|| _ = black_box(sha256::sha256_pair(black_box(a), black_box(b)))) / 2.0;
        println!("{size:8} {alone:10.1} {pair:10.1}  {:5.2} {:5.2} GB/s", size as f64 / alone, size as f64 / pair);
    }
    if sha256::is_fast() {
        sha256::make_portable();
        hash_speed();
    }
}

/// Writes one word in each 64 bytes, as an evaluator that fills its heap does.
fn heap(huge: bool, mib: usize) {
    let start = Instant::now();
    vm::reserve(HEAP, HEAP_BYTES, if huge { 0 } else { vm::SMALL_PAGES }).unwrap();
    let reserved = start.elapsed();
    let start = Instant::now();
    for at in (HEAP..HEAP + (mib << 20)).step_by(64) {
        unsafe { without_provenance_mut::<u64>(at).write(at as u64) };
    }
    println!("reserve {reserved:?}, fill {mib} MiB {:?}", start.elapsed());
    let status = std::fs::read_to_string("/proc/self/smaps").unwrap();
    let region = status.split_once("60000000-").unwrap().1;
    for name in ["Rss:", "AnonHugePages:", "VmFlags:"] {
        println!("{}", region.lines().find(|line| line.starts_with(name)).unwrap());
    }
}

fn fail(kind: &str) {
    fault::catch(3);
    vm::reserve(HEAP, HEAP_BYTES, 0).unwrap();
    let end = HEAP + HEAP_BYTES - 4096;
    unsafe { fault::guard(without_provenance_mut(end), 4096, "error: the heap is full (24 GiB)\n").unwrap() };
    unsafe { without_provenance_mut::<u8>(HEAP).write(1) };
    println!("before the fault");
    match kind {
        "heap" => unsafe { without_provenance_mut::<u8>(end).write(1) },
        "stack" => _ = black_box(depth(1 << 40)),
        "big-stack" => _ = stack::with_stack(1 << 30, || depth(1 << 40)),
        "c-stack" => fill_stack(),
        "c-big-stack" => _ = stack::with_stack(1 << 30, || fill_stack()),
        "wild" => unsafe { without_provenance_mut::<u8>(0x1234).write(1) },
        "panic" => panic!("a panic"),
        _ => eprintln!("{USAGE}"),
    }
    println!("after the fault");
}

/// Calls itself `left` times.
#[inline(never)]
fn depth(left: u64) -> u64 {
    if left == 0 { 0 } else { black_box(depth(black_box(left - 1))) + 1 }
}

/// Goes down until 15/16 of the stack are full, if a level takes 32 bytes.
fn big_stack(mib: usize) {
    let empty = time(|| stack::with_stack(8 << 20, || ()));
    let start = Instant::now();
    let levels = stack::with_stack(mib << 20, move || depth((mib as u64) * (1 << 15) * 15 / 16));
    println!("{levels} levels in {:?}; an empty thread: {empty:.0} ns", start.elapsed());
}
