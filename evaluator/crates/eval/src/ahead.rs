//! Work ahead: what a helper evaluates before the main thread needs it. Perhaps nobody ever needs it.
//!
//! # The rule for all code that a helper can run
//!
//! 1. No failure of a helper is visible, also not that of a full table. The helper gives its thunks back, and the main thread
//!    evaluates them again if it needs them.
//! 2. All helpers together may only be some bytes ahead of the main thread: see `has_share`. At this limit, they rest. A helper
//!    goes on if the main thread waits for it.
//! 3. A native operation whose cost has no small limit asks if it has to end, at least one time in 1 ms: a loop has a `Pace`.
//!    Before a large result or buffer, it calls `Vm::ask_room`. A call asks for itself, but the force of a cell that is done does
//!    not.
//! 4. A helper changes nothing outside and waits for nothing outside. It reads only ordinary files and folders.
//! 5. The main thread forces nothing out of the order of Nix. If it does not know the order, `Vm::settle` lets the helpers
//!    evaluate the cells, and the main thread only reads what is there. If this gives no answer, the program starts again with
//!    one thread. A helper that does not know the order calls `Vm::guess`. Then the main thread waits for it only a short time.
//!
//! `tests/ahead` checks all this with a table of programs. With `NIXEVAL_PACE`, a helper also measures the longest time
//! between two questions of rule 3. `builtins/limits.rs` says for each builtin what limits it.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::builtins::internal_builtin;
use crate::error::Failed;
use crate::heap::{Heap, at, state};
use crate::par::{self, How, LARGE, MAX_THREADS, Progress, Task, Team};
use crate::sys::{self, Part};
use crate::vm::Vm;
use crate::word::*;

/// How many bytes one cell of a task can need more than what the main thread has used.
const CELL_AHEAD: usize = 32 << 20;
/// The same for all tasks together, and twice what the main thread has used. For the same work, Nix needs two to three times the
/// memory. With these limits, no helper rests in a NixOS system, in 16 systems or in all of nixpkgs, with up to 16 threads.
const ALL_AHEAD: usize = 64 << 20;
/// All work ahead together never needs more than this, with the parts of the heap that the helpers have not filled.
const MOST_AHEAD: usize = 1 << 30;
/// A helper makes no larger text, list or buffer. The main thread does that.
pub(crate) const MOST_AT_ONCE: usize = 4 << 20;
/// Most of a large file for `import` is a set whose values the parser skips.
pub(crate) const MOST_CODE: usize = 32 << 20;
/// Nor does it work with larger sets, because an operation with sets does not ask.
const MOST_NAMES: u32 = 1 << 18;
/// Nor does it start something that needs more time and cannot end before.
const MOST_NS: usize = 1_000_000;
/// Something smaller needs no question.
pub(crate) const SMALL: usize = 64 << 10;

/// The bytes of the parts of the heap that the helpers took, without those that the main thread has used. A cell of `Table::ended` has
/// what it filled. Nobody knows yet for which cell the rest of a part will be.
static MADE: AtomicUsize = AtomicUsize::new(0);
/// The same for tasks with `Task::is_far`.
static MADE_FAR: AtomicUsize = AtomicUsize::new(0);
/// The bytes that the main thread made or used.
static USED: AtomicUsize = AtomicUsize::new(0);
/// What the collections have freed.
static FREED: AtomicUsize = AtomicUsize::new(0);

/// A cell that the main thread gave away, with all tasks that its evaluation gives away. The main thread has used the parts of all of
/// them when it has used the cell. Each helper has one at a time, and a task of an older one has no root any more.
#[repr(align(64))]
struct Root {
    /// The thread, and `MAX_THREADS` for each start and each end. 0 is for all that has no root.
    number: AtomicU32,
    /// See `Task::order`.
    order: AtomicU64,
    /// See `Task::is_far`.
    is_far: AtomicBool,
    /// The bytes of the parts that the threads took for it.
    made: AtomicUsize,
}

static ROOTS: [Root; MAX_THREADS] = [const {
    Root {
        number: AtomicU32::new(0),
        order: AtomicU64::new(0),
        is_far: AtomicBool::new(false),
        made: AtomicUsize::new(0),
    }
}; MAX_THREADS];

/// A part of the heap that one thread filled for one root: words of objects or of thunks.
pub(crate) type Piece = (Word, Word);

/// A cell that made so much is a large one: see `order_for_tasks`. Most packages need less, and a test or a system needs more.
const LARGE_ROOT: usize = 16 << 20;
/// Many small cells count together, with the last one of them.
pub(crate) const SMALL_ROOT: usize = 128 << 10;

/// A root with a value that the main thread has perhaps not used.
struct Ended {
    /// `None`: the main thread left it before a collection, but something else has a part of its value.
    cell: Option<Word>,
    order: u64,
    is_far: bool,
    bytes: usize,
    pieces: Vec<Piece>,
}

struct Table {
    ended: Vec<Ended>,
    /// What other helpers did for the root of each thread.
    pieces: [Vec<Piece>; MAX_THREADS],
}

static TABLE: Mutex<Table> = Mutex::new(Table { ended: Vec::new(), pieces: [const { Vec::new() }; MAX_THREADS] });

/// Since the last collection: what the helpers made for roots without a value, and for those that the main thread has used.
static LOST: AtomicUsize = AtomicUsize::new(0);
static HELPED: AtomicUsize = AtomicUsize::new(0);

/// `LOST` and `HELPED`, for `Goal::rest_helpers`.
pub(crate) fn take_lost() -> (usize, usize) {
    (LOST.swap(0, Ordering::Relaxed), HELPED.swap(0, Ordering::Relaxed))
}

/// A table with a fixed size is half full. The other half is for the main thread.
static IS_SHORT: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// The team, if this is a helper.
    static HELPER: Cell<Option<*mut Team>> = const { Cell::new(None) };
}

fn table() -> MutexGuard<'static, Table> {
    TABLE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The root of a task, if its thread still has it.
fn root_of(number: u32) -> Option<&'static Root> {
    let root = &ROOTS[number as usize % MAX_THREADS];
    (number != 0 && root.number.load(Ordering::Relaxed) == number).then_some(root)
}

/// The helper `me` starts with a cell that the main thread gave away.
pub(crate) fn start_root(me: u32, order: u64, is_far: bool) -> u32 {
    let root = &ROOTS[me as usize];
    let number =
        (root.number.load(Ordering::Relaxed) & !(MAX_THREADS as u32 - 1) | me).wrapping_add(MAX_THREADS as u32);
    root.is_far.store(is_far, Ordering::Relaxed);
    root.order.store(order, Ordering::Relaxed);
    root.number.store(number, Ordering::Relaxed);
    number
}

/// The root has these pieces if `cell` has a value and they are enough.
pub(crate) fn end_root(number: u32, cell: Word, pieces: Option<Vec<Piece>>) {
    let root = &ROOTS[number as usize % MAX_THREADS];
    let (order, is_far) = (root.order.load(Ordering::Relaxed), root.is_far.load(Ordering::Relaxed));
    root.number.fetch_add(MAX_THREADS as u32, Ordering::Relaxed);
    root.made.store(0, Ordering::Relaxed);
    if let Some(mut pieces) = pieces {
        let mut table = table();
        pieces.append(&mut table.pieces[number as usize % MAX_THREADS]);
        let bytes = bytes_of(&pieces);
        table.ended.push(Ended { cell: Some(cell), order, is_far, bytes, pieces });
    }
}

/// A cell for this root has no value, or none that lies in the heap, but it filled so many bytes. If `is_done` is false, another
/// thread makes the same garbage again.
pub(crate) fn note_lost(root: u32, is_done: bool, bytes: usize) {
    if bytes != 0 {
        if !is_done {
            LOST.fetch_add(bytes, Ordering::Relaxed);
        }
        use_made(is_far(root), bytes);
    }
}

/// Another helper has ended a cell for this root.
pub(crate) fn end_part(number: u32, pieces: Vec<Piece>) {
    if root_of(number).is_some() {
        table().pieces[number as usize % MAX_THREADS].extend(pieces);
    }
}

/// Whether the root of this thread has a part of the heap that no cell of `Table::ended` has.
pub(crate) fn has_parts(number: u32) -> bool {
    root_of(number).is_some_and(|root| root.made.load(Ordering::Relaxed) != 0)
}

/// From now on, all that this root has made counts for `MADE_FAR`.
fn make_far(number: u32) {
    if let Some(root) = root_of(number)
        && !root.is_far.swap(true, Ordering::Relaxed)
    {
        let bytes = root.made.load(Ordering::Relaxed);
        // A pause can come between the two.
        let _ = MADE.try_update(Ordering::Relaxed, Ordering::Relaxed, |made| Some(made.saturating_sub(bytes)));
        MADE_FAR.fetch_add(bytes, Ordering::Relaxed);
    }
}

pub(crate) fn is_far(root: u32) -> bool {
    root_of(root).is_some_and(|root| root.is_far.load(Ordering::Relaxed))
}

/// For a new evaluator.
pub(crate) fn start() {
    IS_SHORT.store(false, Ordering::Relaxed);
    take_lost();
    par::costs::forget();
    forget();
    USED.store(0, Ordering::Relaxed);
    FREED.store(0, Ordering::Relaxed);
}

/// The bytes of all parts of the heap that the threads have.
pub(crate) fn heap_bytes() -> usize {
    Part::Objects.taken() + Part::Thunks.taken()
}

/// The same, with what the collections have freed.
pub(crate) fn all_bytes() -> usize {
    heap_bytes() + FREED.load(Ordering::Relaxed)
}

/// What the helpers have made with `Task::is_far`, without what the main thread has used.
pub(crate) fn far_bytes() -> usize {
    MADE_FAR.load(Ordering::Relaxed)
}

/// No helper has a root.
fn forget() {
    let mut table = table();
    table.pieces.iter_mut().for_each(Vec::clear);
    ROOTS.iter().for_each(|root| root.made.store(0, Ordering::Relaxed));
    forget_made(&mut table);
}

fn forget_made(table: &mut Table) {
    table.ended.clear();
    MADE.store(0, Ordering::Relaxed);
    MADE_FAR.store(0, Ordering::Relaxed);
}

/// All that the helpers have ended until now counts as used. They can have roots, and go on with them.
pub(crate) fn use_all() {
    forget_made(&mut table());
}

/// At the start of a pause. The main thread gives back so many bytes of its parts, because nothing is in them.
pub(crate) fn start_pause(rest: usize) {
    count_used();
    USED.store(USED.load(Ordering::Relaxed).saturating_sub(rest), Ordering::Relaxed);
    FREED.fetch_add(heap_bytes(), Ordering::Relaxed);
}

/// In a collection: `renew` gives the new word of a cell, and `place` that of the end of a piece. What is live in the pieces is work
/// ahead, also if the cell is garbage: the main thread perhaps had an error before it came to the cell.
pub(crate) fn move_pieces(renew: impl Fn(Word) -> Option<Word>, place: impl Fn(Word) -> Word) {
    table().ended.retain_mut(|ended| {
        for (start, end) in &mut ended.pieces {
            (*start, *end) = (place(*start), place(*end));
        }
        ended.pieces.retain(|&(start, end)| start < end);
        ended.bytes = bytes_of(&ended.pieces);
        ended.cell = ended.cell.and_then(&renew);
        ended.bytes != 0
    });
}

pub(crate) fn bytes_of(pieces: &[Piece]) -> usize {
    pieces.iter().map(|&(start, end)| (end - start) as usize * 8).sum()
}

/// At its end. The main thread has used all that is there but the cells that wait for it.
pub(crate) fn end_pause() {
    let ended = std::mem::take(&mut table().ended);
    forget();
    for ended in &ended {
        made(ended.is_far).fetch_add(ended.bytes, Ordering::Relaxed);
    }
    table().ended = ended;
    let all = heap_bytes();
    FREED.store(FREED.load(Ordering::Relaxed).saturating_sub(all), Ordering::Relaxed);
    USED.store(all.saturating_sub(ahead_bytes()), Ordering::Relaxed);
}

/// All work ahead.
fn ahead_bytes() -> usize {
    MADE.load(Ordering::Relaxed) + MADE_FAR.load(Ordering::Relaxed)
}

/// The main thread took a part of the heap.
pub(crate) fn note_used(bytes: usize) {
    USED.fetch_add(bytes, Ordering::Relaxed);
}

pub(crate) fn note_made(bytes: usize, root: u32) {
    if let Some(root) = root_of(root) {
        root.made.fetch_add(bytes, Ordering::Relaxed);
    }
    made(is_far(root)).fetch_add(bytes, Ordering::Relaxed);
}

fn made(is_far: bool) -> &'static AtomicUsize {
    if is_far { &MADE_FAR } else { &MADE }
}

/// The main thread comes to the next result. It has used all that the helpers made, but at most so many bytes of the far tasks.
pub(crate) fn note_next_result(most: usize) {
    count_used();
    table().ended.retain(|ended| ended.is_far);
    for (is_far, most) in [(false, 0), (true, most)] {
        use_made(is_far, made(is_far).load(Ordering::Relaxed).saturating_sub(most));
    }
}

fn use_made(is_far: bool, used: usize) {
    // A pause can come between the two.
    let _ = made(is_far).try_update(Ordering::Relaxed, Ordering::Relaxed, |made| Some(made.saturating_sub(used)));
    note_used(used);
}

/// Takes what the main thread has used away from what the helpers made.
fn count_used() {
    table().ended.retain(|ended| {
        let Some(cell) = ended.cell else { return true };
        // SAFETY: the address of a thunk. A collection gives it its new word.
        let now = unsafe { par::read(at(cell)) };
        let is_ahead = now & 3 != state::DONE || now & state::EARLY != 0;
        if !is_ahead {
            HELPED.fetch_add(ended.bytes, Ordering::Relaxed);
            use_made(ended.is_far, ended.bytes);
        }
        is_ahead
    });
}

/// Something without a root is for a question of the main thread, which waits.
fn order_of(root: u32) -> u64 {
    root_of(root).map_or(u64::MAX, |root| root.order.load(Ordering::Relaxed))
}

/// `Task::order` for the tasks that this root gives away. If its cell is a large one, the helpers end it before they start the next one.
/// But the parts of a small cell are not worth a question to another thread as long as whole cells wait.
pub(crate) fn order_for_tasks(root: u32) -> u64 {
    match root_of(root) {
        Some(root) if root.made.load(Ordering::Relaxed) < LARGE_ROOT => {
            root.order.load(Ordering::Relaxed) & !(u32::MAX as u64)
        }
        _ => order_of(root),
    }
}

/// What the helpers made for this root and for those that the main thread needs before it.
fn made_until(root: u32) -> usize {
    let first = order_of(root);
    let is_before = |root: &&Root| root.order.load(Ordering::Relaxed) >= first && !root.is_far.load(Ordering::Relaxed);
    let now: usize = ROOTS.iter().filter(is_before).map(|root| root.made.load(Ordering::Relaxed)).sum();
    let table = table();
    let ended = table.ended.iter().filter(|ended| ended.order >= first && !ended.is_far);
    now + ended.map(|ended| ended.bytes).sum::<usize>()
}

/// The limit for all work ahead together, without the parts of the heap that the threads have perhaps not filled.
fn most_ahead() -> usize {
    MOST_AHEAD - sys::unfilled().min(MOST_AHEAD / 2)
}

/// Whether a helper can take more for this root, if its cell has needed so many bytes. The work for cells that the main thread needs
/// later only stops it if all work ahead together is too much. A result needs as much as the one before it, which a collection has
/// freed. So for a far task, all counts that the main thread has ever used. If the heap is larger than its goal, the main thread is
/// at a place where it cannot make a collection. Then the helpers go on, but less far ahead of it.
fn has_share(cell: usize, more: usize, root: u32) -> bool {
    let is_far = is_far(root);
    let is_fine = |is_exact: bool| {
        let all = ahead_bytes();
        let used = if is_far { all_bytes().saturating_sub(all) } else { USED.load(Ordering::Relaxed) };
        let ahead = match is_exact && root != 0 && !is_far {
            true => made_until(root),
            false => made(is_far).load(Ordering::Relaxed),
        };
        let most = ALL_AHEAD + if sys::is_over_goal(heap_bytes()) { used / 2 } else { 2 * used };
        cell + more <= CELL_AHEAD + used && ahead + more <= most && all + more <= most_ahead()
    };
    is_fine(false) || {
        count_used();
        is_fine(true)
    }
}

/// Something for which nobody asked. The tests look at this.
static UNASKED: AtomicUsize = AtomicUsize::new(0);

/// A helper takes room in the heap. A buffer that grows has twice the size of the text.
pub(crate) fn check_room(bytes: usize) {
    if bytes > 2 * MOST_AT_ONCE + SMALL {
        UNASKED.fetch_add(1, Ordering::Relaxed);
    }
}

pub fn unasked() -> usize {
    UNASKED.load(Ordering::Relaxed)
}

pub(crate) fn note_short() {
    IS_SHORT.store(true, Ordering::Relaxed);
}

/// The last way out for something that has no room. A helper that cannot return sleeps until the end of the program: see
/// `Team::leave`. Each such place is a fault, because the helper should have asked before.
pub(crate) fn leave_if_helper() {
    if let Some(team) = HELPER.get() {
        par::leave_locks();
        // SAFETY: the team lives as long as this thread, which does nothing else with it now.
        unsafe { (*team).leave() }
    }
}

/// For code that has no `Vm`.
pub(crate) fn is_helper() -> bool {
    HELPER.get().is_some()
}

/// Whether this helper has to end what it does. After a yes, no thunk gets a value from it, so an operation can leave its result
/// empty. But it may not put a wrong entry into a table: then it returns an error.
#[inline]
pub fn must_end() -> bool {
    HELPER.get().is_some_and(|team| {
        // SAFETY: the team lives as long as this thread.
        let ends = unsafe { (*team).must_stop() };
        if ends {
            give_up();
        }
        ends
    })
}

/// A part of a message. Nobody sees the failure of a helper, so it gets no parts that need time.
pub(crate) fn part_of_message(part: &[u8]) -> &[u8] {
    if part.len() >= SMALL && is_helper() { b"" } else { part }
}

/// Runs something for another thread, which needs all of it.
pub(crate) fn for_others<T>(work: impl FnOnce() -> T) -> T {
    let team = HELPER.take();
    let result = work();
    HELPER.set(team);
    result
}

/// For an operation that needs more than a helper may have, and that has no `Vm`. It returns something, and `must_end` says yes
/// until the end of the cell.
#[cold]
pub fn give_up() {
    if let Some(team) = HELPER.get() {
        // SAFETY: the team lives as long as this thread.
        unsafe { (*team).give_up() }
    }
}

/// Before an operation without a `Vm` makes a buffer with so many bytes. False: it has to end. For others, see `Vm::ask_room`.
#[inline]
pub fn may_make(bytes: usize) -> bool {
    if bytes > MOST_AT_ONCE {
        give_up();
    }
    bytes < SMALL || !must_end()
}

/// Counts the work of a loop that calls nothing, so that it asks `must_end` often enough.
#[derive(Default)]
pub struct Pace(usize);

impl Pace {
    /// About 0.2 ms.
    const STEP: usize = 200_000;

    /// Before work of about so many ns. False: this has to end.
    #[inline(always)]
    pub fn goes_on(&mut self, cost: usize) -> bool {
        !self.is_time(cost) || !must_end()
    }

    #[inline(always)]
    fn is_time(&mut self, cost: usize) -> bool {
        self.0 += cost;
        let is_time = self.0 >= Pace::STEP;
        if is_time {
            self.0 = 0;
        }
        is_time
    }
}

/// The longest time between two questions of a helper, for the tests. It is processor time without that of the system, so
/// other programs do not change it.
pub mod pace {
    use std::cell::Cell;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::time::Duration;

    static IS_MEASURED: AtomicBool = AtomicBool::new(false);
    static LONGEST: AtomicU64 = AtomicU64::new(0);

    thread_local! {
        static LAST: Cell<Option<Duration>> = const { Cell::new(None) };
    }

    pub(crate) fn is_measured() -> bool {
        IS_MEASURED.load(Ordering::Relaxed)
    }

    pub fn measure() {
        IS_MEASURED.store(true, Ordering::Relaxed);
    }

    /// In microseconds.
    pub fn longest() -> u64 {
        LONGEST.load(Ordering::Relaxed)
    }

    /// Between two calls with true, the time counts.
    pub(crate) fn note(is_working: bool) {
        if is_measured() {
            let now = native::program::thread_time();
            if let Some(last) = LAST.replace(is_working.then_some(now)) {
                LONGEST.fetch_max((now - last).as_micros() as u64, Ordering::Relaxed);
            }
        }
    }

    /// Around a time in which a thread does nothing.
    pub(crate) fn note_rest(starts: bool) {
        if super::is_helper() {
            note(!starts);
        }
    }
}

impl Vm {
    /// This is the evaluator of a helper, which stays at its place.
    pub(crate) fn start_as_helper(&mut self) {
        HELPER.set(Some(&mut self.par.team));
        if pace::is_measured() {
            self.par.team.measure_pace();
        }
    }

    /// Between two steps of a loop in native code. `safe_point!` has it, too.
    #[inline(always)]
    pub(crate) fn go_on_ahead(&mut self) -> Result<(), Failed> {
        if self.is_helper() && self.par.team.must_stop() { Err(self.give_up()) } else { Ok(()) }
    }

    #[cold]
    fn give_up(&mut self) -> Failed {
        self.stop();
        Failed
    }

    /// Before an operation of about so many ns that does not ask. A helper may not do it if it is long.
    #[inline(always)]
    pub(crate) fn ask_time(&mut self, cost: usize) -> Result<(), Failed> {
        if cost > MOST_NS && self.is_helper() { Err(self.give_up()) } else { Ok(()) }
    }

    /// For a loop that calls nothing, before work of about so many ns that makes a buffer or an object with so many bytes. `Err`:
    /// this helper has to end.
    #[inline(always)]
    pub(crate) fn go_at(&mut self, pace: &mut Pace, cost: usize, bytes: usize) -> Result<(), Failed> {
        if self.is_helper() && pace.is_time(cost) { self.ask(bytes) } else { Ok(()) }
    }

    #[cold]
    #[inline(never)]
    fn ask(&mut self, bytes: usize) -> Result<(), Failed> {
        if bytes <= MOST_AT_ONCE && self.waits_for_share(bytes) {
            return Ok(());
        }
        Err(self.give_up())
    }

    /// Before a native operation makes something with so many bytes. `Err`: this thread may not do it.
    #[inline(always)]
    pub(crate) fn ask_room(&mut self, bytes: usize) -> Result<(), Failed> {
        if bytes < SMALL { Ok(()) } else { self.ask_large(bytes) }
    }

    #[cold]
    #[inline(never)]
    fn ask_large(&mut self, bytes: usize) -> Result<(), Failed> {
        if self.is_helper() { self.ask(bytes) } else { Ok(()) }
    }

    /// Before a read of a file, with links in the path. A pipe can wait for ever for its writer, and a helper reads no large file.
    pub(crate) fn ask_to_read(&mut self, path: &[u8], most: usize) -> Result<(), Failed> {
        self.check_unread(path)?;
        if !self.is_helper() {
            return Ok(());
        }
        match sys::size_to_read(path) {
            Ok(Some(size)) if size > most => Err(self.give_up()),
            Ok(None) => self.need_main(),
            // An error comes again with the read.
            _ => self.go_on_ahead(),
        }
    }

    /// Before an operation with a set of so many names. `Err`: this thread may not do it.
    #[inline(always)]
    pub(crate) fn ask_names(&mut self, names: u32) -> Result<(), Failed> {
        if names > MOST_NAMES { self.ask_many_names() } else { Ok(()) }
    }

    #[cold]
    #[inline(never)]
    fn ask_many_names(&mut self) -> Result<(), Failed> {
        if self.is_helper() { Err(self.give_up()) } else { Ok(()) }
    }

    /// `Heap::list_of` for a list of any length, with one new thunk or number for each item.
    pub(crate) fn list_of(&mut self, count: usize, make: impl FnMut(&mut Heap, usize) -> Word) -> Result<Word, Failed> {
        const BYTES: usize = size_of::<Word>() + 16;
        self.ask_room(count.saturating_mul(BYTES))?;
        Ok(self.heap.list_of(count, make))
    }

    /// Before a helper takes a new part of the heap. False: it has to give up what it does.
    #[cold]
    #[inline(never)]
    pub(crate) fn take_parts_ahead(&mut self) -> bool {
        if IS_SHORT.load(Ordering::Relaxed) {
            self.par.team.need_no_help();
            return false;
        }
        if self.par.has_small_result && self.heap.task_bytes() >= LARGE && !self.grow_result() {
            return false;
        }
        self.waits_for_share(0) && self.heap.take_parts(true)
    }

    /// The small result that this helper evaluates is a large one. False if too many have started: this one has to wait.
    fn grow_result(&mut self) -> bool {
        if !self.par.team.grow_result(self.heap.task_bytes()) {
            return false;
        }
        self.par.has_small_result = false;
        make_far(self.heap.root);
        true
    }

    /// Rests until this helper can have so many more bytes.
    fn waits_for_share(&mut self, more: usize) -> bool {
        loop {
            if self.par.stopped || must_end() || !self.par.team.has_room() {
                return false;
            }
            if has_share(self.heap.cell_bytes(), more, self.heap.root) || self.par.team.serves_main() {
                return true;
            }
            debug_assert!(par::holds_no_lock());
            pace::note_rest(true);
            let mut area = self.take_area();
            self.par.team.rest(&mut area);
            self.set_area(area);
            pace::note_rest(false);
        }
    }
}

/// How long the main thread waits for cells that Nix perhaps does not evaluate, at least. In a longer evaluation, it waits as long
/// as everything before took.
/// In a unit test, other programs can use all processors for some time.
const LEAST_WAIT: Duration = Duration::from_millis(if cfg!(test) { 5000 } else { 200 });
/// If no helper has a new answer for so long, one more helper looks at the cells that nobody has taken.
const NEXT_TURN: Duration = Duration::from_millis(50);

/// The cells of `Vm::settle` that are not done, by their places.
pub(crate) struct Open {
    pub places: Vec<usize>,
    /// Each of them has an error that `tryEval` catches.
    pub throw: bool,
}

impl Vm {
    /// Lets the helpers evaluate cells whose order the main thread does not know. A cell with the value `false` says that Nix
    /// perhaps needs no other one.
    ///
    /// The main thread sleeps meanwhile. It waits without an end only if each cell that is left has a helper that works, and Nix
    /// surely needs it: no cell has failed or is `false`, or can still do so in the main thread.
    pub(crate) fn settle(&mut self, cells: &[Word]) -> Open {
        let open = self.settle_together(cells);
        self.end_asking_store();
        open
    }

    fn settle_together(&mut self, cells: &[Word]) -> Open {
        let open = |vm: &Vm| {
            let is_open = |&i: &usize| is_thunk(cells[i]) && vm.heap.done(cells[i]).is_none();
            (0..cells.len()).filter(is_open).collect::<Vec<_>>()
        };
        let mut throw = false;
        loop {
            let places = open(self);
            let is_decided = places.len() < cells.len() && cells.iter().any(|&cell| self.is_false(cell));
            let is_clear = places.is_empty() || places.len() == 1 && !is_decided;
            if throw || is_clear || self.is_helper() || !par::is_on() {
                return Open { places, throw };
            }
            let waiting: Vec<Word> = places.iter().map(|&i| cells[i]).collect();
            let thrown = self.ask_helpers(&waiting, is_decided) as usize;
            let places = open(self);
            throw = thrown == places.len();
            if !throw && !self.ask_store_for_helpers() {
                return Open { places, throw };
            }
        }
    }

    /// Whether a cell has this value, also if Nix perhaps does not have it now.
    pub(crate) fn is_false(&self, cell: Word) -> bool {
        self.heap.done(cell) == Some(FALSE)
    }

    /// The result is the number of the cells with an error that `tryEval` catches.
    #[cold]
    fn ask_helpers(&mut self, cells: &[Word], is_decided: bool) -> u32 {
        self.par.asked += 1;
        let list = self.heap.list(cells);
        let calls = self.active_calls();
        self.let_helpers_use_for_asked();
        let area = self.take_area();
        self.par.team.ask(Task { calls, ..Task::new(How::Value, list, 0..cells.len() as u32) }, area);
        let start = Instant::now();
        let started = self.par.started;
        let patience = |since: Instant| LEAST_WAIT.max(since - started);
        let mut decided = is_decided.then_some(start);
        let (mut left, mut answered, mut changed) = (cells.len() as u32, start, start);
        let thrown = loop {
            if self.par.team.is_asking() && !self.start_helper() {
                self.par.team.end_rests_for_asked();
            }
            let asked = self.par.team.watch_asked();
            let now = Instant::now();
            if asked.running + asked.waiting < left {
                (left, answered, changed) = (asked.running + asked.waiting, now, now);
            }
            if asked.is_decided && decided.is_none() {
                decided = Some(now);
            }
            // Then each caller needs the order of Nix, whatever the other cells are.
            let needs_order = asked.open > 1 && asked.open > asked.thrown;
            if left == 0
                || needs_order
                || native::host::was_stopped()
                || decided.is_some_and(|decided| now - decided > patience(start))
            {
                break asked.thrown;
            }
            let is_late = now - changed > NEXT_TURN;
            let Progress { has_turns, is_sure } = self.par.team.look_at_asked(now - answered > NEXT_TURN);
            let is_blocked = is_late && (asked.waiting > 0 || !has_turns) && !self.par.team.lend_turn();
            // An open cell can fail when the main thread evaluates it.
            let can_fail = is_blocked || !is_sure || asked.open > 0;
            if decided.is_none() && can_fail && now - answered > patience(answered) {
                break asked.thrown;
            }
            if is_late && !is_blocked {
                changed = now;
            }
        };
        self.par.team.end_asked();
        let area = self.par.team.take_turn_back();
        self.set_area(area);
        self.take_thunks();
        self.par.team.set_room_for_asked(0);
        thrown
    }

    /// Lets this helper evaluate something that Nix perhaps does not evaluate, or not yet.
    pub(crate) fn guess<T>(&mut self, evaluate: impl FnOnce(&mut Vm) -> Result<T, Failed>) -> Result<T, Failed> {
        let is_new = self.par.team.start_guess();
        let result = evaluate(self);
        self.par.team.end_guess(is_new);
        if result.is_err() {
            self.stop();
        }
        result
    }

    /// The thunk of a builtin of this module.
    pub(crate) fn thunk_ahead(&mut self, name: &str, arguments: &[Word]) -> Word {
        self.heap.app(internal_builtin(name), arguments)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::vm;

    #[test]
    fn helpers_have_a_small_part_of_the_memory() {
        let (_lock, _vm) = vm();
        forget();
        sys::set_due(usize::MAX);
        assert!(has_share(CELL_AHEAD, 0, 0) && !has_share(CELL_AHEAD, 1, 0));
        MADE.store(ALL_AHEAD, Ordering::Relaxed);
        assert!(has_share(0, 0, 0) && !has_share(0, 1, 0));
        USED.store(MOST_AHEAD, Ordering::Relaxed);
        MADE.store(most_ahead(), Ordering::Relaxed);
        assert!(has_share(0, 0, 0) && !has_share(0, 1, 0));
        sys::set_due(0);
        assert!(!has_share(0, 0, 0), "a collection is due");
        sys::set_due(usize::MAX);
        forget();
    }

    #[test]
    fn a_far_task_has_a_part_of_all_that_was_ever_used() {
        let (_lock, _vm) = vm();
        forget();
        let far = start_root(1, 0, true);
        FREED.store(MOST_AHEAD, Ordering::Relaxed);
        MADE_FAR.store(most_ahead() - 1, Ordering::Relaxed);
        assert!(!has_share(0, ALL_AHEAD + 1, 0) && has_share(0, 1, far) && !has_share(0, 2, far));
        MADE_FAR.store(MOST_AHEAD, Ordering::Relaxed);
        assert!(!has_share(0, 1, far) && !has_share(0, 1, 0), "all work ahead together");
        note_next_result(4);
        assert_eq!(MADE_FAR.load(Ordering::Relaxed), 4);
        forget();
    }

    #[test]
    fn work_that_the_main_thread_needs_later_does_not_stop_a_helper() {
        let (_lock, mut vm) = vm();
        forget();
        let [late, soon] = [1, 2].map(|order| start_root(order, order as u64, false));
        note_made(ALL_AHEAD, late);
        assert!(!has_share(0, 1, late) && has_share(0, CELL_AHEAD, soon));
        note_made(ALL_AHEAD, soon);
        assert!(!has_share(0, 1, soon));
        note_lost(soon, false, ALL_AHEAD);
        end_root(soon, 0, None);
        assert_eq!((made_until(late), USED.load(Ordering::Relaxed)), (ALL_AHEAD, ALL_AHEAD));
        let cell = vm.heap.app(TRUE, &[TRUE]);
        end_root(late, cell, Some(vec![(0, (ALL_AHEAD / 8) as Word)]));
        assert_eq!(root_of(late).map(|root| root.number.load(Ordering::Relaxed)), None);
        let next = start_root(1, 1, false);
        assert_eq!((order_of(late), made_until(next)), (u64::MAX, ALL_AHEAD), "nobody has used it");
        forget();
    }

    #[test]
    fn the_parts_of_a_small_cell_come_after_whole_cells() {
        let (_lock, _vm) = vm();
        forget();
        let [list, cell] = [5 << 32, 9];
        let root = start_root(1, list | cell, false);
        note_made(LARGE_ROOT - 1, root);
        assert_eq!(order_for_tasks(root), list);
        note_made(1, root);
        assert_eq!(order_for_tasks(root), list | cell);
        assert_eq!(order_for_tasks(0), u64::MAX, "for a question");
        forget();
    }

    #[test]
    fn all_work_ahead_together_has_a_limit() {
        let (_lock, mut vm) = vm();
        forget();
        USED.store(MOST_AHEAD, Ordering::Relaxed);
        const EACH: usize = MOST_AHEAD / 8;
        sys::set_heap_goal(usize::MAX, EACH.div_ceil(Part::BOTH_STEPS));
        for order in 1..=7 {
            let root = start_root(order, order as u64, false);
            assert!(has_share(0, EACH - Part::BOTH_STEPS, root));
            note_made(EACH, root);
            end_root(root, vm.heap.app(TRUE, &[TRUE]), Some(vec![(0, (EACH / 8) as Word)]));
        }
        assert!(!has_share(0, 1, start_root(9, 9, false)), "also not for the newest one");
        assert!(!has_share(0, 1, start_root(9, 9, true)));
        sys::set_heap_goal(usize::MAX, 1);
        forget();
    }

    #[test]
    fn a_collection_counts_what_is_live_of_the_work_ahead() {
        let (_lock, mut vm) = vm();
        let live = vm.heap.app(TRUE, &[TRUE]);
        forget();
        for (order, cell) in [(1, 100), (2, 200)] {
            let root = start_root(1, order, false);
            note_made(16 << 20, root);
            end_root(
                root,
                FIRST_THUNK + cell,
                Some(vec![(cell, cell + 50), (FIRST_THUNK + cell, FIRST_THUNK + cell + 50)]),
            );
        }
        move_pieces(
            |cell| (cell != FIRST_THUNK + 200).then_some(live),
            |place| if (place & 0xFFFF) % 100 == 0 { place - 60 } else { place - 90 },
        );
        end_pause();
        assert_eq!(ahead_bytes(), 4 * 20 * 8, "the pieces of a dead cell, too");
        assert_eq!(USED.load(Ordering::Relaxed), heap_bytes().saturating_sub(640));
        count_used();
        assert_eq!(table().ended.iter().map(|ended| ended.cell).collect::<Vec<_>>(), [Some(live), None]);
        forget();
    }

    /// `Results` counts the far results that run: such a mark may not go away before the end of its result.
    #[test]
    fn a_helper_keeps_its_root_when_the_main_thread_has_used_all() {
        let (_lock, _vm) = vm();
        forget();
        let root = start_root(1, 7, false);
        note_made(LARGE, root);
        make_far(root);
        use_all();
        assert!(ahead_bytes() == 0 && is_far(root) && has_parts(root));
        assert_eq!(order_of(root), 7);
        end_root(root, 0, None);
        assert!(!is_far(root) && !has_parts(root));
        forget();
    }

    /// A helper takes a part for a cell that fails, and fills the rest of it for many small ones.
    #[test]
    fn the_rest_of_a_part_counts_for_the_next_cells() {
        let (_lock, mut vm) = vm();
        forget();
        const PART: usize = 16 << 20;
        let root = start_root(1, 2, false);
        note_made(PART, root);
        note_lost(root, false, PART / 4);
        end_root(root, 0, None);
        assert_eq!(ahead_bytes(), PART / 4 * 3);
        let words = (PART / 8) as Word;
        let early = vm.heap.app(TRUE, &[TRUE]);
        end_root(start_root(1, 1, false), early, Some(vec![(words / 4, words)]));
        assert_eq!(ahead_bytes(), PART / 4 * 3);
        assert_eq!(table().ended.iter().map(|ended| ended.bytes).sum::<usize>(), ahead_bytes());
        note_next_result(0);
        assert_eq!((ahead_bytes(), table().ended.len()), (0, 0));
        forget();
    }
}
