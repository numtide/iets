//! Code as text, for people.

use crate::code::desc::Desc;
use crate::code::*;
use crate::vm::Vm;
use crate::word::*;

/// A value or a set with more parts is cut.
const MAX_PARTS: u32 = 12;

impl Vm {
    /// The code of a body. `^1` is the frame around the own one.
    pub fn show_body(&self, b: BodyId) -> String {
        let code = &self.code;
        let body = code.body(b);
        let name = code.name_of(b).map_or(String::new(), |name| format!(" {}", self.syms.show(name)));
        let place = if body.in_heap != 0 { " in the heap" } else { "" };
        let mut out = format!("body {b}{name}: arity {}, slots {}{place}\n", body.arity, body.header >> 8);
        if body.form != NONE {
            out += &self.show_form(code.form(body.form));
        }
        let mut pc = body.pc;
        let mut end = pc;
        loop {
            let word = code.word(pc);
            let (operation, a, operands) = code.decode(pc);
            if operation.arg == Arg::Jump {
                end = end.max(pc + 4 * a);
            }
            out += &format!(
                "{:5} {}",
                (pc - body.pc) / 4,
                self.show_operation(operation, a, &operands, (pc - body.pc) / 4)
            );
            out.push('\n');
            pc += 4 * (1 + operands.len() as u32);
            if Code::ends_run(word) && pc > end {
                return out;
            }
        }
    }

    /// `at` is the word offset in the body.
    fn show_operation(&self, operation: Operation, a: u32, operands: &[u32], at: u32) -> String {
        let mut out = operation.name.to_string() + &self.show_arg(operation.arg, a, at);
        for (i, &operand) in operands.iter().enumerate() {
            out.push(' ');
            out += &match operation.operands.get(i).copied().unwrap_or(Operand::Desc) {
                Operand::Name => self.syms.show(operand),
                Operand::Desc => self.show_desc(operand),
                Operand::Word => self.show_word(operand),
                Operand::Slot => format!("slot {operand}"),
                Operand::Depth => format!("^{operand}"),
                Operand::Cache => format!("cache {operand}"),
                Operand::Length => format!("of {operand}"),
                Operand::Together => {
                    let Together { index, count } = Together::read(operand);
                    format!("{} of {count}", index + 1)
                }
            };
        }
        out
    }

    fn show_arg(&self, arg: Arg, a: u32, at: u32) -> String {
        match arg {
            Arg::None => String::new(),
            Arg::Local => format!(" {}", show_place(a & 0xFFFF, a >> 16)),
            Arg::Slot => format!(" {}", show_place(a, 0)),
            Arg::Jump => format!(" ->{}", at + a),
            Arg::Frame => format!(" {}{}", a & MAX_FRAME, if a > MAX_FRAME { " in the heap" } else { "" }),
            Arg::Length => format!(" of {a}"),
            Arg::Literal => format!(" {}", self.show_literal(a)),
            _ => format!(" {a}"),
        }
    }

    fn show_form(&self, form: Form) -> String {
        let mut parts: Vec<String> = Vec::new();
        for (&name, &default) in form.names.iter().zip(form.defaults) {
            let default = if default == NONE { String::new() } else { format!(" ? {}", self.show_desc(default)) };
            parts.push(self.syms.show(name) + &default);
        }
        if form.ellipsis {
            parts.push("...".into());
        }
        format!("      {{ {} }}\n", parts.join(", "))
    }

    fn show_literal(&self, literal: LitId) -> String {
        let lit = self.code.lits.get(literal);
        let names = self.shapes.names(lit.shape);
        let part = |i: u32| {
            format!("{} = {};", self.syms.show(names[i as usize]), self.show_desc(self.code.descs.get(lit.desc + i)))
        };
        format!("{{ {} }}", show_parts(lit.n, part))
    }

    fn show_desc(&self, descriptor: u32) -> String {
        let code = &self.code;
        match desc::read(descriptor) {
            Desc::Local { slot, depth } => show_place(slot, depth),
            Desc::WideLocal(index) => show_place(code.descs.get(index), code.descs.get(index + 1)),
            Desc::Constant(index) => self.show_word(code.consts.get(index)),
            Desc::Thunk(body) => format!("thunk:{body}"),
            Desc::Function(body) => format!("function:{body}"),
        }
    }

    fn show_word(&self, w: Word) -> String {
        match w {
            NULL => "null".into(),
            TRUE => "true".into(),
            FALSE => "false".into(),
            EMPTY_LIST => "[ ]".into(),
            EMPTY_SET => "{ }".into(),
            _ if is_builtin(w) => crate::builtins::BUILTINS[(w - FIRST_BUILTIN) as usize].name.to_string(),
            _ if self.heap.is_string(w) => {
                let text = self.heap.text_of(&self.syms, w);
                format!("{:?}", String::from_utf8_lossy(&text[..text.len().min(60)]))
            }
            _ => match (self.heap.as_int(w), self.heap.as_float(w), self.heap.as_path(w)) {
                (Some(number), ..) => number.to_string(),
                (_, Some(number), _) => format!("{number:?}"),
                (.., Some(path)) => String::from_utf8_lossy(path).into_owned(),
                _ => format!("word:{w:#x}"),
            },
        }
    }
}

fn show_place(slot: u32, depth: u32) -> String {
    format!("{slot}{}", "^".repeat(depth.min(1) as usize) + &if depth > 0 { depth.to_string() } else { String::new() })
}

fn show_parts(count: u32, show: impl Fn(u32) -> String) -> String {
    let mut parts: Vec<String> = (0..count.min(MAX_PARTS)).map(show).collect();
    if count > MAX_PARTS {
        parts.push(format!("… {} more", count - MAX_PARTS));
    }
    parts.join(" ")
}
