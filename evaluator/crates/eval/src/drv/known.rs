//! What stays of each derivation after its text is gone, and the inputs of a new one.

use super::read::Read;
use crate::ctx::{Elem, tag};
use crate::error::{Class, Failed, Msg};
use crate::par;
use crate::table::{NumberMap, Table};
use crate::vm::Vm;
use crate::word::*;

/// What stands for a derivation in the texts from which the paths of other derivations come.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Modulo {
    /// Its outputs have no paths yet.
    Deferred,
    Whole([u8; 32]),
    /// The hash of its only output is known.
    Fixed([u8; 32]),
}

/// Who made a derivation.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Made {
    Before,
    /// This evaluation did, and the variable `name` of its environment is the name of the derivation.
    Here,
    /// The same, but there is no such variable.
    WithoutName,
    /// The same, but the variable has the path of an output.
    WithOtherName,
}

#[derive(Clone)]
pub struct Record {
    /// The set from which it was made. `NONE` if it comes from the store, if a collection has freed the set, or with a host: that
    /// one has the text.
    pub attrs: Word,
    pub made: Made,
    pub modulo: Modulo,
    /// The names in the order of their texts, and the strings of the paths. A string is a placeholder if nobody knows the
    /// path yet.
    pub outputs: Vec<(Sym, Word)>,
    /// Its input sources, and the outputs that it needs from other derivations.
    pub inputs: CtxId,
}

/// The records by the symbols of the paths. A reader needs no lock, because a record never moves, and only `collect.rs` changes one.
pub struct Known {
    index: NumberMap,
    records: Table<Record>,
}

impl Default for Known {
    fn default() -> Known {
        Known { index: NumberMap::small(1 << 12), records: Table::shared("table of derivations", 1 << 24, 0) }
    }
}

impl Known {
    pub fn bytes(&self) -> usize {
        let record = |record: &Record| size_of::<Record>() + record.outputs.capacity() * size_of::<(Sym, Word)>();
        self.index.bytes() + self.records.all().iter().map(record).sum::<usize>()
    }

    pub(super) fn words(&mut self, with_attributes: bool) -> impl Iterator<Item = &mut Word> {
        let records = self.records.all_mut().iter_mut();
        records.flat_map(move |record| {
            let attrs = with_attributes.then_some(&mut record.attrs);
            record.outputs.iter_mut().map(|output| &mut output.1).chain(attrs)
        })
    }

    pub(super) fn move_attributes(&mut self, renew: impl Fn(Word) -> Option<Word>) {
        for record in self.records.all_mut().iter_mut().filter(|record| record.attrs != NONE) {
            record.attrs = renew(record.attrs).unwrap_or(NONE);
        }
    }

    /// Takes all strings that are not old out of the records, and forgets the attributes of these derivations.
    fn take_strings(&mut self, is_old: impl Fn(Word) -> bool) -> Vec<OutputPlace> {
        let mut places = Vec::new();
        for (number, record) in self.records.all_mut().iter_mut().enumerate() {
            let new = record.outputs.iter().enumerate().filter(|(_, output)| !is_old(output.1));
            places.extend(new.map(|(output, &(_, string))| OutputPlace { record: number, output, string }));
            if !is_old(record.attrs) || places.last().is_some_and(|place| place.record == number) {
                record.attrs = NONE;
            }
        }
        places
    }

    pub fn get(&self, drv: Sym) -> Option<&Record> {
        Some(&self.records[self.index.get(drv as u64)? as usize])
    }

    pub fn insert(&mut self, drv: Sym, record: Record) {
        match self.index.get(drv as u64) {
            // The evaluator has forgotten them.
            Some(number) if !par::is_on() && self.records[number as usize].attrs == NONE => {
                self.records.all_mut()[number as usize].attrs = record.attrs;
            }
            Some(_) => {}
            None => {
                let number = self.records.push(record);
                self.index.insert(drv as u64, number);
            }
        }
    }
}

/// Where a string of a derivation belongs.
struct OutputPlace {
    record: usize,
    output: usize,
    string: Word,
}

/// The strings of outputs without their objects.
pub(crate) struct OutputTexts(Vec<(OutputPlace, Vec<u8>, CtxId)>);

pub struct Input {
    pub drv: Sym,
    /// In the order of their texts.
    pub outputs: Vec<Sym>,
}

/// All lists are in the order of the texts.
#[derive(Default)]
pub struct Inputs {
    pub drvs: Vec<Input>,
    pub sources: Vec<Sym>,
    /// Both of them.
    pub references: Vec<Sym>,
    /// The hash for each derivation, and the outputs. It is not complete if `deferred`.
    pub masked: Vec<([u8; 32], Vec<Sym>)>,
    pub deferred: bool,
    /// See `Vm::gives_features_to_host`.
    pub is_for_host: bool,
    /// The context without `tag::WHOLE`.
    pub context: CtxId,
}

impl Vm {
    /// Forgets all words that are not old, before their objects go away. `keep_output_texts` makes the strings again: a string can
    /// have the context of a derivation that nobody makes again.
    pub(crate) fn forget_derivations(&mut self, is_old: impl Fn(Word) -> bool) -> OutputTexts {
        self.drvs.forget_results(&is_old);
        let places = self.drvs.known.take_strings(&is_old);
        let with_text = |place: OutputPlace| {
            let (text, context) = self.heap.str(&self.syms, place.string).expect("a string");
            let text = text.to_vec();
            (place, text, context)
        };
        OutputTexts(places.into_iter().map(with_text).collect())
    }

    pub(crate) fn keep_output_texts(&mut self, OutputTexts(texts): OutputTexts) {
        for (OutputPlace { record, output, .. }, text, context) in texts {
            let string = self.heap.string(&text, context);
            self.drvs.known.records.all_mut()[record].outputs[output].1 = string;
        }
    }

    /// A number that orders most store paths as their texts do.
    fn order_of(&self, path: Sym) -> u64 {
        let start = self.options.store_dir.len() + 1;
        let digits = self.syms.text(path).get(start..start + 8);
        digits.map_or(0, |digits| u64::from_be_bytes(digits.try_into().expect("8 bytes")))
    }

    fn sort_paths(&self, paths: &mut Vec<Sym>) {
        let mut keyed: Vec<(u64, Sym)> = paths.iter().map(|&path| (self.order_of(path), path)).collect();
        keyed.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| self.syms.text(a.1).cmp(self.syms.text(b.1))));
        keyed.dedup();
        paths.clear();
        paths.extend(keyed.iter().map(|entry| entry.1));
    }

    fn sort_names(&self, names: &mut Vec<Sym>) {
        if names.len() > 1 {
            names.sort_unstable_by(|&a, &b| self.syms.text(a).cmp(self.syms.text(b)));
            names.dedup();
        }
    }

    pub(super) fn inputs_of(&mut self, context: CtxId) -> Result<Inputs, Failed> {
        let context = self.without_whole(context)?;
        let mut inputs = Inputs { context, ..Inputs::default() };
        let elems = self.ctxs.elems(context).to_vec();
        for elems in elems.chunk_by(|a, b| a.item == b.item) {
            let item = elems[0].item;
            inputs.references.push(item);
            if elems.iter().any(|elem| elem.tag == tag::PATH) {
                inputs.sources.push(item);
            }
            let outputs = elems.iter().filter(|elem| elem.tag & 3 == tag::OUTPUT).map(|elem| elem.tag >> 2);
            let mut outputs: Vec<Sym> = outputs.collect();
            if !outputs.is_empty() {
                self.sort_names(&mut outputs);
                self.mask(item, &outputs, &mut inputs)?;
                inputs.drvs.push(Input { drv: item, outputs });
            }
        }
        self.sort_paths(&mut inputs.references);
        self.sort_paths(&mut inputs.sources);
        inputs.drvs.sort_by_cached_key(|input| (self.order_of(input.drv), self.syms.text(input.drv)));
        self.merge_equal_hashes(&mut inputs.masked);
        Ok(inputs)
    }

    /// Whether the host makes each derivation that uses an experimental feature, and each one that depends on such a one or
    /// on one that this evaluator did not make. The host reads the inputs in the store, so without a store it cannot do that.
    pub(super) fn gives_features_to_host(&self) -> bool {
        native::host::is_there() && !self.options.read_only
    }

    fn is_plain(&self, drv: Sym) -> bool {
        self.drvs.known.get(drv).is_some_and(|record| record.made != Made::Before && record.modulo != Modulo::Deferred)
    }

    fn mask(&mut self, drv: Sym, outputs: &[Sym], inputs: &mut Inputs) -> Result<(), Failed> {
        if self.gives_features_to_host() && !self.is_plain(drv) {
            inputs.is_for_host = true;
            return Ok(());
        }
        match self.record_of(drv)?.modulo {
            Modulo::Deferred => inputs.deferred = true,
            Modulo::Whole(hash) => inputs.masked.push((hash, outputs.to_vec())),
            Modulo::Fixed(hash) => {
                let out = self.syms.intern(b"out");
                if let Some(&other) = outputs.iter().find(|&&output| output != out) {
                    let msg = Msg::new("no hash for output '").bytes(self.syms.text(other));
                    let msg = msg.text("' of derivation '").bytes(self.syms.text(drv)).text("'");
                    return Err(self.failed(Class::Plain, msg));
                }
                inputs.masked.push((hash, vec![out]));
            }
        }
        Ok(())
    }

    fn merge_equal_hashes(&self, masked: &mut Vec<([u8; 32], Vec<Sym>)>) {
        masked.sort_unstable_by_key(|a| a.0);
        masked.dedup_by(|later, first| {
            let same = later.0 == first.0;
            if same {
                first.1.append(&mut later.1);
                self.sort_names(&mut first.1);
            }
            same
        });
    }

    /// The record of a derivation. One that this process did not make is read from the store.
    pub(super) fn record_of(&mut self, drv: Sym) -> Result<&Record, Failed> {
        if self.drvs.known.get(drv).is_none() {
            let record = self.read_record(drv)?;
            let _lock = self.drvs.lock();
            self.drvs.known.insert(drv, record);
        }
        Ok(self.drvs.known.get(drv).expect("it is there now"))
    }

    fn read_record(&mut self, drv: Sym) -> Result<Record, Failed> {
        let text = self.read_drv_file(drv)?;
        let Some(read) = Read::new(&text) else { return Err(self.fail_drv_text(drv)) };
        let mut elems = Vec::new();
        for path in &read.sources {
            elems.push(Elem { item: self.syms.intern(path), tag: tag::PATH });
        }
        for (path, outputs) in &read.drvs {
            let item = self.syms.intern(path);
            for output in outputs {
                elems.push(Elem { item, tag: tag::OUTPUT | self.syms.intern(output) << 2 });
            }
        }
        let context = self.ctxs.from_elems(elems);
        let modulo = self.recursive(|vm| vm.modulo_of(&text, &read, context))?;
        let mut outputs = Vec::with_capacity(read.outputs.len());
        for output in &read.outputs {
            let name = self.syms.intern(output.name);
            outputs.push((name, self.output_string(drv, name, output.path)));
        }
        Ok(Record { attrs: NONE, made: Made::Before, modulo, outputs, inputs: context })
    }

    fn modulo_of(&mut self, text: &[u8], read: &Read, context: CtxId) -> Result<Modulo, Failed> {
        if let [output] = &read.outputs[..]
            && !output.hash.is_empty()
            && output.hash != b"impure"
        {
            let seed = [b"fixed:out:", output.algo, b":", output.hash, b":", output.path].concat();
            return Ok(Modulo::Fixed(native::sha256::sha256(&seed)));
        }
        let inputs = self.inputs_of(context)?;
        if inputs.deferred || inputs.is_for_host || read.outputs.iter().any(|output| output.path.is_empty()) {
            return Ok(Modulo::Deferred);
        }
        let mut masked = text[..read.inputs.start].to_vec();
        self.write_masked_inputs(&inputs, &mut masked);
        masked.extend_from_slice(&text[read.inputs.end..]);
        Ok(Modulo::Whole(native::sha256::sha256(&masked)))
    }

    pub(crate) fn is_made(&self, drv: Sym) -> bool {
        self.drvs.known.get(drv).is_some()
    }

    /// The path of an output, or the placeholder for it.
    pub(crate) fn output_text(&mut self, drv: Sym, output: Sym) -> Result<Vec<u8>, Failed> {
        let found = self.record_of(drv)?.outputs.iter().find(|entry| entry.0 == output).map(|entry| entry.1);
        match found {
            Some(text) => Ok(self.text_of(text).to_vec()),
            None => {
                let msg = Msg::new("derivation '").bytes(self.syms.text(drv)).text("' does not have wanted outputs '");
                Err(self.failed(Class::Plain, msg.bytes(self.syms.text(output)).text("'")))
            }
        }
    }

    /// Replaces each whole derivation by all that it needs: the paths of its closure, and all outputs of the derivations
    /// there.
    fn without_whole(&mut self, context: CtxId) -> Result<CtxId, Failed> {
        if self.ctxs.elems(context).iter().all(|elem| elem.tag != tag::WHOLE) {
            return Ok(context);
        }
        let elems = self.sorted_context(context);
        let (whole, mut elems): (Vec<Elem>, Vec<Elem>) = elems.into_iter().partition(|elem| elem.tag == tag::WHOLE);
        for elem in &whole {
            if !self.is_valid(elem.item)? {
                let msg = Msg::new("path '").bytes(self.syms.text(elem.item)).text("' is not valid");
                return Err(self.failed(Class::Plain, msg));
            }
        }
        for item in self.closure(whole.iter().map(|elem| elem.item).collect())? {
            elems.push(Elem { item, tag: tag::PATH });
            if self.syms.text(item).ends_with(b".drv") {
                let outputs = self.record_of(item)?.outputs.iter();
                elems.extend(outputs.map(|&(output, _)| Elem { item, tag: tag::OUTPUT | output << 2 }));
            }
        }
        Ok(self.ctxs.from_elems(elems))
    }

    /// The paths, their references, the references of those, and so on.
    pub fn closure(&mut self, mut open: Vec<Sym>) -> Result<Vec<Sym>, Failed> {
        let mut seen: std::collections::HashSet<Sym> = open.iter().copied().collect();
        let mut all = Vec::new();
        while let Some(path) = open.pop() {
            self.go_on_ahead()?;
            all.push(path);
            for reference in self.references_of(path)? {
                if seen.insert(reference) {
                    open.push(reference);
                }
            }
        }
        Ok(all)
    }

    /// The store paths that a store path needs.
    pub fn references_of(&mut self, path: Sym) -> Result<Vec<Sym>, Failed> {
        let is_drv = self.syms.text(path).ends_with(b".drv") && !self.is_added(path);
        let context = if is_drv { self.record_of(path)?.inputs } else { self.references_of_file(path)? };
        let mut references: Vec<Sym> = self.ctxs.elems(context).iter().map(|elem| elem.item).collect();
        references.dedup();
        Ok(references)
    }
}
