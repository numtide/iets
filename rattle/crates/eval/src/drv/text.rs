//! The text of a derivation, and the paths that follow from it. The sources are derivation/aterm.cc and
//! derivation/masked.cc in N/../libstore.

use native::sha256::{sha256, sha256_pair};

use super::known::{Inputs, Modulo, Record};
use super::{Draft, Outputs};
use crate::error::Failed;
use crate::hash::{Digest, write_base16};
use crate::spath;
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

const fn is_special(c: u8) -> bool {
    matches!(c, b'"' | b'\\' | b'\n' | b'\r' | b'\t')
}

/// Escapes the text from `start` to the end, where it is.
pub fn escape_from(text: &mut Vec<u8>, start: usize) {
    let count = text[start..].iter().fold(0, |count, &c| count + is_special(c) as usize);
    if count == 0 {
        return;
    }
    let mut from = text.len();
    text.resize(from + count, 0);
    let mut to = text.len();
    while to > from {
        from -= 1;
        to -= 1;
        let c = text[from];
        text[to] = match c {
            b'\n' => b'n',
            b'\r' => b'r',
            b'\t' => b't',
            c => c,
        };
        if is_special(c) {
            to -= 1;
            text[to] = b'\\';
        }
    }
}

pub fn write_escaped(text: &[u8], out: &mut Vec<u8>) {
    let start = out.len();
    out.extend_from_slice(text);
    escape_from(out, start);
}

/// Writes `["a","b"]`. The texts have no special characters.
fn write_list<'t>(texts: impl Iterator<Item = &'t [u8]>, out: &mut Vec<u8>) {
    out.push(b'[');
    for (i, text) in texts.enumerate() {
        out.extend_from_slice(if i == 0 { b"\"" } else { b",\"" });
        out.extend_from_slice(text);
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
        let [mut text, mut other] = std::mem::take(&mut self.drvs.texts);
        let made = self.write_with(draft, inputs, outputs, &mut text, &mut other);
        self.drvs.texts = [text, other];
        made
    }

    fn write_with(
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
        self.drvs.bytes += text.len() as u64;
        let drv = self.drv_path(&draft.name, inputs, digest)?;
        let mut outputs = Vec::with_capacity(count);
        for (i, &name) in draft.outputs.iter().enumerate() {
            outputs.push((name, self.output_string(drv, name, paths.get(i).map_or(b"", |path| path))));
        }
        let made = self.result_set(drv, &outputs);
        self.drvs.known.insert(drv, Record { modulo, outputs, inputs: inputs.context });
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
            kind.extend_from_slice(self.syms.text(path));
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
        text.extend_from_slice(b"Derive([");
        for (i, (&name, output)) in draft.outputs.iter().zip(outputs).enumerate() {
            text.extend_from_slice(if i == 0 { b"(\"" } else { b",(\"" });
            for part in [self.syms.text(name), output.path, output.algo.as_bytes(), output.hash.as_bytes()] {
                text.extend_from_slice(part);
                text.extend_from_slice(b"\",\"");
            }
            text.truncate(text.len() - 2);
            text.push(b')');
        }
        text.extend_from_slice(b"],[");
        if masked {
            self.write_masked_inputs(inputs, text);
        } else {
            self.write_inputs(inputs, text);
        }
        text.extend_from_slice(b"],");
        write_list(inputs.sources.iter().map(|&path| self.syms.text(path)), text);
        text.extend_from_slice(b",\"");
        text.extend_from_slice(&draft.system);
        text.extend_from_slice(b"\",\"");
        text.extend_from_slice(&draft.builder);
        text.extend_from_slice(b"\",[");
        text.extend_from_slice(&draft.args);
        text.extend_from_slice(b"],");
        let start = text.len();
        self.write_variables(draft, outputs, text);
        // Each variable starts with a comma, and the list starts in place of the first one.
        match text.get_mut(start) {
            Some(comma) => *comma = b'[',
            None => text.push(b'['),
        }
        text.extend_from_slice(b"])");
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
            text.extend_from_slice(&draft.env[done..start_of(first)]);
            done = start_of(first);
            if draft.entries.get(first).is_some_and(|entry| entry.0 == name) {
                first += 1;
                done = start_of(first);
            }
            text.extend_from_slice(b",(\"");
            write_escaped(name_text, text);
            text.extend_from_slice(b"\",\"");
            text.extend_from_slice(output.variable);
            text.extend_from_slice(b"\")");
        }
        text.extend_from_slice(&draft.env[done..]);
    }

    fn write_inputs(&self, inputs: &Inputs, text: &mut Vec<u8>) {
        for (i, input) in inputs.drvs.iter().enumerate() {
            text.extend_from_slice(if i == 0 { b"(\"" } else { b",(\"" });
            text.extend_from_slice(self.syms.text(input.drv));
            text.extend_from_slice(b"\",");
            write_list(input.outputs.iter().map(|&name| self.syms.text(name)), text);
            text.push(b')');
        }
    }

    pub(super) fn write_masked_inputs(&self, inputs: &Inputs, text: &mut Vec<u8>) {
        for (i, (hash, outputs)) in inputs.masked.iter().enumerate() {
            text.extend_from_slice(if i == 0 { b"(\"" } else { b",(\"" });
            write_base16(hash, text);
            text.extend_from_slice(b"\",");
            write_list(outputs.iter().map(|&name| self.syms.text(name)), text);
            text.push(b')');
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_in_place() {
        for (text, expected) in [("", ""), ("abc", "abc"), ("a\"b\\\n", "a\\\"b\\\\\\n"), ("\r\t", "\\r\\t")] {
            let mut out = b"\"keep\"".to_vec();
            write_escaped(text.as_bytes(), &mut out);
            assert_eq!(out, ["\"keep\"", expected].concat().as_bytes());
        }
    }
}
