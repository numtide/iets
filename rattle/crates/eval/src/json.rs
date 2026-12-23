//! JSON texts and Nix values.

use crate::error::{Class, Failed, Msg};
use crate::ops::Coerce;
use crate::vm::Vm;
use crate::word::*;

impl Vm {
    /// Adds a value or cell as JSON to `out`, and its context to `c`. With `copy`, a path goes to the store.
    pub fn json(&mut self, v: Word, copy: bool, out: &mut Vec<u8>, c: &mut CtxId) -> Result<(), Failed> {
        self.nested(|vm| vm.json_value(v, copy, out, c))
    }

    fn json_value(&mut self, cell: Word, copy: bool, out: &mut Vec<u8>, c: &mut CtxId) -> Result<(), Failed> {
        let v = self.forced(cell)?;
        if let Some((text, context)) = self.heap.str(&self.syms, v) {
            write_string(text, out);
            *c = self.ctxs.join(*c, context);
            return Ok(());
        }
        if self.is_set(v) {
            return self.json_set(v, copy, out, c);
        }
        if self.heap.is_list(v) {
            out.push(b'[');
            for i in 0..self.length(v) {
                if i > 0 {
                    out.push(b',');
                }
                self.json(self.heap.item(v, i), copy, out, c)?;
            }
            out.push(b']');
            return Ok(());
        }
        if self.heap.as_path(v).is_some() {
            let mut path = Vec::new();
            self.coerce(v, if copy { Coerce::COPY } else { Coerce::PLAIN }, &mut path, c)?;
            write_string(&path, out);
            return Ok(());
        }
        let text = match v {
            NULL => "null".to_string(),
            TRUE => "true".to_string(),
            FALSE => "false".to_string(),
            _ => match (self.heap.as_int(v), self.heap.as_float(v)) {
                (Some(i), _) => i.to_string(),
                (_, Some(f)) => float_text(f),
                _ => {
                    let msg = Msg::new("cannot convert ").bytes(&self.type_text(v)).text(" to JSON");
                    return Err(self.failed(Class::Type, msg));
                }
            },
        };
        out.extend_from_slice(text.as_bytes());
        Ok(())
    }

    fn json_set(&mut self, set: Word, copy: bool, out: &mut Vec<u8>, c: &mut CtxId) -> Result<(), Failed> {
        let (v, called) = self.peel(set)?;
        if called && !self.heap.is_string(v) && self.heap.as_path(v).is_none() {
            let msg = Msg::new("`__toString` should return a string, but got ").bytes(&self.describe(v));
            return Err(self.failed(Class::Type, msg));
        }
        if !self.is_set(v) {
            // Nix keeps the raw path if it comes from `__toString`.
            return self.json(v, copy && !called, out, c);
        }
        let shape = self.shape_of(v);
        out.push(b'{');
        for k in 0..self.set_size(v) {
            if k > 0 {
                out.push(b',');
            }
            let (name, cell) = self.nth_by_name(v, shape, k);
            write_string(self.syms.text(name), out);
            out.push(b':');
            self.json(cell, copy, out, c)?;
        }
        out.push(b'}');
        Ok(())
    }

    /// `builtins.fromJSON`
    ///
    /// STAND-IN (team E): it accepts some texts that are not JSON, and its error has no details.
    pub fn from_json(&mut self, text: &[u8]) -> Word {
        let mut reader = Reader { text, at: 0 };
        let value = reader.value(self);
        match value {
            Some(value) if reader.at == text.len() => value,
            _ => self.fail(Class::Eval, format!("cannot parse JSON at byte {}", reader.at)),
        }
    }
}

/// A JSON string. It copies the runs between special characters.
pub fn write_string(text: &[u8], out: &mut Vec<u8>) {
    out.push(b'"');
    let mut start = 0;
    for (i, &c) in text.iter().enumerate() {
        if c >= b' ' && c != b'"' && c != b'\\' {
            continue;
        }
        out.extend_from_slice(&text[start..i]);
        start = i + 1;
        match c {
            b'"' | b'\\' => out.extend_from_slice(&[b'\\', c]),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'\t' => out.extend_from_slice(b"\\t"),
            8 => out.extend_from_slice(b"\\b"),
            12 => out.extend_from_slice(b"\\f"),
            _ => out.extend_from_slice(format!("\\u{c:04x}").as_bytes()),
        }
    }
    out.extend_from_slice(&text[start..]);
    out.push(b'"');
}

/// The shortest text that gives the same number, in the form of the JSON library of Nix.
pub fn float_text(f: f64) -> String {
    if !f.is_finite() {
        return "null".to_string();
    }
    if f == 0.0 {
        return if f.is_sign_negative() { "-0.0" } else { "0.0" }.to_string();
    }
    let digits = format!("{f:e}");
    let (mantissa, exponent) = digits.split_once('e').expect("an exponent");
    let exponent: i32 = exponent.parse().expect("a number");
    if (-4..15).contains(&exponent) {
        let text = format!("{f}");
        return if text.contains('.') { text } else { text + ".0" };
    }
    let sign = if exponent < 0 { '-' } else { '+' };
    format!("{mantissa}e{sign}{:02}", exponent.abs())
}

struct Reader<'t> {
    text: &'t [u8],
    at: usize,
}

impl Reader<'_> {
    fn peek(&self) -> Option<u8> {
        self.text.get(self.at).copied()
    }

    fn skip_space(&mut self) {
        while self.peek().is_some_and(|c| c.is_ascii_whitespace()) {
            self.at += 1;
        }
    }

    fn take(&mut self, word: &[u8]) -> Option<()> {
        let found = self.text[self.at..].starts_with(word);
        self.at += if found { word.len() } else { 0 };
        found.then_some(())
    }

    /// A value and the space around it.
    fn value(&mut self, vm: &mut Vm) -> Option<Word> {
        self.skip_space();
        let value = match self.peek()? {
            b'{' => self.object(vm)?,
            b'[' => self.array(vm)?,
            b'"' => {
                let text = self.string()?;
                vm.heap.string(&text, 0)
            }
            b't' => self.take(b"true").map(|()| TRUE)?,
            b'f' => self.take(b"false").map(|()| FALSE)?,
            b'n' => self.take(b"null").map(|()| NULL)?,
            _ => self.number(vm)?,
        };
        self.skip_space();
        Some(value)
    }

    fn number(&mut self, vm: &mut Vm) -> Option<Word> {
        let start = self.at;
        while self.peek().is_some_and(|c| matches!(c, b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E')) {
            self.at += 1;
        }
        let text = std::str::from_utf8(&self.text[start..self.at]).ok()?;
        match text.parse::<i64>() {
            Ok(i) => Some(vm.heap.int(i)),
            Err(_) => Some(vm.heap.float(text.parse().ok()?)),
        }
    }

    fn array(&mut self, vm: &mut Vm) -> Option<Word> {
        self.at += 1;
        let mut items = Vec::new();
        self.skip_space();
        while self.take(b"]").is_none() {
            if !items.is_empty() {
                self.take(b",")?;
            }
            items.push(self.value(vm)?);
        }
        Some(vm.heap.list(&items))
    }

    fn object(&mut self, vm: &mut Vm) -> Option<Word> {
        self.at += 1;
        let mut entries: Vec<(Sym, Word)> = Vec::new();
        self.skip_space();
        while self.take(b"}").is_none() {
            if !entries.is_empty() {
                self.take(b",")?;
                self.skip_space();
            }
            let name = self.string()?;
            self.skip_space();
            self.take(b":")?;
            let value = self.value(vm)?;
            entries.push((vm.syms.intern(&name), value));
        }
        // The last one of a name counts.
        entries.reverse();
        entries.sort_by_key(|entry| entry.0);
        entries.dedup_by_key(|entry| entry.0);
        Some(vm.set_from(&entries, 0))
    }

    fn string(&mut self) -> Option<Vec<u8>> {
        self.take(b"\"")?;
        let mut out = Vec::new();
        loop {
            let c = self.peek()?;
            self.at += 1;
            match c {
                b'"' => return Some(out),
                b'\\' => self.escape(&mut out)?,
                _ => out.push(c),
            }
        }
    }

    fn escape(&mut self, out: &mut Vec<u8>) -> Option<()> {
        let c = self.peek()?;
        self.at += 1;
        out.push(match c {
            b'n' => b'\n',
            b't' => b'\t',
            b'r' => b'\r',
            b'b' => 8,
            b'f' => 12,
            b'"' | b'\\' | b'/' => c,
            b'u' => {
                let mut code = self.hex()?;
                if (0xD800..0xDC00).contains(&code) {
                    self.take(b"\\u")?;
                    code = 0x10000 + ((code - 0xD800) << 10) + self.hex()?.checked_sub(0xDC00)?;
                }
                out.extend_from_slice(char::from_u32(code)?.encode_utf8(&mut [0; 4]).as_bytes());
                return Some(());
            }
            _ => return None,
        });
        Some(())
    }

    fn hex(&mut self) -> Option<u32> {
        let digits = self.text.get(self.at..self.at + 4)?;
        self.at += 4;
        u32::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::eval;

    #[test]
    fn floats() {
        let cases = [
            (1.0, "1.0"),
            (0.1, "0.1"),
            (1e14, "100000000000000.0"),
            (1e15, "1e+15"),
            (1.5e-7, "1.5e-07"),
            (0.00001, "1e-05"),
            (0.0001, "0.0001"),
            (f64::NAN, "null"),
        ];
        for (f, expected) in cases {
            assert_eq!(float_text(f), expected);
        }
    }

    #[test]
    fn there_and_back() {
        for (expression, expected) in [
            (
                "builtins.toJSON { b = [ 1 null \"\\n\" ]; a = { outPath = \"x\"; }; }",
                r#""{\"a\":\"x\",\"b\":[1,null,\"\\n\"]}""#,
            ),
            (
                "builtins.fromJSON \"{\\\"a\\\": [1, 2.5, \\\"\\\\u00e9\\\"], \\\"b\\\": {}}\"",
                "{ a = [ 1 2.5 \"é\" ]; b = { }; }",
            ),
            ("builtins.fromJSON \"[1,,2]\"", "error: cannot parse JSON at byte 3"),
            ("builtins.toJSON (x: x)", "error: cannot convert a function to JSON"),
        ] {
            assert_eq!(eval(expression), expected);
        }
    }
}
