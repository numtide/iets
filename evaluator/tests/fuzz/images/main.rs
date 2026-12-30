//! images FOLDER SEED COUNT FILE..    evaluates the files with changed images of their compiled code
//!
//! Each FILE is a set with `value` and `fails`. The program writes an image of all files to FOLDER. Then it changes some words of
//! this image for each number from SEED on, and gives the image right hashes again, so only the checks of `image/load.rs` and
//! `verify.rs` can find the change. A copy of the process evaluates the files with it.
//!
//! A changed image can give another value. It can also end the evaluator with a text: by a panic, at the end of a stack, at a
//! limit, or after some time. Only a signal is an access to a wrong address. The exit status is 1 then.
//! `THREADS` is the number of threads, `STRESS=1` makes a collection at each safe point, and `ONE=NUMBER` shows the change with this
//! number and what it does.

use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::path::PathBuf;
use std::sync::atomic::Ordering::Relaxed;

use native::cache::{Folder, Place, set_place};
use nixeval::check::CheckMode;
use nixeval::error::Failed;
use nixeval::image::{COMPARES, entries_of, seal};
use nixeval::par::{self, Settings};
use nixeval::vm::{Options, Vm};
use nixeval::word::Word;

#[path = "../src/random.rs"]
#[allow(dead_code)]
mod random;
use random::Random;

/// As `ENTRY_WORDS` of `image.rs`.
const ENTRY: usize = 10;
const SECONDS: u32 = 10;
const FAULT: i32 = 10;
/// `PR_SET_DUMPABLE`. The system would keep the memory of each panic.
#[cfg(target_os = "linux")]
const NOT_DUMPABLE: i32 = 4;

/// What the copy says about its evaluation, in its exit status.
const SAME: i32 = 0;
const OTHER: i32 = 2;
const REFUSED: i32 = 3;

fn main() {
    let words: Vec<String> = std::env::args().skip(1).collect();
    let [folder, seed, count, files @ ..] = &words[..] else { panic!("usage: images FOLDER SEED COUNT FILE..") };
    let (seed, count): (u64, u64) = (seed.parse().expect("a number"), count.parse().expect("a number"));
    let folder = PathBuf::from(folder);
    let one = std::env::var("ONE").ok().map(|number| number.parse::<u64>().expect("a number"));

    let mut questions = Vec::new();
    for file in files {
        let names = in_copy(|| {
            let names = format!("builtins.concatStringsSep \" \" (builtins.attrNames (import {file}).fails)");
            print!("{}", evaluate(&names, false).0);
            SAME
        });
        questions.push(format!("(import {file}).value"));
        let names = names.text.trim().trim_matches('"').split(' ').map(|name| format!("(import {file}).fails.{name}"));
        questions.extend(names);
    }
    let answers: Vec<String> = questions
        .iter()
        .map(|question| {
            let end = in_copy(|| {
                set_place(Some(Place::Folder(Folder::new(folder.clone()))));
                print!("{}", evaluate(question, true).0);
                SAME
            });
            assert_eq!(end.status, exit_of(SAME), "{}", end.text);
            end.text
        })
        .collect();
    let entry = std::fs::read_dir(&folder).expect("a folder").next().expect("an image").expect("an entry");
    let bytes = std::fs::read(entry.path()).expect("an image");
    let image: Vec<u32> = bytes.as_chunks().0.iter().map(|word| u32::from_le_bytes(*word)).collect();
    println!("{} questions, {} files, {} words", questions.len(), image[5], image.len());

    COMPARES.store(false, Relaxed);
    let run = |number: Option<u64>| {
        in_copy(|| {
            let mut other = image.clone();
            let mut asked: Vec<usize> = (0..questions.len()).collect();
            if let Some(number) = number {
                let mut random = Random::new(7, number);
                let changes = change(&mut other, &mut random);
                if one.is_some() {
                    eprintln!("{changes}");
                }
                seal(&mut other);
                // The value has most of the code.
                asked = vec![0, random.below(asked.len()), random.below(asked.len())];
            }
            let bytes: Vec<u8> = other.iter().flat_map(|word| word.to_le_bytes()).collect();
            let mut end = SAME;
            for i in asked {
                set_place(Some(Place::Bytes(bytes.clone())));
                let (text, refused) = evaluate(&questions[i], false);
                if text != answers[i] {
                    if number.is_none() || one.is_some() {
                        eprintln!("{}\n{text}", questions[i]);
                    }
                    end = OTHER;
                } else if refused != 0 && end == SAME {
                    end = REFUSED;
                }
            }
            end
        })
    };
    let same = run(None);
    assert_eq!(same.status, exit_of(SAME), "the image that nobody has changed: {}", same.text);
    if one.is_some() {
        let end = run(one);
        println!("status {:#x}\n{}", end.status, end.text);
        return;
    }
    let mut counts = std::collections::BTreeMap::new();
    let mut is_bad = false;
    for number in seed..seed + count {
        let end = run(Some(number));
        let kind = kind_of(&end);
        if kind.starts_with("SIGNAL") {
            is_bad = true;
            println!("{number}: {kind}: {}", end.text.lines().next_back().unwrap_or_default());
        }
        *counts.entry(kind).or_insert(0u64) += 1;
    }
    for (kind, count) in counts {
        println!("{count:8} {kind}");
    }
    std::process::exit(is_bad as i32);
}

struct End {
    status: i32,
    text: String,
}

fn exit_of(code: i32) -> i32 {
    code << 8
}

fn kind_of(End { status, text }: &End) -> String {
    let last =
        || text.lines().find(|line| line.starts_with("error:") || line.contains("panicked at")).unwrap_or_default();
    if libc_exited(*status) {
        return match status >> 8 {
            SAME => "same value".into(),
            OTHER => "other value".into(),
            REFUSED => "refused".into(),
            code => format!("ended with {code}: {}", last()),
        };
    }
    match status & 0x7F {
        14 => "too much time".into(),
        // `panic = "abort"`, after the text of the panic.
        6 if text.contains("panicked at") => {
            let mut lines = text.lines().skip_while(|line| !line.contains("panicked at"));
            let place = lines.next().and_then(|line| line.split_once("panicked at ")).unwrap_or_default().1;
            format!("panic at {place} {}", lines.next().unwrap_or_default())
        }
        signal => format!("SIGNAL {signal}"),
    }
}

fn libc_exited(status: i32) -> bool {
    status & 0x7F == 0
}

unsafe extern "C" {
    fn fork() -> i32;
    fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    fn pipe(ends: *mut i32) -> i32;
    fn dup2(from: i32, to: i32) -> i32;
    fn alarm(seconds: u32) -> u32;
    #[cfg(target_os = "linux")]
    fn prctl(what: i32, value: u64) -> i32;
    fn _exit(status: i32) -> !;
}

/// Runs `work` in a copy of the process. `text` is what it prints.
fn in_copy(work: impl FnOnce() -> i32 + Send) -> End {
    let mut ends = [0; 2];
    // SAFETY: this process has one thread, and the copy only runs `work`.
    let pid = unsafe {
        assert_eq!(pipe(ends.as_mut_ptr()), 0);
        fork()
    };
    // SAFETY: nobody else has these.
    let [from, to] = ends.map(|end| unsafe { std::fs::File::from_raw_fd(end) });
    if pid == 0 {
        // SAFETY: numbers only.
        unsafe {
            dup2(to.as_raw_fd(), 1);
            dup2(to.as_raw_fd(), 2);
            alarm(SECONDS);
            #[cfg(target_os = "linux")]
            prctl(NOT_DUMPABLE, 0);
        }
        native::fault::catch(FAULT);
        std::thread::scope(|scope| {
            let thread = std::thread::Builder::new().stack_size(256 << 20).spawn_scoped(scope, || {
                native::fault::use_signal_stack();
                work()
            });
            let code = thread.expect("a thread").join().unwrap_or(101);
            let _ = std::io::stdout().flush();
            // SAFETY: the copy has nothing to put away.
            unsafe { _exit(code) }
        });
    }
    drop(to);
    let (mut bytes, mut status) = (Vec::new(), 0);
    let _ = (&from).take(1 << 20).read_to_end(&mut bytes);
    drop(from);
    // SAFETY: a process of this one.
    assert_eq!(unsafe { waitpid(pid, &mut status, 0) }, pid);
    End { status, text: String::from_utf8_lossy(&bytes).into_owned() }
}

/// The value or the report, and how many files of the image were bad.
fn evaluate(question: &str, keeps: bool) -> (String, u32) {
    let number = |name, other| std::env::var(name).map_or(other, |text| text.parse().expect("a number"));
    let count = number("THREADS", 1);
    let threads = Settings { batch: 1, start: 0, ..Settings::with_threads(count) };
    let threads = if count == 1 { Settings::with_threads(1) } else { threads };
    let collect_stress = number("STRESS", 0);
    let options =
        Options { check: CheckMode::Import, threads, max_call_depth: 500, collect_stress, ..Options::default() };
    let mut vm = Vm::new(options).expect("an evaluator");
    let cell = vm.eval_text(question.as_bytes(), b"/");
    let mut out = Vec::new();
    let mut made = add_value(&mut vm, cell, &mut out);
    if made.is_err() && vm.has_second_pass() && vm.go_alone() {
        out.clear();
        made = add_value(&mut vm, cell, &mut out);
    }
    if made.is_err() {
        out.clear();
        vm.report(&mut out, true);
    }
    if keeps {
        vm.keep_image_if(|new, _| new != 0);
    }
    par::wait_idle(&mut vm);
    (String::from_utf8_lossy(&out).into_owned(), vm.files_of_image().1)
}

fn add_value(vm: &mut Vm, cell: Word, out: &mut Vec<u8>) -> Result<(), Failed> {
    let value = vm.forced(cell)?;
    vm.deep(value)?;
    vm.print(value, out)
}

/// Changes one to four places, or takes away the end. Returns what it did.
fn change(image: &mut Vec<u32>, random: &mut Random) -> String {
    let all = entries_of(image).expect("the entries");
    let entries: Vec<usize> = all.clone().step_by(ENTRY).collect();
    let tapes: Vec<(usize, usize)> =
        entries.iter().map(|&at| (image[at + 8] as usize, image[at + 9] as usize)).collect();
    let mut done = String::new();
    if random.below(50) == 0 {
        image.truncate(random.below(image.len()));
        return format!("only {} words", image.len());
    }
    if random.below(50) == 0 {
        image[1] = image[1].wrapping_add(random.below(3) as u32).wrapping_sub(1);
        done += &format!("version {}; ", image[1]);
    }
    for _ in 0..1 + random.below(4) * random.below(2) {
        let (first, size) = *random.pick(&tapes);
        let at = first + random.below(size);
        let before = image[at];
        let what = random.below(20);
        match what {
            0..4 => image[at] = before.wrapping_add(1),
            4..7 => image[at] = before.wrapping_sub(1),
            7..9 => image[at] = before ^ 1 << random.below(32),
            // The number of an operation, or the kind of a descriptor.
            9..11 => image[at] = before & !0xFF | random.below(64) as u32,
            11 => image[at] = before & 0xFF | (random.below(300) as u32) << 8,
            12 => image[at] = random.below(40) as u32,
            13 => {
                image[at] =
                    *random.pick(&[u32::MAX, u32::MAX - 1, 1 << 31, 1 << 30, (1 << 24) - 1, 0xC000_0003, 0xC000_0004])
            }
            14..17 => image[at] = image[first + random.below(size)],
            17 => {
                let other = first + random.below(size);
                image.swap(at, other);
            }
            // The code of one file for the text of another one.
            18 => {
                let (one, two) = (*random.pick(&entries), *random.pick(&entries));
                (0..4).for_each(|i| image.swap(one + i, two + i));
            }
            // The names, their places and the entries.
            _ => {
                let at = 2 + random.below(all.end - 2);
                image[at] =
                    if random.percent(50) { image[at] ^ 1 << random.below(32) } else { image[at].wrapping_add(1) };
            }
        }
        done += &format!("{what} at {} of {size}: {before:#x} to {:#x}; ", at - first, image[at]);
    }
    done
}
