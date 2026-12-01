//! Builds during evaluation (import from derivation).
//!
//! One thread per evaluation, started by the first derivation an evaluation
//! needs built. It owns the connection to the builder, so the evaluator
//! never speaks to a store. A fiber posts derivations and the demand path
//! waits for their verdicts. Each derivation is built at most once per run,
//! with every output, and its verdict is kept: a failure is as final as a
//! success.
//!
//! The handle lives in the evaluator and clones by reference. The thread
//! ends, and the connection closes, when the last evaluator of the run
//! drops it.
//!
//! An evaluator builds only when its configuration says so
//! (`EvalConfig::builds`). The default handle is off and answers
//! [`Verdict::Unreachable`]: evaluating an expression in a library, a test
//! or a fuzzer starts no build.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{Builder as ThreadBuilder, JoinHandle};

use crate::build::executor::Places;
use crate::build::render::Style;
use crate::build::upload::StreamUpload;
use crate::build::{Dispatcher, Target};
use crate::error::Result;
use crate::eval::Evaluator;
use crate::provenance::Provenance;
use crate::remote::worker::Options;
use crate::store::path::StorePath;
use crate::{session, settings};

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

/// What builds a batch. The real one is [`Store`]; a test brings its own.
pub trait Build {
    /// One verdict per derivation of `drvs`, in their order.
    fn build(&mut self, drvs: &[StorePath]) -> Result<Vec<Verdict>>;
}

/// Makes the [`Build`] on the build thread, on the first batch.
pub type Open = Box<dyn FnOnce() -> Result<Box<dyn Build>> + Send>;

#[derive(Default)]
struct State {
    /// `None` until the verdict.
    drvs: HashMap<StorePath, Option<Verdict>>,
    tx: Option<Sender<StorePath>>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    done: Condvar,
}

/// Shared on clone. The default one is off.
#[derive(Clone, Default)]
pub struct Realiser(Arc<Owner>);

/// Joins the thread when the last handle goes.
#[derive(Default)]
/// The flag says an output was realised whose closure no pure read walked
/// yet ([`Realiser::realised`]).
struct Owner(Arc<Shared>, bool, AtomicBool);

impl Drop for Owner {
    fn drop(&mut self) {
        let thread = {
            let mut s = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
            s.tx = None;
            s.thread.take()
        };
        if let Some(t) = thread {
            let _ = t.join();
        }
    }
}

impl Realiser {
    /// A handle that builds when `on`.
    pub fn new(on: bool) -> Realiser {
        Realiser(Arc::new(Owner(Arc::default(), on, AtomicBool::new(false))))
    }

    /// An output was marked realised in the table of known paths, after the
    /// mark: its closure is for a pure read to walk.
    pub fn realised(&self) {
        self.0.2.store(true, Ordering::Release);
    }

    /// Whether an output was realised since the last call, before the walk
    /// of the closures. One atomic swap: a refused pure read asks for every
    /// component of its path.
    pub fn take_unwalked(&self) -> bool {
        self.0.2.swap(false, Ordering::AcqRel)
    }

    /// The verdict `drv` already has, without asking for one.
    pub fn known(&self, drv: &StorePath) -> Option<Verdict> {
        self.0.0.state.lock().unwrap().drvs.get(drv)?.clone()
    }

    /// Asks for `drvs` to be built and does not wait. `open` is called at
    /// most once per run, on the build thread.
    pub fn post(&self, drvs: &[StorePath], open: impl FnOnce() -> Open) {
        let shared = &self.0.0;
        let mut s = shared.state.lock().unwrap();
        let mut open = Some(open);
        for d in drvs {
            let Entry::Vacant(slot) = s.drvs.entry(d.clone()) else {
                continue;
            };
            if !self.0.1 {
                let off = Verdict::Unreachable("this evaluation was given no builder".into());
                slot.insert(Some(off));
                continue;
            }
            slot.insert(None);
            // the thread is started once, so `open` is still there
            let mut why = "the build thread is gone".to_string();
            if let Some(open) = open.take().filter(|_| s.tx.is_none()) {
                let (tx, rx) = channel();
                let (shared, open) = (shared.clone(), open());
                match ThreadBuilder::new()
                    .name("realise".into())
                    .spawn(session::bind(move || run(&shared, rx, open)))
                {
                    Ok(t) => {
                        s.thread = Some(t);
                        s.tx = Some(tx);
                    }
                    Err(e) => why = format!("cannot start the build thread: {e}"),
                }
            }
            let sent = s.tx.as_ref().is_some_and(|tx| tx.send(d.clone()).is_ok());
            if !sent {
                s.drvs.insert(d.clone(), Some(Verdict::Unreachable(why)));
            }
        }
    }

    /// [`Realiser::post`], then the verdicts, in the order of `drvs`. Blocks
    /// the calling thread: only the demand path may wait.
    // Never inlined into a function that forces: this blocks the thread a
    // fiber runs on (ARCHITECTURE.md, "Changing the evaluator").
    #[inline(never)]
    pub fn wait(&self, drvs: &[StorePath], open: impl FnOnce() -> Open) -> Vec<Verdict> {
        self.post(drvs, open);
        let shared = &self.0.0;
        let mut s = shared.state.lock().unwrap();
        loop {
            let all: Option<Vec<Verdict>> = drvs.iter().map(|d| s.drvs.get(d)?.clone()).collect();
            match all {
                Some(v) => return v,
                None => s = shared.done.wait(s).unwrap(),
            }
        }
    }
}

fn publish(shared: &Shared, verdicts: impl IntoIterator<Item = (StorePath, Verdict)>) {
    let mut s = shared.state.lock().unwrap();
    for (d, v) in verdicts {
        s.drvs.insert(d, Some(v));
    }
    shared.done.notify_all();
}

/// The first derivation and what queued behind it.
fn next_batch(rx: &Receiver<StorePath>) -> Option<Vec<StorePath>> {
    let mut batch = vec![rx.recv().ok()?];
    while let Ok(d) = rx.try_recv() {
        batch.push(d);
    }
    Some(batch)
}

fn run(shared: &Shared, rx: Receiver<StorePath>, open: Open) {
    let mut open = Some(open);
    let mut build: Option<Box<dyn Build>> = None;
    while let Some(batch) = next_batch(&rx) {
        if let Some(open) = open.take() {
            match open() {
                Ok(b) => build = Some(b),
                Err(e) => {
                    let why = Verdict::Unreachable(e.to_string());
                    publish(shared, batch.into_iter().map(|d| (d, why.clone())));
                    break;
                }
            }
        }
        let Some(b) = build.as_mut() else { break };
        match b.build(&batch) {
            Ok(v) => publish(shared, batch.into_iter().zip(v)),
            Err(e) => {
                let why = Verdict::Unreachable(e.to_string());
                publish(shared, batch.into_iter().map(|d| (d, why.clone())));
                break;
            }
        }
    }
    // the connection is gone: what is queued, and what comes later, has an
    // answer all the same
    drop(build);
    let why = Verdict::Unreachable("the connection to the builder was lost".into());
    loop {
        {
            let mut s = shared.state.lock().unwrap();
            for v in s.drvs.values_mut().filter(|v| v.is_none()) {
                *v = Some(why.clone());
            }
            shared.done.notify_all();
        }
        if rx.recv().is_err() {
            return;
        }
    }
}

/// The builder of a run: one dispatcher, and the upload that remembers what
/// the builder holds.
pub struct Store {
    d: Dispatcher,
    up: StreamUpload,
}

/// The [`Open`] of an evaluation: its tables, and the first place the
/// `builder` setting names, else nix.conf's `store`. `keep-going` is on, so
/// one failure leaves no other derivation of a batch without a verdict.
pub fn opener(ev: &Evaluator) -> Open {
    let (drvs, sources) = (ev.drv.drvs.clone(), ev.known.clone());
    let cfg = ev.session().nix_conf.get().cloned().unwrap_or_default();
    Box::new(move || {
        let places = Places::parse(&settings::builders(None, &cfg), &cfg.system())?;
        let options = Options {
            keep_going: true,
            ..Options::fields(&cfg)?
        };
        let transport = &places.get(0).transport;
        let d = Dispatcher::open(transport, &options, Provenance::off(), Style::detect())?;
        let up = StreamUpload::new(drvs, sources);
        Ok(Box::new(Store { d, up }) as Box<dyn Build>)
    })
}

impl Build for Store {
    fn build(&mut self, drvs: &[StorePath]) -> Result<Vec<Verdict>> {
        let batch = drvs
            .iter()
            .map(|d| Target::new(d.name(), d.clone(), Vec::new()))
            .collect();
        let outcomes = self.d.submit(&mut self.up, batch)?;
        Ok(drvs
            .iter()
            .map(|d| match outcomes.iter().find(|o| o.drv == *d) {
                Some(o) if o.success => Verdict::Built,
                Some(o) => Verdict::Failed(o.reason.clone().unwrap_or_default()),
                None => Verdict::Unreachable(format!("the builder gave no result for '{d}'")),
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc::sync_channel;
    use std::thread;

    fn drv(name: &str) -> StorePath {
        StorePath::from_base_name(&format!("00000000000000000000000000000000-{name}.drv")).unwrap()
    }

    /// Fails a derivation named `bad`, and counts what it was asked.
    struct Fake {
        batches: Arc<Mutex<Vec<Vec<String>>>>,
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

    fn fake(batches: &Arc<Mutex<Vec<Vec<String>>>>, opened: &Arc<AtomicUsize>) -> Open {
        let (batches, opened) = (batches.clone(), opened.clone());
        Box::new(move || {
            opened.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(Fake { batches }) as Box<dyn Build>)
        })
    }

    #[test]
    fn a_derivation_is_built_once_and_its_verdict_kept() {
        let (batches, opened) = Default::default();
        let r = Realiser::new(true);
        assert_eq!(r.known(&drv("a")), None);
        let v = r.wait(&[drv("a"), drv("bad")], || fake(&batches, &opened));
        assert_eq!(v, [Verdict::Built, Verdict::Failed("exit code 1".into())]);
        let v = r.wait(&[drv("bad"), drv("a")], || panic!("opened twice"));
        assert_eq!(v, [Verdict::Failed("exit code 1".into()), Verdict::Built]);
        assert_eq!(r.known(&drv("a")), Some(Verdict::Built));
        assert_eq!(opened.load(Ordering::SeqCst), 1);
        let asked: Vec<String> = batches.lock().unwrap().concat();
        assert_eq!(asked.len(), 2, "{asked:?}");
    }

    #[test]
    fn nothing_is_opened_before_the_first_derivation() {
        let (batches, opened) = Default::default();
        let r = Realiser::new(true);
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
        let r = Realiser::new(true);
        r.post(&[drv("a")], || fake(&batches, &opened));
        let other = r.clone();
        let waiter = thread::spawn(move || other.wait(&[drv("a")], || panic!("opened twice")));
        assert_eq!(waiter.join().unwrap(), [Verdict::Built]);
        assert_eq!(batches.lock().unwrap().concat(), ["a.drv"]);
    }

    #[test]
    fn what_queues_behind_a_build_is_one_batch() {
        struct Slow(Receiver<()>, Arc<Mutex<Vec<usize>>>);
        impl Build for Slow {
            fn build(&mut self, drvs: &[StorePath]) -> Result<Vec<Verdict>> {
                self.1.lock().unwrap().push(drvs.len());
                self.0.recv().unwrap();
                Ok(vec![Verdict::Built; drvs.len()])
            }
        }
        let (go, gate) = sync_channel(0);
        let sizes: Arc<Mutex<Vec<usize>>> = Default::default();
        let seen = sizes.clone();
        let r = Realiser::new(true);
        r.post(&[drv("a")], || {
            Box::new(move || Ok(Box::new(Slow(gate, seen)) as Box<dyn Build>))
        });
        // the first build is running once this send is taken
        while sizes.lock().unwrap().is_empty() {
            thread::yield_now();
        }
        r.post(&[drv("b"), drv("c")], || panic!("opened twice"));
        go.send(()).unwrap();
        go.send(()).unwrap();
        r.wait(&[drv("a"), drv("b"), drv("c")], || panic!("opened twice"));
        assert_eq!(*sizes.lock().unwrap(), [1, 2]);
    }

    #[test]
    fn a_builder_that_cannot_be_reached_answers_every_request() {
        let r = Realiser::new(true);
        let open = || -> Open { Box::new(|| Err(Error::Protocol("no daemon".into()))) };
        let v = r.wait(&[drv("a")], open);
        assert!(
            matches!(&v[0], Verdict::Unreachable(m) if m.contains("no daemon")),
            "{v:?}"
        );
        let v = r.wait(&[drv("b")], || panic!("opened twice"));
        assert!(matches!(&v[0], Verdict::Unreachable(_)), "{v:?}");
    }

    #[test]
    fn a_lost_connection_fails_the_batch_and_what_follows() {
        let (batches, opened) = Default::default();
        let r = Realiser::new(true);
        let v = r.wait(&[drv("broken")], || fake(&batches, &opened));
        assert!(
            matches!(&v[0], Verdict::Unreachable(m) if m.contains("connection reset")),
            "{v:?}"
        );
        let v = r.wait(&[drv("a")], || panic!("opened twice"));
        assert!(matches!(&v[0], Verdict::Unreachable(_)), "{v:?}");
    }
}
