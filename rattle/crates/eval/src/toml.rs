//! `builtins.fromTOML`
//!
//! STAND-IN (team E): it reads the files of Nixpkgs. It has no dates, no checks for double names, and one error text.

use crate::error::Class;
use crate::vm::Vm;
use crate::word::*;

type Table = Vec<(Vec<u8>, Item)>;

enum Item {
    Value(Word),
    Table(Table),
    Array(Vec<Item>),
}

impl Vm {
    pub fn from_toml(&mut self, text: &[u8]) -> Word {
        let mut reader = Reader { text, at: 0 };
        match reader.document(self) {
            Some(table) => self.toml_value(Item::Table(table)),
            None => self.fail(Class::Eval, format!("cannot parse TOML at byte {}", reader.at)),
        }
    }

    fn toml_value(&mut self, item: Item) -> Word {
        match item {
            Item::Value(value) => value,
            Item::Array(items) => {
                let items: Vec<Word> = items.into_iter().map(|item| self.toml_value(item)).collect();
                self.heap.list(&items)
            }
            Item::Table(table) => {
                let mut entries: Vec<(Sym, Word)> =
                    table.into_iter().map(|(name, item)| (self.syms.intern(&name), self.toml_value(item))).collect();
                entries.sort_by_key(|entry| entry.0);
                self.set_from(&entries, 0)
            }
        }
    }
}

/// The table at a path of names. It makes tables that do not exist, and goes into the last table of an array.
fn table_at<'t>(mut table: &'t mut Table, path: &[Vec<u8>]) -> Option<&'t mut Table> {
    for name in path {
        let item = item_at(table, name, || Item::Table(Vec::new()));
        table = match item {
            Item::Table(table) => table,
            Item::Array(items) => match items.last_mut()? {
                Item::Table(table) => table,
                _ => return None,
            },
            Item::Value(_) => return None,
        };
    }
    Some(table)
}

fn item_at<'t>(table: &'t mut Table, name: &[u8], new: impl FnOnce() -> Item) -> &'t mut Item {
    let at = match table.iter().position(|entry| entry.0 == name) {
        Some(at) => at,
        None => {
            table.push((name.to_vec(), new()));
            table.len() - 1
        }
    };
    &mut table[at].1
}

struct Reader<'t> {
    text: &'t [u8],
    at: usize,
}

impl Reader<'_> {
    /// 0 at the end.
    fn peek(&self) -> u8 {
        self.text.get(self.at).copied().unwrap_or(0)
    }

    fn take(&mut self, word: &[u8]) -> Option<()> {
        let found = self.text[self.at..].starts_with(word);
        self.at += if found { word.len() } else { 0 };
        found.then_some(())
    }

    /// Skips spaces and a comment. With `lines`, also ends of lines.
    fn skip_space(&mut self, lines: bool) {
        loop {
            match self.peek() {
                b' ' | b'\t' => self.at += 1,
                b'\n' | b'\r' if lines => self.at += 1,
                b'#' => {
                    while !matches!(self.peek(), b'\n' | 0) {
                        self.at += 1;
                    }
                }
                _ => return,
            }
        }
    }

    fn document(&mut self, vm: &mut Vm) -> Option<Table> {
        let mut root = Vec::new();
        let mut current = Vec::new();
        loop {
            self.skip_space(true);
            if self.at >= self.text.len() {
                return Some(root);
            }
            if self.take(b"[[").is_some() {
                current = self.path()?;
                self.take(b"]]")?;
                let (last, outer) = current.split_last()?;
                match item_at(table_at(&mut root, outer)?, last, || Item::Array(Vec::new())) {
                    Item::Array(items) => items.push(Item::Table(Vec::new())),
                    _ => return None,
                }
            } else if self.take(b"[").is_some() {
                current = self.path()?;
                self.take(b"]")?;
                table_at(&mut root, &current)?;
            } else {
                self.entry(table_at(&mut root, &current)?, vm)?;
            }
        }
    }

    /// `name = value`
    fn entry(&mut self, table: &mut Table, vm: &mut Vm) -> Option<()> {
        let path = self.path()?;
        self.take(b"=")?;
        self.skip_space(false);
        let value = self.value(vm)?;
        let (last, outer) = path.split_last()?;
        table_at(table, outer)?.push((last.clone(), value));
        Some(())
    }

    /// `a.b."c"`
    fn path(&mut self) -> Option<Vec<Vec<u8>>> {
        let mut path = Vec::new();
        loop {
            self.skip_space(false);
            path.push(if matches!(self.peek(), b'"' | b'\'') { self.string()? } else { self.bare_name()? });
            self.skip_space(false);
            if self.take(b".").is_none() {
                return Some(path);
            }
        }
    }

    fn bare_name(&mut self) -> Option<Vec<u8>> {
        let start = self.at;
        while self.peek().is_ascii_alphanumeric() || matches!(self.peek(), b'_' | b'-') {
            self.at += 1;
        }
        (self.at > start).then(|| self.text[start..self.at].to_vec())
    }

    fn value(&mut self, vm: &mut Vm) -> Option<Item> {
        match self.peek() {
            b'"' | b'\'' => {
                let text = self.string()?;
                Some(Item::Value(vm.heap.string(&text, 0)))
            }
            b'[' => {
                self.at += 1;
                let mut items = Vec::new();
                while !self.ends_group(b']') {
                    items.push(self.value(vm)?);
                }
                Some(Item::Array(items))
            }
            b'{' => {
                self.at += 1;
                let mut table = Vec::new();
                while !self.ends_group(b'}') {
                    self.entry(&mut table, vm)?;
                }
                Some(Item::Table(table))
            }
            _ => self.simple(vm),
        }
    }

    /// Goes to the next item, or behind the closing bracket.
    fn ends_group(&mut self, close: u8) -> bool {
        self.skip_space(true);
        if self.take(b",").is_some() {
            self.skip_space(true);
        }
        self.take(&[close]).is_some()
    }

    /// A Boolean or a number.
    fn simple(&mut self, vm: &mut Vm) -> Option<Item> {
        let start = self.at;
        while !matches!(self.peek(), b',' | b']' | b'}' | b'\n' | b'\r' | b'#' | b' ' | 0) {
            self.at += 1;
        }
        let text = std::str::from_utf8(&self.text[start..self.at]).ok()?.replace('_', "");
        Some(Item::Value(match &*text {
            "true" => TRUE,
            "false" => FALSE,
            _ => match text.parse::<i64>() {
                Ok(i) => vm.heap.int(i),
                Err(_) => vm.heap.float(text.parse().ok()?),
            },
        }))
    }

    fn string(&mut self) -> Option<Vec<u8>> {
        let quote = self.peek();
        let long = [quote; 3];
        let end = if self.take(&long).is_some() { &long[..] } else { &long[..1] };
        if end.len() == 1 {
            self.at += 1;
        } else {
            self.take(b"\n");
        }
        let mut out = Vec::new();
        while self.take(end).is_none() {
            let c = self.text.get(self.at).copied()?;
            self.at += 1;
            if c == b'\\' && quote == b'"' { self.escape(&mut out)? } else { out.push(c) }
        }
        Some(out)
    }

    fn escape(&mut self, out: &mut Vec<u8>) -> Option<()> {
        let c = self.peek();
        self.at += 1;
        out.push(match c {
            b'n' => b'\n',
            b't' => b'\t',
            b'r' => b'\r',
            b'b' => 8,
            b'f' => 12,
            b'"' | b'\\' => c,
            b'\n' => {
                while self.peek().is_ascii_whitespace() {
                    self.at += 1;
                }
                return Some(());
            }
            b'u' | b'U' => {
                let digits = self.text.get(self.at..self.at + if c == b'u' { 4 } else { 8 })?;
                self.at += digits.len();
                let code = u32::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()?;
                out.extend_from_slice(char::from_u32(code)?.encode_utf8(&mut [0; 4]).as_bytes());
                return Some(());
            }
            _ => return None,
        });
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use crate::testing::eval;

    #[test]
    fn tables_and_values() {
        let text = r#"builtins.fromTOML ''
            a.b = 1_000 # comment
            c = [ "x\n", 'y\n', ]
            [t]
            f = 1.5
            i = { k = true }
            [[l]]
            n = 1
            [[l]]
            [l.m]
            n = 2
        ''"#;
        let expected = "{ a = { b = 1000; }; c = [ \"x\\n\" \"y\\\\n\" ]; l = [ { n = 1; } { m = { n = 2; }; } ]; \
                        t = { f = 1.5; i = { k = true; }; }; }";
        assert_eq!(eval(text), expected);
        assert_eq!(eval("builtins.fromTOML \"a 1\""), "error: cannot parse TOML at byte 2");
    }
}
