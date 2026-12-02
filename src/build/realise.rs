//! Builds during evaluation (import from derivation).
//!
//! Build threads own the builder connections. The evaluator posts
//! derivations, and only the demand path waits. Each derivation is built at
//! most once per run, and its verdict, a failure too, is kept.
//!
//! The worker protocol is serial per connection, so a post that finds every
//! thread busy starts another one, up to [`MAX_CONNECTIONS`]. A thread takes
//! the whole queue as one build op. All connections share one renderer.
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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, Builder as ThreadBuilder, JoinHandle};
use std::{fs, mem, slice};

use crate::build::executor::Places;
use crate::build::outputs::{self, Pulled};
use crate::build::render::Style;
use crate::build::upload::{StreamUpload, Uploader};
use crate::build::{Dispatcher, Heartbeat, Outcome, Reporter, Target};
use crate::error::{Error, Result};
use crate::eval::Evaluator;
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

/// One builder connection, [`Store`] outside of tests.
pub trait Build {
    /// One verdict per path, in order. A `.drv` is built. Any other path is
    /// a reference of a copied output, and is copied too.
    fn build(&mut self, drvs: &[StorePath]) -> Result<Vec<Verdict>>;
}

/// Opens a connection, once per build thread.
pub type Open = Arc<dyn Fn() -> Result<Box<dyn Build>> + Send + Sync>;

#[derive(Default)]
struct State {
    /// `None` until the verdict.
    drvs: HashMap<StorePath, Option<Verdict>>,
    /// Posted, not taken yet.
    queue: VecDeque<StorePath>,
    open: Option<Open>,
    threads: Vec<JoinHandle<()>>,
    alive: usize,
    idle: usize,
    connected: usize,
    /// Set once the builder refused a connection.
    limit: Option<usize>,
    closed: bool,
    /// Why nothing can be built any more.
    dead: Option<String>,
}

impl State {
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
    pulls: Pulls,
    claims: Arc<Claims>,
    /// See [`Realiser::take_unwalked`].
    unwalked: AtomicBool,
    /// See [`Realiser::walk`].
    walk: Mutex<()>,
}

/// The derivations the demand path waited for, and the shared reporter. A
/// build nobody claimed prints nothing (`Renderer::park`).
#[derive(Default)]
struct Claims(Mutex<(HashSet<StorePath>, Option<Reporter>)>);

impl Claims {
    fn lock(&self) -> MutexGuard<'_, (HashSet<StorePath>, Option<Reporter>)> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Holds back the output of the unclaimed `drvs`.
    fn park(&self, drvs: &[StorePath]) {
        let s = self.lock();
        if let (claimed, Some(board)) = &*s {
            board.park((drvs.iter().filter(|d| !claimed.contains(*d))).map(ToString::to_string));
        }
    }

    /// Releases the output of `drvs`.
    fn claim(&self, drvs: &[StorePath]) {
        let mut s = self.lock();
        for d in drvs {
            if s.0.insert(d.clone())
                && let Some(board) = &s.1
            {
                board.claim(&d.to_string());
            }
        }
    }
}

/// The paths this run reads from the outputs cache.
type Pulls = Arc<PullTable>;

#[derive(Default)]
struct PullTable {
    map: Mutex<HashMap<StorePath, Arc<Pulled>>>,
    /// Lets a run that copied nothing skip the lock.
    any: AtomicBool,
}

impl PullTable {
    fn lock(&self) -> MutexGuard<'_, HashMap<StorePath, Arc<Pulled>>> {
        self.map.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn insert(&self, path: StorePath, pulled: Arc<Pulled>) {
        self.lock().insert(path, pulled);
        self.any.store(true, Ordering::Release);
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        self.claims.lock().1 = None;
        self.shared.close();
    }
}

impl Shared {
    /// Stops new builds, waits for the running ones, and drops the opener,
    /// which finishes the renderer.
    fn close(&self) {
        let threads = {
            let mut s = self.lock();
            s.closed = true;
            s.kill("the evaluation is over");
            mem::take(&mut s.threads)
        };
        self.work.notify_all();
        self.done.notify_all();
        for t in threads {
            let _ = t.join();
        }
        // not under the lock: the renderer writes on drop
        let open = self.lock().open.take();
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
            pulls: Pulls::default(),
            claims: Arc::default(),
            unwalked: AtomicBool::new(false),
            walk: Mutex::new(()),
        }))
    }

    /// An output was marked realised in `Evaluator::known`.
    pub fn realised(&self) {
        self.0.unwalked.store(true, Ordering::Release);
    }

    /// Whether an output was realised since the last call.
    pub fn take_unwalked(&self) -> bool {
        self.0.unwalked.swap(false, Ordering::AcqRel)
    }

    /// Held while the closures of the realised outputs are allowed
    /// (`builtins::store_hooks::allowed`).
    pub fn walk(&self) -> MutexGuard<'_, ()> {
        self.0.walk.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The outputs-cache entry this run reads for `out`.
    pub fn pulled(&self, out: &StorePath) -> Option<Arc<Pulled>> {
        self.0.pulls.lock().get(out).cloned()
    }

    pub fn note_pulled(&self, out: StorePath, pulled: Arc<Pulled>) {
        self.0.pulls.insert(out, pulled);
    }

    /// Whether this run reads anything from the outputs cache. Cheap: every
    /// path read asks.
    #[inline]
    pub fn reads_pulled(&self) -> bool {
        self.0.pulls.any.load(Ordering::Acquire)
    }

    /// Whether a path read from the outputs cache references `path`.
    pub fn in_a_pulled_closure(&self, path: &StorePath) -> bool {
        self.reads_pulled() && (self.0.pulls.lock().values()).any(|p| p.references.contains(path))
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
        self.0.claims.lock().1 = None;
        self.0.shared.close();
    }

    pub fn known(&self, drv: &StorePath) -> Option<Verdict> {
        self.0.shared.lock().drvs.get(drv)?.clone()
    }

    /// Queues `drvs` without waiting. `open` is called at most once per run.
    pub fn post(&self, drvs: &[StorePath], open: impl FnOnce() -> Open) {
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
        let open = s.open.get_or_insert_with(open).clone();
        // an idle thread takes the whole queue, so one is enough
        if s.idle == 0 && s.alive < s.limit.unwrap_or(MAX_CONNECTIONS) {
            let theirs = shared.clone();
            match ThreadBuilder::new()
                .name("realise".into())
                .spawn(session::bind(move || run(&theirs, &open)))
            {
                Ok(t) => {
                    s.threads.push(t);
                    s.alive += 1;
                }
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

    /// Posts `drvs` and blocks for their verdicts. Demand path only.
    // never inlined into a function that forces: it blocks the fiber's
    // thread (ARCHITECTURE.md, "Changing the evaluator")
    #[inline(never)]
    pub fn wait(&self, drvs: &[StorePath], open: impl FnOnce() -> Open) -> Vec<Verdict> {
        self.0.claims.claim(drvs);
        self.post(drvs, open);
        let shared = &self.0.shared;
        let mut s = shared.lock();
        loop {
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
    shared: &'a Shared,
    connected: bool,
}

impl Drop for Leave<'_> {
    fn drop(&mut self) {
        let mut s = self.shared.lock();
        s.alive -= 1;
        s.connected -= usize::from(self.connected);
        if thread::panicking() {
            let why = "a build thread panicked";
            for v in s.drvs.values_mut().filter(|v| v.is_none()) {
                *v = Some(Verdict::Unreachable(why.into()));
            }
            s.kill(why);
        }
        self.shared.done.notify_all();
    }
}

fn publish(shared: &Shared, verdicts: impl IntoIterator<Item = (StorePath, Verdict)>) {
    let mut s = shared.lock();
    for (d, v) in verdicts {
        s.drvs.insert(d, Some(v));
    }
    shared.done.notify_all();
}

/// Fails `batch` and stops all building, under one lock: a waiter woken by
/// the verdict must not find the handle alive and open a new connection.
fn give_up(shared: &Shared, batch: Vec<StorePath>, why: &str, dead: &str) {
    let mut s = shared.lock();
    for d in batch {
        s.drvs
            .insert(d, Some(Verdict::Unreachable(why.to_string())));
    }
    s.kill(dead);
    shared.done.notify_all();
}

/// Waits for work and takes the whole queue. `None` once closed.
fn next_batch(shared: &Shared) -> Option<Vec<StorePath>> {
    let mut s = shared.lock();
    loop {
        if s.closed {
            return None;
        }
        if !s.queue.is_empty() {
            return Some(s.queue.drain(..).collect());
        }
        s.idle += 1;
        s = shared.work.wait(s).unwrap_or_else(|e| e.into_inner());
        s.idle -= 1;
    }
}

fn run(shared: &Shared, open: &Open) {
    let mut leave = Leave {
        shared,
        connected: false,
    };
    let mut build: Option<Box<dyn Build>> = None;
    while let Some(batch) = next_batch(shared) {
        let b = match &mut build {
            Some(b) => b,
            None => match open() {
                Ok(b) => {
                    shared.lock().connected += 1;
                    leave.connected = true;
                    build.insert(b)
                }
                Err(e) => {
                    let mut s = shared.lock();
                    if s.connected > 0 {
                        // the builder refuses more connections, the open
                        // ones take the batch
                        s.limit = Some(s.alive - 1);
                        for d in batch.into_iter().rev() {
                            s.queue.push_front(d);
                        }
                        shared.work.notify_one();
                    } else {
                        drop(s);
                        let why = e.to_string();
                        give_up(shared, batch, &why, &why);
                    }
                    return;
                }
            },
        };
        match b.build(&batch) {
            Ok(v) => publish(shared, batch.into_iter().zip(v)),
            Err(e) => {
                // the batch's state is unknown, and the other
                // connections reach the same builder
                let why = e.to_string();
                let dead = format!("the connection to the builder was lost: {why}");
                give_up(shared, batch, &why, &dead);
                return;
            }
        }
    }
}

/// One connection: a dispatcher, and an upload that tracks what the builder
/// has.
pub struct Store {
    d: Dispatcher,
    up: StreamUpload,
    pulls: Pulls,
    claims: Arc<Claims>,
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
    let pulls = ev.realise.0.pulls.clone();
    let claims = ev.realise.0.claims.clone();
    let board: Mutex<Option<Board>> = Mutex::new(None);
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
        let reporter = {
            let mut board = board.lock().unwrap_or_else(|e| e.into_inner());
            let board = board.get_or_insert_with(|| {
                let reporter = Reporter::new(Style::detect());
                claims.lock().1 = Some(reporter.share());
                Board {
                    _heartbeat: reporter.heartbeat(),
                    reporter,
                }
            });
            board.reporter.share()
        };
        let d = Dispatcher::open_with(&transport, &options, Provenance::off(), reporter)?;
        let up = StreamUpload::new(drvs.clone(), sources.clone());
        let (pulls, claims) = (pulls.clone(), claims.clone());
        let store = Store {
            d,
            up,
            pulls,
            claims,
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
    fn pull(&mut self, out: &StorePath) -> Result<()> {
        if fs::symlink_metadata(out.on_disk()).is_ok() {
            return Ok(());
        }
        let pulled = match outputs::get(out) {
            Some(p) => p,
            None => {
                let path = out.to_full_string();
                let copy =
                    |e: Error| Error::Store(format!("cannot copy '{out}' from the builder: {e}"));
                let references = self.d.references(&path).map_err(copy)?;
                outputs::put(out, &references, |dir| self.d.fetch(&path, dir)).map_err(copy)?
            }
        };
        self.pulls.insert(out.clone(), pulled);
        Ok(())
    }

    fn pull_all<'a>(&mut self, paths: impl Iterator<Item = &'a String>) -> Result<()> {
        for path in paths {
            self.pull(&StorePath::parse(path)?)?;
        }
        Ok(())
    }
}

/// What [`submit`] made of a batch: the outcomes of the builds it sent, and
/// why it sent none for the others.
type Submitted = (Vec<Outcome>, HashMap<StorePath, String>);

/// Builds `targets` in one op. A failed preflight sent no build, so one
/// target that cannot go up, such as a source that cannot be dumped, is
/// tried on its own and refused alone: the others in its batch may be what
/// the evaluation waits for. An error after the builds were sent leaves them
/// in an unknown state, and is returned.
fn submit(d: &mut Dispatcher, up: &mut dyn Uploader, targets: &[StorePath]) -> Result<Submitted> {
    let batch = |ts: &[StorePath]| -> Vec<Target> {
        (ts.iter())
            .map(|t| Target::new(t.name(), t.clone(), Vec::new()))
            .collect()
    };
    let mut refused = HashMap::new();
    let alone = match targets {
        [] => return Ok((Vec::new(), refused)),
        [one] => one,
        _ => match d.submit(up, batch(targets)) {
            Ok(o) => return Ok((o, refused)),
            Err(e) if d.sent() => return Err(e),
            Err(_) => return each(d, up, targets),
        },
    };
    match d.submit(up, batch(slice::from_ref(alone))) {
        Ok(o) => Ok((o, refused)),
        Err(e) if d.sent() => Err(e),
        Err(e) => {
            refused.insert(alone.clone(), e.to_string());
            Ok((Vec::new(), refused))
        }
    }
}

/// [`submit`] of each target on its own.
fn each(d: &mut Dispatcher, up: &mut dyn Uploader, targets: &[StorePath]) -> Result<Submitted> {
    let mut all: Submitted = Default::default();
    for t in targets {
        let (outcomes, refused) = submit(d, up, slice::from_ref(t))?;
        all.0.extend(outcomes);
        all.1.extend(refused);
    }
    Ok(all)
}

impl Build for Store {
    fn build(&mut self, drvs: &[StorePath]) -> Result<Vec<Verdict>> {
        let targets: Vec<StorePath> = (drvs.iter().filter(|d| d.is_derivation()))
            .cloned()
            .collect();
        self.claims.park(&targets);
        let (outcomes, refused) = submit(&mut self.d, &mut self.up, &targets)?;
        let copied = |r: Result<()>| match r {
            Ok(()) => Verdict::Built,
            Err(e) => Verdict::Unreachable(e.to_string()),
        };
        Ok(drvs
            .iter()
            .map(|d| match outcomes.iter().find(|o| o.drv == *d) {
                _ if !d.is_derivation() => copied(self.pull(d)),
                None if refused.contains_key(d) => Verdict::Unreachable(refused[d].clone()),
                Some(o) if o.success => copied(self.pull_all(o.outputs.values())),
                Some(o) => {
                    let why = o.message.as_deref().or(o.reason.as_deref());
                    Verdict::Failed(nix_reason(why.unwrap_or_default()))
                }
                None => Verdict::Unreachable(format!("the builder gave no result for '{d}'")),
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::backend::{Backend, Drv};
    use crate::build::render::Mode;
    use crate::build::tests::Fan;
    use crate::build::upload::Stats;
    use crate::remote::event::Event;
    use std::io;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::time::Duration;

    fn drv(name: &str) -> StorePath {
        StorePath::from_base_name(&format!("00000000000000000000000000000000-{name}.drv")).unwrap()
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

    /// Fails a derivation named `bad`, loses the connection on `broken`, and
    /// keeps what it was asked.
    struct Fake {
        batches: Batches,
    }

    impl Build for Fake {
        fn build(&mut self, drvs: &[StorePath]) -> Result<Vec<Verdict>> {
            let names: Vec<String> = drvs.iter().map(|d| d.name().to_string()).collect();
            self.batches.lock().unwrap().push(names.clone());
            if names.iter().any(|n| n == "broken.drv") {
                return Err(Error::Protocol("connection reset".into()));
            }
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
        fn build(&mut self, drvs: &[StorePath]) -> Result<Vec<Verdict>> {
            let names = drvs.iter().map(|d| d.name().to_string()).collect();
            self.started.send(names).unwrap();
            self.go.lock().unwrap().recv().unwrap();
            Ok(vec![Verdict::Built; drvs.len()])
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

    #[test]
    fn a_derivation_is_built_once_and_its_verdict_kept() {
        let (batches, opened) = Default::default();
        let r = building();
        assert_eq!(r.known(&drv("a")), None);
        let v = r.wait(&[drv("a"), drv("bad")], || fake(&batches, &opened));
        assert_eq!(v, [Verdict::Built, Verdict::Failed("exit code 1".into())]);
        let v = r.wait(&[drv("bad"), drv("a")], || panic!("opened twice"));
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
        assert_eq!(r.wait(&[], || fake(&batches, &opened)), []);
        drop(r);
        assert_eq!(opened.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn the_default_handle_builds_nothing() {
        let r = Realiser::default();
        let v = r.wait(&[drv("a")], || panic!("opened"));
        assert!(
            matches!(&v[0], Verdict::Unreachable(m) if m.contains("no builder")),
            "{v:?}"
        );
    }

    #[test]
    fn a_posted_build_is_joined_by_a_later_wait() {
        let (batches, opened) = Default::default();
        let r = building();
        r.post(&[drv("a")], || fake(&batches, &opened));
        let other = r.clone();
        let waiter = thread::spawn(move || other.wait(&[drv("a")], || panic!("opened twice")));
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
        r.wait(&[drv("a"), drv("b"), drv("c")], || panic!("opened twice"));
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
        r.wait(&[drv("a"), drv("b"), drv("c")], || panic!("opened twice"));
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
        let v = r.wait(&[drv("a"), drv("b")], || panic!("opened twice"));
        assert_eq!(v, [Verdict::Built, Verdict::Built]);
        // the refusal set the limit, so no third attempt
        r.post(&[drv("c")], || panic!("opened twice"));
        go.send(()).unwrap();
        assert_eq!(
            r.wait(&[drv("c")], || panic!("opened twice")),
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
        let dropper = thread::spawn(move || drop(r));
        // the running build ends only after the handle closed
        while !shared.lock().closed {
            thread::yield_now();
        }
        go.send(()).unwrap();
        dropper.join().unwrap();
        assert!(starts.try_recv().is_err());
    }

    /// Refuses to upload a batch with a root named `bad.drv`, the way a
    /// source that cannot be dumped fails before any build is sent.
    struct FailOn;

    impl Uploader for FailOn {
        fn upload(
            &mut self,
            _: &mut dyn Backend,
            roots: &[StorePath],
            _: &mut dyn FnMut(Event),
        ) -> Result<Stats> {
            match roots.iter().any(|r| r.name() == "bad.drv") {
                true => Err(Error::Plan("cannot dump a source".into())),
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
        let (outcomes, refused) =
            submit(&mut d, &mut FailOn, &[drv("a"), drv("bad"), drv("b")]).unwrap();
        let built: Vec<&str> = outcomes.iter().map(|o| o.drv.name()).collect();
        assert_eq!(built, ["a.drv", "b.drv"]);
        assert!(outcomes.iter().all(|o| o.success));
        assert_eq!(refused.len(), 1);
        assert!(refused[&drv("bad")].contains("cannot dump"), "{refused:?}");
        let (outcomes, refused) = submit(&mut d, &mut FailOn, &[drv("c")]).unwrap();
        assert!(outcomes[0].success && refused.is_empty());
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
            r.wait(&[drv("a")], || fake(&batches, &opened)),
            [Verdict::Built]
        );
        r.close();
        let v = r.wait(&[drv("b")], || panic!("opened twice"));
        assert!(
            matches!(&v[0], Verdict::Unreachable(m) if m.contains("is over")),
            "{v:?}"
        );
        assert_eq!(r.known(&drv("a")), Some(Verdict::Built));
        assert_eq!(batches.lock().unwrap().concat(), ["a.drv"]);
    }

    #[test]
    fn a_builder_that_cannot_be_reached_answers_every_request() {
        let r = building();
        let open = || -> Open { Arc::new(|| Err(Error::Protocol("no daemon".into()))) };
        let v = r.wait(&[drv("a")], open);
        assert!(
            matches!(&v[0], Verdict::Unreachable(m) if m.contains("no daemon")),
            "{v:?}"
        );
        let v = r.wait(&[drv("b")], || panic!("opened twice"));
        assert!(
            matches!(&v[0], Verdict::Unreachable(m) if m.contains("no daemon")),
            "{v:?}"
        );
    }

    #[test]
    fn a_lost_connection_fails_the_batch_and_what_follows() {
        let (batches, opened) = Default::default();
        let r = building();
        let v = r.wait(&[drv("broken")], || fake(&batches, &opened));
        assert!(
            matches!(&v[0], Verdict::Unreachable(m) if m.contains("connection reset")),
            "{v:?}"
        );
        let v = r.wait(&[drv("a")], || panic!("opened twice"));
        assert!(
            matches!(&v[0], Verdict::Unreachable(m) if m.contains("connection reset")),
            "{v:?}"
        );
        assert_eq!(opened.load(Ordering::SeqCst), 1);
    }

    /// A post right after a lost connection opens no new one, even while
    /// the old one is still closing.
    #[test]
    fn a_post_right_after_a_lost_connection_opens_nothing() {
        struct Lost;
        impl Build for Lost {
            fn build(&mut self, _: &[StorePath]) -> Result<Vec<Verdict>> {
                Err(Error::Protocol("connection reset".into()))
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
        r.wait(&[drv("broken")], || open);
        let v = r.wait(&[drv("a")], || panic!("opened twice"));
        assert!(
            matches!(&v[0], Verdict::Unreachable(m) if m.contains("was lost")),
            "{v:?}"
        );
        assert_eq!(opened.load(Ordering::SeqCst), 1);
    }
}
