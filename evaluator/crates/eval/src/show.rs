//! `nix-instantiate --parse`.

use crate::check::CheckMode;
use crate::error::Failed;
use crate::parse::{Tree, parse_to_show};
use crate::sym::Syms;
use crate::tree_text::TreeText;
use crate::vm::Vm;
use crate::word::FileId;

impl Vm {
    /// `nix-instantiate --parse FILE`, with a line end. It evaluates nothing.
    pub fn show_file(&mut self, path: &[u8], out: &mut Vec<u8>) -> Result<(), Failed> {
        let path = self.resolve_import(path)?;
        let file = self.read_source(&path)?;
        self.show_source(file, out)
    }

    /// The same for the text after `-E` or from the standard input. `name` is `«string»` or `«stdin»`.
    pub fn show_text(&mut self, name: &str, text: &[u8], dir: &[u8], out: &mut Vec<u8>) -> Result<(), Failed> {
        let file = self.files.add_text(name.as_bytes(), dir, text);
        self.show_source(file, out)
    }

    fn show_source(&mut self, file: FileId, out: &mut Vec<u8>) -> Result<(), Failed> {
        let mode = std::mem::replace(&mut self.options.check, CheckMode::All);
        let checked = self.check_file(file, &[]);
        self.options.check = mode;
        checked?;
        let (source, mut tree) = (self.files.file(file), Tree::new());
        parse_to_show(source.text, &mut self.syms, source.dir, &mut tree)
            .map_err(|error| self.fail_syntax(file, error))?;
        show(&tree, &mut self.syms, out);
        out.push(b'\n');
        Ok(())
    }
}

/// Adds the tree that `parse_to_show` made.
pub fn show(tree: &Tree, syms: &mut Syms, out: &mut Vec<u8>) {
    TreeText { file: None, syms, out }.node(tree, tree.root);
}

#[cfg(test)]
mod tests {
    use crate::testing::vm;

    #[test]
    fn show_makes_no_value() {
        let (_lock, mut vm) = vm();
        let mut out = Vec::new();
        let text = b"{ b = ./x; a = throw \"a\" + 1.0; }";
        assert!(vm.show_text("\u{ab}stdin\u{bb}", text, b"/d", &mut out).is_ok());
        assert!(vm.show_text("\u{ab}stdin\u{bb}", b"a", b"/d", &mut out).is_err());
        assert_eq!(str::from_utf8(&out), Ok("{ a = ((throw \"a\") + 1); b = /d/x; }\n"));
        assert_eq!(vm.error.current.msg.as_bytes(), b"undefined variable 'a'");
    }
}
