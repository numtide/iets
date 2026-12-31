//! The C compiler proves that `eval_core.h` has the same structs and numbers.

use std::io::Write;
use std::mem::offset_of;
use std::process::{Command, Stdio};

use super::*;

/// The assertions for one struct: its size, and the place and the size of each field.
macro_rules! same {
    ($own:ident = $other:literal {$($field:ident = $name:literal),* $(,)?}) => {{
        fn size_of_field<T, F>(_: fn(&T) -> &F) -> usize {
            size_of::<F>()
        }
        let mut lines = vec![format!("SAME(sizeof({}), {});", $other, size_of::<$own>())];
        $(
            lines.push(format!("SAME(offsetof({}, {}), {});", $other, $name, offset_of!($own, $field)));
            let size = size_of_field(|whole: &$own| &whole.$field);
            lines.push(format!("SAME(sizeof((({} *)0)->{}), {size});", $other, $name));
        )*
        // A field that this test forgot, or that only the header has, leaves a hole.
        let sizes = [$(size_of_field(|whole: &$own| &whole.$field)),*];
        assert_eq!(sizes.iter().sum::<usize>(), size_of::<$own>(), "the fields of {}", $other);
        lines
    }};
}

fn structs() -> Vec<String> {
    [
        same!(Text = "ec_text" {at = "data", size = "size"}),
        same!(Ref = "ec_ref" {id = "id", side = "side", zero = "zero"}),
        same!(Attr = "ec_attr" {name = "name", zero = "zero", pos = "pos", value = "value"}),
        same!(Formal = "ec_formal" {name = "name", has_default = "has_default", pos = "pos"}),
        same!(Function = "ec_function" {
            code = "code", name = "name", argument = "argument", has_formals = "has_formals", has_ellipsis = "has_ellipsis",
            formal_count = "formal_count", formals = "formals", doc_begin = "doc_begin", doc_end = "doc_end",
        }),
        same!(Value = "ec_value" {
            kind = "kind", tree = "tree", own = "self", pos = "pos", number = "number", real = "real", text = "text",
            count = "count", contexts = "contexts", items = "items", attrs = "attrs", function = "function",
        }),
        same!(Trace = "ec_trace" {text = "text", pos = "pos", always = "always", zero = "zero"}),
        same!(Failure = "ec_error" {
            class = "error_class", status = "status", is_from_expression = "is_from_expression", zero = "zero",
            origin = "origin", text = "text", pos = "pos", trace_count = "trace_count", traces = "traces",
            suggestion_count = "suggestion_count", suggestions = "suggestions", distances = "distances",
            copy_of = "copy_of",
        }),
        same!(Message = "ec_message" {
            kind = "kind", zero = "zero", text = "text", pos = "pos", trace_count = "trace_count", traces = "traces",
        }),
        same!(Values = "ec_values" {
            force = "force", call = "call", look = "look", name = "name", error = "error", release = "release",
        }),
        same!(Read = "ec_read" {kind = "kind", zero = "zero", path = "path"}),
        same!(Soon = "ec_soon" {value = "value", path_count = "path_count", paths = "paths"}),
        same!(Attribute = "ec_attribute" {found = "found", zero = "zero", value = "value", pos = "pos"}),
        same!(Event = "ec_event" {kind = "kind", name = "name", number = "number", real = "real", text = "text"}),
        same!(Object = "ec_object" {
            kind = "kind", is_filtered = "is_filtered", path = "path", text = "text", source = "source",
            reference_count = "reference_count", references = "references", kept_count = "kept_count", kept = "kept",
            is_early = "is_early", masked_kind = "masked_kind", source_size = "source_size",
            source_hash = "source_hash", masked = "masked",
        }),
        same!(Host = "ec_host" {
            version = "version", size = "size", own = "self", values = "values", kind = "type", read = "read", list = "list",
            locate = "locate", references = "references", add = "add", need = "need", message = "message",
            builtin = "builtin", realise = "realise", place = "place", file = "file", shown = "shown", reads = "reads",
            recall = "recall", keep = "keep", aside = "aside", known = "known", memory = "memory",
        }),
        same!(Memory = "ec_memory" {free = "free", most = "most", can_end = "can_end", zero = "zero"}),
        same!(Builtin = "ec_builtin" {
            name = "name", arity = "arity", is_internal = "is_internal", is_global = "is_global",
            is_external = "is_external", value = "value",
        }),
        same!(Options = "ec_options" {
            version = "version", size = "size", flags = "flags", threads = "threads", max_call_depth = "max_call_depth",
            lint_urls = "lint_url_literals", lint_short_paths = "lint_short_paths",
            lint_absolute_paths = "lint_absolute_paths", now = "now", max_bytes = "max_bytes",
            store_folder = "store_folder", home = "home", feature_count = "feature_count", features = "features",
            builtin_count = "builtin_count", builtins = "builtins",
        }),
        same!(Core = "ec_core" {
            version = "version", size = "size", own = "self", values = "values", file = "file", source = "source",
            names = "names", forget_files = "forget_files", set_flags = "set_flags", statistics = "statistics", stop = "stop",
            end = "end", text = "text", wishes = "wishes", attribute = "attribute", json = "json", walk = "walk",
            soon = "soon", symbol = "symbol",
        }),
    ]
    .concat()
}

fn numbers() -> Vec<String> {
    let numbers: &[(&str, u64)] = &[
        ("EC_VERSION", EC_VERSION.into()),
        ("EC_CORE", CORE.into()),
        ("EC_HOST", HOST.into()),
        ("EC_NOT_MINE", NOT_MINE),
        ("EC_LATER", LATER),
        ("EC_CAUGHT", CAUGHT),
        ("EC_ASKER", ASKER),
        ("EC_THUNK_POS", THUNK_POS),
        ("EC_ALL_ATTRS", ALL_ATTRS),
        ("EC_PEEK", PEEK),
        ("EC_TRY", TRY),
        ("EC_LONG_LIST", LONG_LIST as u64),
        ("EC_LINK_TEXT", LINK_TEXT),
        ("EC_HOST_POS", HOST_POS),
        ("EC_NULL", kind::NULL.into()),
        ("EC_BOOL", kind::BOOL.into()),
        ("EC_INT", kind::INT.into()),
        ("EC_FLOAT", kind::FLOAT.into()),
        ("EC_STRING", kind::STRING.into()),
        ("EC_PATH", kind::PATH.into()),
        ("EC_LIST", kind::LIST.into()),
        ("EC_SET", kind::SET.into()),
        ("EC_FUNCTION", kind::FUNCTION.into()),
        ("EC_BUILTIN", kind::BUILTIN.into()),
        ("EC_WAITING", state::WAITING as u64),
        ("EC_DONE", state::DONE as u64),
        ("EC_RUNNING", state::RUNNING as u64),
        ("EC_LATE", state::LATE as u64),
        ("EC_ERROR", class::ERROR.into()),
        ("EC_EVAL_BASE", class::EVAL_BASE.into()),
        ("EC_EVAL", class::EVAL.into()),
        ("EC_ASSERTION", class::ASSERTION.into()),
        ("EC_THROWN", class::THROWN.into()),
        ("EC_ABORT", class::ABORT.into()),
        ("EC_TYPE", class::TYPE.into()),
        ("EC_UNDEFINED_VARIABLE", class::UNDEFINED_VARIABLE.into()),
        ("EC_MISSING_ARGUMENT", class::MISSING_ARGUMENT.into()),
        ("EC_INFINITE_RECURSION", class::INFINITE_RECURSION.into()),
        ("EC_STACK_OVERFLOW", class::STACK_OVERFLOW.into()),
        ("EC_RECOVERABLE", class::RECOVERABLE.into()),
        ("EC_INVALID_PATH", class::INVALID_PATH.into()),
        ("EC_PARSE", class::PARSE.into()),
        ("EC_RESTRICTED_PATH", class::RESTRICTED_PATH.into()),
        ("EC_INTERRUPTED", class::INTERRUPTED.into()),
        ("EC_USAGE", class::USAGE.into()),
        ("EC_CAREFUL", crate::host::Other::InOrder as u64),
        ("EC_DEAD", crate::host::Other::Host as u64),
        ("EC_DEAD", class::DEAD.into()),
        ("EC_TRACE", MessageKind::Trace as u64),
        ("EC_WARNING", MessageKind::Warning as u64),
        ("EC_EVALUATION_WARNING", MessageKind::EvaluationWarning as u64),
        ("EC_PATH_IN_TEXT", MessageKind::PathInText as u64),
        ("EC_READ_FILE", read::FILE.into()),
        ("EC_READ_FOLDER", read::FOLDER.into()),
        ("EC_READ_TYPE", read::TYPE.into()),
        ("EC_READ_TREE", read::TREE.into()),
        ("EC_WISH_RELEASE", wish::RELEASE.into()),
        ("EC_FOUND", found::FOUND.into()),
        ("EC_ABSENT", found::ABSENT.into()),
        ("EC_NO_SET", found::NO_SET.into()),
        ("EC_JSON_COPY", json::COPY.into()),
        ("EC_JSON_META", json::META.into()),
        ("EC_NEED_VALUE", need::VALUE.into()),
        ("EC_NEED_DERIVATION", need::DERIVATION.into()),
        ("EC_NEED_JSON", need::JSON.into()),
        ("EC_NEED_SMALL", need::SMALL.into()),
        ("EC_WALK_STRICT", walk::STRICT.into()),
        ("EC_WALK_PRINT", walk::PRINT.into()),
        ("EC_LEAVE", event::LEAVE.into()),
        ("EC_REPEATED", event::REPEATED.into()),
        ("EC_DRV", event::DRV.into()),
        ("EC_FAILED", event::FAILED.into()),
        ("EC_PURE", flag::PURE.into()),
        ("EC_READ_ONLY", flag::READ_ONLY.into()),
        ("EC_SHOW_TRACE", flag::SHOW_TRACE.into()),
        ("EC_TRACE_VERBOSE", flag::TRACE_VERBOSE.into()),
        ("EC_ABORT_ON_WARN", flag::ABORT_ON_WARN.into()),
        ("EC_WARNINGS_ARE_SHOWN", flag::WARNINGS_ARE_SHOWN.into()),
        ("EC_IN_ORDER", flag::IN_ORDER.into()),
        ("EC_TELL_PATHS", flag::TELL_PATHS.into()),
        ("EC_LATE_SETS", flag::LATE_SETS.into()),
        ("EC_UNKNOWN", crate::host::UNKNOWN as u64),
    ];
    numbers.iter().map(|(name, number)| format!("SAME({name}, {number}u);")).collect()
}

#[test]
#[should_panic(expected = "only on its own thread")]
fn later_is_no_number_of_an_error() {
    crate::host::now(LATER);
}

#[test]
fn the_header_has_the_same_structs_and_numbers() {
    let head = "#include \"eval_core.h\"\n#define SAME(a, b) _Static_assert((a) == (b), #a)\n";
    let text = [head, &structs().join("\n"), "\n", &numbers().join("\n"), "\n"].concat();
    let header = concat!(env!("CARGO_MANIFEST_DIR"), "/../embed");
    // Rust needs this program, too: it links with it.
    let mut compiler = Command::new("cc")
        .args(["-std=c11", "-fsyntax-only", "-x", "c", "-I", header, "-"])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("there is a C compiler");
    compiler.stdin.take().unwrap().write_all(text.as_bytes()).unwrap();
    let output = compiler.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
}
