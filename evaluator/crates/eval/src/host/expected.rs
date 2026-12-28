//! What the host is about to ask, and the errors that it ignores: `expect` and `EC_TRY` of `eval_core.h`.

use native::host::layout::{CORE, Question};

use super::Vm;
use crate::ahead;
use crate::error::Failed;
use crate::par::{self, How, Task};
use crate::word::*;

impl Vm {
    /// Gives the helpers what the host needs after this question. The main thread does not look at the results: it finds the cells
    /// done, or evaluates them itself.
    pub(super) fn expect(&mut self, question: &Question) {
        if !par::is_on() {
            return;
        }
        let expected = question.expected();
        // SAFETY: the host keeps the texts until the return.
        let paths = expected.paths.iter().map(|path| unsafe { path.bytes() });
        let paths: Vec<Word> = paths.map(|path| self.path_of_names(path)).collect();
        let has_paths = !paths.is_empty();
        let paths = self.heap.list(&paths);
        let cells = expected.values.iter().filter(|value| value.side == CORE).map(|value| self.host.own.word(value.id));
        let cells: Vec<Word> = cells.filter(|&cell| self.is_open(cell, has_paths)).collect();
        let cells: Vec<Word> = cells.into_iter().map(|cell| self.thunk_ahead("aheadParts", &[cell, paths])).collect();
        let list = self.heap.list(&cells);
        self.set_calls_before(0);
        self.offer_first(Task { is_kept: true, ..Task::new(How::Value, list, 0..cells.len() as u32) });
        self.host.is_expecting = true;
    }

    fn path_of_names(&mut self, path: &[u8]) -> Word {
        let names: Vec<Word> = path.split(|&c| c == 0).map(|name| sym_word(self.syms.intern(name))).collect();
        self.heap.list(&names)
    }

    fn is_open(&self, cell: Word, has_paths: bool) -> bool {
        match self.heap.settled(cell) {
            None => true,
            Some(value) => has_paths && self.is_set(value),
        }
    }

    /// Before a question: whether helpers still do what `expect` gave them. If not, what they are ahead does not count any more.
    pub(super) fn look_at_expected(&mut self) {
        self.host.is_expecting = self.host.is_expecting && !self.par.team.is_idle();
        if !self.host.is_expecting {
            ahead::forget();
        }
    }
}

/// Evaluates a cell and some attributes of its value, as the host does it. The first error ends this.
pub(crate) fn parts_ahead(vm: &mut Vm, cell: Word, paths: Word) -> Result<(), Failed> {
    let whole = vm.forced_ahead(cell)?;
    for i in 0..vm.length(paths) {
        let path = vm.heap.item(paths, i);
        let mut value = whole;
        for k in 0..vm.length(path) {
            if !vm.is_set(value) {
                break;
            }
            let Some(part) = vm.get(value, word_sym(vm.heap.item(path, k))) else { break };
            value = vm.forced_ahead(part)?;
        }
    }
    Ok(())
}
