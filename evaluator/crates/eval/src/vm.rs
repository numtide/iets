//! The evaluator: one struct with the fields of each module in a struct of its own.
//!
//! The functions of a module are in `impl Vm` blocks in its file. A module changes its own fields, and calls functions for
//! the fields of others.

use crate::alias::Aliases;
use crate::check::{CheckMode, Checks};
use crate::code::Code;
use crate::collect::Collector;
use crate::ctx::Ctxs;
use crate::depth::Depth;
use crate::drv::{Drafts, Drvs};
use crate::early::Early;
use crate::error::Errors;
use crate::files::Files;
use crate::flake::Flakes;
use crate::r#gen::{GenState, Parser};
use crate::heap::Heap;
use crate::height::Heights;
use crate::host::{HostBuiltin, HostState};
use crate::image::Images;
use crate::ops::OpsState;
use crate::origin::Origins;
use crate::par::{self, Settings, Shared};
use crate::print::PrintState;
use crate::rank::Ranks;
use crate::regex::Regexes;
use crate::run::{MAX_NATIVE_DEPTH, Machine};
use crate::set::SetState;
use crate::shape::Shapes;
use crate::slow::SlowState;
use crate::store::Reference;
use crate::sym::Syms;
use crate::sys::{Stacks, Texts};
use crate::team::Par;

/// What to do with a literal that a lint finds.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Lint {
    #[default]
    Ignore,
    Warn,
    Fatal,
}

#[derive(Clone, Debug)]
pub struct Options {
    /// Make the code of a long value at its first use.
    pub late: bool,
    pub check: CheckMode,
    /// `--pure-eval`
    pub pure: bool,
    /// Nix would write nothing to its store. If it does, it checks each derivation again. This evaluator never writes.
    pub read_only: bool,
    pub trace_verbose: bool,
    pub show_trace: bool,
    /// `builtins.warn` fails after its text.
    pub abort_on_warn: bool,
    /// `allow-import-from-derivation = false`: the evaluation cannot read the outputs of derivations.
    pub refuse_outputs: bool,
    /// `trace-import-from-derivation`
    pub trace_outputs: bool,
    /// The nested calls that are allowed.
    pub max_call_depth: u32,
    /// `lint-url-literals`, `lint-short-path-literals` and `lint-absolute-path-literals`.
    pub lint_urls: Lint,
    pub lint_short_paths: Lint,
    pub lint_absolute_paths: Lint,
    /// The names of the experimental features that are on, as `nix.conf` has them.
    pub features: Vec<String>,
    /// Prefix and path, in the order of the search. The prefix can be empty.
    pub search_path: Vec<(Vec<u8>, Vec<u8>)>,
    pub store_dir: Vec<u8>,
    /// The store that knows which paths are valid.
    pub store: Reference,
    pub system: Vec<u8>,
    /// When the heap has more bytes than this, copies of the process evaluate the rest of a JSON result. The heap of each
    /// copy can grow by as much. One thread does this only if the number is less than `collect::FIRST_GOAL`. If it is larger, the
    /// evaluator can go back to an older heap between two results, and with `usize::MAX` it never forgets a value.
    pub heap_step: usize,
    /// How many threads evaluate.
    pub threads: Settings,
    /// The host takes a derivation or a large set without its attributes.
    pub late_sets: bool,
    /// All builtins of the evaluation, if a host gives them.
    pub builtins: Option<Vec<HostBuiltin>>,
    /// For tests: after so many safe points, one of them frees all that it can. 0 means that the size of the heap says when to
    /// do this.
    pub collect_stress: u32,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            late: true,
            check: CheckMode::Helpers,
            pure: false,
            read_only: true,
            trace_verbose: false,
            show_trace: true,
            abort_on_warn: false,
            refuse_outputs: false,
            trace_outputs: false,
            max_call_depth: 10_000,
            lint_urls: Lint::Ignore,
            lint_short_paths: Lint::Ignore,
            lint_absolute_paths: Lint::Ignore,
            features: Vec::new(),
            search_path: Vec::new(),
            store_dir: b"/nix/store".to_vec(),
            store: Reference::Dummy,
            system: b"x86_64-linux".to_vec(),
            heap_step: 512 << 20,
            threads: Settings::with_threads(1),
            late_sets: false,
            builtins: None,
            collect_stress: 0,
        }
    }
}

/// Each thread has one. A field that is `Shared`, or that has `Shared` in it, is a handle for something that all of them use.
pub struct Vm {
    /// The first field, so the helper threads end before the main thread drops what they use.
    pub par: Par,
    pub options: Options,
    pub heap: Heap,
    pub(crate) collector: Collector,
    pub syms: Syms,
    pub shapes: Shapes,
    pub sets: SetState,
    pub origins: Origins,
    pub code: Code,
    pub generator: GenState,
    pub(crate) parser: Parser,
    pub(crate) machine: Machine,
    pub(crate) slow: SlowState,
    pub ops: OpsState,
    pub error: Errors,
    pub ctxs: Ctxs,
    pub files: Shared<Files>,
    /// Where this thread puts the texts of its files, if there are several threads.
    pub(crate) texts: Option<Texts>,
    pub checks: Shared<Checks>,
    pub(crate) ranks: Ranks,
    pub(crate) aliases: Shared<Aliases>,
    pub(crate) depth: Depth,
    pub(crate) heights: Heights,
    pub(crate) early: Early,
    pub(crate) images: Images,
    pub drvs: Shared<Drvs>,
    pub(crate) drafts: Drafts,
    pub flakes: Flakes,
    pub regexes: Regexes,
    pub printer: PrintState,
    pub(crate) host: HostState,
}

impl Vm {
    /// The memory of the tables, for `--stats`.
    pub fn table_bytes(&self) -> [(&'static str, usize); 11] {
        [
            ("text-bytes", self.files.text_bytes()),
            ("symbol-table-bytes", self.syms.bytes()),
            ("shape-bytes", self.shapes.bytes()),
            ("shape-index-bytes", self.shapes.index_bytes()),
            ("code-table-bytes", self.code.table_bytes()),
            ("generator-bytes", self.generator.bytes()),
            ("origin-bytes", self.origins.bytes()),
            ("context-bytes", self.ctxs.bytes()),
            ("derivation-table-bytes", self.drvs.table_bytes()),
            ("pattern-bytes", self.slow.bytes()),
            ("error-bytes", self.error.bytes()),
        ]
    }

    /// A process can have one `Vm` at a time, because its heap has a fixed address.
    ///
    /// The evaluator uses native recursion for some things. Call it on a thread with a large stack; see
    /// `native::stack::with_stack`.
    pub fn new(options: Options) -> std::io::Result<Vm> {
        par::start_alone();
        let par = Par::new(options.threads);
        // Its region holds the code, its tables and the operand stack, too.
        let heap = Heap::new()?;
        let mut vm = Vm {
            par,
            options,
            syms: Syms::shared(),
            shapes: Shapes::new(),
            sets: SetState::default(),
            origins: Origins::default(),
            generator: GenState::new()?,
            parser: Parser::new(),
            code: Code::new(),
            machine: Machine {
                starts: Vec::with_capacity(MAX_NATIVE_DEPTH as usize + 1),
                ..Machine::new(heap.stacks())
            },
            heap,
            collector: Collector::new(false),
            slow: SlowState::new(1 << 12),
            ops: OpsState::default(),
            error: Errors::new(),
            ctxs: Ctxs::new(),
            files: Shared::new(Files::new()?),
            texts: if crate::par::is_on() { Some(Texts::new()?) } else { None },
            checks: Shared::new(Checks::default()),
            ranks: Ranks::new(),
            aliases: Shared::new(Aliases::default()),
            depth: Depth::default(),
            heights: Heights::default(),
            early: Early::new(),
            images: Images::default(),
            drvs: Shared::new(Drvs::new()),
            drafts: Drafts::default(),
            flakes: Flakes::default(),
            regexes: Regexes::default(),
            printer: PrintState::default(),
            host: HostState::new(),
        };
        vm.set_max_calls(vm.options.max_call_depth);
        if vm.options.collect_stress != 0 {
            vm.heap.is_never_small();
        }
        vm.define_builtins();
        vm.keep_all();
        vm.open_image();
        vm.start_looking();
        Ok(vm)
    }

    /// The evaluator of a helper thread, on the heap and the tables of this one.
    pub(crate) fn for_helper(&self, helper: u32) -> std::io::Result<Vm> {
        let mut vm = Vm {
            par: self.par.again(helper),
            options: self.options.clone(),
            heap: self.heap.again(self.par.team.again(helper)),
            collector: Collector::new(true),
            syms: self.syms.again(helper),
            shapes: self.shapes.again(helper),
            sets: SetState::default(),
            origins: self.origins.again(helper),
            code: self.code.again(helper),
            generator: self.generator.again(helper)?,
            parser: Parser::default(),
            machine: Machine::new(Stacks::of_helper(helper)?),
            slow: SlowState::new(1 << 8),
            ops: OpsState::default(),
            error: Errors::new(),
            ctxs: self.ctxs.again(helper),
            files: self.files.again(helper),
            texts: Some(Texts::new()?),
            checks: self.checks.again(helper),
            ranks: Ranks::unused(),
            aliases: self.aliases.again(helper),
            depth: Depth::default(),
            heights: Heights::default(),
            early: self.early.again(helper),
            images: self.images.again(),
            drvs: self.drvs.again(helper),
            drafts: Drafts::default(),
            flakes: Flakes::default(),
            regexes: Regexes::default(),
            printer: PrintState::default(),
            host: self.host.again(helper),
        };
        vm.set_max_calls(vm.options.max_call_depth);
        Ok(vm)
    }
}
