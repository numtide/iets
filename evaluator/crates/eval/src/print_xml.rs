//! Values as XML: `--xml`. N/value-to-xml.cc and N/../libutil/xml-writer.cc.

use std::collections::HashSet;

use crate::ahead::Pace;
use crate::ctx::Union;
use crate::error::{self, Failed};
use crate::lex::{class, is_class};
use crate::pos::Pos;
use crate::print::{short_float, write_path};
use crate::skip::skip_group;
use crate::sym;
use crate::vm::Vm;
use crate::word::*;

/// How to print a value. `builtins.toXML` is strict and has no locations.
#[derive(Clone, Copy, Debug)]
pub struct Xml {
    /// Evaluate all parts.
    pub strict: bool,
    /// Add the position of each attribute and function.
    pub location: bool,
}

impl Vm {
    /// `builtins.toXML`
    pub fn xml(&mut self, v: Word, out: &mut Vec<u8>, c: &mut Union) -> Result<(), Failed> {
        self.print_xml(v, Xml { strict: true, location: false }, out, c)
    }

    /// Adds a value as XML, and its context to `c`. After an error, `out` has the elements before it, all closed.
    pub fn print_xml(&mut self, v: Word, how: Xml, out: &mut Vec<u8>, c: &mut Union) -> Result<(), Failed> {
        out.extend_from_slice(b"<?xml version='1.0' encoding='utf-8'?>\n");
        let at = error::Place::Unknown;
        let mut writer = Writer {
            vm: self,
            how,
            out,
            contexts: c,
            depth: 0,
            at,
            seen: HashSet::new(),
            pace: Pace::default(),
            asked: 0,
        };
        writer.element("expr", &[], |writer| writer.value(v))
    }
}

/// An attribute of an element. The caller sorts them by name.
type Attribute<'a> = (&'static str, &'a [u8]);

struct Writer<'a> {
    vm: &'a mut Vm,
    how: Xml,
    out: &'a mut Vec<u8>,
    contexts: &'a mut Union,
    /// The open elements.
    depth: usize,
    /// The innermost attribute that has the value.
    at: error::Place,
    /// The `drvPath` of each derivation that has its attributes in the output.
    seen: HashSet<Vec<u8>>,
    pace: Pace,
    /// The size of `out` at the last step of `pace`.
    asked: usize,
}

impl Writer<'_> {
    fn start(&mut self, name: &str, attributes: &[Attribute], end: &str) {
        self.out.resize(self.out.len() + 2 * self.depth, b' ');
        self.out.push(b'<');
        self.out.extend_from_slice(name.as_bytes());
        for (name, value) in attributes {
            self.out.extend_from_slice(format!(" {name}=\"").as_bytes());
            write_escaped(value, self.out);
            self.out.push(b'"');
        }
        self.out.extend_from_slice(end.as_bytes());
    }

    fn empty(&mut self, name: &str, attributes: &[Attribute]) {
        self.start(name, attributes, " />\n");
    }

    fn scalar(&mut self, name: &str, value: &[u8]) {
        self.empty(name, &[("value", value)]);
    }

    fn element(
        &mut self,
        name: &str,
        attributes: &[Attribute],
        inner: impl FnOnce(&mut Self) -> Result<(), Failed>,
    ) -> Result<(), Failed> {
        self.start(name, attributes, ">\n");
        self.depth += 1;
        let result = inner(self);
        self.depth -= 1;
        self.out.resize(self.out.len() + 2 * self.depth, b' ');
        self.out.extend_from_slice(format!("</{name}>\n").as_bytes());
        result
    }

    /// One call in the count of `max-call-depth`.
    fn value(&mut self, cell: Word) -> Result<(), Failed> {
        self.vm.start_call(self.at)?;
        let result = self.value_here(cell);
        self.vm.end_call();
        let size = self.out.len();
        self.vm.go_at(&mut self.pace, 50 + (size - self.asked), size)?;
        self.asked = size;
        result
    }

    fn value_here(&mut self, cell: Word) -> Result<(), Failed> {
        let Some(v) = self.known(cell)? else {
            self.empty("unevaluated", &[]);
            return Ok(());
        };
        if self.vm.is_set(v) {
            return self.set(v);
        }
        if self.vm.heap.is_list(v) {
            return self.element("list", &[], |writer| {
                for i in 0..writer.vm.length(v) {
                    writer.value(writer.vm.heap.item(v, i))?;
                }
                Ok(())
            });
        }
        if self.vm.heap.is_function(v) {
            return self.function(v);
        }
        if let Some((text, _)) = self.vm.heap.str(&self.vm.syms, v) {
            let size = text.len();
            self.vm.ask_room(size)?;
        }
        self.constant(v);
        Ok(())
    }

    /// `None` for a thunk, if nobody asks for all parts.
    fn known(&mut self, cell: Word) -> Result<Option<Word>, Failed> {
        if self.how.strict {
            return self.vm.forced_at(cell, self.at).map(Some);
        }
        let cell = self.vm.shared_cell(cell);
        Ok(self.vm.known_value(cell))
    }

    fn constant(&mut self, v: Word) {
        let (name, text) = match v {
            NULL => return self.empty("null", &[]),
            TRUE => ("bool", b"true".to_vec()),
            FALSE => ("bool", b"false".to_vec()),
            _ => {
                let heap = &self.vm.heap;
                if let Some((text, context)) = heap.str(&self.vm.syms, v) {
                    self.contexts.add(context);
                    ("string", text.to_vec())
                } else if let Some(path) = heap.as_path(v) {
                    let mut text = Vec::new();
                    write_path(path, &mut text);
                    ("path", text)
                } else if let Some(i) = heap.as_int(v) {
                    ("int", i.to_string().into_bytes())
                } else {
                    let f = heap.as_float(v).expect("a value without parts");
                    ("float", short_float(f).into_bytes())
                }
            }
        };
        self.scalar(name, &text);
    }

    fn set(&mut self, set: Word) -> Result<(), Failed> {
        if !self.vm.is_derivation(set)? {
            return self.element("attrs", &[], |writer| writer.attributes(set));
        }
        let path = self.text_attribute(set, sym::DRV_PATH)?;
        let output = self.text_attribute(set, sym::OUT_PATH)?;
        let mut attributes = Vec::new();
        attributes.extend(path.as_deref().map(|path| ("drvPath", path)));
        attributes.extend(output.as_deref().map(|output| ("outPath", output)));
        let is_new = path.as_ref().is_some_and(|path| !path.is_empty() && self.seen.insert(path.clone()));
        self.element("derivation", &attributes, |writer| {
            if is_new {
                return writer.attributes(set);
            }
            writer.empty("repeated", &[]);
            Ok(())
        })
    }

    /// The text of an attribute that is an evaluated string.
    fn text_attribute(&mut self, set: Word, name: Sym) -> Result<Option<Vec<u8>>, Failed> {
        let Some(cell) = self.vm.get(set, name) else { return Ok(None) };
        let around = std::mem::replace(&mut self.at, error::Place::Attribute(self.vm.origin_of(set), name));
        let value = self.known(cell)?;
        self.at = around;
        Ok(value.filter(|&v| self.vm.heap.is_string(v)).map(|v| self.vm.text_of(v).to_vec()))
    }

    fn attributes(&mut self, set: Word) -> Result<(), Failed> {
        self.vm.ask_names_of(set)?;
        let shape = self.vm.shape_of(set);
        let origin = self.vm.origin_of(set);
        let around = self.at;
        for k in 0..self.vm.set_size(set) {
            let (name, cell) = self.vm.nth_by_name(set, shape, k);
            let place = if self.how.location { self.vm.attr_place(origin, name) } else { None };
            let text = self.vm.syms.text(name).to_vec();
            let place = self.place(place);
            let mut attributes = place.attributes();
            attributes.push(("name", &text));
            attributes.sort_unstable();
            self.at = error::Place::Attribute(origin, name);
            self.element("attr", &attributes, |writer| writer.value(cell))?;
        }
        self.at = around;
        Ok(())
    }

    fn place(&self, pos: Option<Pos>) -> Place {
        let Some(pos) = pos else { return Place::default() };
        let (line, column) = self.vm.line_col(pos);
        let path = self.vm.files.file(pos.file).path;
        let path = if path.starts_with(b"/") { path } else { b"" };
        Place { line: line.to_string(), column: column.to_string(), path }
    }

    fn function(&mut self, f: Word) -> Result<(), Failed> {
        let Some(function) = Function::of(self.vm, f) else {
            self.empty("unevaluated", &[]);
            return Ok(());
        };
        let place = self.place(function.pos.filter(|_| self.how.location));
        let Function { argument, pattern, .. } = &function;
        self.element("function", &place.attributes(), |writer| {
            let Some(pattern) = pattern else {
                writer.empty("varpat", &[("name", argument.as_deref().unwrap_or_default())]);
                return Ok(());
            };
            writer.pattern(pattern, argument.as_deref())
        })
    }

    fn pattern(&mut self, pattern: &Pattern, argument: Option<&[u8]>) -> Result<(), Failed> {
        let mut attributes: Vec<Attribute> = Vec::new();
        if pattern.has_ellipsis {
            attributes.push(("ellipsis", b"1"));
        }
        attributes.extend(argument.map(|name| ("name", name)));
        self.element("attrspat", &attributes, |writer| {
            for name in &pattern.names {
                writer.empty("attr", &[("name", name)]);
            }
            Ok(())
        })
    }
}

#[derive(Default)]
struct Place {
    line: String,
    column: String,
    /// Empty for a text that is not in a file.
    path: &'static [u8],
}

impl Place {
    fn attributes(&self) -> Vec<Attribute<'_>> {
        let all = [("column", self.column.as_bytes()), ("line", self.line.as_bytes()), ("path", self.path)];
        all.into_iter().filter(|attribute| !attribute.1.is_empty()).collect()
    }
}

struct Function {
    pos: Option<Pos>,
    argument: Option<Vec<u8>>,
    pattern: Option<Pattern>,
}

struct Pattern {
    has_ellipsis: bool,
    names: Vec<Vec<u8>>,
}

impl Function {
    /// `None` for a builtin, also with some of its arguments.
    fn of(vm: &mut Vm, f: Word) -> Option<Function> {
        if let Some(function) = vm.function_of_host(f) {
            let argument = function.argument.map(|name| vm.syms.text(name).to_vec());
            let formals = function.formals.as_deref();
            let names = formals.map(|formals| formals.iter().map(|formal| formal.0));
            let pattern = names.map(|names| Pattern::new(vm, function.has_ellipsis, names));
            return Some(Function { pos: None, argument, pattern });
        }
        let (inner, held) = vm.innermost(f);
        let (body, _) = vm.heap.lambda(inner)?;
        let pos = vm.argument_pos(body, held);
        let argument = pos.and_then(|pos| argument_name(vm.files.text(pos.file), pos.byte as usize));
        let form = vm.code.body(body).form;
        let form = (form != NONE).then(|| vm.code.form(form));
        let pattern = form.map(|form| Pattern::new(vm, form.ellipsis, form.names.iter().copied()));
        Some(Function { pos, argument: argument.map(<[u8]>::to_vec), pattern })
    }
}

impl Pattern {
    fn new(vm: &Vm, has_ellipsis: bool, names: impl Iterator<Item = Sym>) -> Pattern {
        let mut names: Vec<Vec<u8>> = names.map(|name| vm.syms.text(name).to_vec()).collect();
        names.sort_unstable();
        Pattern { has_ellipsis, names }
    }
}

/// The name of an argument, or the name that `@` gives to a set pattern. `at` is the start of the argument in the source.
/// The code of a function does not have this name.
pub(crate) fn argument_name(text: &[u8], at: usize) -> Option<&[u8]> {
    if text.get(at) != Some(&b'{') {
        return name_at(text, at);
    }
    let end = skip_group(text, at as u32)? as usize;
    let sign = space_end(text, end);
    if text.get(sign) == Some(&b'@') { name_at(text, space_end(text, sign + 1)) } else { None }
}

fn name_at(text: &[u8], at: usize) -> Option<&[u8]> {
    let rest = text.get(at..)?;
    let end = rest.iter().position(|&c| !is_class(c, class::ID)).unwrap_or(rest.len());
    Some(&rest[..end]).filter(|name| !name.is_empty())
}

fn space_end(text: &[u8], from: usize) -> usize {
    let mut at = from;
    loop {
        let rest = &text[at.min(text.len())..];
        at += match rest {
            [c, ..] if c.is_ascii_whitespace() => 1,
            [b'#', ..] => rest.iter().position(|&c| c == b'\n').unwrap_or(rest.len()),
            [b'/', b'*', ..] => rest.windows(2).skip(2).position(|end| end == b"*/").map_or(rest.len(), |at| at + 4),
            _ => return at,
        };
    }
}

fn write_escaped(text: &[u8], out: &mut Vec<u8>) {
    for &c in text {
        match c {
            b'"' => out.extend_from_slice(b"&quot;"),
            b'<' => out.extend_from_slice(b"&lt;"),
            b'>' => out.extend_from_slice(b"&gt;"),
            b'&' => out.extend_from_slice(b"&amp;"),
            b'\n' => out.extend_from_slice(b"&#xA;"),
            _ => out.push(c),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::vm;

    fn xml(expression: &str, how: Xml) -> (String, bool) {
        let (_lock, mut vm) = vm();
        let value = vm.eval_text(expression.as_bytes(), b"/");
        let (value, mut out) = (vm.force(value), Vec::new());
        let result = vm.print_xml(value, how, &mut out, &mut Union::default());
        let text = String::from_utf8(out).unwrap();
        (text.lines().skip(2).map(str::trim_start).collect(), result.is_ok())
    }

    const STRICT: Xml = Xml { strict: true, location: false };

    #[test]
    fn values() {
        for (expression, expected) in [
            ("1", "<int value=\"1\" />"),
            (
                "[ 1.5 null true \"<\\\"&\\n\\t>\" /a ]",
                concat!(
                    "<list><float value=\"1.5\" /><null /><bool value=\"true\" />",
                    "<string value=\"&lt;&quot;&amp;&#xA;\t&gt;\" /><path value=\"/a\" /></list>"
                ),
            ),
            (
                "{ b = builtins.add 1; a = { }; }",
                concat!(
                    "<attrs><attr name=\"a\"><attrs></attrs></attr>",
                    "<attr name=\"b\"><unevaluated /></attr></attrs>"
                ),
            ),
        ] {
            assert_eq!(xml(expression, STRICT), (format!("{expected}</expr>"), true));
        }
    }

    #[test]
    fn derivations() {
        let text =
            "let d = { type = \"derivation\"; drvPath = \"/d\"; outPath = 1; }; in [ d d (d // { drvPath = 1; }) ]";
        let (text, is_ok) = xml(text, STRICT);
        assert!(is_ok);
        assert!(text.starts_with("<list><derivation drvPath=\"/d\"><attr name=\"drvPath\">"), "{text}");
        let end = "</derivation><derivation drvPath=\"/d\"><repeated /></derivation><derivation><repeated /></derivation></list></expr>";
        assert!(text.ends_with(end), "{text}");
    }

    #[test]
    fn an_error_leaves_closed_elements() {
        let (text, is_ok) = xml("[ 1 (throw \"x\") 2 ]", STRICT);
        assert_eq!((&*text, is_ok), ("<list><int value=\"1\" /></list></expr>", false));
        let lazy = Xml { strict: false, location: false };
        assert_eq!(xml("[ (throw \"x\") ]", lazy), ("<list><unevaluated /></list></expr>".to_string(), true));
    }

    #[test]
    fn names_of_arguments() {
        let name =
            |text: &'static str| argument_name(text.as_bytes(), 0).map(|name| std::str::from_utf8(name).unwrap());
        assert_eq!(name("x: x"), Some("x"));
        assert_eq!(name("args@{ a }: x"), Some("args"));
        assert_eq!(name("{ a ? { }, b }: x"), None);
        assert_eq!(name("{ a, ... } /* c */ @ # d\n  z-1': x"), Some("z-1'"));
    }
}
