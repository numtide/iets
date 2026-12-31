//! The text of an expression, as `Expr::show` in N/nixexpr.cc writes it for `--parse` and for messages. It is not the text of
//! the source: Nix has no nodes for some operators, and it writes all parentheses.

use crate::files::File;
use crate::parse::{BindingKind, DYNAMIC, Node, NodeId, NodeKind, Tree, parse_at_to_show};
use crate::print::{short_float, write_name, write_string};
use crate::sym::{self, Syms};
use crate::word::{NONE, Sym};

/// `file` is the source of the tree. Only late values need it.
pub(crate) struct TreeText<'t> {
    pub file: Option<File>,
    pub syms: &'t mut Syms,
    pub out: &'t mut Vec<u8>,
}

impl TreeText<'_> {
    fn text(&mut self, text: &str) {
        self.out.extend_from_slice(text.as_bytes());
    }

    fn name(&mut self, name: Sym) {
        write_name(self.syms.text(name), self.out);
    }

    /// The nodes with the text `separator` between them.
    fn joined(&mut self, tree: &Tree, nodes: &[NodeId], separator: &str) {
        for (i, &n) in nodes.iter().enumerate() {
            if i != 0 {
                self.text(separator);
            }
            self.node(tree, n);
        }
    }

    fn two(&mut self, tree: &Tree, node: Node, operator: &str) {
        self.text("(");
        self.joined(tree, &[node.a, node.b], operator);
        self.text(")");
    }

    fn enclosed(&mut self, tree: &Tree, function: &str, args: &[NodeId]) {
        self.text(function);
        self.joined(tree, args, " ");
        self.text(")");
    }

    /// The text of a call without its last parenthesis. A call of the result of a call is one call with more arguments, but
    /// the grammar rule of `a or` makes a new call in any case.
    fn open_call(&mut self, tree: &Tree, node: Node) {
        use NodeKind::*;
        let (function, args) = match node.kind {
            Call => {
                let args = &tree.extra[node.b as usize + 1..][..tree.extra[node.b as usize] as usize];
                let (function, first) = (tree.node(node.a), tree.node(args[0]));
                let is_old_or = first.kind == Var && first.a == sym::OR;
                let is_call = matches!(function.kind, Call | SearchPath | Negate | Less | Greater | Sub | Mul | Div);
                if is_call && !is_old_or {
                    self.open_call(tree, function);
                } else {
                    self.node(tree, node.a);
                }
                ("", args)
            }
            SearchPath => {
                self.text("__findFile __nixPath ");
                write_string(self.syms.text(node.a), self.out);
                return;
            }
            Negate => ("__sub 0", &[node.a][..]),
            Less => ("__lessThan", &[node.a, node.b][..]),
            Greater => ("__lessThan", &[node.b, node.a][..]),
            Sub => ("__sub", &[node.a, node.b][..]),
            Mul => ("__mul", &[node.a, node.b][..]),
            _ => ("__div", &[node.a, node.b][..]),
        };
        self.text(function);
        for &arg in args {
            self.text(" ");
            self.node(tree, arg);
        }
    }

    pub fn node(&mut self, tree: &Tree, n: NodeId) {
        use NodeKind::*;
        let node = tree.node(n);
        match node.kind {
            Int => self.text(&((node.b as i64) << 32 | node.a as i64).to_string()),
            Float => self.text(&short_float(tree.floats[node.a as usize])),
            Text => write_string(self.syms.text(node.a), self.out),
            LongText => write_string(tree.text(node.a), self.out),
            Path | RawPath => self.out.extend_from_slice(tree.text(node.a)),
            Var => self.name(node.a),
            CurPos => self.text("__curPos"),
            Select => self.select(tree, node),
            Has => {
                self.text("((");
                self.node(tree, node.a);
                self.text(") ? ");
                self.path(tree, node.b);
                self.text(")");
            }
            Call | SearchPath | Negate | Less | Greater | Sub | Mul | Div => {
                self.text("(");
                self.open_call(tree, node);
                self.text(")");
            }
            NodeKind::Lambda => self.lambda(tree, node.a),
            Let => {
                self.text("(let ");
                self.bindings(tree, node.a);
                self.text("in ");
                self.node(tree, node.b);
                self.text(")");
            }
            Set => {
                self.text(if tree.sets[node.a as usize].recursive { "rec { " } else { "{ " });
                self.bindings(tree, node.a);
                self.text("}");
            }
            List => {
                self.text("[ ");
                for i in 0..node.b {
                    self.text("(");
                    self.node(tree, tree.extra[(node.a + i) as usize]);
                    self.text(") ");
                }
                self.text("]");
            }
            If => {
                self.text("(if ");
                self.node(tree, node.a);
                self.text(" then ");
                self.joined(tree, &tree.extra[node.b as usize..][..2], " else ");
                self.text(")");
            }
            Assert => {
                self.text("assert ");
                self.joined(tree, &[node.a, node.b], "; ");
            }
            With => {
                self.text("(with ");
                self.joined(tree, &[node.a, node.b], "; ");
                self.text(")");
            }
            Not => self.enclosed(tree, "(! ", &[node.a]),
            LessEqual => self.negated(tree, node.b, node.a),
            GreaterEqual => self.negated(tree, node.a, node.b),
            Equal => self.two(tree, node, " == "),
            NotEqual => self.two(tree, node, " != "),
            And => self.two(tree, node, " && "),
            Or => self.two(tree, node, " || "),
            Implies => self.two(tree, node, " -> "),
            Add => self.two(tree, node, " + "),
            Update => self.two(tree, node, " // "),
            Concat => self.two(tree, node, " ++ "),
            Interpolation | InterpolatedPath => {
                self.text("(");
                self.joined(tree, &tree.extra[node.a as usize..][..node.b as usize], " + ");
                self.text(")");
            }
            NodeKind::Late => self.late(node),
        }
    }

    /// `!(a < b)`
    fn negated(&mut self, tree: &Tree, a: NodeId, b: NodeId) {
        self.text("(! ");
        self.enclosed(tree, "(__lessThan ", &[a, b]);
        self.text(")");
    }

    fn select(&mut self, tree: &Tree, node: Node) {
        let (path, default) = (tree.extra[node.b as usize], tree.extra[node.b as usize + 1]);
        self.text("(");
        self.node(tree, node.a);
        self.text(").");
        self.path(tree, path);
        if default != NONE {
            self.enclosed(tree, " or (", &[default]);
        }
    }

    fn path(&mut self, tree: &Tree, path: u32) {
        for (i, &name) in tree.path(path).iter().enumerate() {
            if i != 0 {
                self.text(".");
            }
            if name & DYNAMIC == 0 {
                self.name(name);
                continue;
            }
            self.text("\"${");
            self.node(tree, name & !DYNAMIC);
            self.text("}\"");
        }
    }

    fn sorted<T>(&self, items: impl Iterator<Item = T>, name: impl Fn(&T) -> Sym) -> Vec<T> {
        let mut items: Vec<T> = items.collect();
        items.sort_by(|a, b| self.syms.text(name(a)).cmp(self.syms.text(name(b))));
        items
    }

    fn lambda(&mut self, tree: &Tree, number: u32) {
        let lambda = tree.lambdas[number as usize];
        self.text("(");
        let (first, end) = lambda.formals;
        if first != NONE {
            self.text("{ ");
            let formals = &tree.formals[first as usize..end as usize];
            for (i, formal) in self.sorted(formals.iter(), |formal| formal.name).into_iter().enumerate() {
                if i != 0 {
                    self.text(", ");
                }
                self.name(formal.name);
                if formal.default != NONE {
                    self.text(" ? ");
                    self.node(tree, formal.default);
                }
            }
            if lambda.ellipsis {
                self.text(if formals.is_empty() { "..." } else { ", ..." });
            }
            self.text(if lambda.arg == NONE { " }" } else { " } @ " });
        }
        if lambda.arg != NONE {
            self.name(lambda.arg);
        }
        self.text(": ");
        self.node(tree, lambda.body);
        self.text(")");
    }

    fn bindings(&mut self, tree: &Tree, set: u32) {
        let names = tree.bindings_of(set).filter(|binding| binding.name & DYNAMIC == 0);
        let names = self.sorted(names, |binding| binding.name);
        self.inherited(tree, None, names.iter().filter(|b| b.kind == BindingKind::Inherited).map(|b| b.name).collect());
        // The tree has the last source first.
        let mut sources = Vec::new();
        let mut next = tree.sets[set as usize].sources;
        while next != NONE {
            sources.push(next);
            next = tree.sources[next as usize].next;
        }
        for source in sources.into_iter().rev() {
            let own = names.iter().filter(|b| b.kind == BindingKind::InheritedFrom && b.value == source);
            self.inherited(tree, Some(tree.sources[source as usize].value), own.map(|b| b.name).collect());
        }
        for binding in names.iter().filter(|binding| binding.kind == BindingKind::Plain) {
            self.name(binding.name);
            self.text(" = ");
            self.node(tree, binding.value);
            self.text("; ");
        }
        for binding in tree.bindings_of(set).filter(|binding| binding.name & DYNAMIC != 0) {
            self.text("\"${");
            self.node(tree, binding.name & !DYNAMIC);
            self.text("}\" = ");
            self.node(tree, binding.value);
            self.text("; ");
        }
    }

    fn inherited(&mut self, tree: &Tree, from: Option<NodeId>, names: Vec<Sym>) {
        if names.is_empty() {
            return;
        }
        self.text("inherit");
        if let Some(from) = from {
            self.enclosed(tree, " (", &[from]);
        }
        for name in names {
            self.text(" ");
            self.name(name);
        }
        self.text("; ");
    }

    fn late(&mut self, node: Node) {
        let file = self.file.expect("the source of a late value");
        let mut tree = Tree::new();
        if parse_at_to_show(file.text, (node.a, node.b), self.syms, file.dir, &mut tree).is_ok() {
            self.node(&tree, tree.root);
        }
    }
}
