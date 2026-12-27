//! Gives the evaluator a hash of its own source. Compiled code on a disk is for the same source only: see `src/image.rs`.

use std::fs;
use std::path::{Path, PathBuf};

const FOLDERS: [&str; 2] = ["src", "../native/src"];

fn main() {
    let mut files = Vec::new();
    for folder in FOLDERS {
        println!("cargo::rerun-if-changed={folder}");
        add_files(Path::new(folder), &mut files);
    }
    files.sort();
    let mut hash = 0xCBF2_9CE4_8422_2325_CBF2_9CE4_8422_2325_u128;
    for file in files {
        let text = fs::read(&file).expect("a source file");
        let name = file.to_str().expect("a name").as_bytes();
        for &byte in name.iter().chain(&(text.len() as u64).to_le_bytes()).chain(&text) {
            hash = (hash ^ byte as u128).wrapping_mul(0x0000_0000_0100_0000_0000_0000_0000_013B);
        }
    }
    println!("cargo::rustc-env=EVALUATOR_SOURCE={hash:032x}");
}

fn add_files(folder: &Path, files: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(folder).expect("a folder") {
        let path = entry.expect("an entry").path();
        if path.is_dir() {
            add_files(&path, files);
        } else {
            files.push(path);
        }
    }
}
