//! The evaluator as a library: it answers the questions of `crates/embed/eval_core.h`. See `native::host`.
//!
//! The asking thread of the host and the main thread of the evaluator never run at the same time. So the asking thread can use
//! the evaluator of the main thread, in `there` and in all functions of `Functions` but `serve`.
//! It must not evaluate anything: its stack is that of the host.

mod answers;
mod calls;
mod errors;
mod json;
mod meta;
mod numbers;
mod soon;
mod values;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::time::Instant;

use native::host::layout::{self, Failure, Functions, Question, Text, state, what};
use native::host::{self, Other, asking, there};

use crate::builtins::internal_builtin;
use crate::builtins::messages::quietly;
use crate::collect::Caller;
use crate::error::{Class, Failed, INTERRUPTED, Place, Step};
use crate::heap::Heap;
use crate::par::{self, Settings, Shared};
use crate::parse::has_relative_path;
use crate::pos::Pos;
use crate::team::Par;
use crate::vm::{Options, Vm};
use crate::word::*;

pub(crate) use soon::parts_ahead;

/// The file of a place that only the host knows. The byte is its number there.
pub(crate) const HOST_FILE: FileId = FileId::MAX - 1;
/// The file of the place `EC_ASKER`.
pub(crate) const ASKER_FILE: FileId = FileId::MAX - 2;

/// Whether only the host knows the place, which it did not give. Its errors have this place then, but not its traces.
pub(crate) fn is_asker(at: Place) -> bool {
    matches!(at, Place::Source(Pos { file: ASKER_FILE, .. }))
}

/// A builtin of the host: an `ec_builtin`.
#[derive(Clone, Debug)]
pub struct HostBuiltin {
    pub name: String,
    pub arity: u32,
    pub is_internal: bool,
    pub is_global: bool,
    pub is_external: bool,
    pub value: layout::Ref,
}

/// The fields of `Vm` for this module. Without a host, nothing here changes.
pub struct HostState {
    /// The values and the functions of the host are applications of these two. See `builtins/host.rs`.
    value_word: Word,
    function_word: Word,
    known: Shared<Known>,
    own: numbers::Numbers,
    /// The cell for each value of the host, by its number.
    cells: HashMap<u64, Word>,
    /// The numbers of its cells, lists and sets. The host gets them back as they are, because Nix knows them by their addresses.
    numbers: HashMap<Word, u64>,
    names: HashMap<u32, Sym>,
    /// What the names of builtins mean, with the internal ones. They have no `__`.
    builtins: HashMap<Vec<u8>, Word>,
    /// How many functions of the host wait for an answer of this evaluator.
    nested: u32,
    /// The place that came with the question.
    asker: u64,
    /// The depth that the host got with the last call of one of its functions.
    depth: u32,
    calls: calls::Log,
    answers: answers::Answers,
    json: json::JsonState,
    soon: soon::Soon,
    /// The comments of the functions in each file, from `doc_comments`.
    docs: HashMap<FileId, HashMap<u32, (u32, u32)>>,
    /// The errors that the host has, and the last number of one. No number comes again.
    errors: HashMap<u64, errors::Kept>,
    /// The files that have no code because of an error, with its number in `Errors` and the question.
    pub(crate) failed_files: HashMap<Vec<u8>, (u32, u32)>,
    last_error: u64,
    /// The functions of the host with their numbers.
    functions: Vec<(Word, u64)>,
    /// Numbers of the host that had no word at some time. One can be here several times, or have a word again.
    lost: Vec<u64>,
    /// The origins of the sets of the host, by their places.
    origins: HashMap<Places, OriginId>,
    /// How many bytes the first collection after the last `take_back` left, and whether it is still to come.
    left: usize,
    was_released: bool,
    /// The last collection because of a release freed nearly nothing. So the next one waits until there is something new.
    was_vain: bool,
    questions: u32,
    /// The numbers of the host that the open questions have as arguments. Each pass of an answer reads them again.
    arguments: Vec<u64>,
    has_wish: bool,
    /// The host has forgotten its files. What only they needed is garbage as soon as the numbers are back.
    has_forgotten: bool,
    /// The answers of `host_has_object`.
    stored: HashMap<Sym, bool>,
    /// Who has to do the work in place of this evaluator, and why.
    other: Option<(Other, String)>,
    passes: u64,
    /// How many questions had a second pass.
    second: u32,
    /// The host ignores the errors of this question that a `tryEval` catches.
    pub(crate) is_tried: bool,
}

/// The places of names, in the order of the names.
type Places = Arc<[(Sym, u32)]>;

/// What helpers can use, too.
#[derive(Default)]
struct Known {
    functions: HashMap<u64, values::HostFunction>,
    /// The places of the names in the sets of the host.
    places: Vec<Places>,
    nix_path: Option<Word>,
    /// Answers of Nix that stay the same: `<name>` in its own search path, and variables of the environment.
    files: HashMap<Sym, Word>,
    variables: HashMap<Sym, Word>,
}

impl HostState {
    pub fn new() -> HostState {
        HostState::with(Shared::new(Known::default()))
    }

    fn with(known: Shared<Known>) -> HostState {
        HostState {
            value_word: internal_builtin("hostValue"),
            function_word: internal_builtin("hostFunction"),
            known,
            own: numbers::Numbers::default(),
            cells: HashMap::new(),
            numbers: HashMap::new(),
            names: HashMap::new(),
            builtins: HashMap::new(),
            nested: 0,
            asker: 0,
            depth: 0,
            calls: calls::Log::default(),
            answers: answers::Answers::default(),
            json: json::JsonState::default(),
            soon: soon::Soon::default(),
            docs: HashMap::new(),
            errors: HashMap::new(),
            failed_files: HashMap::new(),
            last_error: 0,
            functions: Vec::new(),
            lost: Vec::new(),
            origins: HashMap::new(),
            left: 0,
            was_released: false,
            was_vain: false,
            questions: 0,
            arguments: Vec::new(),
            has_wish: false,
            has_forgotten: false,
            stored: HashMap::new(),
            other: None,
            passes: 0,
            second: 0,
            is_tried: false,
        }
    }

    pub fn again(&self, helper: u32) -> HostState {
        HostState::with(self.known.again(helper))
    }

    // For `collect.rs`. No helper runs then.

    /// What a collection has to keep.
    pub(crate) fn words(&mut self) -> impl Iterator<Item = &mut Word> {
        let known = &mut *self.known;
        let kept = known.files.values_mut().chain(known.variables.values_mut()).chain(known.nix_path.as_mut());
        self.own
            .words()
            .chain(kept)
            .chain(self.builtins.values_mut())
            .chain(self.calls.words())
            .chain(self.soon.words())
    }

    /// The errors that a later question can give again, by their numbers in `Errors`.
    pub(crate) fn raised(&self) -> impl Iterator<Item = u32> {
        let of_files = self.failed_files.values().map(|&(raised, _)| raised);
        self.errors.values().map(errors::Kept::number_in_errors).chain(of_files)
    }

    /// The cells of values of the host are here only so that each has one. A cell that is done becomes its value then, unless
    /// somebody can compare it.
    pub(crate) fn shorten_cells(&mut self, heap: &Heap) {
        for cell in self.cells.values_mut() {
            if let Some(value) = heap.done(*cell).filter(|&value| !heap.keeps_cell(value)) {
                *cell = value;
            }
        }
    }

    /// `renew` gives the new word of what is live.
    pub(crate) fn move_words(&mut self, renew: &dyn Fn(Word) -> Option<Word>) {
        self.own.moved();
        self.errors.values_mut().for_each(|error| error.move_words(renew));
        let lost = &mut self.lost;
        let mut stays = |id: u64, word: &mut Word| {
            // What has no place in the heap does not need the host.
            match renew(*word).filter(|&new| new < FIRST_IMMEDIATE) {
                Some(new) => *word = new,
                None => {
                    lost.push(id);
                    return false;
                }
            }
            true
        };
        self.cells.retain(|&id, cell| stays(id, cell));
        self.functions.retain_mut(|(function, id)| stays(*id, function));
        let numbers = std::mem::take(&mut self.numbers).into_iter();
        self.numbers = numbers.filter_map(|(word, number)| Some((renew(word)?, number))).collect();
        // The cell can be dead while its value lives.
        let functions = self.functions.iter().map(|&(word, number)| (number, word));
        let mut alone: Vec<(u64, Word)> = self.numbers.iter().map(|(&word, &number)| (number, word)).collect();
        alone.extend(functions);
        alone.retain(|(number, _)| !self.cells.contains_key(number));
        alone.sort_unstable();
        alone.into_iter().for_each(|(number, word)| _ = self.cells.entry(number).or_insert(word));
    }

    /// About the memory of these tables, and of what the host keeps for them. An error counts so many times.
    pub(crate) fn bytes(&self, error: usize) -> usize {
        const CELL: usize = 90;
        const NUMBER: usize = 24;
        let errors = self.errors.len() + native::host::failures().len();
        self.cells.len() * CELL
            + self.own.count() * NUMBER
            + self.functions.len() * size_of::<(Word, u64)>()
            + self.lost.len() * size_of::<u64>()
            + errors * calls::BYTES_OF_ERROR * error
    }
}

/// The number of a place in `eval_core.h`.
pub(crate) fn number_of_place(at: Option<Pos>) -> u64 {
    match at {
        None => 0,
        Some(Pos { file: HOST_FILE, byte }) => layout::HOST_POS | byte as u64,
        Some(Pos { file: ASKER_FILE, .. }) => layout::ASKER,
        Some(Pos { file, byte }) => (file as u64 + 1) << 32 | byte as u64,
    }
}

fn place_of_number(number: u64) -> Option<Pos> {
    match number {
        0 => None,
        layout::ASKER => Some(Pos { file: ASKER_FILE, byte: 0 }),
        _ if number & layout::HOST_POS != 0 => Some(Pos { file: HOST_FILE, byte: number as u32 }),
        _ => Some(Pos { file: (number >> 32) as u32 - 1, byte: number as u32 }),
    }
}

static MAIN: AtomicPtr<Vm> = AtomicPtr::new(std::ptr::null_mut());

fn main_vm() -> &'static mut Vm {
    // SAFETY: the rules at the top of this file.
    unsafe { MAIN.load(Ordering::Acquire).as_mut() }.expect("the evaluator runs")
}

static FUNCTIONS: Functions = Functions { serve: answer, quick, look, name, error, source, counts, names, symbol };

/// Answers all questions of the host. After `last_answer`, another thread has this stack. So what follows is a call: the compiler
/// can keep the address of data of a thread inside of one function.
pub fn serve(options: Options, home: Vec<u8>) {
    let vm = answer_all(options, home);
    host::last_answer(vm.as_ref().err().map_or("", String::as_str));
    give_back(vm);
}

#[inline(never)]
fn answer_all(options: Options, home: Vec<u8>) -> Result<Box<Vm>, String> {
    host::start(&options.store_dir, home);
    crate::sys::ask_memory();
    let mut vm = Box::new(Vm::new(options).map_err(|error| error.to_string())?);
    vm.watch_limit();
    MAIN.store(&mut *vm, Ordering::Release);
    host::serve(&FUNCTIONS);
    vm.keep_image();
    MAIN.store(std::ptr::null_mut(), Ordering::Release);
    vm.par.team.end();
    Ok(vm)
}

#[inline(never)]
fn give_back(vm: Result<Box<Vm>, String>) {
    let Ok(vm) = vm else { return };
    // Most programs end now, and then the system takes all memory at once. The next session does not wait: see `host::open`.
    std::thread::park_timeout(std::time::Duration::from_millis(50));
    drop(vm);
    crate::sys::give_all_back();
}

fn answer(question: &Question, is_nested: bool) -> u64 {
    if is_nested { main_vm().answer_inside(question) } else { main_vm().answer_first(question) }
}

fn quick(question: &Question) -> bool {
    let vm = main_vm();
    if question.what == what::JSON {
        return vm.settled_json(question);
    }
    let Some(value) = vm.heap.settled(vm.host.own.word(question.id)) else { return false };
    vm.give(question, value);
    true
}

fn look(value: u64) -> i32 {
    let vm = main_vm();
    vm.state_for_host(vm.host.own.word(value))
}

fn name(name: u32) -> Text {
    Text::new(main_vm().syms.text(name - 1))
}

fn error(number: u64) -> Failure {
    main_vm().kept_error(number)
}

fn source(file: u32) -> (Text, usize) {
    let files = &main_vm().files;
    (Text::new(files.file(file - 1).shown), files.text(file - 1).len())
}

/// The host has made these names since the last call. With `symbol`, there is only one call.
fn names(names: &[Text]) {
    let vm = main_vm();
    // SAFETY: the texts of the host stay until the return.
    let names: Vec<Sym> = names.iter().map(|text| vm.syms.intern(unsafe { text.bytes() })).collect();
    vm.note_names_of_host(&names);
}

fn symbol(name: &[u8]) -> u32 {
    let vm = main_vm();
    let name = vm.syms.intern(name);
    vm.number_for_host(name).map_or(0, |number| number + 1)
}

fn counts() -> Vec<(&'static str, u64)> {
    let vm = main_vm();
    vec![
        ("bytes", vm.heap.bytes() as u64),
        ("collections", vm.collections()),
        ("numbers", vm.host.own.count() as u64),
        ("sources", vm.files.len() as u64),
        ("loaded", vm.files_of_image().0 as u64),
        ("refused", vm.files_of_image().1 as u64),
        ("names-loaded", vm.lists_of_names().0 as u64),
        ("names-read", vm.lists_of_names().1 as u64),
        ("values", vm.host.cells.len() as u64),
        ("late-sets", vm.host.answers.late_sets),
        ("attributes", vm.host.answers.attributes),
        ("json", vm.host.json.count),
        ("json-refused", vm.host.json.refused),
        ("soon", vm.host.soon.count),
        ("threads", vm.options.threads.most as u64),
        ("passes", vm.host.passes),
    ]
}

impl Vm {
    /// A question that is no part of another one.
    fn answer_first(&mut self, question: &Question) -> u64 {
        self.host.arguments = question.argument_of_host().into_iter().collect();
        if self.needs_folder(question) {
            return layout::NOT_MINE;
        }
        match question.what {
            what::FORGET => {
                self.forget_files();
                self.host.has_forgotten = true;
                self.host.stored.clear();
                return 0;
            }
            what::FLAGS => {
                self.options.show_trace = question.id as u32 & layout::flag::SHOW_TRACE != 0;
                return 0;
            }
            what::RELEASE => {
                if self.take_back(question) {
                    let before = self.heap.bytes();
                    self.collect_all();
                    self.host.was_vain = self.heap.bytes() > before / 8 * 7;
                }
                return 0;
            }
            what::SOON => {
                self.begin_soon(question);
                return 0;
            }
            what::FORCE | what::ATTRIBUTE => _ = self.pass_soon(question),
            what::JSON if !self.pass_soon(question) => self.end_soon(),
            _ => {}
        }
        // Between two questions, nothing but the tables has words.
        self.host.questions = self.host.questions.wrapping_add(1);
        let is_past = self.heap.is_past_outer_limit();
        if is_past || self.host.questions.is_multiple_of(64) && self.has_many_tables() {
            self.safe_point_now(Caller::Program, [], &mut []);
        }
        // For Nix, a call is a level of the depth before the function runs. Here it is one after that.
        self.set_calls_before(question.depth - (question.what == what::CALL) as u32);
        self.look_at_small();
        self.par.started = Instant::now();
        self.host.passes += 1;
        self.host.is_tried = question.what == what::FORCE && question.pos == layout::TRY && par::is_on();
        let given = self.par.team.given();
        let result = self.answer(question);
        let has_failed = result.is_err();
        self.keep_failures();
        if std::mem::take(&mut self.host.is_tried)
            && has_failed
            && self.error.current.class.is_caught()
            && self.may_catch()
        {
            self.par.team.drop_tasks(given);
            self.host.calls.clear();
            return layout::CAUGHT;
        }
        if has_failed {
            self.end_soon();
        }
        // The text of an error can evaluate names again, so helpers can start then.
        let mut number = if has_failed && self.has_second_pass() { 0 } else { self.finished(question, result) };
        if has_failed && self.has_second_pass() {
            number = self.answer_alone(question).unwrap_or(0);
        }
        self.host.calls.clear();
        self.need_other_for_order();
        if let Some((other, why)) = &self.host.other {
            host::refuse(*other, why);
            return 0;
        }
        number
    }

    /// A question from a function of the host that runs for this evaluator.
    fn answer_inside(&mut self, question: &Question) -> u64 {
        if self.needs_folder(question) {
            return layout::NOT_MINE;
        }
        match question.what {
            what::RELEASE if self.take_back(question) => self.collect_soon(),
            _ => {}
        }
        if matches!(question.what, what::RELEASE | what::SOON) {
            return 0;
        }
        let arguments = self.host.arguments.len();
        self.host.arguments.extend(question.argument_of_host());
        let calls = question.depth - (question.what == what::CALL) as u32;
        let more = calls.saturating_sub(self.host.depth);
        self.host.nested += 1;
        self.count_calls_outside(more, true);
        let result = self.answer(question);
        // Nix keeps the error as it is now, so its details cannot wait for the second pass of the outer question.
        let number = if result.is_err() && self.has_second_pass() && !self.is_caught() {
            self.answer_alone(question)
        } else {
            Some(self.finished(question, result))
        };
        self.count_calls_outside(more, false);
        self.host.arguments.truncate(arguments);
        self.host.nested -= 1;
        number.unwrap_or_else(|| {
            self.need_other_for_order();
            self.stop();
            self.keep_error()
        })
    }

    /// The host does not have these numbers any more. It can say that inside of another question, too: the words that native code
    /// has stay. Without a number, the host needs memory. The result is whether a collection is good now.
    fn take_back(&mut self, question: &Question) -> bool {
        let released = question.released();
        released.errors.iter().for_each(|number| _ = self.host.errors.remove(number));
        let has_values = !released.values.is_empty();
        let before = self.host.own.count();
        if has_values {
            self.host.own.release(released.values);
        }
        let has_forgotten = std::mem::take(&mut self.host.has_forgotten);
        let is_of_use = !self.host.was_vain || self.has_grown();
        let is_good = has_forgotten || is_of_use && (self.host.has_wish || released.values.len() > before / 8);
        if has_values || self.host.has_wish {
            host::set_wishes(0);
            (self.host.has_wish, self.host.was_released) = (false, true);
        }
        has_values && is_good || released.values.is_empty() && released.errors.is_empty()
    }

    /// After a collection. If much is left, perhaps the host has numbers that it does not need. A program that needs all of them gets
    /// this question only a few times.
    pub(crate) fn note_left(&mut self) {
        const LEAST: usize = 256 << 20;
        let left = self.heap.bytes() + self.bytes_of_tables();
        if std::mem::take(&mut self.host.was_released) {
            self.host.left = left;
        } else if left > LEAST.max(self.host.left / 2 * 3) && self.host.own.count() != 0 {
            host::set_wishes(layout::wish::RELEASE);
            self.host.has_wish = true;
        }
    }

    /// Gives the numbers back that nothing here has any more.
    pub(crate) fn release_lost(&mut self) {
        let mut lost = std::mem::take(&mut self.host.lost);
        lost.sort_unstable();
        lost.dedup();
        lost.retain(|number| !self.host.cells.contains_key(number) && !self.host.arguments.contains(number));
        if !lost.is_empty() {
            let called: HashSet<u64> = self.host.calls.functions().collect();
            (self.host.lost, lost) = lost.into_iter().partition(|number| called.contains(number));
            let _lock = self.host.known.lock();
            lost.iter().for_each(|number| _ = self.host.known.functions.remove(number));
        }
        let errors = self.lost_errors();
        if !lost.is_empty() || !errors.is_empty() {
            there(|| asking::release(&lost, &errors));
        }
    }

    /// Whether it is about a text that needs its folder, which only the host knows.
    fn needs_folder(&self, question: &Question) -> bool {
        question.what == what::FILE && question.text().is_some_and(|text| has_relative_path(&text))
    }

    /// The second pass of several threads, which finds the error of Nix. `None` if it cannot.
    fn answer_alone(&mut self, question: &Question) -> Option<u64> {
        let settings = self.options.threads;
        if !self.go_alone() {
            return None;
        }
        if self.host.nested == 0 {
            self.set_calls_before(question.depth - (question.what == what::CALL) as u32);
        }
        self.host.passes += 1;
        let result = if host::was_stopped() {
            Err(self.failed(Class::Interrupted, INTERRUPTED))
        } else {
            quietly(|| self.answer(question))
        };
        // The texts of an error can evaluate names again, and Nix prints what these say.
        let number = self.finished(question, result);
        self.need_other_for_order();
        self.go_together(settings);
        Some(number)
    }

    fn need_other_for_order(&mut self) {
        if self.needs_order() {
            let why = format!("the order of the evaluation is not known ({})", self.reason_for_order());
            self.host.other.get_or_insert((Other::InOrder, why));
        }
    }

    /// From now on, helpers can run again. The thunks that failed keep their errors.
    pub(crate) fn go_together(&mut self, mut settings: Settings) {
        // Each error costs parts of the heap, and each new helper has its own rooms in the tables of the code.
        const MOST: u32 = 32;
        self.host.second += 1;
        if self.host.second > MOST {
            settings = Settings::with_threads(1);
        }
        let mut second = std::mem::replace(&mut self.par, Par::new(settings));
        if self.host.nested != 0 {
            self.par.go_on_after(&mut second);
        }
        self.fail_caught_again(&mut second);
        if self.par.team.settings.most > 1 {
            self.heap.share();
        }
        self.start_looking();
    }

    fn answer(&mut self, question: &Question) -> Result<Word, Failed> {
        // Nobody here knows the place of the call that a thunk waits for.
        let pos = if (layout::THUNK_POS..=layout::TRY).contains(&question.pos) { 0 } else { question.pos };
        let asker = place_of_number(if pos == 0 { layout::ASKER } else { pos });
        let asker = asker.map_or(Place::Unknown, Place::Source);
        let before = std::mem::replace(&mut self.host.asker, pos);
        let was_json = std::mem::replace(&mut self.host.json.is_asked, question.what == what::JSON);
        let result = self.answer_for(question, asker);
        self.host.json.is_asked = was_json;
        self.host.asker = before;
        result
    }

    fn answer_for(&mut self, question: &Question, asker: Place) -> Result<Word, Failed> {
        match question.what {
            what::FILE => {
                let path = question.path();
                let cell = match question.text() {
                    None => self.import(&path),
                    Some(text) => self.import_text(&path, &text)?,
                };
                if cell == ERR { Err(Failed) } else { self.forced(cell) }
            }
            what::CALL => {
                let argument = self.word_of(question.argument());
                let result = self.called(self.host.own.word(question.id), &[argument]);
                result.inspect_err(|_| self.error.set_step(Step::Called(asker)))
            }
            what::JSON => self.json_of(question, asker),
            what::FORCE if question.pos == layout::PEEK => Ok(self.host.own.word(question.id)),
            _ => {
                let cell = self.host.own.word(question.id);
                self.forced(cell).inspect_err(|_| {
                    self.error.set_step(Step::Applied(asker));
                    if self.error.cycle == cell && self.runs(cell) {
                        self.error.current.at = asker;
                    }
                })
            }
        }
    }

    fn finished(&mut self, question: &Question, result: Result<Word, Failed>) -> u64 {
        match result {
            _ if std::mem::take(&mut self.host.json.is_for_host) => {
                self.host.json.refused += 1;
                layout::NOT_MINE
            }
            Ok(value) => {
                self.give(question, value);
                0
            }
            Err(Failed) => self.keep_error(),
        }
    }

    fn give(&mut self, question: &Question, value: Word) {
        match question.what {
            what::JSON => {}
            what::ATTRIBUTE => {
                let attribute = self.attribute(value, question.attribute().name);
                question.answer_attribute(attribute);
            }
            what::FORCE if question.pos == layout::PEEK => {
                let cell = self.shared_cell(value);
                let known = self.known_value(cell);
                question.answer(known.map_or_else(layout::Value::default, |value| self.view(value, true)));
            }
            _ => question.answer(self.view(value, question.pos != layout::ALL_ATTRS)),
        }
    }

    /// Says that only the host can do this work. Nobody catches this error.
    #[cold]
    pub(crate) fn leave_to_host(&mut self, why: &str) -> Failed {
        if self.need_main().is_err() {
            return Failed;
        }
        self.host.other.get_or_insert((Other::Host, why.to_string()));
        self.stop();
        Failed
    }

    /// Whether Nix has a value for a cell now. If only a helper knows it, a printer has to ask: see `known_value`.
    fn state_for_host(&mut self, cell: Word) -> i32 {
        if self.is_early(cell) {
            state::LATE
        } else if self.heap.settled(cell).is_some() {
            state::DONE
        } else if self.runs(cell) {
            state::RUNNING
        } else if self.is_late_or_alias(cell) {
            state::LATE
        } else {
            state::WAITING
        }
    }
}
