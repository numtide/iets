//! The counters of `--stats`: a line `NAME VALUE` for each of them.

use std::fmt::Write;

#[cfg(feature = "stats")]
use nixeval::code::OPERATIONS;
use nixeval::code::table;
use nixeval::vm::Vm;

pub fn text(vm: &mut Vm) -> String {
    let (object_bytes, thunk_bytes) = vm.heap.used();
    let ends = vm.code.all_ends();
    let (loaded, refused) = vm.files_of_image();
    let (names_loaded, names_read) = vm.lists_of_names();
    let counters = [
        ("files", vm.files.len()),
        ("source-bytes", (0..vm.files.len()).map(|f| vm.files.text(f as u32).len()).sum()),
        ("symbols", vm.syms.len()),
        ("shapes", vm.shapes.len()),
        ("bodies", ends[table::BODIES] as usize),
        ("late-values", ends[table::LATES] as usize),
        ("late-values-made", vm.code.late_values_made()),
        ("loaded-files", loaded as usize),
        ("refused-files", refused as usize),
        ("names-loaded", names_loaded),
        ("names-read", names_read),
        ("code-bytes", ends[table::WORDS] as usize * 4),
        ("object-bytes", object_bytes),
        ("thunk-bytes", thunk_bytes),
        ("derivations", vm.drvs.count as usize),
        ("derivation-bytes", vm.drvs.bytes as usize),
    ];
    let mut text = String::new();
    for (name, value) in counters.into_iter().chain(vm.table_bytes()) {
        let _ = writeln!(text, "{name} {value}");
    }
    event_counters(vm, &mut text);
    text
}

#[cfg(not(feature = "stats"))]
fn event_counters(_vm: &Vm, _text: &mut String) {}

/// These cost time, so they exist only with the feature `stats`.
#[cfg(feature = "stats")]
fn event_counters(vm: &Vm, text: &mut String) {
    let counts = &vm.heap.counts;
    let counters = [
        ("thunks", counts.thunks),
        ("applications", counts.applications),
        ("sets", counts.sets),
        ("frames", counts.frames),
        ("frames-moved", counts.promoted),
        ("updates", counts.updates),
        ("overlays", counts.overlays),
        ("cache-misses", counts.cache_misses),
    ];
    for (name, value) in counters {
        let _ = writeln!(text, "{name} {value}");
    }
    const STEPS: [&str; 6] = ["enter", "run", "force", "return", "apply", "fail"];
    for (name, value) in STEPS.iter().zip(counts.steps) {
        let _ = writeln!(text, "step-{name} {value}");
    }
    for (operations, count) in &counts.operations {
        let names = operations.map(|number| OPERATIONS.get(number as usize).map_or("-", |operation| operation.name));
        let _ = writeln!(text, "operations-{} {count}", names.join("-"));
    }
}
