//! Evaluator side of the parallel runtime: the driver that gives every
//! fiber an `Evaluator`, the parallel `force_thunk`, strict-demand fan-out,
//! and the range tasks helpers run.

use std::collections::HashMap;
use std::mem;
use std::ops::Range;
use std::sync::Mutex;
use std::sync::atomic::Ordering;
use std::time::Instant;

use super::sched::{self, Driver, Runtime, Slot, Task, Worker};
use super::thunk::{self, Claim};
use super::{Ctx, fiber};
use crate::eval::{self, Error, ErrorKind, EvalResult, Evaluator, Pos};
use crate::jobs;
use crate::lint::Finding;
use crate::runtime::{AttrsObj, Cell, Kind, ListObj, Value, Word};
use crate::syntax::symbol::{FxHashSet, Sym};

#[cfg(all(test, unix))]
mod dump_tests;

pub const MIN_FANOUT: usize = 4;
pub const BATCH: u32 = 16;

/// `IETS_FANOUT` bitmask for experiments: 1 deep, 2 coerce, 4 list builtins.
#[inline]
fn fanout_mask(ev: &Evaluator) -> u32 {
    ev.session().settings().fanout
}

pub const T_LIST_WHNF: u8 = 1;
pub const T_ATTRS_WHNF: u8 = 2;
pub const T_LIST_DEEP: u8 = 3;
pub const T_ATTRS_DEEP: u8 = 4;
/// Coercion-shaped walk: lists element-wise, derivations to `outPath`,
/// other attrsets attribute-wise. What `derivationStrict`, `toJSON` and
/// `concatStringsSep` demand.
pub const T_LIST_COERCE: u8 = 6;
pub const T_ATTRS_COERCE: u8 = 7;
/// `iets eval-jobs` prefetch of a range of attrs (`crate::jobs`).
pub const T_JOB: u8 = 8;
/// The same walk for `toJSON` and structured attrs, where a set with no
/// `outPath` is printed attribute by attribute.
pub const T_LIST_JSON: u8 = 9;
pub const T_ATTRS_JSON: u8 = 10;
/// Task kind flag: the fiber that runs it is certain (`Ctx::certain`).
const CERTAIN: u8 = 0x80;
const COERCE_BATCH: u32 = 4;

/// The root evaluator, cloned for every fiber. The `Sync`/`Send` impls
/// below are why it is a type of its own.
pub struct SyncEv(pub Evaluator);
// SAFETY: the template is only read through `Clone`, which copies scalars
// and bumps reference counts on the shared handles.
unsafe impl Sync for SyncEv {}
unsafe impl Send for SyncEv {}

impl Driver for SyncEv {
    fn new_user(&self, _rt: &Runtime) -> *mut () {
        let mut ev = self.0.clone();
        // Pre-existing work belongs to the evaluator that did it.
        ev.clear_local_counts();
        Box::into_raw(Box::new(ev)) as *mut ()
    }

    fn drop_user(&self, user: *mut ()) {
        // SAFETY: `user` is a `Box<Evaluator>` from `new_user` or `try_run`,
        // dropped once by the teardown.
        drop(unsafe { Box::from_raw(user as *mut Evaluator) });
    }

    fn run_task(&self, _rt: &Runtime, slot: &mut Slot) {
        // Everything below reaches the slot through this pointer, so no
        // reference to it is live across the task (see `slot_mut`).
        let slot: *mut Slot = slot;
        // SAFETY: the fiber about to run owns the slot and its evaluator:
        // the scheduler resumes a slot on one worker at a time, and no
        // other reference to either is live here.
        unsafe {
            let ev = ev_of(slot);
            init_ctx(ev, slot);
            let t = (*slot).task;
            run_task(ev, t);
            ev.fold_counters();
        }
    }

    fn on_switch(&self, slot: &mut Slot, w: &mut Worker) {
        // SAFETY: the fiber is switched out and this worker holds the slot,
        // so nothing else references its evaluator.
        let ev = unsafe { ev_of(slot) };
        mem::swap(&mut ev.arena, &mut w.arena);
        ev.interner.swap_cache(&mut w.icache);
        // a fiber parked in the middle of a task keeps its counters until it
        // is resumed, which a stats line printed meanwhile would not see
        ev.fold_counters();
        // the arena stays with the worker, so the run's memory is the sum over
        // workers; on a switch-in `w.arena` is the placeholder and folds zero
        ev.fold_arena(&mut w.arena);
    }
}

/// The evaluator of `slot`, for the fiber that owns it.
///
/// # Safety
/// The caller must own the slot — it runs on that fiber, or the fiber is
/// switched out and this worker holds it — and must hold no other
/// reference to that evaluator.
#[inline]
pub unsafe fn ev_of(slot: *mut Slot) -> &'static mut Evaluator {
    // SAFETY: `new_user` leaked a `Box<Evaluator>` into `user`; the
    // reference is derived from that raw pointer, and the caller
    // guarantees it is the only live one.
    unsafe { &mut *((*slot).user as *mut Evaluator) }
}

/// Bind a slot's evaluator to the fiber that is about to run.
///
/// # Safety
/// `slot` must be the live slot of the fiber that will run `ev`.
pub unsafe fn init_ctx(ev: &mut Evaluator, slot: *mut Slot) {
    // SAFETY: per the contract; only the slot's own fields are read, and
    // the pointer is stored for `slot_mut` to derive borrows from.
    let s = unsafe { &*slot };
    ev.par = Ctx {
        on: true,
        id: s.id,
        is_main: s.is_main,
        timeline_start: s.runtime().timeline_start,
        cancelled: false,
        stack_lo: s.fiber.stack.limit(),
        frames: 0,
        fx: Log::default(),
        slot,
        certain: s.is_main,
        pending: false,
        awaited: Vec::new(),
        order_bail: None,
    };
    ev.interner.helper = !s.is_main;
    ev.call_depth = 0;
}

/// Exclusive borrow of the slot this evaluator's fiber runs on.
///
/// # Safety
/// The borrow must not outlive the call it is passed to, and no other borrow of
/// the slot may be live across it. One fiber owns a slot at a time: a single
/// worker resumes it, and `init_ctx` binds it to the evaluator that fiber runs
/// (docs/explanation/evaluation.md).
#[inline]
pub unsafe fn ev_slot(ev: &Evaluator) -> &'static mut Slot {
    // SAFETY: derived from the raw pointer `init_ctx` stored, never from a
    // reference to the slot; exclusivity is the caller's contract.
    unsafe { &mut *ev.par.slot }
}

#[inline]
unsafe fn slot_mut(ev: &Evaluator) -> &'static mut Slot {
    // SAFETY: same contract as `ev_slot`, which the callers below keep by
    // passing the borrow straight into one call.
    unsafe { ev_slot(ev) }
}

/// Shared view of the slot: its atomics and its runtime handle.
#[inline]
fn slot_ref(ev: &Evaluator) -> &'static Slot {
    // SAFETY: the pointer `init_ctx` stored; a slot outlives its fiber, and no
    // exclusive borrow of the slot is live inside the callers below.
    unsafe { &*ev.par.slot }
}

fn cancelled() -> Box<Error> {
    Error::boxed(ErrorKind::Cancelled, "cancelled", Pos::NONE)
}

/// The fiber is about to go below the margin above its guard page. A
/// helper drops its task, so the demand path — which has the same stack as
/// the sequential run — decides the result; the demand path reports what
/// Nix reports.
#[cold]
pub(crate) fn stack_exhausted(ev: &mut Evaluator, pos: Pos) -> Box<Error> {
    if ev.par.is_main {
        Error::boxed(
            ErrorKind::StackOverflow,
            "stack overflow (possible infinite recursion)",
            pos,
        )
    } else {
        ev.par.cancelled = true;
        cancelled()
    }
}

/// True when this fiber has less than the margin of stack left.
#[inline]
pub fn stack_low(ev: &Evaluator) -> bool {
    ev.par.stack_lo != 0 && fiber::sp() < ev.par.stack_lo
}

/// True once this helper fiber must stop: cancelled by deadlock resolution.
#[inline]
pub fn bail_requested(ev: &Evaluator) -> bool {
    if ev.par.is_main {
        return false;
    }
    if ev.par.cancelled {
        return true;
    }
    slot_ref(ev).cancel.load(Ordering::Relaxed)
}

/// Parallel `Evaluator::force_thunk`: claim, evaluate, publish. A thunk
/// another fiber already forced is answered here and not in the claim
/// protocol, the way the sequential path answers it. A helper leaves the
/// cell boxed, so this is the whole cost of reading a value a helper
/// computed, and every later reader of that cell pays it again.
#[inline]
pub fn force_thunk(ev: &mut Evaluator, w: Word) -> EvalResult<Word> {
    let cell = w.thunk_state_cell();
    // Acquire pairs with the publish that released the value cell.
    let st = cell.get();
    if !st.is_blackhole() && !w.thunk_unforced(st) {
        if w.thunk_speculated(st) {
            read_speculated(ev, cell, st);
        }
        return Ok(w.thunk_value());
    }
    claim_and_run(ev, w, cell)
}

/// A fiber reads a value a helper computed. The demand path takes it: the
/// mark is upgraded so the printers show the value, and the effects parked
/// on the thunk become the program's. A helper notes that the thunk it is
/// forcing read it, so its effects come out where the demand path would
/// have run them.
#[inline]
fn read_speculated(ev: &mut Evaluator, cell: &Cell, st: Word) {
    if ev.par.is_main {
        cell.set(Word::EMPTY);
        if st == Word::SPECULATED_FX {
            release(ev, cell);
        }
    } else if st == Word::SPECULATED_FX && ev.par.frames != 0 {
        note_names(ev);
        ev.par.fx.0.push(Effect::Read(cell as *const Cell as u64));
    }
}

#[inline(never)]
fn claim_and_run(ev: &mut Evaluator, w: Word, cell: &'static Cell) -> EvalResult<Word> {
    let me = ev.par.id;
    let key = cell as *const Cell as u64;
    // SAFETY (every `slot_mut` below): this fiber owns its slot, and each
    // borrow goes straight into one call, so no two are ever live at once.
    //
    // `payload` is the state word the cell held (env, arg, or the map
    // word); a reset stores it back.
    let payload = loop {
        // a thunk that already failed for another helper is not worth
        // starting again: the demand path evaluates it and reports. The
        // check is inside the loop so a waiter that the failure woke stops
        // instead of claiming the reset thunk.
        if !ev.par.is_main && sched::any_failed() {
            let ranked = |name| ev.interner.rank(name).is_some();
            if let Some(why) = slot_ref(ev).runtime().failed(key, ranked) {
                if !ev.par.cancelled {
                    ev.par.order_bail = why;
                }
                ev.par.cancelled = true;
                return Err(cancelled());
            }
        }
        match thunk::try_claim(cell, me, |st| w.thunk_unforced(st)) {
            Claim::Won(p) => break p,
            Claim::Value(st) => {
                if w.thunk_speculated(st) {
                    read_speculated(ev, cell, st);
                }
                return Ok(w.thunk_value());
            }
            Claim::Mine => {
                return Err(Error::boxed(
                    ErrorKind::InfiniteRecursion,
                    "infinite recursion encountered",
                    ev.thunk_pos(w),
                ));
            }
            Claim::Busy(cur) => {
                if thunk::wait(unsafe { slot_mut(ev) }, cell, cur).is_err() {
                    ev.par.cancelled = true;
                    return Err(cancelled());
                }
            }
        }
    };
    if ev.par.timeline_start.is_some() && ev.par.is_main && w.thunk_kind() == Kind::Thunk {
        let p = eval::ir_pos(w.as_thunk().ir());
        slot_ref(ev)
            .runtime()
            .main_pos
            .store(p.0, Ordering::Relaxed);
    }
    if bail_requested(ev) {
        ev.par.cancelled = true;
        thunk::publish(unsafe { slot_mut(ev) }, cell, payload);
        return Err(cancelled());
    }
    if stack_low(ev) {
        let e = stack_exhausted(ev, ev.thunk_pos(w));
        thunk::publish(unsafe { slot_mut(ev) }, cell, payload);
        return Err(e);
    }
    // a helper's effects from here on are this thunk's, in their order
    let spec = !ev.par.is_main;
    note_names(ev);
    let mark = ev.par.fx.0.len();
    ev.par.frames += spec as u32;
    let r = ev.run_thunk(w, payload);
    note_names(ev);
    prune_ranked(ev, mark);
    ev.par.frames -= spec as u32;
    match r {
        Ok(v) => {
            debug_assert!(!v.is_thunk());
            if ev.par.cancelled {
                // Bailed (or hit an effect) somewhere below: transient.
                ev.par.fx.0.truncate(mark);
                thunk::publish(unsafe { slot_mut(ev) }, cell, payload);
                Err(cancelled())
            } else {
                // a value with parked effects is found only through the
                // state, whose read replays them
                let done = if ev.par.fx.0.len() > mark {
                    park(ev, key, mark);
                    w.thunk_hold(v)
                } else {
                    w.thunk_finish(v, ev.par.is_main)
                };
                thunk::publish(unsafe { slot_mut(ev) }, cell, done);
                Ok(v)
            }
        }
        Err(e) => {
            if !ev.par.is_main {
                let rt = slot_ref(ev).runtime();
                // After a helper hits an effect, repeated cancellations can
                // revisit entire dependency chains before the main fiber does.
                // A cell given up for a pending build is forced again once
                // the build is done, so it is not marked.
                let retried = ev.par.pending;
                if e.kind == ErrorKind::Cancelled
                    && let Some(name) = ev.par.order_bail
                {
                    // it would bail again until the demand path ranks `name`
                    rt.note_order_failed(key, name);
                } else if e.kind != ErrorKind::Cancelled
                    || (rt.effect_bails.load(Ordering::Relaxed) != 0 && !retried)
                {
                    rt.note_failed(key);
                }
            }
            // a `tryEval` above may catch the error and keep its value: the
            // thunk that forced this one carries what it did
            if ev.par.cancelled || e.kind == ErrorKind::Cancelled || ev.par.frames == 0 {
                ev.par.fx.0.truncate(mark);
            }
            thunk::publish(unsafe { slot_mut(ev) }, cell, payload);
            Err(e)
        }
    }
}

/// The thunk and position of a callback in its ordered effect group.
pub(crate) type Callbacks = Mutex<HashMap<(u64, usize), Deferred>>;
type Steps = Vec<Effect<()>>;

/// Lint data and child keys follow a thunk across runs. A callback step
/// names its place in the producing runtime's table.
pub(crate) struct Pending(Box<[Mutex<HashMap<u64, Steps>>]>);

/// Shards of `Pending`: every helper thunk with effects parks here.
const PENDING_SHARDS: usize = 64;

impl Default for Pending {
    fn default() -> Pending {
        Pending((0..PENDING_SHARDS).map(|_| Mutex::default()).collect())
    }
}

impl Pending {
    fn shard(&self, key: u64) -> &Mutex<HashMap<u64, Steps>> {
        &self.0[(key >> 4) as usize % PENDING_SHARDS]
    }

    fn take(&self, key: u64) -> Option<Steps> {
        self.shard(key).lock().unwrap().remove(&key)
    }

    fn insert(&self, key: u64, steps: Steps) {
        self.shard(key).lock().unwrap().insert(key, steps);
    }
}

/// Parks the effects a helper produced since `mark` on the thunk at `key`,
/// before its value is published. The thunk that forced it reads it.
#[cold]
fn park(ev: &mut Evaluator, key: u64, mark: usize) {
    let fx = ev.par.fx.0.split_off(mark);
    let steps = fx
        .into_iter()
        .enumerate()
        .map(|(i, effect)| match effect {
            Effect::Run(f) => {
                let callbacks = slot_ref(ev).runtime().callbacks.get_or_init(Mutex::default);
                callbacks.lock().unwrap().insert((key, i), f);
                Effect::Run(())
            }
            Effect::Lint(finding) => Effect::Lint(finding),
            Effect::Read(child) => Effect::Read(child),
            Effect::Publish(sym) => Effect::Publish(sym),
        })
        .collect();
    ev.session().pending_effects.insert(key, steps);
    if ev.par.frames != 0 {
        ev.par.fx.0.push(Effect::Read(key));
    }
}

/// `trace`/`warn` in a helper fiber: the helper abandons its task instead
/// of printing. Cancel is sticky, so every thunk still open in this fiber
/// is reset and no value built after the effect escapes into a cell; the
/// demand path re-evaluates and prints. Returns false when the caller
/// should print.
#[inline]
pub fn journal(ev: &mut Evaluator) -> bool {
    if ev.par.on && !ev.par.is_main {
        ev.par.cancelled = true;
        slot_ref(ev)
            .runtime()
            .effect_bails
            .fetch_add(1, Ordering::Relaxed);
        true
    } else {
        false
    }
}

/// An import needs a build. `None` on the demand path, which waits. A
/// helper gives up its cell, as for `journal`, and gets whether it is
/// certain and so posts the build.
pub fn await_build(ev: &mut Evaluator) -> Option<bool> {
    if !journal(ev) {
        return None;
    }
    ev.par.pending = ev.par.certain;
    Some(ev.par.certain)
}

/// At a cell boundary of a range task: whether the task goes on after a cell
/// was given up for a pending build. No thunk is open here, so clearing the
/// cancel flag is safe. Any other failure ends the task.
fn resume(ev: &mut Evaluator) -> bool {
    if !ev.par.pending || ev.par.frames != 0 {
        return false;
    }
    ev.par.pending = false;
    ev.par.cancelled = false;
    ev.par.order_bail = None;
    true
}

/// Retry a helper on demand before observing or publishing order-dependent state.
#[inline]
pub(crate) fn require_demand(ev: &mut Evaluator) -> EvalResult<()> {
    if journal(ev) {
        Err(cancelled())
    } else {
        Ok(())
    }
}

/// Retry a helper on demand before it depends on the rank of `name`, which
/// only the demand path knows yet. It runs no effect, so unlike `journal` it
/// does not count: helpers skip the thunks it cancels until `name` is ranked.
#[inline]
pub(crate) fn cancel_for_order(ev: &mut Evaluator, name: Sym) -> EvalResult<()> {
    if ev.par.on && !ev.par.is_main {
        if !ev.par.cancelled {
            ev.par.order_bail = Some(name);
        }
        ev.par.cancelled = true;
        Err(cancelled())
    } else {
        Ok(())
    }
}

pub(crate) type Deferred = Box<dyn FnOnce(&mut Evaluator) + Send>;

/// One step of a thunk's effects, in the order its evaluation made it. A
/// `Read` is the value of another speculated thunk with effects: those run
/// there, unless an earlier demand already ran them.
enum Effect<F> {
    Run(F),
    Lint(Box<Finding>),
    Read(u64),
    /// A name the helper interned before the demand path ranked it.
    Publish(Sym),
}

/// The effects of the thunks a helper is forcing (`Ctx::fx`). A clone is a
/// fresh fiber, which forces nothing.
#[derive(Default)]
pub struct Log(Vec<Effect<Deferred>>);

impl Clone for Log {
    fn clone(&self) -> Log {
        Log::default()
    }
}

/// Run an effect on demand. A helper parks it on the innermost thunk it
/// forces. Taking that value directly or through a parent runs the callback
/// in sequential order. Unused callbacks are dropped when this runtime ends.
/// Only for an effect the program may lose without losing anything it returns.
pub fn defer(ev: &mut Evaluator, f: impl FnOnce(&mut Evaluator) + Send + 'static) {
    if ev.par.is_main || ev.par.frames == 0 {
        f(ev);
        return;
    }
    note_names(ev);
    ev.par.fx.0.push(Effect::Run(Box::new(f)));
}

pub(crate) fn defer_finding(ev: &mut Evaluator, finding: Finding) {
    if ev.par.is_main || ev.par.frames == 0 {
        ev.lints.record(finding);
    } else {
        ev.par.fx.0.push(Effect::Lint(Box::new(finding)));
    }
}

/// Parks the names this helper interned since the last effect, so that the
/// demand path publishes them where it takes the thunk. Outside a thunk
/// they are dropped: the demand path publishes such a name where it meets it.
#[inline]
fn note_names(ev: &mut Evaluator) {
    if ev.interner.fresh.is_empty() {
        return;
    }
    if ev.par.frames == 0 {
        ev.interner.fresh.clear();
        return;
    }
    let fresh = ev.interner.fresh.drain(..).map(Effect::Publish);
    ev.par.fx.0.extend(fresh);
}

/// Drops the Publish steps since `mark` whose name is ranked by now, and
/// repeats: their replay changes nothing. A thunk left with no step parks
/// nothing and is not `SPECULATED_FX`, so neither is the thunk reading it.
fn prune_ranked(ev: &mut Evaluator, mark: usize) {
    if ev.par.fx.0.len() <= mark {
        return;
    }
    let tail = ev.par.fx.0.split_off(mark);
    let interner = &ev.interner;
    let mut seen = FxHashSet::default();
    ev.par.fx.0.extend(tail.into_iter().filter(|e| match e {
        Effect::Publish(sym) => interner.rank(*sym).is_none() && seen.insert(*sym),
        _ => true,
    }));
}

/// The demand path took the value of the thunk at `key`: its effects, and
/// those of the thunks it read that nothing took before, are now the
/// program's.
#[cold]
pub(crate) fn release(ev: &mut Evaluator, cell: &Cell) {
    let key = cell as *const Cell as u64;
    let Some(fx) = ev.session().pending_effects.take(key) else {
        return;
    };
    let mut stack = vec![(key, fx.into_iter().enumerate())];
    while let Some((key, top)) = stack.last_mut() {
        match top.next() {
            Some((i, Effect::Run(()))) => {
                if ev.par.on
                    && let Some(callbacks) = slot_ref(ev).runtime().callbacks.get()
                {
                    let f = callbacks.lock().unwrap().remove(&(*key, i));
                    if let Some(f) = f {
                        f(ev);
                    }
                }
            }
            Some((_, Effect::Lint(finding))) => {
                ev.lints.record(*finding);
            }
            Some((_, Effect::Publish(sym))) => {
                ev.interner.publish(sym);
            }
            Some((_, Effect::Read(k))) => {
                if let Some(fx) = ev.session().pending_effects.take(k) {
                    stack.push((k, fx.into_iter().enumerate()));
                }
            }
            None => {
                stack.pop();
            }
        }
    }
}

pub enum CellState {
    Ready(Word),
    Unclaimed,
    Busy,
}

/// What a walk found in a cell, with the demand path's unboxing done in
/// the same read of the thunk. A helper leaves the cell alone: its work
/// must stay invisible until the demand path asks for the value. This is
/// the one path that takes a value without `force_thunk`, so the demand
/// path takes the effects held on a helper's thunk here too.
#[inline]
pub fn take_cell(ev: &mut Evaluator, c: &Cell) -> CellState {
    let w = c.get();
    if !w.is_thunk() {
        return CellState::Ready(w);
    }
    let st = w.thunk_state_cell();
    let s = st.get();
    if s.is_blackhole() {
        return CellState::Busy;
    }
    if w.thunk_unforced(s) {
        return CellState::Unclaimed;
    }
    let v = w.thunk_value();
    if w.thunk_speculated(s) {
        read_speculated(ev, st, s);
    }
    if ev.par.is_main {
        c.set(v);
    }
    CellState::Ready(v)
}

#[inline]
fn cell_state(cell: &Cell) -> CellState {
    let w = cell.get();
    if !w.is_thunk() {
        return CellState::Ready(w);
    }
    let st = w.thunk_state_cell().get();
    if st.is_blackhole() {
        CellState::Busy
    } else if w.thunk_unforced(st) {
        CellState::Unclaimed
    } else {
        CellState::Ready(w.thunk_value())
    }
}

/// Submit `n` cells of `obj` as range tasks on the urgent lane.
pub fn fanout(ev: &Evaluator, kind: u8, obj: Word, n: usize) {
    fanout_batched(ev, kind, obj, n, BATCH)
}

fn fanout_batched(ev: &Evaluator, kind: u8, obj: Word, n: usize, batch: u32) {
    fanout_range(ev, kind, obj, 0, n, batch)
}

/// Submit cells `lo..hi` of `obj` as range tasks of `batch` cells.
/// Disabled parallelism, zero batches and ranges shorter than `MIN_FANOUT` submit no work.
///
/// # Panics
/// For active positive batches: reversed ranges or nontrivial ends above `u32::MAX`.
/// Invalid containers or visited indices can also panic.
pub fn fanout_range(ev: &Evaluator, kind: u8, obj: Word, lo: usize, hi: usize, batch: u32) {
    if !ev.par.on || batch == 0 {
        return;
    }
    let count = hi.checked_sub(lo).expect("fanout range is reversed");
    if count < MIN_FANOUT {
        return;
    }
    let n = u32::try_from(hi).expect("fanout range exceeds 32-bit cell indices");
    // SAFETY: this fiber owns its slot, and the borrow only serves to reach
    // the worker it runs on; nothing else borrows the slot below.
    let slot = unsafe { slot_mut(ev) };
    let rt = slot.runtime();
    let w = slot.worker();
    let cell = |i: usize| -> &'static Cell {
        match kind {
            T_LIST_WHNF | T_LIST_DEEP | T_LIST_COERCE | T_LIST_JSON => {
                &obj.as_list().unwrap().cells()[i]
            }
            _ => &obj.as_attrs().unwrap().attrs()[i].cell,
        }
    };
    let mut start = lo as u32;
    while start < n {
        let len = batch.min(n - start);
        let worth = (start..start + len)
            .any(|i| matches!(cell_state(cell(i as usize)), CellState::Unclaimed));
        if worth {
            // a certain fiber, and a consumer that forces every cell
            let certain = ev.par.certain
                && matches!(
                    kind,
                    T_LIST_DEEP
                        | T_ATTRS_DEEP
                        | T_LIST_COERCE
                        | T_ATTRS_COERCE
                        | T_LIST_JSON
                        | T_ATTRS_JSON
                );
            let t = Task {
                kind: if certain { kind | CERTAIN } else { kind },
                obj,
                start,
                len,
            };
            if !rt.submit_urgent(w, t) {
                return;
            }
        }
        start += len;
    }
}

/// Queues a task again whose builds have a verdict. Wakes every helper:
/// a push alone wakes none (`Runtime::notify`), and the demand path is
/// about to block.
pub fn resubmit(ev: &Evaluator, t: Task) {
    if !ev.par.on {
        return;
    }
    // SAFETY: as in `fanout_range`.
    let slot = unsafe { slot_mut(ev) };
    let rt = slot.runtime();
    if rt.submit_urgent(slot.worker(), t) {
        rt.wake_all();
    }
}

/// The demand path is about to block its thread on a build. A push wakes
/// no helper while the pushing worker could run the task itself
/// (`Runtime::notify`), and this one cannot any more.
pub fn wake_helpers(ev: &Evaluator) {
    if ev.par.on {
        slot_ref(ev).runtime().wake_all();
    }
}

/// Fan out a list a strict builtin is about to walk (elements to WHNF).
#[inline]
pub fn fanout_list(ev: &Evaluator, l: &'static ListObj) {
    fanout_list_from(ev, l, 0);
}

/// A membership test can skip a prefix that has already been indexed.
#[inline]
pub(crate) fn fanout_list_from(ev: &Evaluator, l: &'static ListObj, start: usize) {
    if ev.par.on && fanout_mask(ev) & 4 != 0 {
        fanout_range(
            ev,
            T_LIST_WHNF,
            Word::from_ref(l),
            start,
            l.len as usize,
            BATCH,
        );
    }
}

/// A list whose elements are about to be coerced to strings.
#[inline]
pub fn fanout_list_coerce(ev: &Evaluator, l: &'static ListObj) {
    if ev.par.on && fanout_mask(ev) & 2 != 0 {
        fanout_batched(
            ev,
            T_LIST_COERCE,
            Word::from_ref(l),
            l.len as usize,
            COERCE_BATCH,
        );
    }
}

/// Attrs whose values are about to be coerced (`derivationStrict`, JSON).
#[inline]
pub fn fanout_attrs_coerce(ev: &mut Evaluator, a: &'static AttrsObj) {
    if ev.par.on && fanout_mask(ev) & 2 != 0 {
        let a = ev.arena.flat(a);
        fanout_batched(ev, T_ATTRS_COERCE, Word::from_ref(a), a.len(), COERCE_BATCH);
    }
}

/// A list `print_json` is about to print.
#[inline]
pub fn fanout_list_json(ev: &Evaluator, l: &'static ListObj) {
    if ev.par.on && fanout_mask(ev) & 2 != 0 {
        let n = l.len as usize;
        fanout_batched(ev, T_LIST_JSON, Word::from_ref(l), n, COERCE_BATCH);
    }
}

/// A set `print_json` is about to print.
#[inline]
pub fn fanout_attrs_json(ev: &mut Evaluator, a: &'static AttrsObj) {
    if ev.par.on && fanout_mask(ev) & 2 != 0 {
        let a = ev.arena.flat(a);
        fanout_batched(ev, T_ATTRS_JSON, Word::from_ref(a), a.len(), COERCE_BATCH);
    }
}

/// Helper-side coercion walk of a forced value. Never parks on busy
/// cells; returns false when the task should stop. A nested set with no
/// `__toString` and no `outPath` is walked for `json` only: coercion to a
/// string rejects it.
fn coerce_walk(ev: &mut Evaluator, v: Word, depth: u32, json: bool) -> bool {
    if depth > 64 || bail_requested(ev) {
        return false;
    }
    match v.view() {
        Value::List(l) => {
            let kind = if json { T_LIST_JSON } else { T_LIST_COERCE };
            fanout_batched(ev, kind, v, l.len as usize, COERCE_BATCH);
            for c in l.cells() {
                if !coerce_step(ev, c, depth, json) {
                    return false;
                }
            }
            true
        }
        Value::Attrs(a) => {
            if a.get(ev.s.to_string).is_some() {
                return true;
            }
            if let Some(o) = a.get(ev.s.out_path) {
                return coerce_step(ev, &o.cell, depth, json);
            }
            if !json {
                return true;
            }
            let a = ev.arena.flat(a);
            fanout_batched(ev, T_ATTRS_JSON, Word::from_ref(a), a.len(), COERCE_BATCH);
            for attr in a.attrs() {
                if !coerce_step(ev, &attr.cell, depth, json) {
                    return false;
                }
            }
            true
        }
        _ => true,
    }
}

fn coerce_step(ev: &mut Evaluator, c: &Cell, depth: u32, json: bool) -> bool {
    let v = match take_cell(ev, c) {
        CellState::Busy => return true,
        CellState::Ready(v) => v,
        CellState::Unclaimed => match ev.force_cell(c) {
            Ok(v) => v,
            Err(_) => return resume(ev),
        },
    };
    coerce_walk(ev, v, depth + 1, json)
}

/// Parallel `Evaluator::force_deep`.
pub fn force_deep(ev: &mut Evaluator, w: Word) -> EvalResult<Word> {
    let mut seen = FxHashSet::default();
    let w = ev.force(w)?;
    deep_inner(ev, w, &mut seen, true)?;
    Ok(w)
}

/// Walk `w` deeply. `demand`: park on busy cells (main-style walk) after
/// first doing every unclaimed cell; otherwise skip busy cells.
fn deep_inner(
    ev: &mut Evaluator,
    w: Word,
    seen: &mut FxHashSet<u64>,
    demand: bool,
) -> EvalResult<()> {
    if stack_low(ev) {
        return Err(stack_exhausted(ev, Pos::NONE));
    }
    match w.view() {
        Value::Attrs(a) => {
            if !seen.insert(w.bits()) {
                return Ok(());
            }
            let a = ev.arena.flat(a);
            if fanout_mask(ev) & 1 != 0 {
                fanout(ev, T_ATTRS_DEEP, Word::from_ref(a), a.len());
            }
            let attrs = a.attrs();
            // a helper's walk only forces, in any order
            let ranked = if demand { ev.ranked_attrs(a)? } else { None };
            let at = |i: usize| ranked.as_ref().map_or(&attrs[i], |r| r[i]);
            // a range task counts the entries in symbol order, as `attrs` does
            let slot = |i: usize| match ranked {
                Some(_) => attrs.binary_search_by_key(&at(i).sym, |e| e.sym).unwrap(),
                None => i,
            };
            walk(
                ev,
                attrs.len(),
                seen,
                demand,
                (T_ATTRS_DEEP, Word::from_ref(a), &slot),
                |i| &at(i).cell,
                |ev, i, e| {
                    let mut e = e;
                    e.add_trace(
                        at(i).pos,
                        format!(
                            "while evaluating the attribute '{}'",
                            ev.interner.name_str(at(i).sym)
                        ),
                    );
                    e
                },
            )
        }
        Value::List(l) => {
            if !seen.insert(w.bits()) {
                return Ok(());
            }
            if fanout_mask(ev) & 1 != 0 {
                fanout(ev, T_LIST_DEEP, w, l.len as usize);
            }
            let cells = l.cells();
            walk(
                ev,
                cells.len(),
                seen,
                demand,
                (T_LIST_DEEP, w, &|i| i),
                |i| &cells[i],
                |_, i, mut e| {
                    e.add_list_trace(Pos::NONE, i);
                    e
                },
            )
        }
        _ => Ok(()),
    }
}

/// Walk over `n` cells. Without `demand`, busy cells are skipped. With it,
/// the walk goes in order up to the first busy cell, does the cells after
/// it as a helper would, and then takes every cell from the busy one on,
/// in order. The cells done ahead are speculated, so their effects run
/// where the sequential run has them, and the first error in sequential
/// order is the one reported.
fn walk(
    ev: &mut Evaluator,
    n: usize,
    seen: &mut FxHashSet<u64>,
    demand: bool,
    // the kind and object of the range tasks over these cells, and the
    // place of the walk's `i`th cell in that object
    of: Of<'_>,
    cell: impl Fn(usize) -> &'static Cell,
    decorate: impl Fn(&mut Evaluator, usize, Box<Error>) -> Box<Error>,
) -> EvalResult<()> {
    let mut busy = n;
    for i in 0..n {
        let c = cell(i);
        // a ready cell already gave up its value: forcing it again would
        // walk the claim protocol of a thunk a helper left boxed
        let ready = match take_cell(ev, c) {
            CellState::Busy if demand => {
                busy = i;
                break;
            }
            CellState::Busy => continue,
            CellState::Ready(v) => Some(v),
            CellState::Unclaimed => None,
        };
        if !demand && bail_requested(ev) {
            return Err(cancelled());
        }
        let r = match ready {
            Some(v) => deep_inner(ev, v, seen, demand),
            None => ev
                .force_cell(c)
                .and_then(|v| deep_inner(ev, v, seen, demand)),
        };
        if let Err(e) = r {
            if !demand && resume(ev) {
                continue;
            }
            return Err(if demand { decorate(ev, i, e) } else { e });
        }
    }
    if busy + 1 < n {
        ahead(ev, busy + 1..n, &cell, Some(of));
    }
    for i in busy..n {
        let c = cell(i);
        let r = match take_cell(ev, c) {
            CellState::Ready(v) => deep_inner(ev, v, seen, demand),
            _ => ev
                .force_cell(c)
                .and_then(|v| deep_inner(ev, v, seen, demand)),
        };
        if let Err(e) = r {
            return Err(decorate(ev, i, e));
        }
    }
    Ok(())
}

/// A range task's kind and object, and where the walk's `i`th cell is in it.
type Of<'a> = (u8, Word, &'a dyn Fn(usize) -> usize);

/// The cells `range` as a range task does them, while the walk would
/// otherwise wait on a busy cell before them. The effects of what this
/// forces park on its thunks, outside the thunk this fiber is forcing, if
/// any: the walk that takes the cells next reads them in order.
fn ahead(
    ev: &mut Evaluator,
    range: Range<usize>,
    cell: impl Fn(usize) -> &'static Cell,
    of: Option<Of<'_>>,
) {
    let is_main = mem::replace(&mut ev.par.is_main, false);
    let helper = mem::replace(&mut ev.interner.helper, true);
    let frames = mem::replace(&mut ev.par.frames, 0);
    let cancelled = ev.par.cancelled;
    let pending = ev.par.pending;
    let order_bail = ev.par.order_bail.take();
    let mut seen = FxHashSet::default();
    for i in range {
        let go = range_step(ev, cell(i), true, &mut seen);
        match of {
            Some((kind, obj, slot)) if ev.par.certain => {
                let t = Task {
                    kind: kind | CERTAIN,
                    obj,
                    start: 0,
                    len: 0,
                };
                again(ev, t, slot(i));
            }
            _ => ev.par.awaited.clear(),
        }
        if !go {
            break;
        }
    }
    ev.par.is_main = is_main;
    ev.interner.helper = helper;
    ev.par.frames = frames;
    ev.par.cancelled = cancelled;
    ev.par.pending = pending;
    ev.par.order_bail = order_bail;
}

fn run_task(ev: &mut Evaluator, t: Task) {
    let obj = t.obj;
    let (start, end) = (t.start as usize, (t.start + t.len) as usize);
    ev.par.certain = t.kind & CERTAIN != 0;
    let kind = t.kind & !CERTAIN;
    match kind {
        T_LIST_WHNF | T_LIST_DEEP => {
            let l = obj.as_list().expect("list task");
            let deep = kind == T_LIST_DEEP;
            let mut seen = FxHashSet::default();
            for i in start..end {
                let go = range_step(ev, &l.cells()[i], deep, &mut seen);
                again(ev, t, i);
                if !go {
                    return;
                }
            }
        }
        T_ATTRS_WHNF | T_ATTRS_DEEP => {
            let a = obj.as_attrs().expect("attrs task");
            let deep = kind == T_ATTRS_DEEP;
            let mut seen = FxHashSet::default();
            for i in start..end {
                let go = range_step(ev, &a.attrs()[i].cell, deep, &mut seen);
                again(ev, t, i);
                if !go {
                    return;
                }
            }
        }
        T_LIST_COERCE | T_LIST_JSON => {
            let l = obj.as_list().expect("list task");
            for i in start..end {
                let go = coerce_step(ev, &l.cells()[i], 0, kind == T_LIST_JSON);
                again(ev, t, i);
                if !go {
                    return;
                }
            }
        }
        T_ATTRS_COERCE | T_ATTRS_JSON => {
            let a = obj.as_attrs().expect("attrs task");
            for i in start..end {
                let go = coerce_step(ev, &a.attrs()[i].cell, 0, kind == T_ATTRS_JSON);
                again(ev, t, i);
                if !go {
                    return;
                }
            }
        }
        T_JOB => {
            let a = obj.as_attrs().expect("attrs task");
            jobs::prefetch_range(ev, a, start, end);
        }
        k => panic!("unknown task kind {k}"),
    }
}

/// After cell `i` of `t`: when it was given up for builds, in whole or in a
/// cell under it, it is forced again once they have a verdict
/// (`Realiser::retry`).
fn again(ev: &mut Evaluator, t: Task, i: usize) {
    if !ev.par.awaited.is_empty() {
        let wants = mem::take(&mut ev.par.awaited);
        let one = Task {
            start: i as u32,
            len: 1,
            ..t
        };
        if let Some(t) = ev.realise.retry(wants, one) {
            resubmit(ev, t);
        }
    }
}

/// Force one cell of a range task. Skips cells someone else claimed.
/// Returns false when the task should stop.
fn range_step(ev: &mut Evaluator, c: &Cell, deep: bool, seen: &mut FxHashSet<u64>) -> bool {
    if bail_requested(ev) {
        return false;
    }
    match take_cell(ev, c) {
        CellState::Unclaimed => {}
        CellState::Ready(v) if deep => {
            return deep_inner(ev, v, seen, false).is_ok() || resume(ev);
        }
        _ => return true,
    }
    match ev.force_cell(c) {
        Ok(v) => !deep || deep_inner(ev, v, seen, false).is_ok() || resume(ev),
        Err(_) => resume(ev),
    }
}

/// Lazy import: the cache maps a resolved path to this thunk so that the
/// claim protocol serialises concurrent importers of one file. `end` is where
/// the links of `resolved` lead (`Evaluator::read_import`).
pub fn import_thunk(ev: &mut Evaluator, resolved: &[u8], end: &[u8], pos: Pos) -> Word {
    let path = ev.mk_string(resolved);
    let end = match end == resolved {
        true => path,
        false => ev.mk_string(end),
    };
    let paths = ev.mk_list(&[path, end]);
    let posw = Word::imm_int(pos.0 as i64);
    let s = ev.sym(b"importRaw");
    let op = ev.arena.mk_primop("importRaw", 2, import_raw, s);
    ev.arena.mk_thunk_app2(op, paths, posw)
}

fn import_raw(ev: &mut Evaluator, args: &[Word], _pos: Pos) -> EvalResult<Word> {
    let paths = args[0].as_list().expect("path list").cells();
    let path = |i: usize| paths[i].get().as_string().expect("path string").bytes;
    let (resolved, end) = (path(0), path(1));
    let pos = Pos(args[1].imm_int_value() as u32);
    let timing = ev.par.timeline_start.map(|start| (start, Instant::now()));
    let src = ev.read_import(resolved, end, pos)?;
    let dir = eval::dir_of(resolved).to_vec();
    let ir = ev.compile_file(resolved, src, &dir)?;
    if let Some((start, t0)) = timing {
        // SAFETY: this fiber owns its slot; the borrow ends with the
        // statement and nothing else borrows the slot here.
        let w = unsafe { slot_mut(ev) }.worker().idx;
        errln!(
            "import t={}ms {}us main={} w{} {}",
            start.elapsed().as_millis(),
            t0.elapsed().as_micros(),
            ev.par.is_main,
            w,
            String::from_utf8_lossy(resolved)
        );
    }
    let root = ev.root_env;
    ev.eval(root, ir)
}

#[cfg(test)]
mod tests {
    #[cfg(target_pointer_width = "64")]
    use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
    #[cfg(not(target_os = "wasi"))]
    use std::{fs, sync::Arc};

    use super::*;
    #[cfg(not(target_os = "wasi"))]
    use crate::build::realise::Want;
    #[cfg(not(target_os = "wasi"))]
    use crate::eval::EvalConfig;
    #[cfg(not(target_os = "wasi"))]
    use crate::lint::{Config, Scope};
    use crate::parallel;
    use crate::session::Session;
    use crate::store::path::StorePath;
    #[cfg(not(target_os = "wasi"))]
    use crate::sys;
    #[cfg(not(target_os = "wasi"))]
    use crate::{runtime::Ctx, sys::path_to_internal};

    /// A set whose rank order differs from its symbol order: the walk on
    /// the demand path waits on its first entry by rank, does the next one
    /// ahead, and a build that one gave up for forces that entry again.
    #[test]
    fn a_retry_after_a_build_forces_the_cell_the_walk_gave_up() {
        let (seen, wanted) = parallel::try_run(2, Evaluator::new(), |ev| {
            ev.interner.helper = true;
            let early = ev.sym(b"zz97733402");
            ev.interner.helper = false;
            ev.interner.fresh.clear();
            ev.interner.publish(early);
            let wanted = ev.sym(b"zz97733401");
            let expr = "{ zz97733401 = 2; zz97733402 = builtins.length [ ]; }";
            let set = ev.eval_string(expr, b"/").unwrap();
            let set = ev.force(set).unwrap();
            let a = set.as_attrs().unwrap();
            // the walk finds the first entry by rank busy
            let first = a.get(early).unwrap().cell.get();
            let state = first.thunk_state_cell();
            let claim = thunk::try_claim(state, ev.par.id, |st| first.thunk_unforced(st));
            let Claim::Won(payload) = claim else {
                panic!("not a thunk")
            };
            let path = StorePath::from_base_name("00000000000000000000000000000000-x").unwrap();
            ev.par.awaited.push(Want::Copy(path));
            let mut seen = FxHashSet::default();
            assert!(deep_inner(ev, set, &mut seen, true).is_err());
            thunk::publish(unsafe { slot_mut(ev) }, state, payload);
            let tasks = ev.realise.retried();
            let seen: Vec<Sym> = tasks
                .iter()
                .map(|t| a.attrs()[t.start as usize].sym)
                .collect();
            (seen, wanted)
        })
        .unwrap();
        // asserted here: a panic on the fiber aborts the test binary
        assert_eq!(seen, [wanted], "the retry forces another cell");
    }

    #[cfg(not(target_os = "wasi"))]
    fn lint_evaluator(session: Arc<Session>) -> Evaluator {
        let mut lints = Config::off();
        lints.scope = Scope::All;
        lints.set_pair("dir-copy-unfiltered=warn").unwrap();
        lints.set_pair("eq-type-mismatch=warn").unwrap();
        lints.set_pair("url-literal=warn").unwrap();
        EvalConfig::new().session(session).lints(lints).build()
    }

    #[cfg(not(target_os = "wasi"))]
    fn speculate_first(ev: &mut Evaluator, list: Word) -> Word {
        let cells = list.as_list().unwrap().cells();
        let first = cells[0].get();
        ahead(ev, 0..1, |i| &cells[i], None);
        first
    }

    #[cfg(not(target_os = "wasi"))]
    #[test]
    fn completed_helper_lints_follow_a_returned_thunk() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("child.nix"), "https://example.org").unwrap();
        let base = sys::path_to_internal(dir.path());
        let expr = r#"let shared = builtins.seq (import ./child.nix) (1 == "child");
            in [ (builtins.seq (0 == "before") (builtins.seq shared (3 == "after"))) shared ]"#;
        let mut serial = lint_evaluator(Session::new());
        let list = serial.eval_string(expr, &base).unwrap();
        serial.force_deep(list).unwrap();
        let expected = serial.lints.records();
        assert_eq!(expected.len(), 4);

        for workers in [1, 2] {
            let original = lint_evaluator(Session::new());
            let base = base.clone();
            let (list, completed) = parallel::try_run(2, original.clone(), move |ev| {
                let list = ev.eval_string(expr, &base).unwrap();
                let first = speculate_first(ev, list);
                (list, first.thunk_state_cell().get())
            })
            .unwrap();
            assert_eq!(completed, Word::SPECULATED_FX);
            assert!(original.lints.records().is_empty());
            // A second runtime can speculate another parent that only reads the first.
            let list = if workers == 2 {
                parallel::try_run(2, original.clone(), move |ev| {
                    let head = ev.eval_string("builtins.head", b"/").unwrap();
                    let parent = ev.arena.mk_thunk_app(head, list);
                    let wrapped = ev.arena.mk_list(&[parent]);
                    speculate_first(ev, wrapped);
                    wrapped
                })
                .unwrap()
            } else {
                list
            };
            parallel::try_run(workers, original.clone(), move |ev| {
                ev.force_deep(list).unwrap();
                ev.force_deep(list).unwrap();
            })
            .unwrap();
            assert_eq!(original.lints.records(), expected, "{workers} workers");
        }
    }

    #[cfg(not(target_os = "wasi"))]
    #[test]
    fn late_findings_deduplicate_in_the_original_file_table() {
        let session = Session::new();
        let first = parallel::try_run(2, lint_evaluator(session.clone()), |ev| {
            let list = ev.eval_string(r#"[ (1 == "x") ]"#, b"/").unwrap();
            speculate_first(ev, list)
        })
        .unwrap();
        assert_eq!(first.thunk_state_cell().get(), Word::SPECULATED_FX);
        let mut other = lint_evaluator(session);
        // The same offset in another file table has its own finding.
        let list = other.eval_string("[ (1 == true) ]", b"/").unwrap();
        other.force_deep(list).unwrap();
        other.force(first).unwrap();
        let records = other.lints.records();
        assert_eq!(records.len(), 2);
        assert!(records[1].contains("integer with a string"));
    }

    #[cfg(not(target_os = "wasi"))]
    #[test]
    fn deferred_callbacks_end_with_their_runtime() {
        fn deferred_force(ev: &mut Evaluator, args: &[Word], _: Pos) -> EvalResult<Word> {
            let session = ev.session().clone();
            let child = args[0];
            defer(ev, move |ev| {
                drop(session);
                ev.force(child).unwrap();
            });
            ev.eval_string("true == []", b"/")
        }

        fn parked_callback(ev: &mut Evaluator) -> Word {
            let list = ev.eval_string(r#"[ (1 == "x") ]"#, b"/").unwrap();
            let child = list.as_list().unwrap().cells()[0].get();
            let name = ev.sym(b"deferredForce");
            let op = ev.arena.mk_primop("deferredForce", 1, deferred_force, name);
            let thunk = ev.arena.mk_thunk_app(op, child);
            let list = ev.arena.mk_list(&[thunk]);
            speculate_first(ev, list);
            thunk
        }

        for workers in [1, 2] {
            let owner = lint_evaluator(Session::new());
            parallel::try_run(2, owner, move |ev| {
                let thunk = parked_callback(ev);
                let other = lint_evaluator(ev.session().clone());
                parallel::try_run(workers, other, move |other| {
                    other.force(thunk).unwrap();
                    let records = other.lints.records();
                    assert_eq!(records.len(), 1);
                    assert!(!records[0].contains("integer with a string"));
                })
                .unwrap();
            })
            .unwrap();
        }

        for (same_run, later, count) in [(true, false, 2), (false, true, 1), (false, false, 0)] {
            let mut ev = lint_evaluator(Session::new());
            let session = Arc::downgrade(ev.session());
            let thunk = parallel::try_run(2, ev.clone(), move |ev| {
                let thunk = parked_callback(ev);
                if same_run {
                    ev.force(thunk).unwrap();
                }
                thunk
            })
            .unwrap();
            if later {
                ev.force(thunk).unwrap();
            }
            let records = ev.lints.records();
            assert_eq!(records.len(), count);
            if same_run {
                assert!(records[0].contains("integer with a string"));
            }
            drop(ev);
            assert!(session.upgrade().is_none());
        }
    }

    #[test]
    fn coercion_walk_stops_cancelled_helper() {
        let mut ev = Evaluator::new();
        ev.par.is_main = false;
        // Cancellation short-circuits before accessing a runtime slot.
        ev.par.cancelled = true;
        assert!(!coerce_walk(&mut ev, Word::TRUE, 0, false));
        assert!(!coerce_step(&mut ev, &Cell::new(Word::TRUE), 0, false));
    }

    #[test]
    fn coercion_walk_depth_limit_is_unchanged() {
        let mut ev = Evaluator::new();
        assert!(coerce_walk(&mut ev, Word::TRUE, 64, false));
        assert!(!coerce_walk(&mut ev, Word::TRUE, 65, false));
    }

    #[test]
    fn an_error_context_cannot_cache_a_transient_store_miss() {
        let tmp = tempfile::tempdir().unwrap();
        let name = tmp.path().file_name().unwrap().to_str().unwrap();
        let producer = format!(r#"builtins.toFile "context-probe" "{name}""#);
        let mut reference = Evaluator::new();
        let value = reference.eval_string(&producer, b"/").unwrap();
        let path = reference
            .force_string(value, Pos::NONE, "path")
            .unwrap()
            .bytes;
        let path = String::from_utf8_lossy(path);
        let expr = format!(
            r#"[ ({producer})
            (builtins.tryEval (builtins.addErrorContext (throw "missing") (builtins.readFile "{path}"))).success ]"#
        );
        let ev = eval::EvalConfig::new().pure(false).build();
        let valid = parallel::try_run(2, ev, move |ev| {
            let cells = ev
                .eval_string(&expr, b"/")
                .unwrap()
                .as_list()
                .unwrap()
                .cells();
            ahead(ev, 1..2, |i| &cells[i], None);
            ev.force_cell(&cells[0]).unwrap();
            ev.force_cell(&cells[1]).unwrap() == Word::TRUE
        })
        .unwrap();
        assert!(valid);
    }

    #[test]
    fn zero_batch_submits_no_work() {
        parallel::try_run(2, Evaluator::new(), |ev| {
            let list = ev.eval_string("[1 2 3 4]", b"/").unwrap();
            let list = ev.force(list).unwrap();
            fanout_range(ev, T_LIST_WHNF, list, 0, 4, 0);
        })
        .unwrap();
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    #[should_panic(expected = "fanout range exceeds 32-bit cell indices")]
    fn fanout_rejects_an_unrepresentable_end_before_visiting_cells() {
        parallel::try_run(2, Evaluator::new(), |ev| {
            catch_unwind(AssertUnwindSafe(|| {
                fanout_range(ev, T_LIST_WHNF, Word::TRUE, 0, u32::MAX as usize + 5, 4)
            }))
        })
        .unwrap()
        .unwrap_or_else(|panic| resume_unwind(panic));
    }

    /// Only an effect bail counts toward the failure memo; an order bail
    /// gives up the task and leaves the count alone.
    #[test]
    fn order_bails_do_not_count_as_effects() {
        let seen = parallel::try_run(2, Evaluator::new(), |ev| {
            let rt = slot_ref(ev).runtime();
            let is_main = mem::replace(&mut ev.par.is_main, false);
            let order = cancel_for_order(ev, Sym(0)).is_err();
            ev.par.cancelled = false;
            ev.par.order_bail = None;
            let after_order = rt.effect_bails.load(Ordering::Relaxed);
            let effect = journal(ev);
            ev.par.cancelled = false;
            let after_effect = rt.effect_bails.load(Ordering::Relaxed);
            ev.par.is_main = is_main;
            (order, after_order, effect, after_effect)
        })
        .unwrap();
        assert_eq!(seen, (true, 0, true, 1));
    }

    #[cfg(not(target_os = "wasi"))]
    #[test]
    fn dynamic_names_are_interned_in_demand_order() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("97732101"), b"").unwrap();
        fs::write(dir.path().join("producer.nix"), br#"{ "97732101" = 0; }"#).unwrap();
        for producer in [
            "import ./producer.nix",
            r#"builtins.derivationStrict { name = "p"; system = "test"; builder = "/test"; outputs = ["97732101"]; }"#,
            "builtins.groupBy toString [ 97732101 97732102 ]",
            r#"builtins.fromJSON ''{"97732101":0,"97732102":0}''"#,
            r#"{ "${toString 97732101}"=0; "${toString 97732102}"=0; }"#,
            r#"builtins.fromTOML ''"97732101"=0''"#,
            r#"builtins.unsafeGetAttrPos "97732101" {}"#,
            "builtins.readDir ./.",
        ] {
            let expr = r#"
              let compare = n: builtins.listToAttrs [
                { name = "97732102"; value = n; }
                { name = "97732101"; value = throw "compared the other field"; }
              ];
              in [ (PRODUCER) (builtins.tryEval (compare 0 == compare 1)).success ]
            "#
            .replace("PRODUCER", producer);
            for demand in [false, true] {
                let expr = expr.clone();
                let base = path_to_internal(dir.path());
                let ev = EvalConfig::new().pure(false).build();
                let success = parallel::try_run(2, ev, move |ev| {
                    let list = ev.eval_string(&expr, &base).unwrap();
                    let cells = list.as_list().unwrap().cells();
                    ahead(ev, 0..1, |i| &cells[i], None);
                    if demand {
                        ev.force_cell(&cells[0]).unwrap();
                    }
                    ev.force_cell(&cells[1]).unwrap() == Word::TRUE
                })
                .unwrap();
                assert_eq!(success, !demand, "producer={producer}, demand={demand}");
            }
        }
    }

    /// A helper interns zz97732101 first. Of two bad names, a sequential
    /// run reports zz97732101 when the demand path took the helper's value
    /// and aa97732102 when it did not.
    #[cfg(not(target_os = "wasi"))]
    #[test]
    fn first_errors_follow_demand_order() {
        const SET: &str = r#"(builtins.listToAttrs [
          { name = "aa97732102"; value = 0; } { name = "zz97732101"; value = 0; } ])"#;
        let dir = tempfile::tempdir().unwrap();
        let mut failures = Vec::new();
        for (case, source, error) in [
            (
                "let-binding",
                "let aa97732102 = aa97732102x; zz97732101 = zz97732101x; in 0",
                "undefined variable",
            ),
            (
                "formal-default",
                "{ aa97732102 ? aa97732102x, zz97732101 ? zz97732101x }: 0",
                "undefined variable",
            ),
            (
                "duplicate-formal",
                "{ aa97732102, zz97732101, aa97732102, zz97732101 }: 0",
                "duplicate formal",
            ),
            (
                "missing-argument",
                "({ aa97732102, zz97732101 }: 0) { }",
                "without required argument",
            ),
            ("unexpected-argument", "({ }: 0) SET", "unexpected argument"),
            (
                "append-context",
                r#"builtins.appendContext "" SET"#,
                "is not a store path",
            ),
            (
                "deep-seq",
                "builtins.deepSeq (builtins.mapAttrs (n: _: throw n) SET) 0",
                "97732",
            ),
        ] {
            fs::write(dir.path().join("file.nix"), source.replace("SET", SET)).unwrap();
            let expr = r#"[ (builtins.unsafeGetAttrPos "zz97732101" {}) (import ./file.nix) ]"#;
            for demand in [false, true] {
                let base = path_to_internal(dir.path());
                let ev = EvalConfig::new().pure(false).build();
                let msg = parallel::try_run(2, ev, move |ev| {
                    let list = ev.eval_string(expr, &base).unwrap();
                    let cells = list.as_list().unwrap().cells();
                    ahead(ev, 0..1, |i| &cells[i], None);
                    if demand {
                        ev.force_cell(&cells[0]).unwrap();
                    }
                    ev.force_cell(&cells[1]).err().map(|e| e.msg)
                })
                .unwrap()
                .unwrap_or_default();
                let (first, other) = if demand {
                    ("zz97732101", "aa97732102")
                } else {
                    ("aa97732102", "zz97732101")
                };
                let named = msg.contains(error) && msg.contains(first) && !msg.contains(other);
                if !named {
                    failures.push(format!("case={case}, demand={demand}: {msg}"));
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// A helper's `mapAttrs` entry with effects keeps its value: the demand
    /// path takes that value, not a run of its own, and the effects with it.
    #[cfg(not(target_os = "wasi"))]
    #[test]
    fn a_map_entry_a_helper_ran_is_reused_with_its_effects() {
        let (reused, ranked, before) = parallel::try_run(2, Evaluator::new(), |ev| {
            // the entry itself interns the name, so the effect is the entry's
            let expr = r#"builtins.mapAttrs
              (_: _: builtins.seq (builtins.unsafeGetAttrPos "zz97732199" { }) [ 1 ])
              { a = 1; }"#;
            let set = ev.eval_string(expr, b"/").unwrap();
            let set = ev.force(set).unwrap().as_attrs().unwrap();
            let cell = &set.attrs()[0].cell;
            let entry = cell.get();
            for _ in 0..100 {
                ahead(ev, 0..1, |_| cell, None);
            }
            let held = entry.thunk_value();
            let reused = ev.force_cell(cell).unwrap() == held;
            let name = ev.interner.get(b"zz97732199");
            let rank = name.and_then(|n| ev.interner.rank(n));
            let later = ev.sym(b"aa97732198");
            (reused, rank.is_some(), rank < ev.interner.rank(later))
        })
        .unwrap();
        // asserted here: a panic on the fiber aborts the test binary
        assert!(reused, "the entry ran again");
        assert!(ranked, "the effect was not replayed");
        assert!(before, "the name ranked after a later one");
    }

    #[cfg(not(target_os = "wasi"))]
    #[test]
    fn get_context_interns_store_paths_when_demanded() {
        const PATH: &[u8] = b"/nix/store/00000000000000000000000000000000-context-name";
        parallel::try_run(2, Evaluator::new(), |ev| {
            ev.sym(b"allOutputs");
            ev.sym(b"outputs");
            let op = ev.eval_string("builtins.getContext", b"/").unwrap();
            let value = ev.arena.mk_string_ctx(b"x", &[Ctx::Opaque(PATH)]);
            let call = ev.arena.mk_thunk_app(op, value);
            let list = ev.mk_list(&[call]);
            let cell = &list.as_list().unwrap().cells()[0];
            ahead(ev, 0..1, |_| cell, None);
            let sym = ev.interner.get(PATH).unwrap();
            assert_eq!(ev.interner.rank(sym), None);
            let set = ev.force_cell(cell).unwrap().as_attrs().unwrap();
            assert!(ev.interner.rank(sym).is_some());
            assert!(set.get(sym).is_some());
        })
        .unwrap();
    }

    /// A thunk a helper gave up for an unranked name is left to the demand
    /// path until the name is ranked, and helpers run it again after.
    #[test]
    fn a_name_ranked_later_lets_helpers_run_what_waited_for_it() {
        let (marked, ran) = parallel::try_run(2, Evaluator::new(), |ev| {
            let expr = r#"let
                f = _: builtins.listToAttrs [ { name = "zz977" + "33301"; value = 1; } ];
              in [ (f 0 == f 1) ]"#;
            let list = ev.eval_string(expr, b"/").unwrap();
            let list = ev.force(list).unwrap();
            let cell = &list.as_list().unwrap().cells()[0];
            let key = cell.get().thunk_state_cell() as *const Cell as u64;
            ahead(ev, 0..1, |_| cell, None);
            let rt = slot_ref(ev).runtime();
            let ranked = |name| ev.interner.rank(name).is_some();
            let marked = rt.failed(key, ranked).is_some_and(|why| why.is_some());
            ev.sym(b"zz97733301");
            ahead(ev, 0..1, |_| cell, None);
            (marked, matches!(cell_state(cell), CellState::Ready(_)))
        })
        .unwrap();
        // asserted here: a panic on the fiber aborts the test binary
        assert!(marked, "the order bail left no mark");
        assert!(ran, "the helper did not run it once the name was ranked");
    }
}
