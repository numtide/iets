//! `builtins.fromTOML`

#[cfg(not(target_os = "macos"))]
mod cxx_map;
mod parse;
mod problem;
mod syntax;
mod table;

use crate::colors;
use crate::error::{Class, Failed, Msg};
use crate::json::nul_message;
use crate::vm::Vm;
use crate::word::*;
use table::{Content, Table};

const START: &str = "while parsing TOML: ";

impl Vm {
    /// `builtins.fromTOML`
    pub fn from_toml(&mut self, text: &[u8]) -> Word {
        let mut text = text.to_vec();
        if !matches!(text.last(), None | Some(b'\n' | b'\r')) {
            text.push(b'\n');
        }
        let table = match parse::Parser::new(self, &text).document() {
            Ok(table) => table,
            Err(problems) => {
                let mut text = String::new();
                for problem in &problems {
                    problem.write(&mut text);
                }
                // Nix gives the text a color, so its last line stays, though it is empty.
                let end = if colors::are_on() { "" } else { "\x1b[0m" };
                return self.fail(Class::Eval, Msg::new(START).shown(text).text(end));
            }
        };
        // The parser stops at the end if a helper has to end.
        self.go_on_ahead().and_then(|()| self.toml_table(table)).unwrap_or(ERR)
    }

    fn toml_value(&mut self, content: Content) -> Result<Word, Failed> {
        match content {
            Content::Value(value) => Ok(value),
            Content::WithNul(text) => Err(self.fail_nul_in_toml(&text)),
            Content::Time(text) => self.toml_time(&text),
            Content::Array(items) | Content::TableArray(items) => {
                let mut values = Vec::with_capacity(items.len());
                for item in items {
                    self.go_on_ahead()?;
                    values.push(self.toml_value(item.content)?);
                }
                Ok(self.heap.list(&values))
            }
            Content::Table(_, table) => self.toml_table(table),
        }
    }

    fn toml_table(&mut self, table: Table) -> Result<Word, Failed> {
        let items = table.into_items(&self.syms);
        self.ask_names(items.len() as u32)?;
        let mut entries = Vec::with_capacity(items.len());
        for (name, item) in items {
            self.go_on_ahead()?;
            if self.syms.text(name).contains(&0) {
                let name = self.syms.text(name).to_vec();
                return Err(self.fail_nul_in_toml(&name));
            }
            self.ranks.note(name);
            entries.push((name, self.toml_value(item.content)?));
        }
        Ok(self.set_of(&mut entries, 0))
    }

    fn toml_time(&mut self, text: &str) -> Result<Word, Failed> {
        if !self.options.features.iter().any(|name| name == "parse-toml-timestamps") {
            return Err(self.fail_toml(b"Dates and times are not supported"));
        }
        let mut entries = [("_type", "timestamp"), ("value", text)]
            .map(|(name, text)| (self.name_of(name.as_bytes()), self.heap.string(text.as_bytes(), 0)));
        Ok(self.set_of(&mut entries, 0))
    }

    /// Nix takes the text of its own error with this start.
    #[cold]
    fn fail_nul_in_toml(&mut self, text: &[u8]) -> Failed {
        let mut own = Vec::new();
        colors::paint(colors::RED, &mut own, |out| out.extend_from_slice(b"error:"));
        own.push(b' ');
        own.extend_from_slice(nul_message(text).as_bytes());
        self.fail_toml(&own)
    }

    #[cold]
    fn fail_toml(&mut self, text: &[u8]) -> Failed {
        self.failed(Class::Eval, Msg::new(START).bytes(text))
    }
}

#[cfg(test)]
mod tests {
    use crate::testing::eval;

    #[test]
    fn texts_for_which_nix_has_no_end() {
        for text in [
            r"[ { b = 0xf[0, c = 1 }\n]",
            r"[ x, [ y = 1",
            r"{ b = [ [ c = 1 }",
            r"[ x # c\n# d\n, [ { e = [ f = 1",
            r"[ [ x\n# c\n{ [ d = 1",
        ] {
            let result = eval(&format!("builtins.fromTOML \"a = {text}\""));
            assert!(result.starts_with("error: while parsing TOML: [error] "), "{result}");
        }
        let result = eval(r##"builtins.fromTOML (builtins.fromJSON ''"# \u0001\n# b\n"'')"##);
        assert!(result.starts_with("error: while parsing TOML: [error] toml::parse_comment_line"), "{result}");
    }
}
