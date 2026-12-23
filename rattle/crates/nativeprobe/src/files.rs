//! Ways to read many files. LIST has a path below ROOT in each line. The ways that keep the texts do it once, so measure
//! the whole process: its end also has to take the memory back.

use native::files::{self, AFTER, FileReader, HERE};
use native::vm;
use std::fs::File;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::time::Instant;

pub fn measure(way: &str, root: &str, list: &str) {
    let list = std::fs::read_to_string(list).unwrap();
    let names: Vec<&str> = list.lines().collect();
    let paths: Vec<String> = names.iter().map(|name| format!("{root}/{name}")).collect();
    let folder = File::open(root).unwrap();
    let mut reader = FileReader::new();
    let mut buffer = Vec::new();

    let mut best = f64::MAX;
    let mut sum = 0;
    for _ in 0..if way.starts_with("keep") { 1 } else { 30 } {
        let start = Instant::now();
        sum = match way {
            "std" => paths.iter().map(|path| touch(&std::fs::read(path).unwrap())).sum(),
            "std-buffer" => {
                let mut read = |path: &String| {
                    buffer.clear();
                    File::open(path).unwrap().read_to_end(&mut buffer).unwrap();
                    touch(&buffer)
                };
                paths.iter().map(|path| read(path)).sum()
            }
            "c" => paths.iter().map(|path| touch(reader.read(HERE, path.as_bytes()).unwrap())).sum(),
            "c-folder" => {
                let dir = folder.as_raw_fd();
                names.iter().map(|name| touch(reader.read(dir, name.as_bytes()).unwrap())).sum()
            }
            "threads" => with_threads(&paths, 4),
            "map" => paths.iter().map(|path| map(path, unmap)).sum(),
            "keep-map" => paths.iter().map(|path| map(path, |_| ())).sum(),
            "keep-map-cool" => paths.iter().map(|path| map(path, cool)).sum(),
            "keep-read" => keep(&paths),
            _ => panic!("no such way"),
        };
        best = best.min(start.elapsed().as_nanos() as f64);
    }
    let count = paths.len();
    println!("{way:13} {:8.2} ms {:8.0} ns/file, {count} files, sum {sum}", best / 1e6, best / count as f64);
}

/// Reads one byte in each cache line, as little work as a user of the text can do.
fn touch(bytes: &[u8]) -> u64 {
    bytes.iter().step_by(64).map(|byte| u64::from(*byte)).sum()
}

fn map(path: &str, then: fn(&'static [u8])) -> u64 {
    let bytes = unsafe { files::map(HERE, path.as_bytes()) }.unwrap();
    let sum = touch(bytes);
    then(bytes);
    sum
}

fn unmap(bytes: &'static [u8]) {
    unsafe extern "C" {
        fn munmap(at: *const u8, bytes: usize) -> i32;
    }
    assert!(unsafe { munmap(bytes.as_ptr(), bytes.len() + AFTER) } == 0);
}

fn cool(bytes: &'static [u8]) {
    unsafe { vm::discard(bytes.as_ptr(), bytes.len()).unwrap() }
}

/// Reads all texts into one region, each at a multiple of 64.
fn keep(paths: &[String]) -> u64 {
    const ROOM: usize = 1 << 30;
    let region = vm::reserve(0, ROOM + (2 << 20), true).unwrap();
    let region = region.wrapping_add(region.addr().wrapping_neg() % (2 << 20));
    let region = unsafe { std::slice::from_raw_parts_mut(region, ROOM) };
    let (mut at, mut sum) = (0, 0);
    for path in paths {
        let size = files::read_into(HERE, path.as_bytes(), &mut region[at..]).unwrap();
        sum += touch(&region[at..at + size]);
        at += (size + AFTER).next_multiple_of(64);
    }
    sum
}

fn with_threads(paths: &[String], threads: usize) -> u64 {
    std::thread::scope(|scope| {
        let mut running = Vec::new();
        for part in paths.chunks(paths.len().div_ceil(threads)) {
            running.push(scope.spawn(move || {
                let mut reader = FileReader::new();
                part.iter().map(|path| touch(reader.read(HERE, path.as_bytes()).unwrap())).sum::<u64>()
            }));
        }
        running.into_iter().map(|thread| thread.join().unwrap()).sum()
    })
}
