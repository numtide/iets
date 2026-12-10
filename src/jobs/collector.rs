//! `--max-memory-size`: nix-eval-jobs's worker restarts. The main process
//! runs one collector thread per `--workers`, each driving a worker
//! process (`iets eval-jobs --worker ...`) through a line protocol; a
//! worker whose peak RSS crosses the limit finishes its instantiation
//! batch, says `restart`, and the collector spawns a fresh one.
//!
//! Collector to worker: `do <JSON attr path>` or `exit`. Worker to
//! collector: `next` when ready for a path; after `do`: `{"attrs":[..]}`
//! for a set to recurse into, `ok` for a skipped node or a queued job, or
//! an error line; job lines at any time (the worker's instantiator prints
//! them once their batch is registered); `restart` last when it leaves.
//! `nix-config`, before the first `next`, when the root flake has a
//! `nixConfig`: a worker is hushed, so the collector gives the warnings
//! that wait for one. `submit-part N`, from a `--submit` worker once its
//! stream closes: one completed worker part stream, and the `N` targets its
//! stream reported as errors that no error line told the collector of (a
//! root that could not be lowered).

use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
#[cfg(unix)]
use std::os::fd::OwnedFd;
#[cfg(unix)]
use std::os::unix::net::UnixStream as WorkerInput;
use std::path::Path;
#[cfg(not(unix))]
use std::process::ChildStdin as WorkerInput;
use std::process::{Child, ChildStdout, Command, ExitStatus, Stdio};
use std::str::from_utf8;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;
use std::{env, fs, thread};

use super::instantiate::Instantiator;
use super::line::{ErrorLine, Job, Line, json_str, json_str_list, split_object, stats_json};
use super::{
    FNV_BASIS, Node, attr_join, error_line, find_along_attr_path, fnv_step, node, validate_names,
};
use crate::argv;
use crate::error::{Error, Result};
use crate::eval::Evaluator;
use crate::ignored;
use crate::log;
use crate::print::{lexicographic_entries, lexicographic_order};
use crate::runtime::Word;
use crate::session::{self, Session};
use crate::sys::process;

pub const MSG_NEXT: &str = "next";
pub const MSG_RESTART: &str = "restart";
pub const MSG_OK: &str = "ok";
pub const MSG_EXIT: &str = "exit";
pub const MSG_DO: &str = "do ";
pub const MSG_NIX_CONFIG: &str = "nix-config";
pub const MSG_SUBMIT_PART: &str = "submit-part ";

pub type Out = Arc<Mutex<Box<dyn Write + Send>>>;

pub fn write_out(out: &Out, line: &[u8]) {
    let mut o = out.lock().unwrap();
    let _ = o.write_all(line);
    let _ = o.write_all(b"\n");
    let _ = o.flush();
}

/// `VmHWM` of this process, in MB (Linux only; 0 elsewhere).
pub fn peak_rss_mb() -> u64 {
    read_peak_rss_mb(&mut String::new())
}

fn read_peak_rss_mb(status: &mut String) -> u64 {
    status.clear();
    fs::File::open("/proc/self/status")
        .and_then(|mut file| file.read_to_string(status))
        .ok()
        .and_then(|_| {
            status
                .lines()
                .find(|l| l.starts_with("VmHWM:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|kb| kb.parse::<u64>().ok())
        })
        .map_or(0, |kb| kb / 1024)
}

/// Callback sink for [`run_worker_with`] so both standard JSON instantiation
/// and `--submit` proto submission share the collector worker loop.
pub trait WorkerSink {
    fn on_job(&mut self, job: Job) -> Result<()>;
    fn on_error(&mut self, _err: &ErrorLine) -> Result<()> {
        Ok(())
    }
    /// The walk stopped on `err` before it was done: what it had not reached
    /// yet is missing, and `finish` comes next.
    fn on_abort(&mut self, _err: &Error) {}
    fn finish(self) -> Result<()>;
}

struct JsonWorkerSink<'a> {
    inst: Option<Instantiator>,
    out: &'a Out,
}

impl WorkerSink for JsonWorkerSink<'_> {
    fn on_job(&mut self, job: Job) -> Result<()> {
        let line = Line::Job(job);
        match &self.inst {
            Some(i) => i.push(line),
            None => write_out(self.out, &line.render()),
        }
        Ok(())
    }

    fn finish(self) -> Result<()> {
        if let Some(inst) = self.inst {
            inst.finish()?;
        }
        Ok(())
    }
}

/// The worker side (worker.cc:worker): serve `do` requests from stdin until
/// `exit` or the memory limit.
pub fn run_worker(
    ev: &mut Evaluator,
    root: Word,
    inst: Option<Instantiator>,
    max_memory_mb: u64,
    out: &Out,
) -> Result<()> {
    run_worker_with(ev, root, max_memory_mb, out, JsonWorkerSink { inst, out })
}

/// Like [`run_worker`], routing evaluated jobs and errors through a custom
/// [`WorkerSink`] (used by `--submit --max-memory-size` workers).
pub fn run_worker_with<S: WorkerSink>(
    ev: &mut Evaluator,
    root: Word,
    max_memory_mb: u64,
    out: &Out,
    mut sink: S,
) -> Result<()> {
    let stop = serve_commands(ev, root, max_memory_mb, out, &mut sink);
    if let Err(e) = &stop {
        sink.on_abort(e);
    }
    let finished = sink.finish();
    let stop = match stop {
        Ok(stop) => stop,
        Err(e) => {
            if let Err(f) = finished {
                f.report();
            }
            return Err(e);
        }
    };
    match stop {
        Stop::Done => finished?,
        Stop::Restart => {
            finished?;
            write_out(out, MSG_RESTART.as_bytes());
        }
        // the collector stops reading at this line, so what the sink still
        // had to send went before it; the line says why the run failed, and
        // a sink that could not finish is this worker's own failure
        Stop::Fatal(line) => {
            write_out(out, &line);
            finished?;
        }
    }
    Ok(())
}

/// Why [`serve_commands`] returned.
enum Stop {
    /// The collector sent `exit` or closed the pipe.
    Done,
    /// The peak RSS crossed `--max-memory-size`.
    Restart,
    /// An attribute failed fatally; its error line is the last response.
    Fatal(Vec<u8>),
}

fn serve_commands<S: WorkerSink>(
    ev: &mut Evaluator,
    root: Word,
    max_memory_mb: u64,
    out: &Out,
    sink: &mut S,
) -> Result<Stop> {
    let stdin = io::stdin();
    let mut lines = stdin.lock().lines();
    let mut status = String::new();
    let opts = ev.session().jobs.config().opts;
    loop {
        write_out(out, MSG_NEXT.as_bytes());
        let Some(cmd) = lines.next() else {
            break;
        };
        let cmd = cmd.map_err(|e| Error::io("reading worker command", e))?;
        if cmd == MSG_EXIT {
            break;
        }
        let Some(js) = cmd.strip_prefix(MSG_DO) else {
            return Err(Error::Protocol(format!(
                "worker error: received invalid command '{cmd}'"
            )));
        };
        let path: Vec<String> = serde_json::from_str(js)
            .map_err(|e| Error::Protocol(format!("worker error: bad path: {e}")))?;
        let hash = path
            .iter()
            .fold(FNV_BASIS, |h, n| fnv_step(h, n.as_bytes()));
        let depth = path.len() as u32;
        let response: Vec<u8> = if depth == opts.chunk_depth && !opts.admit(hash, depth, false) {
            MSG_OK.into()
        } else {
            let (t, alloc) = (Instant::now(), ev.arena.bytes_allocated);
            let r = find_along_attr_path(ev, root, &path).and_then(|v| node(ev, v, &path, hash));
            let stats = stats_json(
                t.elapsed().as_millis() as u64,
                ev.arena.bytes_allocated.saturating_sub(alloc) as u64,
            );
            match r {
                Ok(Node::Job(mut job)) => {
                    job.extra.insert("stats".into(), stats);
                    sink.on_job(job)?;
                    MSG_OK.into()
                }
                Ok(Node::Recurse(attrs)) => {
                    validate_names(ev, attrs.attrs()).map_err(Error::Eval)?;
                    let at_boundary = opts.chunks > 1 && depth + 1 == opts.chunk_depth;
                    let names = if at_boundary {
                        let selected = attrs.iter().filter(|a| {
                            let name = ev.interner.name_str(a.sym);
                            opts.admit(fnv_step(hash, name.as_bytes()), depth + 1, false)
                        });
                        json_str_list(
                            lexicographic_entries(ev, selected)
                                .map(|a| ev.interner.name_str(a.sym)),
                        )
                    } else {
                        json_str_list(
                            lexicographic_order(ev, attrs).map(|a| ev.interner.name_str(a.sym)),
                        )
                    };
                    let mut v = b"{\"attr\":".to_vec();
                    v.extend(json_str(&attr_join(&path)));
                    v.extend_from_slice(b",\"attrPath\":");
                    v.extend(json_str_list(path.iter()));
                    v.extend_from_slice(b",\"attrs\":");
                    v.extend(names);
                    v.push(b'}');
                    v
                }
                Ok(Node::Skip) => MSG_OK.into(),
                Err(_) if !opts.admit(hash, depth, true) => MSG_OK.into(),
                Err(e) => {
                    let mut line = error_line(ev, &path, &e);
                    line.stats = Some(stats);
                    sink.on_error(&line)?;
                    if line.fatal {
                        return Ok(Stop::Fatal(line.render()));
                    }
                    line.render()
                }
            }
        };
        write_out(out, &response);
        // 0 is no limit, as it is for the command that starts workers
        if max_memory_mb > 0 && read_peak_rss_mb(&mut status) > max_memory_mb {
            return Ok(Stop::Restart);
        }
    }
    Ok(Stop::Done)
}

pub type Sink = Arc<Mutex<Box<dyn FnMut(Line) + Send>>>;

struct State {
    todo: Vec<VecDeque<Vec<String>>>,
    active: usize,
    failed: Option<String>,
    /// What the `N` of the workers' `submit-part N` lines added up to.
    submit_errors: u64,
    /// Completed `--submit` worker part streams (`submit-part N` lines).
    submit_parts: u32,
}

/// Result of [`run_collector`], preserving worker submit counts even when a
/// worker fails so the closing run-end stream reports the exact number of
/// worker part streams that completed.
pub struct CollectorOutcome {
    pub result: Result<()>,
    pub submit_errors: u64,
    pub submit_parts: u32,
}

type Shared = (Mutex<State>, Condvar);

enum Control {
    Next,
    Restart,
    Ok,
    Attrs(Vec<String>),
    Error(Line),
}

struct Reap(Child);

impl Drop for Reap {
    fn drop(&mut self) {
        let _ = self.0.wait();
    }
}

struct Proc {
    to: WorkerInput,
    from: BufReader<ChildStdout>,
    // Close both pipes before waiting, including on protocol errors.
    child: Reap,
}

impl Proc {
    fn piped(command: &mut Command) -> io::Result<Proc> {
        // UnixStream writes return EPIPE even with the CLI's default SIGPIPE
        // disposition. A worker can exit while the collector sends its frame.
        #[cfg(unix)]
        let to = {
            let (to, stdin) = WorkerInput::pair()?;
            // Darwin's socketpair does not inherit SO_NOSIGPIPE.
            #[cfg(target_vendor = "apple")]
            rustix::net::sockopt::set_socket_nosigpipe(&to, true)?;
            command.stdin(OwnedFd::from(stdin));
            to
        };
        #[cfg(not(unix))]
        command.stdin(Stdio::piped());
        let mut child = Reap(command.stdout(Stdio::piped()).spawn()?);
        #[cfg(not(unix))]
        let to = child.0.stdin.take().expect("piped child stdin");
        let from =
            BufReader::with_capacity(1 << 20, child.0.stdout.take().expect("piped child stdout"));
        Ok(Proc { to, from, child })
    }

    fn start(exe: &Path, args: &[String]) -> io::Result<Proc> {
        Self::piped(
            Command::new(exe)
                .arg("eval-jobs")
                .arg("--worker")
                .env("IETS_SESSION_ID", log::session_id())
                .args(args.iter().map(|a| argv::os(a)))
                .stderr(Stdio::inherit()),
        )
    }

    /// `private` arguments hold what stdin or a file held, which goes
    /// through the startup pipe: the process table shows every process's
    /// arguments to any user.
    fn spawn(args: &[String], private: bool) -> Result<Proc> {
        Session::current()
            .jobs
            .spawned
            .fetch_add(1, Ordering::Relaxed);
        let exe = env::current_exe().map_err(|e| Error::io("current_exe", e))?;
        let from_pipe = || {
            Self::start(&exe, &[argv::WORKER_ARGS_FROM_PIPE.to_string()])
                .map_err(|e| Error::io("spawning worker process", e))
        };
        let mut proc = if private {
            from_pipe()?
        } else {
            match Self::start(&exe, args) {
                Ok(proc) => return Ok(proc),
                Err(e)
                    if e.kind() == io::ErrorKind::ArgumentListTooLong
                        // CreateProcessW reports ERROR_FILENAME_EXCED_RANGE for an overlong command.
                        || (cfg!(windows) && e.raw_os_error() == Some(206))
                        || e.kind() == io::ErrorKind::InvalidInput =>
                {
                    from_pipe()?
                }
                Err(e) => return Err(Error::io("spawning worker process", e)),
            }
        };
        {
            let mut pipe = BufWriter::new(&mut proc.to);
            serde_json::to_writer(&mut pipe, args)
                .map_err(io::Error::other)
                .and_then(|_| pipe.write_all(b"\n"))
                .and_then(|_| pipe.flush())
                .map_err(|e| Error::io("sending worker arguments", e))?;
        }
        Ok(proc)
    }

    fn send(&mut self, line: &str) -> Result<()> {
        self.to
            .write_all(line.as_bytes())
            .and_then(|_| self.to.write_all(b"\n"))
            .and_then(|_| self.to.flush())
            .map_err(|e| Error::io("writing to worker", e))
    }

    /// nix-eval-jobs.cc:handleBrokenWorkerPipe: what a dead worker means.
    fn exit_error(what: &str, status: io::Result<ExitStatus>) -> Error {
        Error::Protocol(match status {
            Ok(st) if st.code() == Some(1) => format!(
                "while {what}, evaluation worker exited with exit code 1, (possible infinite recursion)"
            ),
            Ok(st) if process::signal(&st) == Some(9) => format!(
                "while {what}, evaluation worker got killed by SIGKILL, maybe memory limit reached?"
            ),
            Ok(st) => match process::signal(&st) {
                Some(s) => format!("while {what}, evaluation worker crashed with signal {s}"),
                None => format!(
                    "while {what}, evaluation worker exited with {}",
                    st.code().unwrap_or(-1)
                ),
            },
            Err(e) => format!("while {what}, waitpid for evaluation worker failed: {e}"),
        })
    }

    /// The next control line; job lines on the way go to `sink`.
    fn read_control(&mut self, sink: &Sink, shared: &Shared, what: &str) -> Result<Control> {
        let mut buf = Vec::new();
        loop {
            if !read_line(&mut self.from, &mut buf)? {
                return Err(Self::exit_error(what, self.child.0.wait()));
            }
            if count_submit_line(&buf, shared)? {
                continue;
            }
            match buf.as_slice() {
                b"next" => return Ok(Control::Next),
                b"restart" => return Ok(Control::Restart),
                b"ok" => return Ok(Control::Ok),
                b"nix-config" => ignored::nix_config_seen(),
                s if s.first() == Some(&b'{') => {
                    let fields = split_object(s).map_err(|e| {
                        Error::Protocol(format!(
                            "Received invalid JSON from worker: {e}\n json: '{}'",
                            String::from_utf8_lossy(s)
                        ))
                    })?;
                    if let Some((_, raw)) = fields.iter().find(|(k, _)| k == "attrs") {
                        let names: Vec<String> = serde_json::from_slice(raw).map_err(|e| {
                            Error::Protocol(format!("Received invalid JSON from worker: {e}"))
                        })?;
                        return Ok(Control::Attrs(names));
                    }
                    if !fields.iter().any(|(k, _)| k == "attr") {
                        let msg = fields
                            .iter()
                            .find(|(k, _)| k == "error")
                            .and_then(|(_, raw)| serde_json::from_slice::<String>(raw).ok())
                            .unwrap_or_default();
                        return Err(Error::Protocol(format!("worker error: {msg}")));
                    }
                    let line = Line::from_fields(fields)?;
                    match line {
                        Line::Error(_) => return Ok(Control::Error(line)),
                        Line::Job(_) => (sink.lock().unwrap())(line),
                    }
                }
                other => {
                    return Err(Error::Protocol(format!(
                        "worker error: unexpected line '{}'",
                        String::from_utf8_lossy(other)
                    )));
                }
            }
        }
    }

    /// Reads the job lines a leaving worker still prints, then reaps it.
    fn drain(mut self, sink: &Sink, shared: &Shared) -> Result<()> {
        drop(self.to);
        let mut buf = Vec::new();
        while read_line(&mut self.from, &mut buf)? {
            if count_submit_line(&buf, shared)? {
                continue;
            }
            if buf.first() == Some(&b'{') {
                let fields = split_object(&buf)?;
                if let [(key, raw)] = fields.as_slice()
                    && key == "error"
                    && let Ok(msg) = serde_json::from_slice::<String>(raw)
                {
                    return Err(Error::Protocol(format!("worker error: {msg}")));
                }
                let line = Line::from_fields(fields)?;
                (sink.lock().unwrap())(line);
            }
        }
        // A worker can close its pipe before a queued job has been emitted.
        let status = self.child.0.wait();
        if status.as_ref().is_ok_and(ExitStatus::success) {
            Ok(())
        } else {
            Err(Self::exit_error("retiring worker process", status))
        }
    }
}

/// Records a `submit-part N` line, a finished part and the `N` errors only
/// its stream knew of, on the run's counts; returns `false` for any other line.
fn count_submit_line(line: &[u8], shared: &Shared) -> Result<bool> {
    let Some(n) = line.strip_prefix(MSG_SUBMIT_PART.as_bytes()) else {
        return Ok(false);
    };
    let n: u64 = from_utf8(n)
        .ok()
        .and_then(|n| n.parse().ok())
        .ok_or_else(|| {
            Error::Protocol(format!(
                "worker error: bad line '{}'",
                String::from_utf8_lossy(line)
            ))
        })?;
    let mut st = shared.0.lock().unwrap();
    st.submit_parts = st.submit_parts.saturating_add(1);
    st.submit_errors += n;
    Ok(true)
}

/// The next line without its newline; false at the end of the stream.
fn read_line(from: &mut impl BufRead, buf: &mut Vec<u8>) -> Result<bool> {
    buf.clear();
    let n = from
        .read_until(b'\n', buf)
        .map_err(|e| Error::io("reading from worker", e))?;
    if buf.last() == Some(&b'\n') {
        buf.pop();
    }
    Ok(n > 0)
}

fn next_job(shared: &Shared, worker: usize) -> Option<Vec<String>> {
    let (lock, cv) = shared;
    let mut st = lock.lock().unwrap();
    loop {
        if st.failed.is_some() {
            return None;
        }
        // Walk our subtree first. A free worker takes the oldest job from the longest queue.
        let path = st.todo[worker]
            .pop_back()
            .or_else(|| st.todo.iter_mut().max_by_key(|q| q.len())?.pop_front());
        if let Some(p) = path {
            st.active += 1;
            return Some(p);
        }
        if st.active == 0 {
            return None;
        }
        st = cv.wait(st).unwrap();
    }
}

fn collector(
    shared: &Shared,
    worker: usize,
    args: &[String],
    private: bool,
    sink: &Sink,
) -> Result<()> {
    let mut proc: Option<Proc> = None;
    loop {
        let Some(path) = next_job(shared, worker) else {
            if let Some(mut p) = proc.take() {
                // A worker whose pending status is `restart` is leaving on its own.
                if !matches!(
                    p.read_control(sink, shared, "checking worker process")?,
                    Control::Restart
                ) {
                    p.send(MSG_EXIT)?;
                }
                p.drain(sink, shared)?;
            }
            return Ok(());
        };
        loop {
            let p = match proc {
                Some(ref mut p) => p,
                None => proc.insert(Proc::spawn(args, private)?),
            };
            match p.read_control(sink, shared, "checking worker process")? {
                Control::Next => break,
                Control::Restart => {
                    if let Some(old) = proc.take() {
                        old.drain(sink, shared)?;
                    }
                }
                _ => {
                    return Err(Error::Protocol(
                        "worker error: unexpected response while idle".into(),
                    ));
                }
            }
        }
        let Some(p) = proc.as_mut() else {
            return Err(Error::Protocol("worker error: no worker process".into()));
        };
        let joined = attr_join(&path);
        p.send(&format!(
            "{MSG_DO}{}",
            String::from_utf8_lossy(&json_str_list(path.iter()))
        ))?;
        let what = format!("reading result for attrPath '{joined}'");
        let new_attrs: Vec<Vec<String>> = match p.read_control(sink, shared, &what)? {
            Control::Ok => Vec::new(),
            Control::Attrs(names) => names
                .into_iter()
                .map(|n| {
                    let mut p = path.clone();
                    p.push(n);
                    p
                })
                .collect(),
            Control::Error(line) => {
                let fatal = matches!(&line, Line::Error(e) if e.fatal);
                let text = match &line {
                    Line::Error(e) => e.error.clone(),
                    Line::Job(_) => String::new(),
                };
                (sink.lock().unwrap())(line);
                if fatal {
                    return Err(Error::Protocol(text));
                }
                Vec::new()
            }
            _ => {
                return Err(Error::Protocol(format!(
                    "worker error: unexpected status for '{joined}'"
                )));
            }
        };
        let (lock, cv) = shared;
        let mut st = lock.lock().unwrap();
        st.active -= 1;
        st.todo[worker].extend(new_attrs.into_iter().rev());
        cv.notify_all();
    }
}

/// nix-eval-jobs.cc:main's collector threads: `workers` of them, each with
/// its own worker process, until the tree is walked. Every line reaches
/// `sink` in completion order. `private` arguments start each worker through
/// its startup pipe (`Proc::spawn`).
pub fn run_collector(
    args: &[String],
    private: bool,
    workers: usize,
    sink: Sink,
) -> CollectorOutcome {
    let workers = workers.max(1);
    let mut todo = vec![VecDeque::new(); workers];
    todo[0].push_back(Vec::new());
    let shared: Shared = (
        Mutex::new(State {
            todo,
            active: 0,
            failed: None,
            submit_errors: 0,
            submit_parts: 0,
        }),
        Condvar::new(),
    );
    thread::scope(|s| {
        for worker in 0..workers {
            let shared = &shared;
            let sink = &sink;
            s.spawn(session::bind(move || {
                if let Err(e) = collector(shared, worker, args, private, sink) {
                    let (lock, cv) = &shared;
                    let mut st = lock.lock().unwrap();
                    st.failed.get_or_insert(e.to_string());
                    cv.notify_all();
                }
            }));
        }
    });
    let st = shared.0.lock().unwrap();
    CollectorOutcome {
        result: match &st.failed {
            Some(e) => Err(Error::Protocol(e.clone())),
            None => Ok(()),
        },
        submit_errors: st.submit_errors,
        submit_parts: st.submit_parts,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::sys::tty;

    #[test]
    fn a_worker_that_closes_stdin_cannot_signal_the_collector() {
        if env::var_os("IETS_TEST_WORKER_PIPE").is_some() {
            tty::restore_sigpipe();
            let mut worker = Proc::piped(Command::new("sh").args(["-c", "exit 23"])).unwrap();
            assert_eq!(worker.child.0.wait().unwrap().code(), Some(23));
            assert!(worker.send(MSG_EXIT).is_err());
            return;
        }
        let out = Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "jobs::collector::tests::a_worker_that_closes_stdin_cannot_signal_the_collector",
            ])
            .env("IETS_TEST_WORKER_PIPE", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
    }

    #[test]
    fn retirement_preserves_the_worker_diagnostic() {
        let mut command = Command::new("sh");
        command.args(["-c", r#"printf '%s\n' '{"error":"flush failed"}'; exit 1"#]);
        let worker = Proc::piped(&mut command).unwrap();
        let sink: Sink = Arc::new(Mutex::new(Box::new(|_| panic!("unexpected job"))));
        let err = worker.drain(&sink, &shared()).unwrap_err();
        assert!(err.to_string().contains("worker error: flush failed"));
    }

    fn shared() -> Shared {
        let st = State {
            todo: Vec::new(),
            active: 0,
            failed: None,
            submit_errors: 0,
            submit_parts: 0,
        };
        (Mutex::new(st), Condvar::new())
    }

    /// A `--submit` worker's completed part and target errors reach the run's
    /// counts once, whether reported before `restart` or while draining.
    #[test]
    fn a_leaving_worker_adds_its_submit_errors() {
        let mut command = Command::new("sh");
        command.args(["-c", "printf 'submit-part 2\\nrestart\\nsubmit-part 1\\n'"]);
        let mut worker = Proc::piped(&mut command).unwrap();
        let sink: Sink = Arc::new(Mutex::new(Box::new(|_| panic!("unexpected job"))));
        let shared = shared();
        let control = worker.read_control(&sink, &shared, "testing").unwrap();
        assert!(matches!(control, Control::Restart));
        worker.drain(&sink, &shared).unwrap();
        let st = shared.0.lock().unwrap();
        assert_eq!(st.submit_parts, 2);
        assert_eq!(st.submit_errors, 3);
    }

    #[test]
    fn unsuccessful_retirement_after_stdout_eof() {
        let worker =
            Proc::piped(Command::new("sh").args(["-c", "exec 1>&-; read -r reply; exit 23"]))
                .unwrap();
        let sink: Sink = Arc::new(Mutex::new(Box::new(|_| panic!("unexpected job"))));
        let err = worker.drain(&sink, &shared()).unwrap_err();
        assert!(err.to_string().contains("evaluation worker exited with 23"));
    }
}
