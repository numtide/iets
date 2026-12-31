//! The text of a derivation, and the paths that follow from it. The sources are derivation/aterm.cc and
//! derivation/masked.cc in N/../libstore.

use native::host::{Masked, Source};
use native::sha256::{sha256, sha256_pair};

use super::known::{Inputs, Made, Modulo, Record};
use super::{Draft, Outputs};
use crate::error::Failed;
use crate::escape::write_escaped;
use crate::hash::{Digest, write_base16};
use crate::lanes_text::append;
use crate::spath;
use crate::sym;
use crate::table::clear_buffer;
use crate::vm::Vm;
use crate::word::*;

/// What the text says about one output.
#[derive(Clone, Copy, Default)]
struct Output<'t> {
    path: &'t [u8],
    algo: &'t str,
    hash: &'t str,
    /// The text of its variable.
    variable: &'t [u8],
}

/// Writes `["a","b"]`. The texts have no special characters.
fn write_list<'t>(texts: impl Iterator<Item = &'t [u8]>, out: &mut Vec<u8>) {
    out.push(b'[');
    for (i, text) in texts.enumerate() {
        append(if i == 0 { b"\"" } else { b",\"" }, out);
        append(text, out);
        out.push(b'"');
    }
    out.push(b']');
}

impl Vm {
    pub(super) fn write_derivation(
        &mut self,
        draft: &Draft,
        inputs: &Inputs,
        outputs: Outputs,
    ) -> Result<Word, Failed> {
        let [mut text, mut other] = std::mem::take(&mut self.drafts.texts);
        let made = self.write_with(draft, inputs, outputs, &mut text, &mut other);
        clear_buffer(&mut text);
        clear_buffer(&mut other);
        self.drafts.texts = [text, other];
        made
    }

    pub(super) fn write_with(
        &mut self,
        draft: &Draft,
        inputs: &Inputs,
        outputs: Outputs,
        text: &mut Vec<u8>,
        other: &mut Vec<u8>,
    ) -> Result<Word, Failed> {
        let count = draft.outputs.len();
        let mut modulo = Modulo::Deferred;
        let mut paths = Vec::new();
        let digest = match outputs {
            Outputs::Fixed { path, algo, hash } => {
                let variable: &[u8] = &path;
                self.write_text(
                    draft,
                    inputs,
                    false,
                    &[Output { path: &path, algo: &algo, hash: &hash, variable }],
                    text,
                );
                let seed = [b"fixed:out:", algo.as_bytes(), b":", hash.as_bytes(), b":", &path].concat();
                modulo = Modulo::Fixed(sha256(&seed));
                paths.push(path);
                sha256(text)
            }
            Outputs::Floating { algo, hash } => {
                let variables: Vec<_> = draft.outputs.iter().map(|&o| spath::placeholder(self.syms.text(o))).collect();
                let output = |variable| Output { path: b"", algo: &algo, hash, variable };
                let outputs: Vec<_> = variables.iter().map(|variable| output(&variable[..])).collect();
                self.write_text(draft, inputs, false, &outputs, text);
                sha256(text)
            }
            Outputs::Deferred if inputs.deferred => {
                self.write_text(draft, inputs, false, &vec![Output::default(); count], text);
                sha256(text)
            }
            Outputs::Deferred => {
                self.write_text(draft, inputs, true, &vec![Output::default(); count], text);
                let masked = Digest::of_sha256(sha256(text));
                for &output in &draft.outputs {
                    paths.push(self.output_path(&draft.name, output, &masked)?);
                }
                let output = |path| Output { path, algo: "", hash: "", variable: path };
                let outputs: Vec<_> = paths.iter().map(|path| output(&path[..])).collect();
                self.write_text(draft, inputs, false, &outputs, text);
                self.write_text(draft, inputs, true, &outputs, other);
                let (digest, of_masked) = sha256_pair(text, other);
                modulo = Modulo::Whole(of_masked);
                digest
            }
        };
        let drv = self.drv_path(&draft.name, inputs, digest)?;
        let mut outputs = Vec::with_capacity(count);
        for (i, &name) in draft.outputs.iter().enumerate() {
            outputs.push((name, self.output_string(drv, name, paths.get(i).map_or(b"", |path| path))));
        }
        let made = self.result_set(drv, &outputs);
        self.check_written(draft, inputs, drv)?;
        if native::host::is_there() {
            let masked = match modulo {
                Modulo::Deferred => Masked::Unknown,
                Modulo::Whole(hash) => Masked::Derivation(hash),
                Modulo::Fixed(hash) => Masked::Output(hash),
            };
            self.give_to_host(drv, &inputs.references, Source::Derivation(text, masked))?;
        }
        let _lock = self.drvs.lock();
        self.drvs.bytes += text.len() as u64;
        let attrs = if native::host::is_there() { NONE } else { draft.attrs };
        let who = match draft.structured {
            _ if draft.outputs.contains(&sym::NAME) => Made::WithOtherName,
            true => Made::WithoutName,
            false => Made::Here,
        };
        self.drvs.known.insert(drv, Record { attrs, made: who, modulo, outputs, inputs: inputs.context });
        Ok(made)
    }

    fn output_path(&mut self, name: &[u8], output: Sym, masked: &Digest) -> Result<Vec<u8>, Failed> {
        let output = self.syms.text(output);
        let kind = [b"output:", output].concat();
        let path = spath::store_path_in(&self.options.store_dir, &kind, masked, &spath::output_name(name, output));
        path.map_err(|error| self.fail_name(error))
    }

    /// The path of the text itself.
    fn drv_path(&mut self, name: &[u8], inputs: &Inputs, digest: [u8; 32]) -> Result<Sym, Failed> {
        let mut kind = b"text".to_vec();
        kind.reserve(inputs.references.len() * 100);
        for &path in &inputs.references {
            kind.push(b':');
            append(self.syms.text(path), &mut kind);
        }
        let name = [name, b".drv"].concat();
        match spath::store_path_in(&self.options.store_dir, &kind, &Digest::of_sha256(digest), &name) {
            Ok(path) => Ok(self.syms.intern(&path)),
            Err(error) => Err(self.fail_name(error)),
        }
    }

    /// With `masked`, a hash stands for each input derivation.
    fn write_text(&self, draft: &Draft, inputs: &Inputs, masked: bool, outputs: &[Output], text: &mut Vec<u8>) {
        text.clear();
        append(b"Derive([", text);
        for (i, (&name, output)) in draft.outputs.iter().zip(outputs).enumerate() {
            append(if i == 0 { b"(\"" } else { b",(\"" }, text);
            for part in [self.syms.text(name), output.path, output.algo.as_bytes(), output.hash.as_bytes()] {
                append(part, text);
                append(b"\",\"", text);
            }
            text.truncate(text.len() - 2);
            text.push(b')');
        }
        append(b"],[", text);
        if masked {
            self.write_masked_inputs(inputs, text);
        } else {
            self.write_inputs(inputs, text);
        }
        append(b"],", text);
        write_list(inputs.sources.iter().map(|&path| self.syms.text(path)), text);
        append(b",\"", text);
        append(&draft.system, text);
        append(b"\",\"", text);
        append(&draft.builder, text);
        append(b"\",[", text);
        append(&draft.args, text);
        append(b"],", text);
        let start = text.len();
        self.write_variables(draft, outputs, text);
        // Each variable starts with a comma, and the list starts in place of the first one.
        match text.get_mut(start) {
            Some(comma) => *comma = b'[',
            None => text.push(b'['),
        }
        append(b"])", text);
    }

    /// The variables of the draft, and one for each output. That one replaces an attribute with its name.
    fn write_variables(&self, draft: &Draft, outputs: &[Output], text: &mut Vec<u8>) {
        let mut done = 0;
        let mut first = 0;
        let start_of = |entry: usize| if entry == 0 { 0 } else { draft.entries[entry - 1].1 as usize };
        for (&name, output) in draft.outputs.iter().zip(outputs) {
            if draft.submits_outputs {
                break;
            }
            let name_text = self.syms.text(name);
            first += draft.entries[first..].partition_point(|entry| self.syms.text(entry.0) < name_text);
            append(&draft.env[done..start_of(first)], text);
            done = start_of(first);
            if draft.entries.get(first).is_some_and(|entry| entry.0 == name) {
                first += 1;
                done = start_of(first);
            }
            append(b",(\"", text);
            write_escaped(name_text, text);
            append(b"\",\"", text);
            append(output.variable, text);
            append(b"\")", text);
        }
        append(&draft.env[done..], text);
    }

    fn write_inputs(&self, inputs: &Inputs, text: &mut Vec<u8>) {
        for (i, input) in inputs.drvs.iter().enumerate() {
            append(if i == 0 { b"(\"" } else { b",(\"" }, text);
            append(self.syms.text(input.drv), text);
            append(b"\",", text);
            write_list(input.outputs.iter().map(|&name| self.syms.text(name)), text);
            text.push(b')');
        }
    }

    pub(super) fn write_masked_inputs(&self, inputs: &Inputs, text: &mut Vec<u8>) {
        for (i, (hash, outputs)) in inputs.masked.iter().enumerate() {
            append(if i == 0 { b"(\"" } else { b",(\"" }, text);
            write_base16(hash, text);
            append(b"\",", text);
            write_list(outputs.iter().map(|&name| self.syms.text(name)), text);
            text.push(b')');
        }
    }
}
