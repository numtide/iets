//! The evaluator: one struct with the fields of each module in a struct of its own.
//!
//! The functions of a module are in `impl Vm` blocks in its file. A module changes its own fields, and calls functions for
//! the fields of others.

use crate::alias::Aliases;
use crate::check::{CheckMode, Checks};
use crate::code::Code;
use crate::ctx::Ctxs;
use crate::depth::Depth;
use crate::drv::Drvs;
use crate::error::Errors;
use crate::files::Files;
use crate::flake::Flakes;
use crate::r#gen::GenState;
use crate::heap::Heap;
use crate::ops::OpsState;
use crate::origin::Origins;
use crate::print::PrintState;
use crate::rank::Ranks;
use crate::regex::Regexes;
use crate::run::Machine;
use crate::set::SetState;
use crate::shape::Shapes;
use crate::slow::SlowState;
use crate::store::Reference;
use crate::sym::Syms;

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
    /// copy can grow by as much.
    pub heap_step: usize,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            late: true,
            check: CheckMode::Helpers,
            pure: false,
            read_only: true,
            trace_verbose: false,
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
        }
    }
}

pub struct Vm {
    pub options: Options,
    pub heap: Heap,
    pub syms: Syms,
    pub shapes: Shapes,
    pub sets: SetState,
    pub origins: Origins,
    pub code: Code,
    pub generator: GenState,
    pub(crate) machine: Machine,
    pub(crate) slow: SlowState,
    pub ops: OpsState,
    pub error: Errors,
    pub ctxs: Ctxs,
    pub files: Files,
    pub checks: Checks,
    pub(crate) ranks: Ranks,
    pub(crate) aliases: Aliases,
    pub(crate) depth: Depth,
    pub drvs: Drvs,
    pub flakes: Flakes,
    pub regexes: Regexes,
    pub printer: PrintState,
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
        // Its region holds the code and the operand stack, too.
        let heap = Heap::new()?;
        let code = Code::new();
        let mut vm = Vm {
            options,
            syms: Syms::new(),
            shapes: Shapes::new(),
            sets: SetState::new(),
            origins: Origins::default(),
            generator: GenState::new(&code),
            code,
            machine: Machine::new(&heap),
            heap,
            slow: SlowState::new(),
            ops: OpsState::default(),
            error: Errors::new(),
            ctxs: Ctxs::new(),
            files: Files::new()?,
            checks: Checks::default(),
            ranks: Ranks::new(),
            aliases: Aliases::default(),
            depth: Depth::default(),
            drvs: Drvs::default(),
            flakes: Flakes::default(),
            regexes: Regexes::default(),
            printer: PrintState::default(),
        };
        vm.set_max_calls(vm.options.max_call_depth);
        vm.define_builtins();
        Ok(vm)
    }
}
