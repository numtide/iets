//! A/B of two iets binaries over the work CI gives iets.
//!
//! `cargo run --release --manifest-path bench/Cargo.toml --features ab --bin iets-ab -- BEFORE AFTER [--full] [--only SUBSTR] [--skip SUBSTR]
//! [--rounds N] [--max-rounds N] [--threshold PCT] [--json FILE] [--allow-output-change]`
//!
//! Each scenario runs at least `--rounds` rounds (6), and more, up to
//! `--max-rounds` (20), until each interval is narrower than the threshold
//! (2 % without one). Set both round counts equal for a fixed sample size.
//! The reported coverage is per interval, assuming independent paired ratios
//! with a common median. Adaptive stopping and testing several intervals can
//! change the error rate.
//!
//! `NIXPKGS` names the nixpkgs tree, by default the flake's locked input.
//! Exits 1 when a run fails, the outputs differ, or with `--threshold` when
//! a wall-time, peak RSS or instruction interval lies wholly above it.
//! `--allow-output-change` is for a change that alters the output on purpose:
//! a difference between the two binaries is shown and does not fail. An
//! output that differs between two runs of one binary still fails.
//! Hardware counters are omitted unless every event ran for its entire enabled
//! time; multiplexed counts are not treated as totals or scaled estimates.
//! Two zero counts give a paired ratio of 1. A positive count after zero
//! gives an infinite ratio, written as null in a JSON interval.

use std::process::ExitCode;

#[cfg(not(unix))]
fn main() -> ExitCode {
    eprintln!("ab: unix only");
    ExitCode::from(2)
}

#[cfg(unix)]
fn main() -> ExitCode {
    ab::main()
}

#[cfg(unix)]
mod ab {
    use std::borrow::Cow;
    use std::cmp::Reverse;
    use std::env;
    use std::fs::{self, File};
    use std::io::{self, BufRead, BufReader, Read};
    use std::mem::MaybeUninit;
    use std::os::unix::fs::FileExt;
    use std::os::unix::process::ExitStatusExt;
    use std::path::{Path, PathBuf};
    use std::process::{self, Command, ExitCode, Stdio};
    use std::range::Range;
    use std::sync::{LazyLock, mpsc};
    use std::thread;
    use std::time::{Duration, Instant};

    use memchr::{memchr, memmem::Finder};
    #[cfg(target_os = "linux")]
    use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
    use rustix::process::{WaitOptions, wait};
    use serde_core::de::IgnoredAny;
    use serde_json::json;
    use sha2::{Digest, Sha256};

    const EDIT_FILE: &str = "nixos/modules/misc/version.nix";

    #[derive(Clone, Copy, PartialEq)]
    enum Cache {
        Cold,
        Warm,
        /// Warm, with a file every NixOS evaluation reads changed each round.
        Edit,
    }

    struct Scenario {
        id: &'static str,
        full: bool,
        cache: Cache,
        checkout: bool,
        args: Vec<String>,
    }

    struct Ctx {
        np: String,
        checkout: PathBuf,
        work: PathBuf,
        workloads: PathBuf,
    }

    fn scenarios(c: &Ctx) -> Vec<Scenario> {
        let table = [
            (
                "nixos/server-w1",
                false,
                Cache::Cold,
                "eval --impure --strict --no-cache --workers 1 -I nixpkgs={np} {wl}/nixos-server.nix",
            ),
            (
                "nixos/server-w4",
                false,
                Cache::Cold,
                "eval --impure --strict --no-cache --workers 4 -I nixpkgs={np} {wl}/nixos-server.nix",
            ),
            (
                "nixos/plasma-w1",
                false,
                Cache::Cold,
                "eval --impure --strict --no-cache --workers 1 -I nixpkgs={np} {wl}/nixos-plasma.nix",
            ),
            (
                "nixos/plasma-w4",
                false,
                Cache::Cold,
                "eval --impure --strict --no-cache --workers 4 -I nixpkgs={np} {wl}/nixos-plasma.nix",
            ),
            (
                "nixos/server-pure-w1",
                false,
                Cache::Cold,
                "eval --strict --no-cache --workers 1 --lint absolute-path-in-drv=off {ck}/bench.nix",
            ),
            (
                "nixos/minimal-w1",
                true,
                Cache::Cold,
                "eval --impure --strict --no-cache --workers 1 -I nixpkgs={np} {wl}/nixos-minimal.nix",
            ),
            (
                "nixos/server-warm-ir",
                false,
                Cache::Warm,
                "eval --impure --strict --no-tracing-cache --workers 1 -I nixpkgs={np} {wl}/nixos-server.nix",
            ),
            (
                "rerun/server-hit",
                false,
                Cache::Warm,
                "eval --impure --strict --workers 1 -I nixpkgs={np} {wl}/nixos-server.nix",
            ),
            (
                "rerun/server-edit",
                false,
                Cache::Edit,
                "eval --impure --strict --workers 1 -I nixpkgs={ck} {wl}/nixos-server.nix",
            ),
            (
                "rerun/git-rev",
                false,
                Cache::Warm,
                "eval --impure --strict --no-tracing-cache --workers 1 {work}/fetch-git.nix",
            ),
            (
                "jobset/initial-ramdisk",
                false,
                Cache::Cold,
                "eval --impure --strict --no-cache --workers 1 -I nixpkgs={np} {wl}/nixos-release.nix",
            ),
            (
                "jobset/release-w4",
                true,
                Cache::Cold,
                "eval-jobs --impure --no-instantiate --no-cache --force-recurse --workers 4 -I nixpkgs={np} --arg nixpkgs {rs} --arg supportedSystems [builtins.currentSystem] {np}/nixos/release.nix",
            ),
            (
                "jobset/release-small",
                true,
                Cache::Cold,
                "eval-jobs --impure --no-instantiate --no-cache --force-recurse --workers 4 -I nixpkgs={np} --arg nixpkgs {rs} {np}/nixos/release-small.nix",
            ),
            (
                "nixpkgs/intersect-lists-w1",
                true,
                Cache::Cold,
                "eval --impure --strict --no-cache --workers 1 -I nixpkgs={np} {wl}/nixpkgs-intersect-lists.nix",
            ),
            (
                "nixpkgs/intersect-lists-w4",
                true,
                Cache::Cold,
                "eval --impure --strict --no-cache --workers 4 -I nixpkgs={np} {wl}/nixpkgs-intersect-lists.nix",
            ),
            (
                "nixpkgs/outpaths-slice-w1",
                false,
                Cache::Cold,
                "eval-jobs --impure --no-instantiate --no-cache --workers 1 --max-memory-size 0 --chunks 4096 --chunk 0 -I nixpkgs={np} {work}/outpaths.nix",
            ),
            (
                "nixpkgs/outpaths-slice-w4",
                false,
                Cache::Cold,
                "eval-jobs --impure --no-instantiate --no-cache --workers 4 --max-memory-size 0 --chunks 4096 --chunk 0 -I nixpkgs={np} {work}/outpaths.nix",
            ),
            (
                "nixpkgs/outpaths-chunk-w1",
                true,
                Cache::Cold,
                "eval-jobs --impure --no-instantiate --no-cache --workers 1 --chunks 8 --chunk 0 -I nixpkgs={np} {work}/outpaths.nix",
            ),
            (
                "nixpkgs/outpaths-w8",
                true,
                Cache::Cold,
                "eval-jobs --impure --no-instantiate --no-cache --workers 8 -I nixpkgs={np} {work}/outpaths.nix",
            ),
        ];
        let np = &c.np;
        let fill = |a: &str| {
            a.replace("{np}", np)
                .replace("{ck}", &c.checkout.display().to_string())
                .replace("{wl}", &c.workloads.display().to_string())
                .replace("{work}", &c.work.display().to_string())
                .replace(
                    "{rs}",
                    &format!(r#"{{ outPath = "{np}"; revCount = 1; shortRev = "abcdefg"; }}"#),
                )
        };
        table
            .into_iter()
            .map(|(id, full, cache, args)| Scenario {
                id,
                full,
                cache,
                checkout: args.contains("{ck}"),
                args: args.split(' ').map(fill).collect(),
            })
            .collect()
    }

    struct Run {
        load1: Option<f64>,
        wall: f64,
        user: f64,
        sys: f64,
        /// Peak RSS of the largest process, in bytes.
        rss: f64,
        blocks_read: f64,
        blocks_written: f64,
        counts: Option<Vec<f64>>,
        out: [u8; 32],
    }

    fn secs(t: libc::timeval) -> f64 {
        t.tv_sec as f64 + t.tv_usec as f64 / 1e6
    }

    /// User and system seconds, and blocks read and written, of every
    /// child reaped so far.
    fn children() -> [f64; 4] {
        let mut ru = MaybeUninit::<libc::rusage>::zeroed();
        // SAFETY: getrusage fills the struct it is given.
        let ru = unsafe {
            libc::getrusage(libc::RUSAGE_CHILDREN, ru.as_mut_ptr());
            ru.assume_init()
        };
        [
            secs(ru.ru_utime),
            secs(ru.ru_stime),
            ru.ru_inblock as f64,
            ru.ru_oublock as f64,
        ]
    }

    #[derive(Debug)]
    enum RunError {
        /// This scenario failed, and the next one can run.
        Scenario(String),
        /// Processes are left that later runs would be measured with.
        Cleanup(String),
    }

    impl From<String> for RunError {
        fn from(message: String) -> Self {
            Self::Scenario(message)
        }
    }

    fn measured_fields<'a, const N: usize>(
        object: &'a [u8],
        keys: [&str; N],
    ) -> Option<[Option<&'a [u8]>; N]> {
        fn ws(s: &[u8]) -> &[u8] {
            let end = s
                .iter()
                .position(|b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
                .unwrap_or(s.len());
            &s[end..]
        }
        fn take<'a, T: serde_core::Deserialize<'a>>(s: &mut &'a [u8]) -> Option<(T, &'a [u8])> {
            let mut tokens = serde_json::Deserializer::from_slice(s).into_iter();
            let value = tokens.next()?.ok()?;
            let (raw, rest) = s.split_at(tokens.byte_offset());
            *s = ws(rest);
            Some((value, raw))
        }

        let mut fields = [None; N];
        let mut s = ws(ws(object).strip_prefix(b"{")?);
        if !s.starts_with(b"}") {
            loop {
                let key = match take::<&str>(&mut s) {
                    Some((key, _)) => Cow::Borrowed(key),
                    None => Cow::Owned(take::<String>(&mut s)?.0),
                };
                s = ws(s.strip_prefix(b":")?);
                let (_, value) = take::<IgnoredAny>(&mut s)?;
                if let Some(index) = keys.iter().position(|&k| k == key)
                    && fields[index].replace(value).is_some()
                {
                    return None;
                }
                if s.starts_with(b"}") {
                    break;
                }
                s = ws(s.strip_prefix(b",")?);
            }
        }
        ws(s.strip_prefix(b"}")?).is_empty().then_some(fields)
    }

    /// Preserve every output byte except the two measurements on an eval-jobs row.
    fn mask_stats(line: &mut Vec<u8>) {
        fn ranges(line: &[u8]) -> Option<[Option<Range<usize>>; 2]> {
            static KEY: LazyLock<Finder<'static>> = LazyLock::new(|| Finder::new(br#""stats""#));
            if KEY.find(line).is_none() && memchr(b'\\', line).is_none() {
                return None;
            }
            str::from_utf8(line).ok()?;
            let [Some(stats)] = measured_fields(line, ["stats"])? else {
                return None;
            };
            let fields = measured_fields(stats, ["allocBytes", "wallMs"])?;
            Some(fields.map(|field| {
                let value = field?;
                matches!(value.first(), Some(b'-' | b'0'..=b'9'))
                    .then(|| line.subslice_range(value).expect("borrowed JSON value"))
            }))
        }

        if let Some(mut ranges) = ranges(line) {
            ranges.sort_unstable_by_key(|r| Reverse(r.as_ref().map(|r| r.start)));
            for range in ranges.into_iter().flatten() {
                line.splice(range, *b"0");
            }
        }
    }

    fn hash_output(r: impl Read, jobs: bool, finished: mpsc::Sender<()>) -> io::Result<[u8; 32]> {
        if !jobs {
            let mut digest = blake3::Hasher::new();
            let read = digest.update_reader(r);
            let _ = finished.send(());
            return Ok(read?.finalize().into());
        }
        // Parallel job rows can arrive in any order.
        let lines = (|| -> io::Result<_> {
            let mut reader = BufReader::new(r);
            let mut line = Vec::new();
            let mut hashes = Vec::new();
            while reader.read_until(b'\n', &mut line)? != 0 {
                if line.last() == Some(&b'\n') {
                    line.pop();
                }
                mask_stats(&mut line);
                hashes.push(<[u8; 32]>::from(Sha256::digest(&line)));
                line.clear();
            }
            Ok(hashes)
        })();
        // Once reading ends, sorting cannot block on an inherited writer.
        let _ = finished.send(());
        let mut lines = lines?;
        lines.sort_unstable();
        let mut h = Sha256::new();
        for l in &lines {
            h.update(l);
        }
        Ok(h.finalize().into())
    }

    fn finish_stdout(
        reading: mpsc::Receiver<()>,
        hasher: thread::JoinHandle<io::Result<[u8; 32]>>,
        limit: Duration,
    ) -> Result<[u8; 32], RunError> {
        if reading.recv_timeout(limit) == Err(mpsc::RecvTimeoutError::Timeout) {
            return Err(RunError::Cleanup(
                "benchmark stdout did not reach EOF".into(),
            ));
        }
        hasher
            .join()
            .expect("the hash thread")
            .map_err(|e| RunError::Cleanup(format!("read benchmark stdout: {e}")))
    }

    /// How long processes a run left behind may go on before they are killed.
    const LEFTOVER_LIMIT: Duration = Duration::from_secs(60);
    /// How long killed processes may take to go away.
    const KILL_LIMIT: Duration = Duration::from_secs(2);

    const COUNTERS: [&str; 5] = [
        "instructions",
        "cycles",
        "cache_references",
        "cache_misses",
        "branch_misses",
    ];

    /// [`COUNTERS`] in user space, of the process and everything it starts.
    #[cfg(target_os = "linux")]
    mod counters {
        use std::fs::File;
        use std::io::Read;
        use std::os::fd::FromRawFd;

        const CONFIG: [u64; 5] = [1, 0, 2, 3, 5];

        /// Counters of the calling thread that start at an exec: a child it
        /// spawns inherits them, and the thread itself never counts. None where
        /// the kernel refuses, as with perf_event_paranoid > 2.
        pub fn open() -> Option<Vec<File>> {
            CONFIG
                .iter()
                .map(|&config| {
                    // perf_event_attr, PERF_ATTR_SIZE_VER7
                    let mut attr = [0u64; 16];
                    attr[0] = 128 << 32; // type PERF_TYPE_HARDWARE, size
                    attr[1] = config;
                    // PERF_FORMAT_TOTAL_TIME_ENABLED | PERF_FORMAT_TOTAL_TIME_RUNNING
                    attr[4] = 3;
                    // disabled, inherit, exclude_kernel, exclude_hv, enable_on_exec
                    attr[5] = 1 | 1 << 1 | 1 << 5 | 1 << 6 | 1 << 12;
                    // SAFETY: attr is a perf_event_attr of the size it names.
                    let fd = unsafe {
                        libc::syscall(libc::SYS_perf_event_open, attr.as_ptr(), 0, -1, -1, 8)
                    };
                    // SAFETY: a new descriptor that nothing else owns.
                    (fd >= 0).then(|| unsafe { File::from_raw_fd(fd as i32) })
                })
                .collect()
        }

        pub fn read(files: &mut [File]) -> Option<Vec<f64>> {
            files.iter_mut().map(read_counter).collect()
        }

        fn read_counter(mut f: impl Read) -> Option<f64> {
            let mut b = [0u8; 24];
            f.read_exact(&mut b).ok()?;
            let value = u64::from_ne_bytes(b[..8].try_into().ok()?);
            let enabled = u64::from_ne_bytes(b[8..16].try_into().ok()?);
            let running = u64::from_ne_bytes(b[16..].try_into().ok()?);
            // A partial count is not a total. Scaling assumes the measured
            // phases represent the unmeasured ones, which a short run need not do.
            (enabled != 0 && running == enabled).then_some(value as f64)
        }

        #[cfg(test)]
        mod tests {
            use super::*;

            fn sample(value: u64, enabled: u64, running: u64) -> Vec<u8> {
                [value, enabled, running]
                    .into_iter()
                    .flat_map(u64::to_ne_bytes)
                    .collect()
            }

            #[test]
            fn only_complete_counts_are_totals() {
                assert_eq!(read_counter(&sample(42, 100, 100)[..]), Some(42.0));
                // A fully observed event can legitimately have no occurrences.
                assert_eq!(read_counter(&sample(0, 100, 100)[..]), Some(0.0));
                assert_eq!(read_counter(&sample(42, 100, 99)[..]), None);
                assert_eq!(read_counter(&sample(0, 100, 0)[..]), None);
                assert_eq!(read_counter(&sample(0, 0, 0)[..]), None);
                assert_eq!(read_counter(&sample(42, 99, 100)[..]), None);
                assert_eq!(read_counter(&sample(42, 100, 100)[..23]), None);
            }
        }
    }

    /// Processes a run leaves behind become children of this one.
    #[cfg(target_os = "linux")]
    fn enable_subreaper() -> io::Result<()> {
        // With an inherited SIG_IGN the kernel reaps children itself, and no
        // wait gets their exit status.
        // SAFETY: SIG_DFL is a valid disposition.
        if unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) } == libc::SIG_ERR {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a prctl that takes an integer.
        if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Kills every child of this process. `/proc` only supplies candidates:
    /// `waitid` says which are ours, and a child stays ours until
    /// `reap_leftovers` reaps it, so the signal cannot reach another process.
    #[cfg(target_os = "linux")]
    fn kill_leftovers(deadline: Instant) -> bool {
        let Ok(procs) = fs::read_dir("/proc") else {
            return false;
        };
        let mut live = false;
        for pid in procs
            .take_while(|_| Instant::now() < deadline)
            .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<libc::pid_t>().ok())
            .filter(|&pid| pid > 0)
            .filter_map(Pid::from_raw)
        {
            let ask = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
            if matches!(waitid(WaitId::Pid(pid), ask), Ok(None)) {
                live = true;
                let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
            }
        }
        live
    }

    #[cfg(not(target_os = "linux"))]
    fn kill_leftovers(_: Instant) -> bool {
        false
    }

    /// Waits for the processes a run left behind, and kills them after
    /// `limit`. False when a child was still running after that limit; an error when some are
    /// still there [`KILL_LIMIT`] later.
    fn reap_leftovers(limit: Duration) -> io::Result<bool> {
        let mut next_sweep = Instant::now() + limit;
        let deadline = next_sweep + KILL_LIMIT;
        let poll = Duration::from_millis(10);
        let mut clean = true;
        let mut final_poll = false;
        loop {
            // before the poll, so a child that exits after it is not a timeout
            let now = Instant::now();
            let reaped = match wait(WaitOptions::NOHANG) {
                Ok(child) => child.is_some(),
                Err(rustix::io::Errno::CHILD) => return Ok(clean),
                Err(e) => return Err(e.into()),
            };
            if now >= deadline {
                if !reaped || final_poll {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                // The child just reaped may have been the last. Check once for ECHILD.
                final_poll = true;
                continue;
            }
            if now >= next_sweep {
                // again each time: a killed process's own children come to us in turn
                let live = kill_leftovers(deadline);
                clean &= reaped && !live;
                next_sweep = Instant::now() + poll;
            }
            if !reaped {
                thread::sleep(poll.min(deadline.saturating_duration_since(Instant::now())));
            }
        }
    }

    fn cleanup_error(error: String, log: &File) -> RunError {
        let mut buf = [0; 4096];
        let tail = log.metadata().and_then(|meta| {
            if !meta.is_file() {
                return Ok(0);
            }
            let len = meta.len().min(buf.len() as u64);
            log.read_exact_at(&mut buf[..len as usize], meta.len() - len)?;
            Ok(len as usize)
        });
        match tail {
            Ok(n) if n > 0 => {
                let text = String::from_utf8_lossy(&buf[..n]);
                RunError::Cleanup(format!("{error}\nworkload stderr (tail):\n{text}"))
            }
            _ => RunError::Cleanup(error),
        }
    }

    fn run_once(bin: &Path, args: &[String], cache: &Path, stderr: &Path) -> Result<Run, RunError> {
        // a thread of its own, so the counters it opens cover only the run
        thread::scope(|s| {
            s.spawn(|| run(bin, args, cache, stderr))
                .join()
                .expect("the run thread")
        })
        .map_err(|e| {
            let at = |m| format!("{}: {m}", bin.display());
            match e {
                RunError::Scenario(m) => RunError::Scenario(at(m)),
                RunError::Cleanup(m) => RunError::Cleanup(at(m)),
            }
        })
    }

    fn run(bin: &Path, args: &[String], cache: &Path, stderr: &Path) -> Result<Run, RunError> {
        let load1 = fs::read_to_string("/proc/loadavg")
            .ok()
            .and_then(|s| s.split_whitespace().next()?.parse().ok());
        let mut cmd = Command::new(bin);
        cmd.arg(&args[0])
            .arg("--cache-dir")
            .arg(cache)
            .args(&args[1..]);
        for (k, _) in env::vars_os() {
            if k.to_string_lossy().starts_with("IETS_") {
                cmd.env_remove(k);
            }
        }
        let log = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(stderr)
            .map_err(|e| e.to_string())?;
        cmd.env("IETS_PROGRESS", "false")
            .env("XDG_CACHE_HOME", cache)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(log.try_clone().map_err(|e| e.to_string())?);
        let before = children();
        #[cfg(target_os = "linux")]
        let mut counters = counters::open();
        let t0 = Instant::now();
        let mut child = cmd.spawn().map_err(|e| e.to_string())?;
        let pid = child.id() as libc::pid_t;
        let out = child.stdout.take().expect("piped");
        let (finished, reading) = mpsc::channel();
        let jobs = args[0] == "eval-jobs";
        let hasher = thread::spawn(move || hash_output(out, jobs, finished));
        let mut status = 0;
        let mut ru = MaybeUninit::<libc::rusage>::zeroed();
        // SAFETY: the pid is our child, and wait4 fills the structs it is given.
        while unsafe { libc::wait4(pid, &mut status, 0, ru.as_mut_ptr()) } != pid {
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                // without the wait, `status` says nothing about the run
                return Err(RunError::Cleanup(format!("wait4: {e}")));
            }
        }
        // SAFETY: wait4 succeeded, so it filled the struct.
        let ru = unsafe { ru.assume_init() };
        let wall = t0.elapsed().as_secs_f64();
        // the hash thread may never end while a leftover holds stdout open
        let clean = reap_leftovers(LEFTOVER_LIMIT)
            .map_err(|e| cleanup_error(format!("cannot stop the processes it left: {e}"), &log))?;
        let out = finish_stdout(reading, hasher, KILL_LIMIT)?;
        let used: Vec<f64> = children().iter().zip(before).map(|(a, b)| a - b).collect();
        #[cfg(target_os = "linux")]
        let counts = counters.as_deref_mut().and_then(|files| {
            let counts = counters::read(files);
            if counts.is_none() {
                eprintln!("ab: hardware counters were incomplete; omitting this run's counters");
            }
            counts
        });
        #[cfg(not(target_os = "linux"))]
        let counts = None;
        let status = process::ExitStatus::from_raw(status);
        if !status.success() {
            let err = fs::read_to_string(stderr).unwrap_or_default();
            let tail: Vec<&str> = err.lines().rev().take(5).collect();
            let tail: Vec<&str> = tail.into_iter().rev().collect();
            return Err(format!("{status}:\n{}", tail.join("\n")).into());
        }
        if !clean {
            return Err(RunError::Scenario(format!(
                "processes still ran {}s after it exited",
                LEFTOVER_LIMIT.as_secs()
            )));
        }
        let kb = if cfg!(target_os = "macos") {
            1.0
        } else {
            1024.0
        };
        Ok(Run {
            load1,
            wall,
            user: used[0],
            sys: used[1],
            blocks_read: used[2],
            blocks_written: used[3],
            rss: ru.ru_maxrss as f64 * kb,
            counts,
            out,
        })
    }

    fn median(xs: &[f64]) -> f64 {
        let mut s = xs.to_vec();
        s.sort_by(f64::total_cmp);
        let n = s.len();
        if n % 2 == 1 {
            s[n / 2]
        } else {
            (s[n / 2 - 1] + s[n / 2]) / 2.0
        }
    }

    /// The median and a distribution-free interval for it: the k-th
    /// smallest and largest value, targeting 95 % coverage at fixed n.
    struct Interval {
        median: f64,
        lo: f64,
        hi: f64,
        coverage: f64,
    }

    fn interval(xs: &[f64]) -> Interval {
        let mut s = xs.to_vec();
        s.sort_by(f64::total_cmp);
        let n = s.len();
        let below = |k: usize| -> f64 {
            let mut c = 1.0;
            let mut sum = 0.0;
            for i in 0..k {
                sum += c;
                c = c * (n - i) as f64 / (i + 1) as f64;
            }
            sum / 2f64.powi(n as i32)
        };
        let k = (1..=n / 2)
            .rev()
            .find(|&k| 1.0 - 2.0 * below(k) >= 0.95)
            .unwrap_or(1)
            .min(n);
        Interval {
            median: median(&s),
            lo: s[k - 1],
            hi: s[n - k],
            coverage: if n < 2 { 0.0 } else { 1.0 - 2.0 * below(k) },
        }
    }

    struct Opts {
        before: PathBuf,
        after: PathBuf,
        full: bool,
        only: Option<String>,
        skip: Option<String>,
        rounds: usize,
        max_rounds: usize,
        threshold: Option<f64>,
        json: Option<PathBuf>,
        allow_output_change: bool,
    }

    fn usage() -> ! {
        eprintln!(
            "usage: cargo run --release --manifest-path bench/Cargo.toml --features ab --bin iets-ab -- BEFORE AFTER [--full] [--only SUBSTR] [--skip SUBSTR] \
             [--rounds N] [--max-rounds N] [--threshold PCT] [--json FILE] [--allow-output-change]"
        );
        process::exit(2);
    }

    fn parse() -> Opts {
        let mut args = env::args().skip(1);
        let mut bins = Vec::new();
        let mut o = Opts {
            before: PathBuf::new(),
            after: PathBuf::new(),
            full: false,
            only: None,
            skip: None,
            rounds: 6,
            max_rounds: 20,
            threshold: None,
            json: None,
            allow_output_change: false,
        };
        while let Some(a) = args.next() {
            let mut val = || args.next().unwrap_or_else(|| usage());
            match a.as_str() {
                "--full" => o.full = true,
                "--only" => o.only = Some(val()),
                "--skip" => o.skip = Some(val()),
                "--rounds" => o.rounds = val().parse().unwrap_or_else(|_| usage()),
                "--max-rounds" => o.max_rounds = val().parse().unwrap_or_else(|_| usage()),
                "--threshold" => o.threshold = Some(val().parse().unwrap_or_else(|_| usage())),
                "--json" => o.json = Some(val().into()),
                "--allow-output-change" => o.allow_output_change = true,
                s if s.starts_with('-') => usage(),
                _ => bins.push(PathBuf::from(a)),
            }
        }
        let [before, after] = <[PathBuf; 2]>::try_from(bins).unwrap_or_else(|_| usage());
        o.max_rounds = o.max_rounds.max(o.rounds);
        if o.rounds < 2 {
            usage();
        }
        (o.before, o.after) = (before, after);
        o
    }

    fn nixpkgs() -> String {
        if let Ok(np) = env::var("NIXPKGS") {
            return np;
        }
        let expr = concat!(
            "(builtins.getFlake \"",
            env!("CARGO_MANIFEST_DIR"),
            "\").inputs.nixpkgs.outPath"
        );
        let out = Command::new("nix")
            .args(["eval", "--raw", "--impure", "--expr", expr])
            .output()
            .expect("run nix");
        assert!(out.status.success(), "set NIXPKGS: nix eval failed");
        String::from_utf8(out.stdout).expect("utf-8 path")
    }

    fn make_checkout(np: &str, at: &Path, workloads: &Path) -> Result<(), String> {
        let ok = |c: &mut Command| c.status().is_ok_and(|s| s.success());
        if !ok(Command::new("cp").arg("-r").arg(format!("{np}/.")).arg(at))
            || !ok(Command::new("chmod").arg("-R").arg("u+w").arg(at))
        {
            return Err(format!("cannot copy {np}"));
        }
        let server = workloads.join("nixos-server.nix");
        let server =
            fs::read_to_string(&server).map_err(|e| format!("{}: {e}", server.display()))?;
        let w = |name: &str, text: &str| fs::write(at.join(name), text).map_err(|e| e.to_string());
        // a project marker, so a pure evaluation may read the whole tree
        w("iets.toml", "")?;
        w("bench.nix", &server.replace("<nixpkgs>", "./."))
    }

    /// Commits nixpkgs to a bare repository, and writes the workload that
    /// fetches it by rev. iets clones a bare repository like a remote one.
    fn make_git_workload(np: &str, work: &Path) -> Result<(), String> {
        let script = r#"
            export GIT_DIR="$1/nixpkgs.git" GIT_CONFIG_GLOBAL=/dev/null
            git init -q --bare
            git --work-tree=. add --all --force
            git --work-tree=. -c user.name=ab -c user.email=ab commit -q -m nixpkgs
            rev=$(git rev-parse HEAD)
            echo "(builtins.fetchGit { url = \"file://$GIT_DIR\"; rev = \"$rev\"; }).narHash" > "$1/fetch-git.nix"
        "#;
        let mut sh = Command::new("sh");
        sh.args(["-euc", script, "sh"]).arg(work).current_dir(np);
        match sh.status().is_ok_and(|s| s.success()) {
            true => Ok(()),
            false => Err(format!("cannot commit {np}")),
        }
    }

    struct Row {
        id: &'static str,
        runs: [Vec<Run>; 2],
        status: String,
    }

    fn measure(c: &Ctx, sc: &Scenario, o: &Opts) -> Result<Row, String> {
        let bins = [&o.before, &o.after];
        let mut row = Row {
            id: sc.id,
            runs: [Vec::new(), Vec::new()],
            status: String::new(),
        };
        let err = c.work.join("stderr");
        let edit_at = c.checkout.join(EDIT_FILE);
        let original = fs::read(Path::new(&c.np).join(EDIT_FILE)).unwrap_or_default();
        let fresh = || tempfile::tempdir_in(&c.work).expect("a cache directory");
        let kept = [fresh(), fresh()];
        let result = (|| -> Result<(), RunError> {
            if sc.cache == Cache::Edit {
                fs::write(&edit_at, &original).map_err(|e| e.to_string())?;
            }
            // untimed: warms the page cache, and the kept caches
            for (b, k) in bins.iter().zip(&kept) {
                let d = fresh();
                let cache = if sc.cache == Cache::Cold {
                    d.path()
                } else {
                    k.path()
                };
                run_once(b, &sc.args, cache, &err)?;
            }
            // until the intervals are narrow enough to tell a change of the
            // threshold from none
            let precision = o.threshold.unwrap_or(2.0) / 100.0;
            for round in 0..o.max_rounds {
                if round >= o.rounds
                    && intervals(&row.runs)
                        .iter()
                        .flatten()
                        .all(|i| i.hi - i.lo <= precision)
                {
                    break;
                }
                if sc.cache == Cache::Edit {
                    let mut text = original.clone();
                    text.extend(format!("\n# ab edit {round}\n").bytes());
                    fs::write(&edit_at, text).map_err(|e| e.to_string())?;
                }
                let order = if round % 2 == 0 { [0, 1] } else { [1, 0] };
                for i in order {
                    let d = fresh();
                    let cache = if sc.cache == Cache::Cold {
                        d.path()
                    } else {
                        kept[i].path()
                    };
                    let r = run_once(bins[i], &sc.args, cache, &err)?;
                    row.runs[i].push(r);
                }
            }
            Ok(())
        })();
        if sc.cache == Cache::Edit {
            let _ = fs::write(&edit_at, &original);
        }
        row.status = match result {
            Err(RunError::Cleanup(e)) => return Err(e),
            Err(RunError::Scenario(e)) => format!("FAILED: {e}"),
            Ok(()) => check_output(sc, &row.runs),
        };
        Ok(row)
    }

    const DIFFERS: &str = "OUTPUT DIFFERS";
    const DIFFERS_ALLOWED: &str = "OUTPUT DIFFERS (allowed)";

    fn check_output(sc: &Scenario, runs: &[Vec<Run>; 2]) -> String {
        let [a, b] = runs;
        if sc.cache == Cache::Edit {
            let differs = a.iter().zip(b).any(|(x, y)| x.out != y.out);
            return if differs {
                DIFFERS.into()
            } else {
                String::new()
            };
        }
        for (name, rs) in [("before", a), ("after", b)] {
            if rs.iter().any(|r| r.out != rs[0].out) {
                return format!("NONDETERMINISTIC ({name})");
            }
        }
        if a[0].out != b[0].out {
            return DIFFERS.into();
        }
        String::new()
    }

    fn paired_ratio(before: f64, after: f64) -> f64 {
        if before == after { 1.0 } else { after / before }
    }

    fn ratios(runs: &[Vec<Run>; 2], f: impl Fn(&Run) -> f64) -> Interval {
        let r: Vec<f64> = runs[0]
            .iter()
            .zip(&runs[1])
            .map(|(a, b)| paired_ratio(f(a), f(b)))
            .collect();
        interval(&r)
    }

    /// Wall time, peak RSS and, where counted, instructions.
    fn intervals(runs: &[Vec<Run>; 2]) -> [Option<Interval>; 3] {
        let counted = runs.iter().flatten().all(|r| r.counts.is_some());
        [
            Some(ratios(runs, |r| r.wall)),
            Some(ratios(runs, |r| r.rss)),
            counted.then(|| ratios(runs, |r| r.counts.as_ref().map_or(0.0, |c| c[0]))),
        ]
    }

    fn pct(x: f64) -> String {
        format!("{:+.1}", (x - 1.0) * 100.0)
    }

    fn run_json(rs: &[Run]) -> Vec<serde_json::Value> {
        rs.iter()
            .map(|r| {
                let mut j = json!({
                    "load1": r.load1,
                    "wall": r.wall,
                    "user": r.user,
                    "sys": r.sys,
                    "rss": r.rss,
                    "blocks_read": r.blocks_read,
                    "blocks_written": r.blocks_written,
                });
                for (name, v) in COUNTERS.iter().zip(r.counts.iter().flatten()) {
                    j[*name] = json!(v);
                }
                j
            })
            .collect()
    }

    pub fn main() -> ExitCode {
        let o = parse();
        for b in [&o.before, &o.after] {
            if !b.is_file() {
                eprintln!("ab: {} does not exist", b.display());
                return ExitCode::from(2);
            }
        }
        #[cfg(target_os = "linux")]
        if let Err(e) = enable_subreaper() {
            eprintln!("ab: cannot adopt the processes a run leaves behind: {e}");
            return ExitCode::from(2);
        }
        #[cfg(target_os = "linux")]
        if counters::open().is_none() {
            let level = fs::read_to_string("/proc/sys/kernel/perf_event_paranoid")
                .ok()
                .and_then(|l| l.trim().parse::<i32>().ok());
            match level {
                Some(l) if l > 2 => eprintln!(
                    "ab: the kernel does not allow counting instructions (perf_event_paranoid is {l}). \
                     To allow it until the next reboot:\n\n    sudo sysctl kernel.perf_event_paranoid=2\n"
                ),
                _ => eprintln!(
                    "ab: this machine has no hardware counters, so instructions are not counted"
                ),
            }
        }
        // not /tmp, which may be memory
        let home = env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env::var_os("HOME").expect("HOME")).join(".cache"))
            .join("iets-ab");
        fs::create_dir_all(&home).expect("create the work directory");
        let work = tempfile::tempdir_in(&home).expect("create the work directory");
        let c = Ctx {
            np: nixpkgs(),
            checkout: work.path().join("nixpkgs"),
            work: work.path().to_path_buf(),
            workloads: env::var_os("IETS_BENCH_WORKLOADS")
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/bench/workloads"))
                }),
        };
        let todo: Vec<Scenario> = scenarios(&c)
            .into_iter()
            .filter(|s| o.full || !s.full)
            .filter(|s| o.only.as_ref().is_none_or(|p| s.id.contains(p.as_str())))
            .filter(|s| o.skip.as_ref().is_none_or(|p| !s.id.contains(p.as_str())))
            .collect();
        if todo.is_empty() {
            eprintln!("ab: no scenario matches (try --full for extended scenarios)");
            return ExitCode::from(2);
        }
        if todo.iter().any(|s| s.checkout)
            && let Err(e) = make_checkout(&c.np, &c.checkout, &c.workloads)
        {
            eprintln!("ab: {e}");
            return ExitCode::from(2);
        }
        if todo.iter().any(|s| s.id == "rerun/git-rev")
            && let Err(e) = make_git_workload(&c.np, &c.work)
        {
            eprintln!("ab: {e}");
            return ExitCode::from(2);
        }
        let outpaths = format!(
            "import {np}/ci/eval/outpaths.nix {{ path = {np}; systems = [ builtins.currentSystem ]; }}\n",
            np = c.np
        );
        fs::write(c.work.join("outpaths.nix"), outpaths).expect("write outpaths.nix");

        let mut rows = Vec::new();
        for sc in &todo {
            eprintln!("ab: {}", sc.id);
            match measure(&c, sc, &o) {
                Ok(row) => rows.push(row),
                Err(e) => {
                    eprintln!("ab: {e}");
                    return ExitCode::FAILURE;
                }
            }
        }

        let mut failed = false;
        let mut table: Vec<[String; 5]> = Vec::new();
        let mut coverage: Option<f64> = None;
        let mut json_rows = Vec::new();
        for row in &mut rows {
            if row.status.starts_with("FAILED") {
                json_rows.push(json!({"id": row.id, "status": row.status}));
                table.push([
                    row.id.into(),
                    String::new(),
                    String::new(),
                    String::new(),
                    row.status.replace('\n', " "),
                ]);
                failed = true;
                continue;
            }
            let [Some(wall), Some(mem), instr] = intervals(&row.runs) else {
                unreachable!()
            };
            coverage = Some(coverage.map_or(wall.coverage, |c| c.min(wall.coverage)));
            if o.allow_output_change && row.status == DIFFERS {
                row.status = DIFFERS_ALLOWED.into();
            }
            if let Some(t) = o.threshold {
                let t = 1.0 + t / 100.0;
                let mut slow = Vec::new();
                if wall.lo > t {
                    slow.push("SLOWER");
                }
                if mem.lo > t {
                    slow.push("MORE MEMORY");
                }
                if instr.as_ref().is_some_and(|i| i.lo > t) {
                    slow.push("MORE INSTRUCTIONS");
                }
                if !slow.is_empty() {
                    row.status = [slow.join(", "), row.status.clone()]
                        .join(" ")
                        .trim()
                        .into();
                }
            }
            failed |= !row.status.is_empty() && row.status != DIFFERS_ALLOWED;
            let after = |f: fn(&Run) -> f64| median(&row.runs[1].iter().map(f).collect::<Vec<_>>());
            let change =
                |i: &Interval| format!("{} % [{}, {}]", pct(i.median), pct(i.lo), pct(i.hi));
            let width = |i: &Interval| json!({"median": i.median, "lo": i.lo, "hi": i.hi});
            json_rows.push(json!({
                "id": row.id,
                "status": row.status,
                "rounds": row.runs[1].len(),
                "wall": width(&wall),
                "rss": width(&mem),
                "counters": COUNTERS
                    .iter()
                    .enumerate()
                    .filter(|_| instr.is_some())
                    .map(|(n, name)| {
                        let i = ratios(&row.runs, |r| r.counts.as_ref().map_or(0.0, |c| c[n]));
                        (name.to_string(), width(&i))
                    })
                    .collect::<serde_json::Map<_, _>>(),
                "before": run_json(&row.runs[0]),
                "after": run_json(&row.runs[1]),
            }));
            table.push([
                row.id.into(),
                format!("{:.2} s {}", after(|r| r.wall), change(&wall)),
                instr.as_ref().map(change).unwrap_or_default(),
                format!("{:.2} GB {}", after(|r| r.rss / 1e9), change(&mem)),
                row.status.clone(),
            ]);
        }
        // columns that are empty everywhere, as instructions without counters
        let header = ["scenario", "wall", "instructions", "RSS", "status"];
        let shown: Vec<usize> = (0..header.len())
            .filter(|&c| c < 2 || table.iter().any(|r| !r[c].is_empty()))
            .collect();
        let line = |cells: Vec<&str>| println!("| {} |", cells.join(" | "));
        line(shown.iter().map(|&c| header[c]).collect());
        line(shown.iter().map(|_| "---").collect());
        for r in &table {
            line(shown.iter().map(|&c| r[c].as_str()).collect());
        }
        if let Some(coverage) = coverage {
            println!(
                "\nMinimum nominal coverage per interval at fixed sample sizes is {:.2} % (independent paired ratios with a common median). No adjustment for adaptive stopping or multiple comparisons.",
                coverage * 100.0
            );
        }

        if let Some(path) = &o.json {
            let doc = json!(json_rows);
            let text = serde_json::to_string_pretty(&doc).expect("json");
            if let Err(e) = fs::write(path, text) {
                eprintln!("ab: {}: {e}", path.display());
                failed = true;
            }
        }
        if failed {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        }
    }

    #[cfg(test)]
    mod tests {
        #[cfg(target_os = "linux")]
        use std::os::unix::process::CommandExt;
        #[cfg(target_os = "linux")]
        use std::sync::Mutex;

        use super::*;
        use std::io::Write;

        #[test]
        fn zero_baselines_distinguish_ties_from_increases() {
            let ties = paired_ratio(0.0, 0.0);
            let increase = paired_ratio(0.0, 7.0);
            assert_eq!(ties, 1.0);
            assert_eq!(increase, f64::INFINITY);
            assert_eq!(paired_ratio(7.0, 0.0), 0.0);
            assert_eq!(json!([ties, increase]), json!([1.0, null]));
        }

        #[test]
        fn fatal_cleanup_keeps_its_context_and_only_the_stderr_tail() {
            let mut log = tempfile::tempfile().unwrap();
            let message = "cannot stop the processes it left: injected failure";
            let mut data = b"distant prefix".to_vec();
            data.extend([b'.'; 4096]);
            data.extend(b"last line");
            log.write_all(&data).unwrap();
            let RunError::Cleanup(text) = cleanup_error(message.into(), &log) else {
                panic!("expected fatal cleanup")
            };
            assert!(text.starts_with(message));
            assert!(text.ends_with("last line"));
            assert!(!text.contains("distant prefix"));
        }

        #[test]
        fn a_writer_outside_the_child_tree_can_keep_stdout_open() {
            let (reader, writer) = io::pipe().unwrap();
            let (finished, reading) = mpsc::channel();
            let hasher = thread::spawn(move || hash_output(reader, false, finished));
            assert!(matches!(
                finish_stdout(reading, hasher, Duration::ZERO),
                Err(RunError::Cleanup(_))
            ));
            drop(writer);
        }

        #[test]
        fn stdout_read_failure_after_a_complete_line_is_fatal_to_the_digest() {
            struct Broken;
            impl Read for Broken {
                fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                    Err(io::Error::other("broken reader"))
                }
            }
            let (finished, reading) = mpsc::channel();
            let result = hash_output(b"line\n".as_slice().chain(Broken), true, finished);
            assert_eq!(result.unwrap_err().to_string(), "broken reader");
            reading.try_recv().unwrap();
        }

        #[test]
        fn only_job_rows_may_change_order() {
            let hash = |bytes: &[u8], jobs| hash_output(bytes, jobs, mpsc::channel().0).unwrap();
            let (a, b) = (&b"one\ntwo\n"[..], &b"two\none\n"[..]);
            assert_ne!(hash(a, false), hash(b, false));
            assert_eq!(hash(a, true), hash(b, true));
        }

        #[test]
        fn stats_numbers_are_masked() {
            let mask = |line: &[u8]| {
                let mut line = line.to_vec();
                mask_stats(&mut line);
                line
            };
            let a = mask(br#"{"attr":"x","stats":{"wallMs":12,"allocBytes":3.5},"y":1}"#);
            let b = mask(br#"{"attr":"x","stats":{"wallMs":99,"allocBytes":7},"y":1}"#);
            assert_eq!(a, b);
            let nested = br#"{"meta":{"stats":{"n":4}},"st\u0061ts":{"wallMs":7,"count":8}}"#;
            assert_eq!(
                mask(nested),
                br#"{"meta":{"stats":{"n":4}},"st\u0061ts":{"wallMs":0,"count":8}}"#
            );
            let invalid_utf8 = b"{\"attr\":\"\xff\",\"stats\":{\"wallMs\":8}}";
            assert_eq!(mask(invalid_utf8), invalid_utf8);
            let invalid = br#"{"stats":{"wallMs":8}} trailing"#;
            assert_eq!(mask(invalid), invalid);
            let duplicate = br#"{"stats":{"wallMs":8,"wallMs":9}}"#;
            assert_eq!(mask(duplicate), duplicate);
            assert_ne!(
                a,
                mask(br#"{"attr":"x","stats":{"wallMs":99,"allocBytes":7},"y":2}"#)
            );
        }

        /// Both wait for any child, and `cargo test` runs them in one process.
        #[cfg(target_os = "linux")]
        static CHILDREN: Mutex<()> = Mutex::new(());

        #[cfg(target_os = "linux")]
        #[test]
        fn an_exited_child_is_clean_even_with_no_grace_period() {
            let _alone = CHILDREN.lock().unwrap();
            enable_subreaper().unwrap();
            let child = Command::new("true").spawn().unwrap();
            waitid(
                WaitId::Pid(Pid::from_child(&child)),
                WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
            )
            .unwrap();
            assert!(reap_leftovers(Duration::ZERO).unwrap());
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn a_leftover_process_is_killed_at_the_limit() {
            let _alone = CHILDREN.lock().unwrap();
            enable_subreaper().unwrap();
            let t = Instant::now();
            let parent = Command::new("sh")
                .process_group(0)
                .args(["-c", "sh -c 'printf x; exec sleep 30' & wait"])
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            parent.stdout.unwrap().read_exact(&mut [0]).unwrap();
            assert!(!reap_leftovers(Duration::from_secs(1)).unwrap());
            assert!(t.elapsed() < Duration::from_secs(10));
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn a_failed_run_fails_even_when_sigchld_was_ignored() {
            let _alone = CHILDREN.lock().unwrap();
            // SAFETY: SIG_IGN is a valid disposition.
            unsafe { libc::signal(libc::SIGCHLD, libc::SIG_IGN) };
            enable_subreaper().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let run = run_once(
                Path::new("false"),
                &["eval".into()],
                dir.path(),
                &dir.path().join("stderr"),
            );
            assert!(matches!(run, Err(RunError::Scenario(m)) if m.contains("exit status")));
        }

        #[test]
        fn the_interval_widens_until_it_covers() {
            let xs: Vec<f64> = (1..=6).map(f64::from).collect();
            let i = interval(&xs);
            assert_eq!((i.lo, i.hi), (1.0, 6.0));
            assert!((i.coverage - 0.96875).abs() < 1e-9);
            let xs: Vec<f64> = (1..=9).map(f64::from).collect();
            let i = interval(&xs);
            assert_eq!((i.lo, i.hi, i.median), (2.0, 8.0, 5.0));
        }
    }
}
