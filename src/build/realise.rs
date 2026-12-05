//! Builds during evaluation (import from derivation).
//!
//! Build threads own the builder connections. The evaluator posts
//! derivations, and only the demand path waits. Each derivation is built at
//! most once per run, and its verdict, a failure too, is kept.
//!
//! The worker protocol is serial per connection, so a post that finds every
//! thread busy starts another one, up to [`MAX_CONNECTIONS`]. The connections
//! split `max-jobs` between them: a thread takes that share of the queue as
//! one build op, so a verdict does not wait for the whole queue, and no
//! more builds run than the setting allows. All connections share one
//! renderer.
//!
//! A helper fiber can post a build the program never reaches. Its output is
//! held back until the demand path waits for it (`Claims`).
//!
//! An output the builder keeps in a store of its own is copied into the
//! outputs cache (`build::outputs`) before its verdict is published.
//!
//! The default handle is off, so a library, test or fuzzer evaluator never
//! builds (`EvalConfig::builds`).

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, Builder as ThreadBuilder};
use std::{fs, mem, result, slice};

use crate::build::executor::Places;
use crate::build::outputs::{self, Pulled};
use crate::build::render::Style;
use crate::build::upload::{StreamUpload, Uploader};
use crate::build::{Dispatcher, Heartbeat, Outcome, Reporter, Target};
use crate::error::{Error, Result};
use crate::eval::Evaluator;
use crate::parallel::sched::Task;
use crate::provenance::Provenance;
use crate::remote::worker::{Options, Transport};
use crate::store::path::StorePath;
use crate::{config, session, settings};

/// The daemon forks per connection, and more than this contend on its
/// database (`remote::closure`).
pub const MAX_CONNECTIONS: usize = 8;

/// Where an import builds.
#[derive(Clone, Debug, Default)]
pub enum Builder {
    /// The `builder` setting, else nix.conf's `store`.
    #[default]
    Configured,
    /// `--builder`: a URL or a machine line.
    Url(String),
    /// The command's own store, with every parameter its URL had. Its
    /// display name, [`Transport::uri`], drops the SSH ones.
    Transport(Transport),
}

/// What became of one derivation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Every output is valid on the builder.
    Built,
    /// The build failed, with the builder's reason.
    Failed(String),
    /// The builder could not be asked: no connection, or it broke.
    Unreachable(String),
}

/// What the evaluation asks a builder for.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Want {
    /// One output of a derivation, at the path it is known to get: built,
    /// and copied from a builder with a store of its own. Each output has its
    /// own verdict, so a missing `dev` does not fail an import of `out`.
    Output { drv: StorePath, path: StorePath },
    /// A reference of a copied output, copied. Its name may end in `.drv`.
    Copy(StorePath),
}

impl Want {
    /// The derivation, for the renderer and the claims.
    fn drv(&self) -> Option<&StorePath> {
        match self {
            Want::Output { drv, .. } => Some(drv),
            Want::Copy(_) => None,
        }
    }
}

/// A connection broke during a build op: the verdicts known by then, one
/// per want or none, and the error.
pub struct Broken {
    pub done: Vec<Option<Verdict>>,
    pub error: Error,
}

impl From<Error> for Broken {
    fn from(error: Error) -> Broken {
        Broken {
            done: Vec::new(),
            error,
        }
    }
}

/// A helper task that gave cells up for builds.
struct Retry(Task);

// SAFETY: the scheduler hands a task from worker to worker as it is.
unsafe impl Send for Retry {}

/// One verdict per want, in order, or what a broken connection knew.
pub type Built = result::Result<Vec<Verdict>, Broken>;

/// One builder connection, [`Store`] outside of tests.
pub trait Build {
    fn build(&mut self, wants: &[Want]) -> Built;
}

/// Opens a connection, once per build thread.
pub type Open = Arc<dyn Fn() -> Result<Box<dyn Build>> + Send + Sync>;

#[derive(Default)]
struct State {
    /// `None` until the verdict.
    drvs: HashMap<Want, Option<Verdict>>,
    /// Posted, not taken yet.
    queue: VecDeque<Want>,
    open: Option<Open>,
    alive: usize,
    idle: usize,
    connected: usize,
    /// Threads opening a connection, which may yet succeed.
    opening: usize,
    /// Set once the builder refused a connection.
    limit: Option<usize>,
    /// The wants a thread takes at once, 0 for the whole queue, and the
    /// most threads, 0 for [`MAX_CONNECTIONS`] ([`split`]).
    share: usize,
    most: usize,
    /// Helper tasks to run again once their builds have a verdict.
    retries: Vec<(Vec<Want>, Retry)>,
    closed: bool,
    /// Why nothing can be built any more.
    dead: Option<String>,
}

impl State {
    /// The most build threads: what `max-jobs` and the builder allow.
    fn most(&self) -> usize {
        let most = match self.most {
            0 => MAX_CONNECTIONS,
            n => n,
        };
        self.limit.unwrap_or(most).min(most)
    }

    /// Stops all building, and fails what is queued.
    fn kill(&mut self, why: &str) {
        self.dead.get_or_insert_with(|| why.to_string());
        for d in mem::take(&mut self.queue) {
            self.drvs
                .insert(d, Some(Verdict::Unreachable(why.to_string())));
        }
    }
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    /// A verdict was published.
    done: Condvar,
    /// New work, or closed.
    work: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Shared on clone. The default one is off.
#[derive(Clone, Default)]
pub struct Realiser(Arc<Owner>);

/// Joins the threads when the last handle drops.
#[derive(Default)]
struct Owner {
    shared: Arc<Shared>,
    on: bool,
    builder: Builder,
    /// The command's `SetOptions`, else nix.conf's.
    options: Option<Options>,
    /// What the copied outputs this run reads reference.
    copied: Mutex<HashSet<StorePath>>,
    /// Lets a run that copied nothing skip the lock.
    copies: AtomicBool,
    claims: Arc<Claims>,
    closures: Mutex<Closures>,
    /// `max-jobs`, which the connections split between them ([`split`]).
    /// 0 until the first opener.
    jobs: AtomicUsize,
}

/// The closures pure evaluation may read (`builtins::store_hooks::allowed`).
#[derive(Default)]
pub struct Closures {
    /// Realised outputs whose closure is not allowed yet.
    pub pending: Vec<StorePath>,
    /// The paths whose references are allowed.
    pub walked: HashSet<StorePath>,
}

/// The derivations the demand path waited for, and the renderer all
/// connections share. A build nobody claimed prints nothing
/// (`Renderer::park`).
#[derive(Default)]
struct Claims(Mutex<ClaimState>);

#[derive(Default)]
struct ClaimState {
    claimed: HashSet<StorePath>,
    board: Option<Board>,
    /// The evaluation is over: no connection opens, nothing prints.
    closed: bool,
}

impl Claims {
    fn lock(&self) -> MutexGuard<'_, ClaimState> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A reporter on the shared renderer, made with the first connection.
    fn reporter(&self) -> Result<Reporter> {
        let mut s = self.lock();
        if s.closed {
            return Err(Error::Protocol("the evaluation is over".into()));
        }
        let board = s.board.get_or_insert_with(|| {
            let reporter = Reporter::new(Style::detect());
            Board {
                _heartbeat: reporter.heartbeat(),
                reporter,
            }
        });
        Ok(board.reporter.share())
    }

    /// Holds back the output of the unclaimed `drvs`.
    fn park(&self, drvs: &[StorePath]) {
        let s = self.lock();
        if let Some(board) = &s.board {
            let unclaimed = drvs.iter().filter(|d| !s.claimed.contains(*d));
            board.reporter.park(unclaimed.map(ToString::to_string));
        }
    }

    /// Releases the output of `drvs`.
    fn claim<'a>(&self, drvs: impl IntoIterator<Item = &'a StorePath>) {
        let mut s = self.lock();
        for d in drvs {
            if s.claimed.insert(d.clone())
                && let Some(board) = &s.board
            {
                board.reporter.claim(&d.to_string());
            }
        }
    }

    /// Finishes the renderer and seals it: a build still running, which
    /// nobody waits for, says nothing more, and no connection opens.
    fn close(&self) {
        let board = {
            let mut s = self.lock();
            s.closed = true;
            s.board.take()
        };
        // not under the lock: the renderer writes
        if let Some(board) = board {
            board.reporter.seal();
        }
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        self.shared.close();
        self.claims.close();
    }
}

impl Shared {
    /// Stops new builds. A build still running is one nobody waits for: the
    /// demand path waits for the verdicts of a whole batch. It is not
    /// waited for either. Its thread ends with its build op, and the daemon
    /// cancels the build when the process exits.
    fn close(&self) {
        let open = {
            let mut s = self.lock();
            s.closed = true;
            s.kill("the evaluation is over");
            s.open.take()
        };
        self.work.notify_all();
        self.done.notify_all();
        drop(open);
    }
}

impl Realiser {
    pub fn new(on: bool, builder: Builder, options: Option<Options>) -> Realiser {
        Realiser(Arc::new(Owner {
            shared: Arc::default(),
            on,
            builder,
            options,
            copied: Mutex::default(),
            copies: AtomicBool::new(false),
            claims: Arc::default(),
            closures: Mutex::default(),
            jobs: AtomicUsize::new(0),
        }))
    }

    /// `out` was realised: its closure is allowed when a read needs it.
    pub fn realised(&self, out: StorePath) {
        let mut c = self.closures();
        if !c.walked.contains(&out) {
            c.pending.push(out);
        }
    }

    /// Held while the closures of the realised outputs are allowed, so a
    /// read that finds the walk taken waits for it.
    pub fn closures(&self) -> MutexGuard<'_, Closures> {
        self.0.closures.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// This run reads `pulled` from the outputs cache.
    pub fn note_copy(&self, pulled: &Pulled) {
        let mut copied = self.0.copied.lock().unwrap_or_else(|e| e.into_inner());
        copied.extend(pulled.references.iter().cloned());
        self.0.copies.store(true, Ordering::Release);
    }

    /// Whether this run reads anything from the outputs cache. Cheap: every
    /// path read asks.
    #[inline]
    pub fn reads_pulled(&self) -> bool {
        self.0.copies.load(Ordering::Acquire)
    }

    /// Whether a path read from the outputs cache references `path`.
    pub fn in_a_pulled_closure(&self, path: &StorePath) -> bool {
        let copied = || self.0.copied.lock().unwrap_or_else(|e| e.into_inner());
        self.reads_pulled() && copied().contains(path)
    }

    pub fn builds(&self) -> bool {
        self.0.on
    }

    #[cfg(test)]
    pub(crate) fn builder(&self) -> &Builder {
        &self.0.builder
    }

    /// Ends the builds of the evaluation while the evaluator lives on, for a
    /// command that then builds with a renderer of its own.
    pub fn close(&self) {
        self.0.shared.close();
        self.0.claims.close();
    }

    /// A helper `task` gave cells up for `wants`. It is handed back once
    /// they all have a verdict: now, or to the demand path in [`wait`].
    ///
    /// [`wait`]: Realiser::wait
    pub fn retry(&self, wants: Vec<Want>, task: Task) -> Option<Task> {
        let mut s = self.0.shared.lock();
        if wants.iter().all(|w| matches!(s.drvs.get(w), Some(Some(_)))) {
            return Some(task);
        }
        // a task that gives up again waits for all it gave up for
        match s.retries.iter_mut().find(|(_, t)| t.0 == task) {
            Some((known, _)) => known.extend(wants),
            None => s.retries.push((wants, Retry(task))),
        }
        None
    }

    pub fn known(&self, want: &Want) -> Option<Verdict> {
        self.0.shared.lock().drvs.get(want)?.clone()
    }

    /// Queues `drvs` without waiting. `open` is called at most once per run.
    pub fn post(&self, drvs: &[Want], open: impl FnOnce() -> Open) {
        let shared = &self.0.shared;
        let mut guard = shared.lock();
        let s = &mut *guard;
        let mut queued = false;
        for d in drvs {
            let Entry::Vacant(slot) = s.drvs.entry(d.clone()) else {
                continue;
            };
            let refused = match &s.dead {
                _ if !self.0.on => Some("this evaluation was given no builder"),
                Some(why) => Some(why.as_str()),
                None => None,
            };
            if let Some(why) = refused {
                slot.insert(Some(Verdict::Unreachable(why.to_string())));
                continue;
            }
            slot.insert(None);
            s.queue.push_back(d.clone());
            queued = true;
        }
        if !queued {
            return;
        }
        s.open.get_or_insert_with(open);
        if let jobs @ 1.. = self.0.jobs.load(Ordering::Relaxed) {
            (s.share, s.most) = split(jobs);
        }
        staff(shared, s);
    }

    /// Posts `drvs` and blocks for their verdicts. Demand path only.
    /// Meanwhile `again` gets each task of [`Realiser::retry`] whose builds
    /// are done, so what is behind an import is found while this waits.
    // never inlined into a function that forces: it blocks the fiber's
    // thread (ARCHITECTURE.md, "Changing the evaluator")
    #[inline(never)]
    pub fn wait(
        &self,
        drvs: &[Want],
        open: impl FnOnce() -> Open,
        mut again: impl FnMut(Task),
    ) -> Vec<Verdict> {
        self.0.claims.claim(drvs.iter().filter_map(Want::drv));
        self.post(drvs, open);
        let shared = &self.0.shared;
        let mut s = shared.lock();
        // what the evaluation waits for goes before what a helper posted
        for d in drvs.iter().rev() {
            if let Some(i) = s.queue.iter().position(|q| q == d) {
                let w = s.queue.remove(i).expect("in range");
                s.queue.push_front(w);
            }
        }
        loop {
            let State {
                retries,
                drvs: known,
                ..
            } = &mut *s;
            let built = |ws: &[Want]| ws.iter().all(|w| matches!(known.get(w), Some(Some(_))));
            for (_, t) in retries.extract_if(.., |(ws, _)| built(ws)) {
                again(t.0);
            }
            let all: Option<Vec<Verdict>> = drvs.iter().map(|d| s.drvs.get(d)?.clone()).collect();
            match all {
                Some(v) => return v,
                None => s = shared.done.wait(s).unwrap_or_else(|e| e.into_inner()),
            }
        }
    }
}

/// Updates the counters and wakes the waiters however a thread ends.
struct Leave<'a> {
    shared: &'a Arc<Shared>,
    connected: bool,
    opening: bool,
    /// The batch this thread builds. A panic fails it, and what is queued,
    /// but not what the other threads build.
    batch: Vec<Want>,
}

impl Drop for Leave<'_> {
    fn drop(&mut self) {
        let mut s = self.shared.lock();
        s.alive -= 1;
        s.connected -= usize::from(self.connected);
        s.opening -= usize::from(self.opening);
        if thread::panicking() {
            let why = "a build thread panicked";
            for w in mem::take(&mut self.batch) {
                s.drvs.insert(w, Some(Verdict::Unreachable(why.into())));
            }
            s.kill(why);
        }
        self.shared.done.notify_all();
    }
}

fn publish(shared: &Shared, verdicts: impl IntoIterator<Item = (Want, Verdict)>) {
    let mut s = shared.lock();
    for (d, v) in verdicts {
        s.drvs.insert(d, Some(v));
    }
    shared.done.notify_all();
}

/// Publishes what a broken connection knew, fails the rest of `batch`, and
/// stops all building, under one lock: a waiter woken by the verdict must
/// not find the handle alive and open a new connection. The other
/// connections reach the same builder.
fn broke(shared: &Shared, batch: Vec<Want>, b: Broken) {
    let why = b.error.to_string();
    let mut s = shared.lock();
    let mut done = b.done.into_iter();
    for w in batch {
        let v = done.next().flatten();
        let v = v.unwrap_or_else(|| Verdict::Unreachable(why.clone()));
        s.drvs.insert(w, Some(v));
    }
    s.kill(&format!("the connection to the builder was lost: {why}"));
    shared.done.notify_all();
}

/// A connection that would not open. The open ones take the batch, as when
/// the builder refuses more connections, and so do the ones still opening:
/// the last of those to fail gives up on what is queued. With neither, or a
/// pool that stops, nothing can be built. One lock, so a connection that
/// opens meanwhile counts, and a stopping pool is given no work.
fn refused(leave: &mut Leave<'_>, batch: Vec<Want>, why: &str) {
    let shared = leave.shared;
    let mut s = shared.lock();
    s.opening -= 1;
    leave.opening = false;
    if (s.connected > 0 || s.opening > 0) && s.dead.is_none() && !s.closed {
        s.limit = Some(s.alive - 1);
        for w in batch.into_iter().rev() {
            s.queue.push_front(w);
        }
        shared.work.notify_one();
        return;
    }
    let why = s.dead.clone().unwrap_or_else(|| why.to_string());
    for w in batch {
        s.drvs.insert(w, Some(Verdict::Unreachable(why.clone())));
    }
    s.kill(&why);
    shared.done.notify_all();
}

/// Waits for work and takes this thread's share of the queue, and gets a
/// thread for the rest. `None` once closed. A thread
/// with no connection counts as opening one under the same lock, so a
/// refused open elsewhere never sees the pool empty while this one tries.
fn next_batch(leave: &mut Leave<'_>, opens: bool) -> Option<Vec<Want>> {
    let shared = leave.shared;
    let mut s = shared.lock();
    loop {
        if s.closed {
            return None;
        }
        if !s.queue.is_empty() {
            if opens {
                s.opening += 1;
                leave.opening = true;
            }
            let n = match s.share {
                0 => s.queue.len(),
                // spread over the threads that can still take some, so a
                // quick build does not wait for a slow one in its op
                share => {
                    let free = s
                        .most()
                        .saturating_sub(s.alive.saturating_sub(s.idle + 1))
                        .max(1);
                    s.queue.len().div_ceil(free).min(share)
                }
            };
            let batch = s.queue.drain(..n).collect();
            staff(shared, &mut s);
            return Some(batch);
        }
        s.idle += 1;
        s = shared.work.wait(s).unwrap_or_else(|e| e.into_inner());
        s.idle -= 1;
    }
}

/// How the connections split `jobs` build slots: the wants one takes at
/// once, and how many connections there are. Each has a `max-jobs` of its
/// own on the daemon, so together they would run a multiple of the setting.
fn split(jobs: usize) -> (usize, usize) {
    let share = jobs.div_ceil(MAX_CONNECTIONS).max(1);
    (share, jobs.div_ceil(share).max(1))
}

/// Gets a thread for what is queued: an idle one takes it, else a new one
/// is started while the builder takes more connections.
fn staff(shared: &Arc<Shared>, s: &mut State) {
    let Some(open) = s.open.clone().filter(|_| !s.queue.is_empty()) else {
        return;
    };
    if s.idle == 0 && s.alive < s.most() {
        let theirs = shared.clone();
        // not joined: see `Shared::close`
        match ThreadBuilder::new()
            .name("realise".into())
            .spawn(session::bind(move || run(&theirs, &open)))
        {
            Ok(_) => s.alive += 1,
            // a busy thread takes the queue later
            Err(_) if s.alive > 0 => {}
            Err(e) => {
                s.kill(&format!("cannot start a build thread: {e}"));
                shared.done.notify_all();
            }
        }
    }
    shared.work.notify_one();
}

fn run(shared: &Arc<Shared>, open: &Open) {
    let mut leave = Leave {
        shared,
        connected: false,
        opening: false,
        batch: Vec::new(),
    };
    let mut build: Option<Box<dyn Build>> = None;
    while let Some(batch) = next_batch(&mut leave, build.is_none()) {
        // held by `leave` from here on, so a panic fails it
        leave.batch = batch;
        let b = match &mut build {
            Some(b) => b,
            None => match open() {
                Ok(b) => {
                    let mut s = shared.lock();
                    s.opening -= 1;
                    s.connected += 1;
                    leave.opening = false;
                    leave.connected = true;
                    drop(s);
                    build.insert(b)
                }
                Err(e) => {
                    let batch = mem::take(&mut leave.batch);
                    return refused(&mut leave, batch, &e.to_string());
                }
            },
        };
        let r = b.build(&leave.batch);
        let batch = mem::take(&mut leave.batch);
        match r {
            Ok(v) => publish(shared, batch.into_iter().zip(v)),
            Err(b) => return broke(shared, batch, b),
        }
    }
}

/// One connection: a dispatcher, and an upload that tracks what the builder
/// has.
pub struct Store {
    d: Dispatcher,
    up: StreamUpload,
    claims: Arc<Claims>,
    /// What became of each derivation this connection built: a later want
    /// of another output of it only copies.
    built: HashMap<StorePath, Verdict>,
}

/// The renderer all connections share, made with the first one.
struct Board {
    // dropped first: it stops before the renderer finishes
    _heartbeat: Heartbeat,
    reporter: Reporter,
}

/// Connects to the command's store, else the first place of `--builder`,
/// the `builder` setting or nix.conf's `store`. `keep-going` is on, so one
/// failure does not leave the rest of a batch unbuilt.
pub fn opener(ev: &Evaluator) -> Open {
    let (drvs, sources) = (ev.drv.drvs.clone(), ev.known.clone());
    let cfg = ev.session().nix_conf.get().cloned().unwrap_or_default();
    let builder = ev.realise.0.builder.clone();
    let given = ev.realise.0.options.clone();
    let claims = ev.realise.0.claims.clone();
    // each connection has its own `max-jobs` on the daemon
    let jobs = match &given {
        Some(o) => o.max_jobs,
        None => cfg.max_jobs().unwrap_or(1),
    };
    let jobs = usize::try_from(jobs).unwrap_or(usize::MAX);
    ev.realise.0.jobs.store(jobs, Ordering::Relaxed);
    let share = split(jobs).0 as u64;
    Arc::new(move || {
        let transport = match &builder {
            Builder::Transport(t) => t.clone(),
            Builder::Url(url) => first_place(Some(url), &cfg)?,
            Builder::Configured => first_place(None, &cfg)?,
        };
        let options = Options {
            keep_going: true,
            ..match &given {
                Some(o) => o.clone(),
                None => Options::fields(&cfg)?,
            }
        };
        let options = Options {
            max_jobs: options.max_jobs.min(share),
            ..options
        };
        let reporter = claims.reporter()?;
        let d = Dispatcher::open_with(&transport, &options, Provenance::off(), reporter)?;
        let up = StreamUpload::new(drvs.clone(), sources.clone());
        let claims = claims.clone();
        let store = Store {
            d,
            up,
            claims,
            built: HashMap::new(),
        };
        Ok(Box::new(store) as Box<dyn Build>)
    })
}

/// The transport of the first place of `url`, the `builder` setting or
/// nix.conf's `store`.
fn first_place(url: Option<&str>, cfg: &config::Config) -> Result<Transport> {
    let specs = settings::builders(url, cfg);
    let places = Places::parse(&specs, &cfg.system())?;
    Ok(places.get(0).transport.clone())
}

/// What an outcome says of its derivation. A target the store never got to,
/// because an earlier build failed, was not built and did not fail.
fn verdict_of(o: &Outcome) -> Verdict {
    match o {
        o if o.success => Verdict::Built,
        o if o.skipped => Verdict::Unreachable(o.reason.clone().unwrap_or_default()),
        o => {
            let why = o.message.as_deref().or(o.reason.as_deref());
            Verdict::Failed(nix_reason(why.unwrap_or_default()))
        }
    }
}

/// The store's message without the backend's `status N: ` prefix, as Nix
/// prints it.
fn nix_reason(reason: &str) -> String {
    let text = (reason.strip_prefix("status "))
        .and_then(|r| r.split_once(": "))
        .filter(|(n, _)| n.bytes().all(|b| b.is_ascii_digit()))
        .map_or(reason, |(_, text)| text);
    text.trim_end().to_string()
}

impl Store {
    /// Copies `out` into the outputs cache unless it is in the local store.
    /// The outer error broke the connection, as in [`submit`]. The inner one
    /// leaves it good.
    fn pull(&mut self, out: &StorePath) -> Result<Result<()>> {
        if fs::symlink_metadata(out.on_disk()).is_ok() || outputs::get(out).is_some() {
            return Ok(Ok(()));
        }
        let path = out.to_full_string();
        let copy = |e: Error| Error::Store(format!("cannot copy '{out}' from the builder: {e}"));
        let references = match self.d.references(&path) {
            Ok(r) => r,
            Err(e) if e.is_local() => return Ok(Err(copy(e))),
            Err(e) => return Err(e),
        };
        // the cache's own errors are local, the fetch's are classified
        let mut lost = false;
        let put = outputs::put(out, &references, |dir| {
            (self.d.fetch(&path, dir)).inspect_err(|e| lost = !e.is_local())
        });
        match put {
            Ok(_) => Ok(Ok(())),
            Err(e) if lost => Err(e),
            Err(e) => Ok(Err(copy(e))),
        }
    }
}

/// What [`submit`] made of a batch: the outcomes of the builds it sent,
/// why it sent none for some, and the error that broke the connection.
#[derive(Default)]
struct Submitted {
    outcomes: Vec<Outcome>,
    refused: HashMap<StorePath, String>,
    lost: Option<Error>,
}

/// Builds `drvs`, with every output, in one op. A local error sent no build
/// and leaves the connection good, so one target that cannot go up, such as
/// a source that cannot be dumped, is tried on its own and refused alone:
/// the others in its batch may be what the evaluation waits for. Any other
/// error broke the connection. The outcomes known by then are kept.
fn submit(d: &mut Dispatcher, up: &mut dyn Uploader, drvs: &[StorePath]) -> Submitted {
    let mut s = Submitted::default();
    let batch = (drvs.iter())
        .map(|t| Target::new(t.name(), t.clone(), Vec::new()))
        .collect();
    match d.submit(up, batch) {
        Ok(o) => s.outcomes = o,
        Err(e) if !e.is_local() => s.lost = Some(e),
        Err(e) if drvs.len() == 1 => {
            s.refused.insert(drvs[0].clone(), e.to_string());
        }
        Err(_) => {
            for t in drvs {
                let one = submit(d, up, slice::from_ref(t));
                s.outcomes.extend(one.outcomes);
                s.refused.extend(one.refused);
                if one.lost.is_some() {
                    s.lost = one.lost;
                    break;
                }
            }
        }
    }
    s
}

impl Build for Store {
    fn build(&mut self, wants: &[Want]) -> Built {
        let mut drvs: Vec<StorePath> = Vec::new();
        for d in wants.iter().filter_map(Want::drv) {
            if !self.built.contains_key(d) && !drvs.contains(d) {
                drvs.push(d.clone());
            }
        }
        self.claims.park(&drvs);
        let sub = submit(&mut self.d, &mut self.up, &drvs);
        for o in &sub.outcomes {
            if drvs.contains(&o.drv) {
                self.built.insert(o.drv.clone(), verdict_of(o));
            }
        }
        let mut lost = sub.lost;
        let mut done = Vec::with_capacity(wants.len());
        for w in wants {
            let copy = match w {
                Want::Copy(p) => Some(p),
                Want::Output { drv, path, .. } => match self.built.get(drv) {
                    Some(Verdict::Built) => Some(path),
                    _ => None,
                },
            };
            let v = match (w, copy) {
                // a copy needs the connection
                (_, Some(_)) if lost.is_some() => None,
                (_, Some(p)) => match self.pull(&p.clone()) {
                    Ok(Ok(())) => Some(Verdict::Built),
                    Ok(Err(e)) => Some(Verdict::Unreachable(e.to_string())),
                    Err(e) => {
                        lost = Some(e);
                        None
                    }
                },
                (Want::Output { drv, .. }, None) => match self.built.get(drv) {
                    Some(v) => Some(v.clone()),
                    _ if sub.refused.contains_key(drv) => {
                        Some(Verdict::Unreachable(sub.refused[drv].clone()))
                    }
                    _ if lost.is_some() => None,
                    _ => Some(Verdict::Unreachable(format!(
                        "the builder gave no result for '{drv}'"
                    ))),
                },
                (Want::Copy(_), None) => unreachable!("a copy always copies"),
            };
            done.push(v);
        }
        match lost {
            Some(error) => Err(Broken { done, error }),
            None => Ok(done.into_iter().map(|v| v.expect("a verdict")).collect()),
        }
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::build::backend::{Backend, Drv};
    use crate::build::render::Mode;
    use crate::build::tests::Fan;
    use crate::build::upload::Stats;
    use crate::remote::event::Event;
    use crate::runtime::Word;
    use std::io;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::time::Duration;

    fn path(name: &str) -> StorePath {
        StorePath::from_base_name(&format!("00000000000000000000000000000000-{name}.drv")).unwrap()
    }

    /// The `out` of the derivation `name`.
    fn drv(name: &str) -> Want {
        Want::Output {
            drv: path(name),
            path: StorePath::from_base_name(&format!("11111111111111111111111111111111-{name}"))
                .unwrap(),
        }
    }

    fn name(w: &Want) -> String {
        match w {
            Want::Output { drv, .. } => drv.name().to_string(),
            Want::Copy(p) => p.name().to_string(),
        }
    }

    /// `v` is `Unreachable`, for a reason that says `why`.
    #[track_caller]
    fn unreachable(v: &Verdict, why: &str) {
        assert!(
            matches!(v, Verdict::Unreachable(m) if m.contains(why)),
            "{v:?}"
        );
    }

    fn building() -> Realiser {
        Realiser::new(true, Builder::Configured, None)
    }

    fn with_limit(n: usize) -> Realiser {
        let r = building();
        r.0.shared.lock().limit = Some(n);
        r
    }

    type Batches = Arc<Mutex<Vec<Vec<String>>>>;

    /// Fails a derivation named `bad`, and keeps what it was asked.
    struct Fake {
        batches: Batches,
    }

    impl Build for Fake {
        fn build(&mut self, wants: &[Want]) -> Built {
            let names: Vec<String> = wants.iter().map(name).collect();
            self.batches.lock().unwrap().push(names.clone());
            Ok(names
                .iter()
                .map(|n| match n.as_str() {
                    "bad.drv" => Verdict::Failed("exit code 1".into()),
                    _ => Verdict::Built,
                })
                .collect())
        }
    }

    fn fake(batches: &Batches, opened: &Arc<AtomicUsize>) -> Open {
        let (batches, opened) = (batches.clone(), opened.clone());
        Arc::new(move || {
            opened.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(Fake {
                batches: batches.clone(),
            }) as Box<dyn Build>)
        })
    }

    /// Says when a build starts and holds it until it is told to go on.
    struct Slow {
        started: Sender<Vec<String>>,
        go: Arc<Mutex<Receiver<()>>>,
    }

    impl Build for Slow {
        fn build(&mut self, wants: &[Want]) -> Built {
            let names = wants.iter().map(name).collect();
            self.started.send(names).unwrap();
            self.go.lock().unwrap().recv().unwrap();
            Ok(vec![Verdict::Built; wants.len()])
        }
    }

    /// The opener, the started batches, and a sender that lets one build
    /// finish. Connection number `refuse` fails to open.
    fn slow(refuse: Option<usize>) -> (Open, Receiver<Vec<String>>, Sender<()>, Arc<AtomicUsize>) {
        let (started, starts) = channel();
        let (go, gate) = channel();
        let gate = Arc::new(Mutex::new(gate));
        let started = Mutex::new(started);
        let opened = Arc::new(AtomicUsize::new(0));
        let count = opened.clone();
        let open: Open = Arc::new(move || {
            if Some(count.fetch_add(1, Ordering::SeqCst)) == refuse {
                return Err(Error::Protocol("too many connections".into()));
            }
            Ok(Box::new(Slow {
                started: started.lock().unwrap().clone(),
                go: gate.clone(),
            }) as Box<dyn Build>)
        });
        (open, starts, go, opened)
    }

    fn with_share(limit: usize, share: usize) -> Realiser {
        let r = with_limit(limit);
        r.0.shared.lock().share = share;
        r
    }

    #[rstest]
    #[case(1, (1, 1))]
    #[case(4, (1, 4))]
    #[case(12, (2, 6))]
    #[case(16, (2, 8))]
    #[case(64, (8, 8))]
    fn the_connections_split_the_build_slots(
        #[case] jobs: usize,
        #[case] expected: (usize, usize),
    ) {
        assert_eq!(split(jobs), expected);
    }

    /// A thread leaves what is over its share to the others, and to its own
    /// next turn.
    #[test]
    fn a_thread_takes_its_share_of_the_queue() {
        let (batches, opened) = Default::default();
        let r = with_share(1, 2);
        let wants = ["a", "b", "c", "d", "e"].map(drv);
        r.wait(&wants, || fake(&batches, &opened), drop);
        let expected: [&[&str]; 3] = [&["a.drv", "b.drv"], &["c.drv", "d.drv"], &["e.drv"]];
        assert_eq!(*batches.lock().unwrap(), expected);
    }

    /// The queue over one share starts the next connection without a post.
    #[test]
    fn a_queue_over_one_share_opens_another_connection() {
        let (open, starts, go, opened) = slow(None);
        let r = with_share(2, 1);
        r.post(&[drv("a"), drv("b")], || open);
        let mut started = [starts.recv().unwrap(), starts.recv().unwrap()].concat();
        started.sort();
        assert_eq!(started, ["a.drv", "b.drv"]);
        assert_eq!(opened.load(Ordering::SeqCst), 2);
        go.send(()).unwrap();
        go.send(()).unwrap();
        r.wait(&[drv("a"), drv("b")], || panic!("opened twice"), drop);
    }

    /// What the evaluation waits for is built before what a helper posted.
    #[test]
    fn a_waited_build_goes_before_the_posted_ones() {
        let (open, starts, go, _) = slow(None);
        let r = with_share(1, 1);
        r.post(&[drv("a"), drv("b"), drv("c")], || open);
        assert_eq!(starts.recv().unwrap(), ["a.drv"]);
        let other = r.clone();
        let waiter =
            thread::spawn(move || other.wait(&[drv("c")], || panic!("opened twice"), drop));
        while r.0.shared.lock().queue.front() != Some(&drv("c")) {
            thread::yield_now();
        }
        go.send(()).unwrap();
        assert_eq!(starts.recv().unwrap(), ["c.drv"]);
        go.send(()).unwrap();
        assert_eq!(waiter.join().unwrap(), [Verdict::Built]);
        go.send(()).unwrap();
    }

    /// A task that gave a cell up for a build comes back when it is built:
    /// to whoever waits meanwhile, or at once.
    #[test]
    fn a_task_comes_back_once_its_build_has_a_verdict() {
        let task = |start| Task {
            kind: 0,
            obj: Word::EMPTY,
            start,
            len: 1,
        };
        let (open, starts, go, _) = slow(None);
        let r = building();
        r.post(&[drv("a")], || open);
        starts.recv().unwrap();
        assert_eq!(r.retry(vec![drv("a")], task(1)), None);
        let other = r.clone();
        let waiter = thread::spawn(move || {
            let mut again = Vec::new();
            other.wait(&[drv("a")], || panic!("opened twice"), |t| again.push(t));
            again
        });
        go.send(()).unwrap();
        assert_eq!(waiter.join().unwrap(), [task(1)]);
        assert_eq!(r.retry(vec![drv("a")], task(2)), Some(task(2)));
    }

    #[test]
    fn a_derivation_is_built_once_and_its_verdict_kept() {
        let (batches, opened) = Default::default();
        let r = building();
        assert_eq!(r.known(&drv("a")), None);
        let v = r.wait(&[drv("a"), drv("bad")], || fake(&batches, &opened), drop);
        assert_eq!(v, [Verdict::Built, Verdict::Failed("exit code 1".into())]);
        let v = r.wait(&[drv("bad"), drv("a")], || panic!("opened twice"), drop);
        assert_eq!(v, [Verdict::Failed("exit code 1".into()), Verdict::Built]);
        assert_eq!(r.known(&drv("a")), Some(Verdict::Built));
        assert_eq!(opened.load(Ordering::SeqCst), 1);
        assert_eq!(*batches.lock().unwrap(), [["a.drv", "bad.drv"]]);
    }

    #[test]
    fn nothing_is_opened_before_the_first_derivation() {
        let (batches, opened) = Default::default();
        let r = building();
        drop(r.clone());
        assert_eq!(r.wait(&[], || fake(&batches, &opened), drop), []);
        drop(r);
        assert_eq!(opened.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn the_default_handle_builds_nothing() {
        let r = Realiser::default();
        let v = r.wait(&[drv("a")], || panic!("opened"), drop);
        unreachable(&v[0], "no builder");
    }

    #[test]
    fn a_posted_build_is_joined_by_a_later_wait() {
        let (batches, opened) = Default::default();
        let r = building();
        r.post(&[drv("a")], || fake(&batches, &opened));
        let other = r.clone();
        let waiter =
            thread::spawn(move || other.wait(&[drv("a")], || panic!("opened twice"), drop));
        assert_eq!(waiter.join().unwrap(), [Verdict::Built]);
        assert_eq!(batches.lock().unwrap().concat(), ["a.drv"]);
    }

    #[test]
    fn a_post_behind_a_running_build_gets_a_connection_of_its_own() {
        let (open, starts, go, opened) = slow(None);
        let r = building();
        r.post(&[drv("a")], || open);
        assert_eq!(starts.recv().unwrap(), ["a.drv"]);
        r.post(&[drv("b"), drv("c")], || panic!("opened twice"));
        assert_eq!(starts.recv().unwrap(), ["b.drv", "c.drv"]);
        assert_eq!(r.known(&drv("a")), None);
        go.send(()).unwrap();
        go.send(()).unwrap();
        r.wait(
            &[drv("a"), drv("b"), drv("c")],
            || panic!("opened twice"),
            drop,
        );
        assert_eq!(opened.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn at_the_limit_what_queues_behind_a_build_is_one_batch() {
        let (open, starts, go, opened) = slow(None);
        let r = with_limit(1);
        r.post(&[drv("a")], || open);
        assert_eq!(starts.recv().unwrap(), ["a.drv"]);
        r.post(&[drv("b")], || panic!("opened twice"));
        r.post(&[drv("c")], || panic!("opened twice"));
        go.send(()).unwrap();
        assert_eq!(starts.recv().unwrap(), ["b.drv", "c.drv"]);
        go.send(()).unwrap();
        r.wait(
            &[drv("a"), drv("b"), drv("c")],
            || panic!("opened twice"),
            drop,
        );
        assert_eq!(opened.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_refused_second_connection_leaves_its_batch_to_the_first() {
        let (open, starts, go, opened) = slow(Some(1));
        let r = building();
        r.post(&[drv("a")], || open);
        assert_eq!(starts.recv().unwrap(), ["a.drv"]);
        r.post(&[drv("b")], || panic!("opened twice"));
        while opened.load(Ordering::SeqCst) < 2 {
            thread::yield_now();
        }
        go.send(()).unwrap();
        assert_eq!(starts.recv().unwrap(), ["b.drv"]);
        go.send(()).unwrap();
        let v = r.wait(&[drv("a"), drv("b")], || panic!("opened twice"), drop);
        assert_eq!(v, [Verdict::Built, Verdict::Built]);
        // the refusal set the limit, so no third attempt
        r.post(&[drv("c")], || panic!("opened twice"));
        go.send(()).unwrap();
        assert_eq!(
            r.wait(&[drv("c")], || panic!("opened twice"), drop),
            [Verdict::Built]
        );
        assert_eq!(opened.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_build_nobody_waits_for_is_not_started_after_the_run() {
        let (open, starts, go, _) = slow(None);
        let r = with_limit(1);
        r.post(&[drv("a")], || open);
        assert_eq!(starts.recv().unwrap(), ["a.drv"]);
        r.post(&[drv("b")], || panic!("opened twice"));
        let shared = r.0.shared.clone();
        // the end of the run does not wait for the build nobody waits for
        drop(r);
        assert!(shared.lock().closed);
        go.send(()).unwrap();
        while shared.lock().alive > 0 {
            thread::yield_now();
        }
        assert!(starts.try_recv().is_err());
    }

    /// Refuses to upload a batch with a root named `bad.drv`, the way a
    /// source that cannot be dumped fails before any build is sent, and
    /// loses the connection on `lost.drv`.
    struct FailOn;

    impl Uploader for FailOn {
        fn upload(
            &mut self,
            _: &mut dyn Backend,
            roots: &[StorePath],
            _: &mut dyn FnMut(Event),
        ) -> Result<Stats> {
            if roots.iter().any(|r| r.name() == "lost.drv") {
                return Err(Error::Protocol("connection reset".into()));
            }
            match roots.iter().any(|r| r.name() == "bad.drv") {
                true => Err(Error::Plan("cannot dump a source".into()).local()),
                false => Ok(Default::default()),
            }
        }

        fn drvs(&self, _: &[StorePath], _: bool) -> Result<Vec<Drv>> {
            Ok(Vec::new())
        }

        fn roots_answered(&mut self, _: &[StorePath], _: &HashSet<String>) {}
    }

    /// A target that fails before its build is sent is refused alone. The
    /// others in its batch build, and the connection stays up.
    #[test]
    fn a_failed_preflight_fails_only_its_own_target() {
        let backend = Fan {
            limit: 1,
            peak: Arc::default(),
            verdicts: true,
        };
        let style = Style {
            mode: Mode::Ci,
            color: false,
            fold: false,
            quiet: true,
        };
        let reporter = Reporter::with_output(style, Box::new(io::sink()));
        let mut d = Dispatcher::with_backend(Box::new(backend), Provenance::off(), reporter);
        let s = submit(&mut d, &mut FailOn, &[path("a"), path("bad"), path("b")]);
        assert!(s.lost.is_none());
        let built: Vec<&str> = s.outcomes.iter().map(|o| o.drv.name()).collect();
        assert_eq!(built, ["a.drv", "b.drv"]);
        assert!(s.outcomes.iter().all(|o| o.success));
        assert_eq!(s.refused.len(), 1);
        let why = &s.refused[&path("bad")];
        assert!(why.contains("cannot dump"), "{why}");
        let s = submit(&mut d, &mut FailOn, &[path("c")]);
        assert!(s.outcomes[0].success && s.refused.is_empty());
        // a lost connection is not retried target by target
        let s = submit(&mut d, &mut FailOn, &[path("e"), path("lost")]);
        assert!(s.outcomes.is_empty() && s.refused.is_empty());
        assert!(s.lost.is_some_and(|e| !e.is_local()));
    }

    /// A connection that breaks keeps the verdicts it knew. The rest of the
    /// batch, and what follows, cannot be built.
    #[test]
    fn a_broken_connection_keeps_what_it_knew() {
        struct Half;
        impl Build for Half {
            fn build(&mut self, wants: &[Want]) -> Built {
                Err(Broken {
                    done: (wants.iter())
                        .map(|w| (name(w) == "a.drv").then_some(Verdict::Built))
                        .collect(),
                    error: Error::Protocol("connection reset".into()),
                })
            }
        }
        let r = building();
        let open: Open = Arc::new(|| Ok(Box::new(Half) as Box<dyn Build>));
        let v = r.wait(&[drv("a"), drv("b")], || open, drop);
        assert_eq!(v[0], Verdict::Built);
        unreachable(&v[1], "connection reset");
        let v = r.wait(&[drv("c")], || panic!("opened twice"), drop);
        unreachable(&v[0], "was lost");
    }

    /// A thread that panics fails its own batch. Another thread's build
    /// still gives its verdict.
    #[test]
    fn a_panic_fails_only_its_own_batch() {
        struct Panics;
        impl Build for Panics {
            fn build(&mut self, _: &[Want]) -> Built {
                panic!("a bug in a build thread")
            }
        }
        let (slow_open, starts, go, _) = slow(None);
        let count = AtomicUsize::new(0);
        let open: Open = Arc::new(move || match count.fetch_add(1, Ordering::SeqCst) {
            0 => slow_open(),
            _ => Ok(Box::new(Panics) as Box<dyn Build>),
        });
        let r = building();
        r.post(&[drv("a")], || open);
        assert_eq!(starts.recv().unwrap(), ["a.drv"]);
        let v = r.wait(&[drv("p")], || panic!("opened twice"), drop);
        unreachable(&v[0], "panicked");
        assert_eq!(r.known(&drv("a")), None, "still building");
        go.send(()).unwrap();
        assert_eq!(
            r.wait(&[drv("a")], || panic!("opened twice"), drop),
            [Verdict::Built]
        );
    }

    /// A connection that fails to open while the pool stops gets no work
    /// back: its batch fails, and nothing waits on it.
    #[test]
    fn a_refused_connection_in_a_stopping_pool_fails_its_batch() {
        let r = building();
        {
            let mut s = r.0.shared.lock();
            s.connected = 1;
            s.alive = 2;
            s.opening = 1;
            s.dead = Some("the connection to the builder was lost: x".into());
            s.drvs.insert(drv("a"), None);
        }
        let mut leave = Leave {
            shared: &r.0.shared,
            connected: false,
            opening: true,
            batch: Vec::new(),
        };
        refused(&mut leave, vec![drv("a")], "too many connections");
        drop(leave);
        let s = r.0.shared.lock();
        assert!(s.queue.is_empty());
        unreachable(s.drvs[&drv("a")].as_ref().unwrap(), "was lost");
    }

    /// A connection that fails to open while another is still opening
    /// leaves its batch to that one, which may yet open.
    #[test]
    fn a_refused_connection_waits_for_one_still_opening() {
        let (go, gate) = channel::<()>();
        let gate = Mutex::new(gate);
        let (batches, opened) = <(Batches, Arc<AtomicUsize>)>::default();
        let inner = fake(&batches, &opened);
        let count = AtomicUsize::new(0);
        let open: Open = Arc::new(move || match count.fetch_add(1, Ordering::SeqCst) {
            0 => {
                gate.lock().unwrap().recv().unwrap();
                inner()
            }
            _ => Err(Error::Protocol("too many connections".into())),
        });
        let r = building();
        r.post(&[drv("a")], || open);
        while r.0.shared.lock().opening == 0 {
            thread::yield_now();
        }
        r.post(&[drv("b")], || panic!("opened twice"));
        // the second thread was refused and gave its batch back
        while r.0.shared.lock().alive > 1 {
            thread::yield_now();
        }
        assert!(r.0.shared.lock().dead.is_none());
        go.send(()).unwrap();
        let v = r.wait(&[drv("a"), drv("b")], || panic!("opened twice"), drop);
        assert_eq!(v, [Verdict::Built, Verdict::Built]);
    }

    /// An opener that panics fails the batch it was opening for.
    #[test]
    fn a_panic_while_opening_fails_the_batch() {
        let r = building();
        let open: Open = Arc::new(|| panic!("a bug in an opener"));
        let v = r.wait(&[drv("a")], || open, drop);
        unreachable(&v[0], "panicked");
        assert_eq!(r.0.shared.lock().opening, 0);
    }

    /// A thread with no connection counts as opening one when it takes its
    /// batch, under the same lock.
    #[test]
    fn taking_a_batch_to_open_for_counts_as_opening() {
        let r = building();
        r.0.shared.lock().queue.push_back(drv("a"));
        let mut leave = Leave {
            shared: &r.0.shared,
            connected: false,
            opening: false,
            batch: Vec::new(),
        };
        r.0.shared.lock().alive = 1;
        assert_eq!(next_batch(&mut leave, true), Some(vec![drv("a")]));
        assert!(leave.opening);
        assert_eq!(r.0.shared.lock().opening, 1);
        drop(leave);
        assert_eq!(r.0.shared.lock().opening, 0);
    }

    /// A target the store skipped after an earlier failure was not built,
    /// and did not fail.
    #[test]
    fn a_skipped_target_is_unreachable() {
        let outcome = |success, skipped| Outcome {
            attr: "a".into(),
            drv: path("a"),
            success,
            skipped,
            reason: Some("an earlier build in the batch failed".into()),
            message: Some("status 1: Cannot build 'a'.".into()),
            log_tail: Vec::new(),
            outputs: Default::default(),
            exit: 1,
        };
        assert_eq!(verdict_of(&outcome(true, false)), Verdict::Built);
        unreachable(&verdict_of(&outcome(false, true)), "earlier build");
        assert_eq!(
            verdict_of(&outcome(false, false)),
            Verdict::Failed("Cannot build 'a'.".into())
        );
    }

    #[test]
    fn a_failure_reads_as_nix_words_it() {
        assert_eq!(
            nix_reason("status 3: Cannot build 'x'."),
            "Cannot build 'x'."
        );
        assert_eq!(nix_reason("status quo: x"), "status quo: x");
        assert_eq!(
            nix_reason("the farm never reached it"),
            "the farm never reached it"
        );
    }

    #[test]
    fn a_closed_handle_builds_nothing_more() {
        let (batches, opened) = Default::default();
        let r = building();
        assert_eq!(
            r.wait(&[drv("a")], || fake(&batches, &opened), drop),
            [Verdict::Built]
        );
        r.close();
        let v = r.wait(&[drv("b")], || panic!("opened twice"), drop);
        unreachable(&v[0], "is over");
        assert_eq!(r.known(&drv("a")), Some(Verdict::Built));
        assert_eq!(batches.lock().unwrap().concat(), ["a.drv"]);
    }

    #[test]
    fn a_builder_that_cannot_be_reached_answers_every_request() {
        let r = building();
        let open = || -> Open { Arc::new(|| Err(Error::Protocol("no daemon".into()))) };
        let v = r.wait(&[drv("a")], open, drop);
        unreachable(&v[0], "no daemon");
        let v = r.wait(&[drv("b")], || panic!("opened twice"), drop);
        unreachable(&v[0], "no daemon");
    }

    /// A post right after a lost connection opens no new one, even while
    /// the old one is still closing.
    #[test]
    fn a_post_right_after_a_lost_connection_opens_nothing() {
        struct Lost;
        impl Build for Lost {
            fn build(&mut self, _: &[Want]) -> Built {
                Err(Error::Protocol("connection reset".into()).into())
            }
        }
        impl Drop for Lost {
            fn drop(&mut self) {
                thread::sleep(Duration::from_millis(100));
            }
        }
        let opened = Arc::new(AtomicUsize::new(0));
        let count = opened.clone();
        let open: Open = Arc::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(Lost) as Box<dyn Build>)
        });
        let r = building();
        r.wait(&[drv("broken")], || open, drop);
        let v = r.wait(&[drv("a")], || panic!("opened twice"), drop);
        unreachable(&v[0], "was lost");
        assert_eq!(opened.load(Ordering::SeqCst), 1);
    }
}
