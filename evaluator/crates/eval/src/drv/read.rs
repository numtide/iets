//! Reads the parts of the text of a derivation that say what it needs and makes.

use std::ops::Range;

use crate::error::{Failed, Msg};
use crate::vm::Vm;
use crate::word::Sym;

pub struct ReadOutput<'t> {
    pub name: &'t [u8],
    pub path: &'t [u8],
    pub algo: &'t [u8],
    pub hash: &'t [u8],
}

pub struct Read<'t> {
    pub outputs: Vec<ReadOutput<'t>>,
    pub drvs: Vec<(&'t [u8], Vec<&'t [u8]>)>,
    pub sources: Vec<&'t [u8]>,
    /// The variable `name`, or an empty text.
    pub name: Vec<u8>,
    /// Where the list of `drvs` is in the text, without its brackets.
    pub inputs: Range<usize>,
}

struct Reader<'t> {
    text: &'t [u8],
    at: usize,
}

impl<'t> Reader<'t> {
    fn expect(&mut self, part: &[u8]) -> Option<()> {
        self.text.get(self.at..)?.starts_with(part).then(|| self.at += part.len())
    }

    /// A string as it is in the text, with its escapes.
    fn string(&mut self) -> Option<&'t [u8]> {
        self.expect(b"\"")?;
        let start = self.at;
        loop {
            match *self.text.get(self.at)? {
                b'"' => break,
                b'\\' => self.at += 2,
                _ => self.at += 1,
            }
        }
        self.at += 1;
        Some(&self.text[start..self.at - 1])
    }

    fn list<T>(&mut self, mut item: impl FnMut(&mut Self) -> Option<T>) -> Option<Vec<T>> {
        self.expect(b"[")?;
        let mut items = Vec::new();
        while self.expect(b"]").is_none() {
            if !items.is_empty() {
                self.expect(b",")?;
            }
            items.push(item(self)?);
        }
        Some(items)
    }

    fn output(&mut self) -> Option<ReadOutput<'t>> {
        self.expect(b"(")?;
        let name = self.string()?;
        let [path, algo, hash] = [(); 3].map(|()| self.expect(b",").and_then(|()| self.string()));
        self.expect(b")")?;
        Some(ReadOutput { name, path: path?, algo: algo?, hash: hash? })
    }

    fn drv(&mut self) -> Option<(&'t [u8], Vec<&'t [u8]>)> {
        self.expect(b"(")?;
        let path = self.string()?;
        self.expect(b",")?;
        let outputs = self.list(Self::string)?;
        self.expect(b")")?;
        Some((path, outputs))
    }

    fn variable(&mut self) -> Option<(&'t [u8], &'t [u8])> {
        self.expect(b"(")?;
        let name = self.string()?;
        self.expect(b",")?;
        let text = self.string()?;
        self.expect(b")")?;
        Some((name, text))
    }
}

fn without_escapes(text: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    let mut bytes = text.iter();
    while let Some(&c) = bytes.next() {
        out.push(match c {
            b'\\' => match bytes.next() {
                Some(b'n') => b'\n',
                Some(b'r') => b'\r',
                Some(b't') => b'\t',
                Some(&c) => c,
                None => c,
            },
            c => c,
        });
    }
    out
}

impl<'t> Read<'t> {
    /// It is `None` for another format, such as the one for dynamic derivations.
    pub fn new(text: &'t [u8]) -> Option<Read<'t>> {
        let mut reader = Reader { text, at: 0 };
        reader.expect(b"Derive(")?;
        let outputs = reader.list(Reader::output)?;
        reader.expect(b",")?;
        let start = reader.at + 1;
        let drvs = reader.list(Reader::drv)?;
        let inputs = start..reader.at - 1;
        reader.expect(b",")?;
        let sources = reader.list(Reader::string)?;
        for _ in 0..2 {
            reader.expect(b",")?;
            reader.string()?;
        }
        reader.expect(b",")?;
        reader.list(Reader::string)?;
        reader.expect(b",")?;
        let variables = reader.list(Reader::variable)?;
        reader.expect(b")")?;
        let name = variables.iter().find(|variable| variable.0 == b"name");
        let name = name.map(|variable| without_escapes(variable.1)).unwrap_or_default();
        Some(Read { outputs, drvs, sources, name, inputs })
    }
}

impl Vm {
    pub(super) fn read_drv_file(&mut self, drv: Sym) -> Result<Vec<u8>, Failed> {
        if let Some(text) = self.derivation_text(drv)? {
            return Ok(text);
        }
        let path = self.syms.text(drv).to_vec();
        match crate::sys::read_file(&path) {
            Ok(text) => Ok(text),
            Err(_) if native::host::is_there() => Err(self.leave_to_host("a derivation that only the host knows")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(self.fail_not_valid(&path)),
            Err(error) => Err(self.fail_io("opening", &path, error)),
        }
    }

    #[cold]
    pub(super) fn fail_drv_text(&mut self, drv: Sym) -> Failed {
        let msg = Msg::new("not supported yet: the format of '").bytes(self.syms.text(drv)).text("'");
        self.fail_unsupported(msg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Random;

    #[test]
    fn reads_all_parts() {
        let text = br#"Derive([("dev","/d","",""),("out","/o","r:sha256","00")],[("/a.drv",["dev","out"]),("/b.drv",["out"])],["/s"],"x","/bin/sh",["-e","a\"]"],[("name","n\n"),("x","")])"#;
        let read = Read::new(text).unwrap();
        assert_eq!(read.outputs[1].algo, b"r:sha256");
        assert_eq!(read.drvs, [(&b"/a.drv"[..], vec![&b"dev"[..], b"out"]), (b"/b.drv", vec![b"out"])]);
        assert_eq!((&read.sources[..], &read.name[..]), (&[&b"/s"[..]][..], &b"n\n"[..]));
        assert!(
            text[read.inputs.clone()].starts_with(b"(\"/a.drv\"") && text[read.inputs.end..].starts_with(b"],[\"/s")
        );
        assert!(Read::new(b"Derive([").is_none());
        assert!(Read::new(b"DrvWithVersion(\"xp-dyn-drv\",[])").is_none());
    }

    #[test]
    fn a_damaged_text_never_ends_the_program() {
        let good = br#"Derive([("dev","/a","",""),("out","/b","r:sha256","00")],[("/c.drv",["dev","out"])],["/d"],"x","/bin/sh",["-c","\"b\" \\"],[("name","a\"b\n"),("x","")])"#;
        assert_eq!(Read::new(good).unwrap().name, b"a\"b\n");
        let mut random = Random::new(1);
        for _ in 0..if cfg!(miri) { 200 } else { 100_000 } {
            let mut text = good.to_vec();
            for _ in 0..=random.below(3) {
                let at = random.below(text.len() as u32) as usize;
                match random.below(3) {
                    0 => text.truncate(at + 1),
                    1 => text[at] = b"\\\"(),[]D\0"[random.below(9) as usize],
                    _ => text.insert(at, b'\\'),
                }
            }
            if let Some(read) = Read::new(&text) {
                assert!(text.get(read.inputs).is_some());
            }
        }
    }
}
