//! A small program that uses each part of the build: std, a file, C code and tests.

use std::collections::HashMap;
use std::process::ExitCode;

unsafe extern "C" {
    fn probe_sum(bytes: *const u8, count: usize) -> u64;
    fn probe_greeting(to: *mut u8, room: usize, number: u32) -> usize;
}

fn sum(bytes: &[u8]) -> u64 {
    unsafe { probe_sum(bytes.as_ptr(), bytes.len()) }
}

fn greeting(number: u32) -> String {
    let mut buffer = [0u8; 64];
    let length = unsafe { probe_greeting(buffer.as_mut_ptr(), buffer.len(), number) };
    String::from_utf8_lossy(&buffer[..length]).into_owned()
}

/// The words with their counts, the most frequent first.
fn count_words(text: &str) -> Vec<(&str, usize)> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for word in text.split_whitespace() {
        *counts.entry(word).or_default() += 1;
    }
    let mut all: Vec<_> = counts.into_iter().collect();
    all.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    all
}

fn main() -> ExitCode {
    let Some(path) = std::env::args().nth(1) else {
        eprintln!("usage: probe FILE");
        return ExitCode::from(2);
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) => {
            eprintln!("probe: {path}: {error}");
            return ExitCode::FAILURE;
        }
    };
    println!("{}", greeting(7));
    println!("compiler: {}", if cfg!(feature = "rattle") { "rattle" } else { "rustc" });
    println!("debug assertions: {}", cfg!(debug_assertions));
    println!("{} bytes, sum {}", text.len(), sum(text.as_bytes()));
    for (word, count) in count_words(&text).iter().take(5) {
        println!("{count:6} {word}");
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_and_orders_words() {
        assert_eq!(count_words("b a b c a b"), [("b", 3), ("a", 2), ("c", 1)]);
    }

    #[test]
    fn calls_c() {
        assert_eq!(sum(&[250, 250, 1]), 501);
        assert_eq!(greeting(42), "hello 42 from C");
    }
}
