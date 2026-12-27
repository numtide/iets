//! The evaluator as a library: it answers the questions of `crates/embed/eval_core.h`. See `native::host`.
//!
//! The asking thread of the host and the main thread of the evaluator never run at the same time. So the asking thread can use
//! the evaluator of the main thread, in `there` and in all functions of `Functions` but `serve`.
//! It must not evaluate anything: its stack is that of the host.

mod answers;
mod calls;
mod errors;
mod json;
mod numbers;
mod values;

use std::collections::HashMap;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::time::Instant;

use native::host::layout::{self, Failure, Functions, Question, Text, state, what};
use native::host::{self, Other};

use crate::builtins::internal_builtin;
use crate::builtins::messages::quietly;
use crate::error::{Class, Failed, INTERRUPTED, Place, Step};
use crate::par::{Settings, Shared};
use crate::parse::has_relative_path;
use crate::pos::Pos;
use crate::team::Par;
use crate::vm::{Options, Vm};
use crate::word::*;

/// The file of a place that only the host knows. The byte is its number there.
pub(crate) const HOST_FILE: FileId = FileId::MAX - 1;
/// The file of the place `EC_ASKER`.
pub(crate) const ASKER_FILE: FileId = FileId::MAX - 2;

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
    /// The comments of the functions in each file, from `doc_comments`.
    docs: HashMap<FileId, HashMap<u32, (u32, u32)>>,
    errors: Vec<errors::Kept>,
    /// The answers of `host_has_object`.
    stored: HashMap<Sym, bool>,
    /// Who has to do the work in place of this evaluator, and why.
    other: Option<(Other, String)>,
    passes: u64,
    /// How many questions had a second pass.
    second: u32,
}

/// What helpers can use, too.
#[derive(Default)]
struct Known {
    functions: HashMap<u64, values::HostFunction>,
    /// The places of the names in the sets of the host.
    places: Vec<HashMap<Sym, u32>>,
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
            docs: HashMap::new(),
            errors: Vec::new(),
            stored: HashMap::new(),
            other: None,
            passes: 0,
            second: 0,
        }
    }

    pub fn again(&self, helper: u32) -> HostState {
        HostState::with(self.known.again(helper))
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

static FUNCTIONS: Functions = Functions { serve: answer, quick, look, name, error, source, counts, names };

/// Answers all questions of the host, on this thread.
pub fn serve(options: Options, home: Vec<u8>) {
    host::start(&options.store_dir, home);
    let mut vm = match Vm::new(options) {
        Ok(vm) => Box::new(vm),
        Err(error) => return host::last_answer(&error.to_string()),
    };
    vm.watch_limit();
    MAIN.store(&mut *vm, Ordering::Release);
    host::serve(&FUNCTIONS);
    MAIN.store(std::ptr::null_mut(), Ordering::Release);
    vm.par.team.end();
    host::last_answer("");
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

/// The host has made these names since the last call.
fn names(names: &[Text]) {
    let vm = main_vm();
    for text in names {
        // SAFETY: the texts of the host stay until the return.
        let name = vm.syms.intern(unsafe { text.bytes() });
        vm.ranks.note(name);
    }
}

fn counts() -> Vec<(&'static str, u64)> {
    let vm = main_vm();
    vec![
        ("bytes", vm.heap.bytes() as u64),
        ("sources", vm.files.len() as u64),
        ("values", vm.host.cells.len() as u64),
        ("late-sets", vm.host.answers.late_sets),
        ("attributes", vm.host.answers.attributes),
        ("json", vm.host.json.count),
        ("json-refused", vm.host.json.refused),
        ("threads", vm.options.threads.most as u64),
        ("passes", vm.host.passes),
    ]
}

impl Vm {
    /// A question that is no part of another one.
    fn answer_first(&mut self, question: &Question) -> u64 {
        if self.needs_folder(question) {
            return layout::NOT_MINE;
        }
        match question.what {
            what::FORGET => {
                self.forget_files();
                self.host.stored.clear();
                return 0;
            }
            what::FLAGS => {
                self.options.show_trace = question.id as u32 & layout::flag::SHOW_TRACE != 0;
                return 0;
            }
            _ => {}
        }
        // For Nix, a call is a level of the depth before the function runs. Here it is one after that.
        self.set_calls_before(question.depth - (question.what == what::CALL) as u32);
        crate::ahead::forget();
        self.par.started = Instant::now();
        self.host.passes += 1;
        let result = self.answer(question);
        let has_failed = result.is_err();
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
        self.host.nested -= 1;
        number.unwrap_or_else(|| {
            self.need_other_for_order();
            self.stop();
            self.keep_error()
        })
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
            self.host.other.get_or_insert((Other::InOrder, "the order of the evaluation is not known".to_string()));
        }
    }

    /// From now on, helpers can run again. The thunks that failed keep their errors.
    fn go_together(&mut self, mut settings: Settings) {
        // Each error costs parts of the heap, and each new helper has its own rooms in the tables of the code.
        const MOST: u32 = 32;
        self.host.second += 1;
        if self.host.second > MOST {
            settings = Settings::with_threads(1);
        }
        let second = std::mem::replace(&mut self.par, Par::new(settings));
        if self.host.nested != 0 {
            self.par.go_on_after(&second);
        }
        if self.par.team.settings.most > 1 {
            self.heap.share();
        }
        self.start_looking();
    }

    fn answer(&mut self, question: &Question) -> Result<Word, Failed> {
        // Nobody here knows the place of the call that a thunk waits for.
        let pos = if (layout::THUNK_POS..=layout::PEEK).contains(&question.pos) { 0 } else { question.pos };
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

    /// Whether Nix has a value for a cell now.
    fn state_for_host(&mut self, cell: Word) -> i32 {
        if self.heap.settled(cell).is_some() {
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
