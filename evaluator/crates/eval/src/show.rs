//! A tree as text: the output of `nix-instantiate --parse`, which is `Expr::show` in N/nixexpr.cc.

use crate::check::CheckMode;
use crate::error::Failed;
use crate::parse::{Binding, BindingKind, DYNAMIC, Formal, Node, NodeId, NodeKind, Tree, parse_to_show};
use crate::print::{short_float, write_name, write_string};
use crate::sym::{self, Syms};
use crate::vm::Vm;
use crate::word::{FileId, NONE, Sym};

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
        show(&tree, &self.syms, out);
        out.push(b'\n');
        Ok(())
    }
}

/// Adds the tree that `parse_to_show` made.
pub fn show(tree: &Tree, syms: &Syms, out: &mut Vec<u8>) {
    Show { tree, syms, out }.node(tree.root);
}

struct Show<'t> {
    tree: &'t Tree,
    syms: &'t Syms,
    out: &'t mut Vec<u8>,
}

impl Show<'_> {
    fn text(&mut self, text: &str) {
        self.out.extend_from_slice(text.as_bytes());
    }

    fn name(&mut self, name: Sym) {
        write_name(self.syms.text(name), self.out);
    }

    fn node(&mut self, n: NodeId) {
        let node = self.tree.node(n);
        match node.kind {
            NodeKind::Int => self.text(&((node.b as i64) << 32 | node.a as i64).to_string()),
            NodeKind::Float => self.text(&short_float(self.tree.floats[node.a as usize])),
            NodeKind::Text => write_string(self.syms.text(node.a), self.out),
            NodeKind::LongText => write_string(self.tree.text(node.a), self.out),
            NodeKind::Path | NodeKind::RawPath => self.out.extend_from_slice(self.tree.text(node.a)),
            NodeKind::Var => self.name(node.a),
            NodeKind::CurPos => self.text("__curPos"),
            NodeKind::Select => self.select(node),
            NodeKind::Has => {
                self.text("((");
                self.node(node.a);
                self.text(") ? ");
                self.path(node.b);
                self.text(")");
            }
            NodeKind::Lambda => self.lambda(node.a),
            NodeKind::Let => {
                self.text("(let ");
                self.bindings(node.a);
                self.text("in ");
                self.node(node.b);
                self.text(")");
            }
            NodeKind::Set => {
                self.text(if self.tree.sets[node.a as usize].recursive { "rec { " } else { "{ " });
                self.bindings(node.a);
                self.text("}");
            }
            NodeKind::List => {
                self.text("[ ");
                for i in 0..node.b {
                    self.text("(");
                    self.node(self.tree.extra[(node.a + i) as usize]);
                    self.text(") ");
                }
                self.text("]");
            }
            NodeKind::If => {
                self.text("(if ");
                self.node(node.a);
                self.text(" then ");
                self.node(self.tree.extra[node.b as usize]);
                self.text(" else ");
                self.node(self.tree.extra[node.b as usize + 1]);
                self.text(")");
            }
            NodeKind::Assert => {
                self.text("assert ");
                self.node(node.a);
                self.text("; ");
                self.node(node.b);
            }
            NodeKind::With => {
                self.text("(with ");
                self.node(node.a);
                self.text("; ");
                self.node(node.b);
                self.text(")");
            }
            NodeKind::Not => {
                self.text("(! ");
                self.node(node.a);
                self.text(")");
            }
            NodeKind::LessEqual | NodeKind::GreaterEqual => {
                self.text("(! ");
                self.comparison(node);
                self.text("))");
            }
            NodeKind::Equal => self.operator(node, "=="),
            NodeKind::NotEqual => self.operator(node, "!="),
            NodeKind::And => self.operator(node, "&&"),
            NodeKind::Or => self.operator(node, "||"),
            NodeKind::Implies => self.operator(node, "->"),
            NodeKind::Update => self.operator(node, "//"),
            NodeKind::Concat => self.operator(node, "++"),
            NodeKind::Add => self.operator(node, "+"),
            NodeKind::Interpolation | NodeKind::InterpolatedPath => {
                for i in 0..node.b {
                    self.text(if i == 0 { "(" } else { " + " });
                    self.node(self.tree.extra[(node.a + i) as usize]);
                }
                self.text(")");
            }
            NodeKind::Late => unreachable!("a tree to show has no late values"),
            _ => {
                self.open_call(n);
                self.text(")");
            }
        }
    }

    fn operator(&mut self, node: Node, sign: &str) {
        self.text("(");
        self.node(node.a);
        self.text(&format!(" {sign} "));
        self.node(node.b);
        self.text(")");
    }

    /// A call without the bracket at its end. Nix adds the arguments of a call to the call that is its function, also if
    /// that one comes from an operator.
    fn open_call(&mut self, n: NodeId) {
        let node = self.tree.node(n);
        match node.kind {
            NodeKind::Call => {
                let count = self.tree.extra[node.b as usize];
                if self.is_old_or(node) {
                    self.text("(");
                    self.node(node.a);
                } else {
                    self.open_call(node.a);
                }
                for i in 1..=count {
                    self.text(" ");
                    self.node(self.tree.extra[(node.b + i) as usize]);
                }
            }
            NodeKind::Negate => {
                self.text("(__sub 0 ");
                self.node(node.a);
            }
            NodeKind::Sub => self.operator_call("__sub", node.a, node.b),
            NodeKind::Mul => self.operator_call("__mul", node.a, node.b),
            NodeKind::Div => self.operator_call("__div", node.a, node.b),
            NodeKind::Less | NodeKind::Greater => self.comparison(node),
            NodeKind::SearchPath => {
                self.text("(__findFile __nixPath ");
                write_string(self.syms.text(node.a), self.out);
            }
            _ => {
                self.text("(");
                self.node(n);
            }
        }
    }

    /// `a or`. Its grammar rule makes a new call in any case.
    fn is_old_or(&self, call: Node) -> bool {
        let argument = self.tree.node(self.tree.extra[call.b as usize + 1]);
        argument.kind == NodeKind::Var && argument.a == sym::OR
    }

    fn operator_call(&mut self, function: &str, left: NodeId, right: NodeId) {
        self.text(&format!("({function} "));
        self.node(left);
        self.text(" ");
        self.node(right);
    }

    fn comparison(&mut self, node: Node) {
        match node.kind {
            NodeKind::Less | NodeKind::GreaterEqual => self.operator_call("__lessThan", node.a, node.b),
            _ => self.operator_call("__lessThan", node.b, node.a),
        }
    }

    fn select(&mut self, node: Node) {
        self.text("(");
        self.node(node.a);
        self.text(").");
        self.path(self.tree.extra[node.b as usize]);
        let default = self.tree.extra[node.b as usize + 1];
        if default != NONE {
            self.text(" or (");
            self.node(default);
            self.text(")");
        }
    }

    fn path(&mut self, at: u32) {
        let tree = self.tree;
        for (i, &name) in tree.path(at).iter().enumerate() {
            if i > 0 {
                self.text(".");
            }
            if name & DYNAMIC == 0 { self.name(name) } else { self.dynamic_name(name) }
        }
    }

    fn dynamic_name(&mut self, name: u32) {
        self.text("\"${");
        self.node(name & !DYNAMIC);
        self.text("}\"");
    }

    fn lambda(&mut self, index: u32) {
        let lambda = self.tree.lambdas[index as usize];
        self.text("(");
        if lambda.formals.0 != NONE {
            self.pattern(lambda.formals, lambda.ellipsis);
            if lambda.arg != NONE {
                self.text(" @ ");
            }
        }
        if lambda.arg != NONE {
            self.name(lambda.arg);
        }
        self.text(": ");
        self.node(lambda.body);
        self.text(")");
    }

    fn pattern(&mut self, (first, end): (u32, u32), ellipsis: bool) {
        let mut formals: Vec<Formal> = self.tree.formals[first as usize..end as usize].to_vec();
        formals.sort_by_key(|formal| self.syms.text(formal.name));
        self.text("{ ");
        for (i, formal) in formals.iter().enumerate() {
            if i > 0 {
                self.text(", ");
            }
            self.name(formal.name);
            if formal.default != NONE {
                self.text(" ? ");
                self.node(formal.default);
            }
        }
        if ellipsis {
            self.text(if formals.is_empty() { "..." } else { ", ..." });
        }
        self.text(" }");
    }

    fn bindings(&mut self, set: u32) {
        let all: Vec<Binding> = self.tree.bindings_of(set).collect();
        let (dynamic, mut named): (Vec<Binding>, Vec<Binding>) =
            all.into_iter().partition(|binding| binding.name & DYNAMIC != 0);
        named.sort_by_key(|binding| self.syms.text(binding.name));
        self.inherited(&named, |binding| binding.kind == BindingKind::Inherited, None);
        for source in self.sources_of(set) {
            let is_from = |binding: &Binding| binding.kind == BindingKind::InheritedFrom && binding.value == source;
            self.inherited(&named, is_from, Some(source));
        }
        for binding in named.iter().filter(|binding| binding.kind == BindingKind::Plain) {
            self.name(binding.name);
            self.value(binding);
        }
        for binding in dynamic {
            self.dynamic_name(binding.name);
            self.value(&binding);
        }
    }

    fn value(&mut self, binding: &Binding) {
        self.text(" = ");
        self.node(binding.value);
        self.text("; ");
    }

    /// The tree has the last source first.
    fn sources_of(&self, set: u32) -> Vec<u32> {
        let mut sources = Vec::new();
        let mut next = self.tree.sets[set as usize].sources;
        while next != NONE {
            sources.push(next);
            next = self.tree.sources[next as usize].next;
        }
        sources.reverse();
        sources
    }

    /// `inherit …;` or `inherit (source) …;`, if there is a name for it.
    fn inherited(&mut self, named: &[Binding], is_wanted: impl Fn(&Binding) -> bool, source: Option<u32>) {
        let mut is_first = true;
        for binding in named.iter().filter(|binding| is_wanted(binding)) {
            if is_first {
                is_first = false;
                self.text("inherit");
                if let Some(source) = source {
                    self.text(" (");
                    self.node(self.tree.sources[source as usize].value);
                    self.text(")");
                }
            }
            self.text(" ");
            self.name(binding.name);
        }
        if !is_first {
            self.text("; ");
        }
    }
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
