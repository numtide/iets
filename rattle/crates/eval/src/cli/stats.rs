//! The counters of `--stats`: a line `NAME VALUE` for each of them.

use std::fmt::Write;

#[cfg(feature = "stats")]
use nixeval::code::OPERATIONS;
use nixeval::vm::Vm;

pub fn text(vm: &mut Vm) -> String {
    let (object_bytes, thunk_bytes) = vm.heap.used();
    let counters = [
        ("files", vm.files.len()),
        ("source-bytes", (0..vm.files.len()).map(|f| vm.files.text(f as u32).len()).sum()),
        ("symbols", vm.syms.len()),
        ("shapes", vm.shapes.len()),
        ("bodies", vm.code.bodies.len() as usize),
        ("late-values", vm.code.lates.len() as usize),
        ("late-values-made", late_values_made(vm)),
        ("code-bytes", vm.code.len() * 4),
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

/// Each one has a unit of code of its own.
fn late_values_made(vm: &Vm) -> usize {
    vm.code.units.all().iter().filter(|unit| unit.late != nixeval::word::NONE).count()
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
