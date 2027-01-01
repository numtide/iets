"""Faults on purpose for run.py: a name, the test that finds it, and (file in crates, text, other text) for each change.

A test is one of these. `ways*8` runs up to 8 times, for a fault that only some runs show.
  ways NAME..        programs of ../ways, in all ways
  checked NAME..     the same in a build that looks at each word of the heap after a collection
  garbage NAME..     programs of ../garbage
  quick PART..       parts of ../quick.sh
  stress PART..      the same with a collection at each safe point
  threads PART..     the same with 8 threads, small tasks, and a collection at each third safe point
  random TOOL COUNT  a tool of ../random
  host PART..        parts of ../host/run.sh, with a collection and a look for dead numbers at each place where one is possible
  unit PACKAGE ..    unit tests: the arguments of `cargo test -p`
  names              ../names.sh
  order PACKAGE TEST..   unit tests of ../sanitize.sh order, for a wrong order of memory accesses
  none               no test finds it. The comment has the reason
A fault whose text is not in the source any more is BAD: write it again for the new source, or take it out with the code that it was in.
"""
import collections

Fault = collections.namedtuple("Fault", "test edits")
FAULTS = {}


def fault(name, test, *edits):
    FAULTS[name] = Fault(test, edits)


fault("sep-unnamed", "ways separator-of-computed-texts",
      ("eval/src/builtins/strings.rs", "append(vm.text_of(vm.kept(places.separator)), &mut text.after);",
       "append(vm.text_of(separator), &mut text.after);"))
fault("long-unnamed", "ways separator-of-computed-texts",
      ("eval/src/collect.rs", "collector.handles.words().chain(&mut collector.kept)",
       "collector.handles.words().chain(&mut [NULL; 0])"))
fault("catattrs-unnamed", "ways error-at-the-end forgotten-trace forgotten-function",
      ("eval/src/builtins/sets.rs", "[list], [found]",
       "[list], []"))
fault("closure-keys-unnamed", "stress builtins",
      ("eval/src/builtins/lists.rs", "        self.found.places(add);\n        self.keys.places(add);\n",
       "        self.found.places(add);\n"))
fault("seen-unnamed", "stress semantics",
      ("eval/src/ops.rs", "[], [self.open, self.seen]",
       "[], [self.open]"))
fault("aliases-old", "ways alias-of-an-alias",
      ("eval/src/collect/tables.rs", "        aliases.move_words(renew);\n",
       ""))
fault("team-old", "threads builtins lang-iets",
      ("eval/src/collect/tables.rs", "        par.team.move_words(renew);\n",
       ""))
fault("removals-old", "ways results-with-new-tables searches-after-garbage",
      ("eval/src/collect/tables.rs", "        shapes.forget_lists();\n",
       ""),
      ("eval/src/shape.rs", "        self.forget_lists();\n        self.forget_plans();\n",
       "        self.forget_plans();\n"))
fault("origins-old", "stress semantics",
      ("eval/src/collect/tables.rs", "        origins.move_lists(renew);\n",
       ""))
# The thunk always lies before the fence, because only a native call runs while an error is on its way.
fault("cycle-old", "none",
      ("eval/src/collect/tables.rs", "        error.move_words(renew);\n",
       "        let _ = Errors::move_words;\n"))
fault("failures-old", "unit nixeval --lib a_failed_thunk_gets_its_recipe_back",
      ("eval/src/collect/tables.rs", "        par.failed.retain_mut(|failure| renew(failure.thunk).map(|thunk| failure.thunk = thunk).is_some());\n",
       ""))
fault("texts-old", "stress builtins",
      ("eval/src/by_word.rs", "            *text = renew(*text).unwrap_or(0);\n",
       "            let _ = renew(*text);\n"))
fault("searches-old", "ways searches-after-garbage",
      ("eval/src/by_word.rs", "        searches.iter_mut().for_each(|found| found.overlay = 0);\n",
       "        let _ = searches;\n"))
fault("hashes-old", "ways hashes-after-garbage",
      ("eval/src/by_word.rs", "        hashes.clear();\n",
       "        let _ = hashes;\n"))
fault("stack-dirty", "checked*2 error-at-the-end",
      ("eval/src/collect.rs", "            clean_stack(&slide, segment, machine.sp, &roots);\n",
       "            let _ = (segment, clean_stack as unsafe fn(_, _, _, _));\n"))
fault("owner-free", "unit nixeval --lib an_old_view_keeps_a_new_owner",
      ("eval/src/collect/old.rs", "            if let Some(owner) = owner_of_view(object) {\n                self.root(owner);",
       "            if false && let Some(owner) = owner_of_view(object) {\n                self.root(owner);"))
fault("view-edge", "ways growing-with-garbage",
      ("eval/src/heap/views.rs", "if before != 0 && start as usize != first || after != 0 && end as usize != first + view.len {",
       "if before != 0 && start as usize != first {"))
# The next three are faults that another program had. They gave wrong values and no error.
fault("empty-plan", "quick semantics",
      ("eval/src/shape.rs", "        self.all.plan_of.get(pair(a, b))\n",
       "        self.all.plan_of.get(pair(a, b)).or((a | b == 0).then_some(0))\n"))
fault("layers-plan", "quick semantics",
      ("eval/src/set.rs", "const NO_SHAPE: u32 = 0xFFFF_FFFE;",
       "const NO_SHAPE: u32 = 0xFFFF_FFFF;"),
      ("eval/src/table.rs", "Entry { high: u32::MAX, low: 0, value: 0 }",
       "Entry { high: u32::MAX, low: u32::MAX, value: 0 }"))
fault("concat-in-stack", "quick semantics",
      ("eval/src/ops.rs", "                self.heap.join_lists(&[left, right])\n",
       "                let place = unsafe { &mut *(self.machine.sp.add(16) as *mut [Word; 2]) };\n"
       "                *place = [left, right];\n"
       "                self.heap.join_lists(place)\n"))
fault("union-without-last", "quick semantics",
      ("eval/src/shape.rs", "self.all.union_of.get(shapes).copied()",
       "self.all.union_of.iter().find(|(known, _)| known.len() == shapes.len() && known[1..] == shapes[1..]).map(|(_, &shape)| shape)"))
fault("map-to-the-end", "unit native",
      ("native/src/files.rs", "Ok((all, &all[..mapped]))",
       "Ok((all, all))"))
fault("links-at-once", "unit native below",
      ("native/src/below.rs", "libc::RESOLVE_BENEATH | libc::RESOLVE_NO_SYMLINKS", "libc::RESOLVE_BENEATH"))
fault("links-by-parts", "unit native below",
      ("native/src/below.rs", "flags | O_NOFOLLOW | O_CLOEXEC", "flags | O_CLOEXEC"))
fault("view-race", "ways two-ends-at-once",
      ("eval/src/heap/views.rs", "} else if !par::change_both(buffer.add(USED), both(start, end), used) {\n                return Growth::Copy(1);\n            }",
       "} else {\n                (buffer.add(USED) as *mut u64).write(used);\n            }"))
fault("literals-stay", "stress review",
      ("eval/src/ops.rs", "        for (cell, recipe) in self.ops.evaluated.drain(..) {\n            self.heap.set_recipe(cell, recipe);\n        }",
       "        self.ops.evaluated.clear();"))
# Only `sanitize.sh thread` finds it: the processors of this kind never change the order of two writes.
fault("relaxed", "none",
      ("eval/src/par.rs", "store(word, Ordering::Release)",
       "store(word, Ordering::Relaxed)"))
# It costs only time.
fault("tasks-stay", "none",
      ("eval/src/slow.rs", "                        self.par.team.drop_tasks(top.fp);\n",
       ""))
fault("depth-guess", "ways*8 depth-of-many-items",
      ("eval/src/height.rs", "        is_low\n            || self.has_calls_for",
       "        is_low\n            || true\n            || self.has_calls_for"))
# A helper never uses its old errors.
fault("helper-keeps", "none",
      ("eval/src/collect/pause.rs", "            self.error = Errors::new();\n",
       "            let _ = Errors::new;\n"))
fault("back-tables", "checked results-with-new-tables",
      ("eval/src/collect/results.rs", "        self.move_tables(&|word| copy.old_word(word));\n",
       "        let _ = Copy::old_word;\n"))
fault("back-messages", "ways message-after-many-results",
      ("eval/src/collect/results.rs", "            && messages::count() == copy.messages\n",
       "            && copy.messages < usize::MAX\n"))
fault("back-cells", "checked results-with-new-tables",
      ("eval/src/collect/results.rs", "        self.files.renew_cells(&mut self.heap, |word| copy.has(word));\n",
       ""))
fault("failed-swap", "unit nixeval --lib a_failed_thunk_gets_its_recipe_back",
      ("eval/src/collect/pause.rs", "        for failure in &mut self.par.failed {\n            unsafe {",
       "        for failure in self.par.failed.iter_mut().take(0) {\n            unsafe {"))
fault("identity-lost", "stress builtins",
      ("eval/src/heap.rs", "1 << Kind::Path as u32 | 1 << Kind::Big as u32;",
       "1 << Kind::Path as u32 | 1 << Kind::Big as u32 | 1 << Kind::Lambda as u32;"))
fault("try-unmarked", "ways caught-after-garbage",
      ("eval/src/collect.rs", "record::TRY | record::CONTEXT | record::FUNCTOR => {",
       "record::TRY => false,\n                record::CONTEXT | record::FUNCTOR => {"))
fault("handles-free", "stress builtins",
      ("eval/src/collect.rs", "collector.handles.words().chain(&mut collector.kept)",
       "collector.handles.words().take(0).chain(&mut collector.kept)"))
fault("origin-unkept", "ways origin-of-a-shown-set origin-of-a-text",
      ("eval/src/collect.rs", "Place::Attribute(origin, _) | Place::Set(origin, _) = place {\n                    marker.origin(origin);\n",
       "Place::Attribute(origin, _) | Place::Set(origin, _) = place {\n                    _ = origin;\n"))
fault("copy-stale", "ways results-that-move-the-copy",
      ("eval/src/collect.rs", "        self.drop_copy_after(fence);\n",
       ""))
fault("scoped-helper", "unit nixeval --lib a_helper_gives_scoped_import_back",
      ("eval/src/files.rs", "        if self.is_helper() {\n            // The names",
       "        if false {\n            // The names"))
fault("elem-once", "unit nixeval --lib builtins::lists",
      ("eval/src/builtins/lists.rs", "        is_known = word != Some(HOLE) || was_done && vm.collections() == collections;",
       "        is_known = word != Some(HOLE) || was_done && vm.collections() == collections || true;"))
fault("elem-forced", "unit nixeval --lib builtins::lists",
      ("eval/src/builtins/lists.rs", "        is_known = word != Some(HOLE) || was_done && vm.collections() == collections;",
       "        is_known = word != Some(HOLE) || vm.collections() == collections;"))
# It counts only if another thread makes the symbol between two instructions.
fault("elem-collected", "none",
      ("eval/src/builtins/lists.rs", "        is_known = word != Some(HOLE) || was_done && vm.collections() == collections;",
       "        is_known = word != Some(HOLE) || was_done || collections == u64::MAX;"))
fault("floor-only-main", "ways alias-of-an-alias caught-after-garbage",
      ("eval/src/collect.rs", "        self.collector.floor = if is_shared { self.heap.ends_at_start::<true>().words() } else { self.heap.own_ends() };\n",
       ""))
fault("hull-end", "ways growing-with-garbage error-at-the-end",
      ("eval/src/collect/cut.rs", "*shown = shown.start.min(units.start)..shown.end.max(units.end);",
       "*shown = shown.start.min(units.start)..units.end;"))
fault("cut-live", "ways list-that-its-items-need",
      ("eval/src/collect/cut.rs", "if objects.has(owner) {",
       "if objects.has(owner) && false {"))
fault("list-units", "ways growing-with-garbage error-at-the-end",
      ("eval/src/collect/slide.rs", "{ 8 } else { 2 };",
       "{ 8 } else { 1 };"))
# It can only keep more: `clean_stack` removes the old words.
fault("join-uses", "none",
      ("eval/src/collect/uses.rs", "*slot &= other",
       "*slot |= other"))
# The code of the condition reads the same names, so the body has their uses already.
fault("assert-names", "none",
      ("eval/src/collect/uses.rs", "self.scope(code, assert.scope, assert.level, open, found);",
       "let _ = (assert.scope, assert.level);"))
fault("wide-slots", "unit nixeval --lib a_slot_with_a_large_number_counts",
      ("eval/src/collect/uses.rs", "if code.word(pc) & 0xFF == op::WIDE {",
       "if false && code.word(pc) & 0xFF == op::WIDE {"))
# It counts only for a mapped set in the old part whose parts several threads made. No program was found.
fault("old-source", "none",
      ("eval/src/collect/old.rs", "self.old_source(object.add(words - 2));",
       ""))
# No program was found, also not in a build with checks.
fault("frame-words", "none",
      ("eval/src/collect/old.rs", "if is_mixed && kind == Kind::Frame as u8 {",
       "if false && is_mixed && kind == Kind::Frame as u8 {"))
fault("crossings", "unit nixeval --lib only_new_and_crossing_pieces_are_mixed",
      ("eval/src/collect/old.rs", "let crossing = pieces.into_iter().filter(|piece| piece.crosses.load(Ordering::Relaxed));",
       "let crossing = pieces.into_iter().filter(|piece| piece.crosses.load(Ordering::Relaxed) && !piece.is_mixed);"))
fault("late-fences", "unit nixeval --lib only_new_and_crossing_pieces_are_mixed",
      ("eval/src/collect/old.rs", "self.0.retain(|known| known.fence.objects <= fence.objects && known.fence.thunks <= fence.thunks);",
       "let _ = fence;"))
fault("reader-unmarked", "ways origin-in-a-reader",
      ("eval/src/collect/mark.rs", "if self.ground.readers.contains(&Self::read(words)) {",
       "if false && self.ground.readers.contains(&Self::read(words)) {"))
# No program was found, also not with `scopedImport` in each of 60 results.
fault("floor-ignored", "none",
      ("eval/src/collect/results.rs", "&& (floor.objects <= copy.ends.objects && floor.thunks <= copy.ends.thunks)",
       "&& (floor.objects <= copy.ends.objects && floor.thunks <= copy.ends.thunks || true)"))
fault("open-words", "ways derivations-again equal-derivations",
      ("eval/src/collect/results.rs", "                .all(|w| copy.has(w))\n",
       "                .all(|w| copy.has(w) || true)\n"))
fault("aliases-once", "ways alias-of-an-alias",
      ("eval/src/collect.rs", "while marker.aliases(aliases) {",
       "if marker.aliases(aliases) {"))
fault("message-below-the-records", "ways literals-in-a-message",
      ("eval/src/slow.rs", "        self.slow.unsaid = Some(Unsaid::Selection(value));\n", "        self.fail_type(\"a set\", value);\n"))
fault("sides-old", "ways equal-with-garbage",
      ("eval/src/equal.rs", "b: self.arg(operands, 1), place: sides.place }",
       "b: sides.b, place: sides.place }"))
fault("sides-of-before", "ways equal-inside-of-equal",
      ("eval/src/equal.rs", "                    self.safe_point_now(caller, [], &mut []);\n                }\n                Sides",
       "                    self.safe_point_now(caller, [], &mut []);\n                } else {\n                    return sides;\n                }\n                Sides"))
fault("comparisons-unnamed", "ways equal-with-garbage",
      ("eval/src/collect.rs", "            ops.running.places(&mut |place| marker.root(place));\n",
       "            _ = &ops.running;\n"))
fault("literal-names", "ways names-that-go-away",
      ("eval/src/collect.rs", "literals.iter().map(|literal| literal.shape)",
       "literals.iter().map(|_| crate::shape::EMPTY)"))
fault("old-names", "ways names-that-go-away",
      ("eval/src/collect/old.rs", "                    self.ground.note_shape(shape);\n",
       "                    let _ = shape;\n"))
fault("old-readers", "ways positions-of-pairs",
      ("eval/src/collect/old.rs", "} else if self.ground.frees_shapes() && self.ground.readers",
       "} else if false && self.ground.readers"))
fault("plans-stay", "ways names-that-go-away positions-that-come-again results-with-new-tables",
      ("eval/src/shape.rs", "        self.forget_lists();\n        self.forget_plans();\n",
       "        self.forget_lists();\n"))
fault("helper-plans", "ways*4 names-that-go-away positions-that-come-again positions-of-pairs",
      ("eval/src/collect/pause.rs", "            self.shapes.forget_plans();\n",
       ""))
fault("steps-old", "ways errors-that-wait error-that-waited",
      ("eval/src/error.rs", "        lasts.extend(self.waiting.iter_mut().map(|waiting| &mut waiting.last));\n",
       ""))
fault("waiting-errors", "unit nixeval --lib a_collection_frees_the_errors_that_nobody_has",
      ("eval/src/error.rs", " && !is_waiting()",
       " && (true || is_waiting())"))
# The thunk fails again, and the program makes the same error in a second pass. `ways error-asked-again` has the state `again` then.
fault("failed-errors", "none",
      ("eval/src/collect.rs", "failed.for_each(|failure| ground.note_failure(failure.second));",
       "failed.for_each(|_| ());"))
# No native code was found that has the shape of a dead object while a function runs.
fault("native-names", "none",
      ("eval/src/collect.rs", "shape < births.shapes || is_used(&of_shapes, shape)",
       "is_used(&of_shapes, shape)"))
# It costs only memory: no shape gets the number of a dead one.
fault("pattern-plans", "none",
      ("eval/src/collect.rs", "            self.slow.forget_plans();\n",
       ""))
fault("no-wait", "ways two-ends-at-once error-at-the-end",
      ("eval/src/collect/slide.rs", "par::wait_until(|| done.is_done(needed));",
       "let _ = needed;"))
fault("levels-stay", "ways sets-with-a-cycle",
      ("eval/src/ops.rs", "return self.known_lists_eq(a, b, levels.checked_sub(1)?);",
       "return self.known_lists_eq(a, b, levels);"))
fault("rest-empty", "unit nixeval --lib each_rest_of_a_part_is_an_object",
      ("eval/src/heap.rs", "2 => write_pair(object, header(Kind::List, 1), EMPTY_LIST),",
       "2 => {}"))
fault("borders-stay", "garbage list-live",
      ("eval/src/collect.rs", "collector.borders.retain(|border| border.objects <= fence.objects);",
       ""))
fault("queue-open", "garbage list-live",
      ("eval/src/par/schedule.rs", "self.queue.is_closed = self.is_pause();\n        self.queue.show(&self.signs);\n    }\n\n    /// Lets the helpers work",
       "self.queue.is_closed = false;\n        self.queue.show(&self.signs);\n    }\n\n    /// Lets the helpers work"))
fault("handlers-stay", "unit native",
      ("native/src/fault.rs", "if now.sa_sigaction == on_fault as Handler as usize {",
       "if true || now.sa_sigaction == on_fault as Handler as usize {"))
fault("signal-inside", "unit native",
      ("native/src/fault.rs", "unsafe { (*self.info).si_code <= 0 &&",
       "unsafe { false && (*self.info).si_code <= 0 &&"))
fault("stack-unguarded", "unit native",
      ("native/src/fault.rs", "if area.is_null() || unsafe { vm::protect(area, vm::PAGE) }.is_err() {",
       "if area.is_null() {"))
fault("two-evaluations", "unit native",
      ("native/src/host/desk.rs", "if IS_USED.swap(true, SeqCst) {",
       "if IS_USED.swap(true, SeqCst) && false {"))
fault("regex-forgets", "unit nixeval --lib what_the_matcher_remembers_changes_no_match",
      ("eval/src/regex/run.rs", "self.finished.insert(state, matches != self.matches);",
       "self.finished.insert(state, matches != self.matches && false);"))
fault("regex-remembers-nothing", "random regexes 300",
      ("eval/src/regex/run.rs", "if self.finished.len() >= self.limits.most_finished {",
       "if self.finished.len() >= 1 {"))
fault("early-shown", "random messages 400",
      ("eval/src/gen.rs", "if self.is_early(cell) {\n            self.note_order(\"whether Nix",
       "if false && self.is_early(cell) {\n            self.note_order(\"whether Nix"),
      ("eval/src/gen.rs", "if let Some(value) = self.heap.done(cell) {", "if let Some(value) = self.heap.settled(cell) {"))
fault("message-of-a-failure", "ways messages-before-an-error",
      ("eval/src/early.rs", "self.par.has_skipped |= self.early.said > start;", "_ = start;"))
fault("helper-for-a-text", "ways messages-in-the-text-of-an-error",
      ("eval/src/offer.rs", "while !self.par.stays_alone && self.start_helper() {}", "while self.start_helper() {}"))
fault("trace-of-a-number", "random messages 400",
      ("eval/src/builtins/basics.rs", "} else if !vm.print_scalar(value, &mut text) {", "} else if vm.knows_order() || !vm.print_scalar(value, &mut Vec::new()) {"))
fault("message-of-a-guess", "names",
      ("eval/src/early.rs", "map_or(steps.len(), |last| last + 1)",
       "map_or(steps.len(), |_| steps.len())"))
fault("walk-in-any-order", "names",
      ("eval/src/early.rs", "self.put_in_order(&mut steps, |step| step.name);", ""))
fault("name-of-a-helper", "names",
      ("eval/src/early.rs", "Effect::Name(name) => _ = self.note_name(name),",
       "Effect::Name(_) => {}"))
fault("turn-for-others", "unit nixeval --lib a_thread_for_the_main_thread_gets_the_next_turn",
      ("eval/src/par/schedule.rs", "        if let Some(next) = self.take_needed() {\n            self.hand(next, area);\n            return self.show(signs);\n        }\n", ""))
fault("hole-twice", "unit nixeval --lib two_threads_that_fill_a_hole_have_one_cell",
      ("eval/src/set.rs", "            par::fill(object.add(SLOTS + i as usize), cell)\n",
       "            par::publish(object.add(SLOTS + i as usize), cell);\n            cell\n"))
fault("rest-skipped", "unit nixeval --lib a_stopped_task_goes_on_with_the_same_cell",
      ("eval/src/offer.rs", "true => Task { next: i, stops, ..*task },",
       "true => Task { next: i + 1, stops, ..*task },"))
fault("share-large", "unit nixeval --lib helpers_have_a_small_part_of_the_memory",
      ("eval/src/ahead.rs", "{ used / 2 } else { 2 * used }", "{ used / 2 } else { 200 * used }"),
      ("eval/src/ahead.rs", "cell + more <= CELL_AHEAD + used", "cell + more <= 100 * CELL_AHEAD + used"))
fault("copy-dirty", "unit nixeval --lib the_words_after_a_new_set_are_clean",
      ("eval/src/set.rs", "        (to as *mut [u32; 8]).write_unaligned([0; 8]);\n", ""))
fault("rest-dirty", "unit nixeval --lib one_thread_alone_has_clean_words_after_its_end",
      ("eval/src/team.rs", "        self.heap.clean_rest();\n", ""))
fault("names-full", "unit nixeval --lib a_full_table_says_so",
      ("eval/src/quick/names.rs", "            self.entries[..=self.mask].fill(UNUSED);\n            (self.count, self.is_full) = (0, true);\n",
       "            self.is_full = true;\n"))
fault("grammar-asks-nothing", "ahead calls import-large-set",
      ("eval/src/lex.rs", "if self.next >= self.ask as usize {", "if false && self.next >= self.ask as usize {"))
fault("host-early-after-errors", "host many-errors",
      ("eval/src/run.rs", "if (MANY || AFTER) && !self.may_use::<HELPER>($thunk, $state, cs) {", "if MANY && !self.may_use::<HELPER>($thunk, $state, cs) {"))
fault("host-with-at-an-old-place", "host many-errors",
      ("eval/src/slow.rs", "None if !par::is_on() || self.heap.done(*place).is_none()", "None if self.heap.done(*place).is_none()"),
      ("eval/src/run.rs", "if par::has_early() { self.force_early(cell) } else { self.force_alone(cell) }",
       "if par::is_on() { self.force_early(cell) } else { self.force_alone(cell) }"))
fault("host-numbers-no-root", "host numbers",
      ("eval/src/host.rs", "            .words()\n            .chain(kept)",
       "            .words()\n            .take(0)\n            .chain(kept)"))
fault("host-cells-old", "host numbers",
      ("eval/src/host.rs", "new.map(|new| *word = new).or_else(",
       "new.map(|_| ()).or_else("))
fault("host-numbers-old", "host numbers collections",
      ("eval/src/host.rs", "numbers.filter_map(|(word, number)| Some((renew(word)?, number)))",
       "numbers.filter_map(|(word, number)| renew(word).map(|_| (word, number)))"))
fault("host-answers-old", "host answers",
      ("eval/src/host.rs", ".chain(self.calls.words())",
       ".chain(self.calls.words().take(0))"))
fault("host-value-early", "host numbers",
      ("eval/src/host.rs", "        lost.retain(|number| !self.host.cells.contains_key(number) && !self.host.arguments.contains(number));\n",
       ""),
      ("eval/src/host.rs", "or_else(|| Some(lost.push(id)).and(None)).is_some()",
       "or_else(|| Some(lost.push(id)).and(None)).inspect(|_| lost.push(id)).is_some()"))
fault("host-function-early", "host numbers",
      ("eval/src/host.rs", "        self.functions.retain_mut(|(function, id)| stays(*id, function));\n",
       "        self.functions.clear();\n"))
fault("host-error-early", "host numbers collections",
      ("eval/src/host/errors.rs", "raised.chain(kept).chain(self.host.calls.errors())",
       "raised.take(0).chain(kept).chain(self.host.calls.errors())"))
fault("host-numbers-stay", "host collections",
      ("eval/src/host.rs", "            self.host.own.release(released.values);\n",
       ""))
fault("host-errors-stay", "host collections",
      ("eval/src/host.rs", "        let errors = self.lost_errors();\n",
       "        let errors: Vec<u64> = Vec::new();\n"))
fault("host-value-loses", "unit nixeval --lib the_number_of_a_value_wins",
      ("eval/src/host/numbers.rs", "is_of_value(next.1) && !is_of_value(known.1)",
       "!is_of_value(next.1) && is_of_value(known.1)"))
fault("host-limit-pulled", "host collections",
      ("eval/src/depth.rs", "        let is_pulled = std::mem::take(&mut self.machine.is_pulled);\n        self.machine.limit.set(self.machine.first_record.wrapping_add(self.depth.limit));\n        self.set_pulled(is_pulled);\n",
       "        self.machine.limit.set(self.machine.first_record.wrapping_add(self.depth.limit));\n"))
fault("host-argument-early", "host numbers",
      ("eval/src/host.rs", " && !self.host.arguments.contains(number)", ""))
fault("names-overflow", "ways more-names-than-room",
      ("eval/src/quick/names.rs", "entry.defined.wrapping_add(1)", "entry.defined + 1"))
# `host small` does not find it any more: a goal is also at most half of what the heap can have (`most_in_memory`).
fault("one-goal-for-each-memory", "unit nixeval --lib a_part_of_the_memory_is_never_all_of_it",
      ("eval/src/sys.rs", "    bytes.min(most / 100 * percent)", "    _ = (most, percent);\n    bytes"))
fault("goal-for-half-a-result", "unit nixeval --lib a_collection_inside_of_a_large_result_does_not_make_the_heap_large",
      ("eval/src/collect/goal.rs", "let most = if is_inside { most.min(par::room_to_end()) } else { most };", "_ = is_inside;"))
fault("keeper-collects-often", "unit nixeval --lib a_program_that_keeps_most_of_its_heap_has_few_collections",
      ("eval/src/collect/goal.rs", "true if live > before / 2 => 4,", "true if live > before => 4,"))
fault("half-a-result-is-settled", "unit nixeval --lib a_collection_inside_of_a_large_result_does_not_make_the_heap_large",
      ("eval/src/collect/goal.rs", "is_inside && is_program || is_larger", "is_inside && is_program && false || is_larger"))
fault("caught-any-class", "host ignored",
      ("eval/src/host.rs", "            && self.error.current.class.is_caught()\n            && self.may_catch()", "            && self.may_catch()"))
# The main thread clears an error that `tryEval` caught, and it skips no step. So if it stops for the order, the error is of no class
# that Nix ignores. The condition is a second guard.
fault("caught-in-any-order", "none",
      ("eval/src/host.rs", "            && self.may_catch()\n        {\n            self.par.team.drop_tasks(given);",
       "        {\n            self.par.team.drop_tasks(given);"))
# `package/asked.py PACKAGE files` finds it. A Nix for each fault would take too long here, and the test host does not ask for this.
fault("text-in-read-only", "none",
      ("eval/src/added.rs", "Ok(self.options.read_only && self.is_given(path) && !self.host_has_object(path)?)", "Ok(false)"))
fault("condition-said-early", "ways literals-in-a-message-of-a-condition",
      ("eval/src/slow.rs", "        self.slow.unsaid = Some(Unsaid::Condition(value));\n",
       "        self.fail_type(\"a Boolean\", value);\n        self.error.set_place(Place::Caller);\n"))
# No program shows it: 20 divisions of a list, by a list or by 0, most of them inside of a comparison, with a collection at each safe point.
fault("div-not-saved", "none",
      ("eval/src/run.rs", "                                    save!();\n                                    try_acc!(self.divide(left, acc));",
       "                                    try_acc!(self.divide(left, acc));"))
fault("wait-without-end", "unit nixeval --lib the_main_thread_does_not_wait_for_a_result_without_an_end",
      ("eval/src/par/schedule.rs", "while self.has_results() && start.elapsed() < most && !native",
       "while self.has_results() && (true || start.elapsed() < most) && !native"))
# The program starts again in both cases, and it writes no message twice. Without the line, the first try only goes on for some time.
fault("after-warning-goes-on", "none",
      ("eval/src/hash.rs", "assuming '{}'\", digest.text(Format::Sri)));\n        self.go_on()?;\n",
       "assuming '{}'\", digest.text(Format::Sri)));\n"))
fault("messages-forgotten", "unit nixeval --lib a_message_comes_once_after_two_new_starts",
      ("eval/src/builtins/messages.rs", "        for message in std::mem::take(&mut self.now) {",
       "        self.before.clear();\n        for message in std::mem::take(&mut self.now) {"))
fault("guess-is-sure", "unit nixeval --lib a_helper_that_only_guesses_does_not_serve_the_main_thread",
      ("eval/src/par/schedule.rs", "let is_sure = |owner: &u32| guesses >> owner & 1 == 0;",
       "let is_sure = |owner: &u32| guesses >> owner & 1 == 0 || true;"))
# Only a race detector sees it, and only a host has such a table. No build here has both.
fault("given-without-lock", "none",
      ("eval/src/par.rs", "        let _lock = Guard(is_on().then(|| {\n            part.lock.lock(me);\n            &raw const part.lock\n        }));\n        // SAFETY: see above.",
       "        _ = me;\n        // SAFETY: see above."))
# The rest of the results is an ordinary task then. All answers are the same, and only the time is different.
fault("grown-loses-rest", "none",
      ("eval/src/offer.rs", "self.par.team.put_back(Task { next: i + 1, stops: 0, ..task });",
       "self.par.team.put_back(Task { next: i + 1, stops: 0, is_result: false, ..task });"))
fault("main-waits-for-a-lost-helper", "host abort",
      ("eval/src/par/schedule.rs", "            native::host::while_waiting();\n            let own = self.arrange(", "            let own = self.arrange("))
fault("next-session-before-the-end", "unit*40 native --test host asks_answers",
      ("native/src/host/desk.rs", "        finish();\n        // Not before", "        IS_ENDING.store(true, SeqCst);\n        finish();\n        // Not before"))
fault("asker-waits-for-a-lost-helper", "host abort",
      ("eval/src/par/schedule.rs", "            native::host::while_waiting();\n            let own", "            let own"))
fault("patience-for-all-guesses", "unit nixeval --lib the_main_thread_waits_for_many_short_guesses",
      ("eval/src/par/schedule.rs", "_ if guess == before => waited + STEP,", "_ if guess == before || true => waited + STEP,"))
fault("walk-has-nothing-left", "names",
      ("eval/src/early.rs", "Effect::Name(name) if self.ranks.has_in_log(name) => 1,", "Effect::Name(_) => 1,"),
      ("eval/src/early.rs", "Effect::Span(number) if table.is_used(table.span(number)) => 1,", "Effect::Span(_) => 1,"))
fault("open-spans-lost", "unit nixeval --lib a_pause_keeps_what_nobody_has_used",
      ("eval/src/effects.rs", "                short.open.push((at as u16, span));\n", "                short.heights[at] = height as u16;\n"))
fault("failures-run-again", "host after-error",
      ("eval/src/host.rs", "        self.keep_failures();\n", ""),
      ("eval/src/team.rs", "    pub(crate) fn keep_failures(", "    pub(crate) fn _keep_failures("))
fault("caught-runs-again", "unit nixeval --lib what_a_try_caught_does_not_run_again",
      ("eval/src/host.rs", "        self.fail_caught_again(&mut second);\n", ""),
      ("eval/src/team.rs", "    pub(crate) fn fail_caught_again(", "    pub(crate) fn _fail_caught_again("))
ORDER = "par::schedule::order::"
fault("order-stopped", "order native host::desk::tests::who_sees_the_limit_sees_the_reason",
      ("native/src/host/desk.rs", "    fence(Acquire);\n", "    let _ = fence;\n    let _ = Acquire;\n"))
fault("order-queue", f"order nixeval {ORDER}a_new_task_wakes_a_helper",
      ("eval/src/par/schedule.rs", "signs.room.store(if has_room { free } else { 0 }, Ordering::SeqCst);",
       "signs.room.store(if has_room { free } else { 0 }, Ordering::Release);"))
fault("order-key", f"order nixeval {ORDER}a_key_comes_with_its_value",
      ("eval/src/table.rs", "par::publish(&raw mut (*entry).high, (key >> 32) as u32);",
       "(*(&raw mut (*entry).high as *const std::sync::atomic::AtomicU32)).store((key >> 32) as u32, std::sync::atomic::Ordering::Relaxed);"))
fault("order-number", f"order nixeval {ORDER}a_number_comes_with_its_thing",
      ("eval/src/par.rs", "(*(p as *const AtomicU32)).load(Ordering::Acquire)",
       "(*(p as *const AtomicU32)).load(Ordering::Relaxed)"))
REAL = f"order nixeval {ORDER}real::"
fault("order-publish", f"{REAL}a_published_word",
      ("eval/src/par.rs", "(*(p as *const AtomicU32)).store(word, Ordering::Release)",
       "(*(p as *const AtomicU32)).store(word, Ordering::Relaxed)"))
fault("order-publish-both", f"{REAL}two_published_words",
      ("eval/src/par.rs", "(*(p as *const AtomicU64)).store(words, Ordering::Release)",
       "(*(p as *const AtomicU64)).store(words, Ordering::Relaxed)"))
fault("order-publish-address", f"{REAL}a_published_address",
      ("eval/src/par.rs", ".store(address, Ordering::Release)", ".store(address, Ordering::Relaxed)"))
fault("order-swap", f"{REAL}the_end_of_a_thunk_of_the_main_thread",
      ("eval/src/par.rs", ".swap(words, Ordering::SeqCst)", ".swap(words, Ordering::Acquire)"))
fault("order-change", f"{REAL}the_end_of_a_thunk_of_a_helper",
      ("eval/src/par.rs", "compare_exchange(old, new, Ordering::SeqCst, Ordering::SeqCst)",
       "compare_exchange(old, new, Ordering::Acquire, Ordering::Acquire)"))
fault("order-slot", f"{REAL}a_slot_that_gets_its_cell",
      ("eval/src/par.rs", "place.compare_exchange(start, word, Ordering::SeqCst, Ordering::SeqCst)",
       "place.compare_exchange(start, word, Ordering::Relaxed, Ordering::Relaxed)"))
fault("order-read-both", f"{REAL}two_published_words",
      ("eval/src/par.rs", "(*(p as *const AtomicU64)).load(Ordering::Acquire)",
       "(*(p as *const AtomicU64)).load(Ordering::Relaxed)"))
fault("order-unlock", f"{REAL}what_a_lock_protects",
      ("eval/src/par.rs", "            self.owner.store(0, Ordering::Release);", "            self.owner.store(0, Ordering::Relaxed);"))
fault("order-lock", f"{REAL}what_a_lock_protects",
      ("eval/src/par.rs", "while self.owner.compare_exchange(0, me + 1, Ordering::SeqCst, Ordering::SeqCst).is_err()",
       "while self.owner.compare_exchange(0, me + 1, Ordering::Relaxed, Ordering::Relaxed).is_err()"))
fault("order-queued", f"order nixeval {ORDER}a_new_task_wakes_a_helper",
      ("eval/src/par/schedule.rs", "if self.signs.room.load(Ordering::SeqCst) == 0 {",
       "if self.signs.room.load(Ordering::Relaxed) == 0 {"))
fault("question-over-the-end", "unit nixeval --lib a_question_or_the_end",
      ("eval/src/par/schedule.rs", "if asked == state || place.compare_exchange(state, asked, Ordering::SeqCst, Ordering::SeqCst).is_ok() {",
       "if asked == state || {\n            place.store(asked, Ordering::Relaxed);\n            true\n        } {"))
fault("two-in-one-room", "unit nixeval --lib two_joins_want_the_same_room",
      ("eval/src/heap/views.rs", "} else if !par::change_both(buffer.add(USED), both(start, end), used) {",
       "} else if {\n            (buffer.add(USED) as *mut u64).write(used);\n            false\n        } {"))
# The only reader outside of the lock is `all_units`, and `keep_image_if` ends all helpers before it. So another order changes nothing now.
fault("order-units", "none",
      ("eval/src/room.rs", "self.units.extend(units);\n        self.units_end.store(self.units.len(), Ordering::Release);",
       "self.units.extend(units);\n        self.units_end.store(self.units.len(), Ordering::Relaxed);"))
fault("order-jobs", "order nixeval collect::team::tests::jobs_that_end_together_are_done",
      ("eval/src/collect/team.rs", "self.jobs[job].store(true, Ordering::SeqCst);",
       "self.jobs[job].store(true, Ordering::Release);"))
fault("ahead-for-ever", "unit nixeval --lib a_collection_counts_what_is_live_of_the_work_ahead",
      ("eval/src/ahead.rs", "ended.bytes != 0 && !std::mem::replace(&mut ended.is_old, true)",
       "ended.bytes != 0"))
# Only the time shows it: the helpers rest too early in `nix-env -qaP --drv-path` for all packages.
fault("asked-part-lost", "none",
      ("eval/src/offer.rs", "if is_thunk(part) { part } else { cell }",
       "cell"))
fault("old-goal-outside", "unit nixeval --lib a_goal_after_a_look_at_nearly_all_is_right_for_all_code",
      ("eval/src/collect/goal.rs", "let place = if old <= self.least_old() { 0 } else { place };\n",
       ""))
fault("failure-two-times", "ways failed-chain-of-derivations",
      ("eval/src/drv/content.rs", "if has_failed && self.is_helper() {", "if has_failed && self.par.stopped {"))
fault("failure-of-another", "ways caught-failure-in-derivation",
      ("eval/src/drv/content.rs", "std::mem::replace(&mut self.drafts.has_failed, outer);", "self.drafts.has_failed;"))
fault("known-before-forget", "ways*8 messages-of-two-steps",
      ("eval/src/early.rs", "known.place >= self.early.last.max(self.early.start)", "known.place >= self.early.start"))
fault("steps-share-a-value", "ways*8 messages-of-two-steps",
      ("eval/src/early.rs", "            // A value that two steps use counts in both.\n            self.early.last = start;\n", ""))
fault("message-in-a-span", "ways*8 messages-of-values-from-others",
      ("eval/src/early.rs", "            if span.has_message {\n                self.early.said = self.early.size;\n            }\n", ""))
fault("place-with-effects", "ways*8 same-value-in-two-places",
      ("eval/src/ops.rs", "if !is_equal || self.early.size != before {\n            self.need_main()?;", "if !is_equal {\n            _ = before;\n            self.need_main()?;"))
fault("useless-comparison-says", "ways*8 messages-of-values-from-others",
      ("eval/src/ops.rs", "        self.forget_effects(before);\n        self.restore_literals();\n        if !self.knows_order() {\n            let size",
       "        self.restore_literals();\n        if !self.knows_order() {\n            let size"))
fault("noted-by-a-helper", "random messages 400",
      ("eval/src/rank.rs", "            self.note_name_ahead(name);\n            return true;",
       "            self.note_name_ahead(name);\n            self.ranks.set_noted(name);\n            return true;"))
fault("slots-forgotten", "ways*8 messages-of-values-from-others",
      ("eval/src/ops.rs", "            if self.forget_effects(effects) {\n                slots = (0..self.shapes.size(shape)).collect();\n            }", "            self.forget_effects(effects);"))
fault("task-of-a-root-stays", "unit nixeval --lib a_pause_keeps_the_tasks_for_live_values",
      ("eval/src/par/schedule.rs", "task.is_kept || task.root == 0 && stays(task)", "task.is_kept || stays(task)"))
fault("search-for-each-name", "unit nixeval --lib many_names_need_few_searches",
      ("eval/src/rank.rs", "if order.searches > FEW && order.unknown.len() > FEW {", "if false && order.searches > FEW {"))
fault("useless-and-alone", "unit nixeval --lib useless_guesses_count_together",
      ("eval/src/par/schedule.rs", "let all = waited + useless.time(signs);", "let all = waited;"))
fault("empty-heap-is-full", "unit nixeval --lib what_a_collection_left_empty_is_free_for_helpers",
      ("eval/src/sys.rs", "own.saturating_add(bytes).saturating_sub(kept)", "own.saturating_add(bytes)"))
fault("no-memory-ends-one-helper", "unit nixeval --lib no_helper_takes_a_task_when_one_found_no_memory",
      ("eval/src/par/schedule.rs", "        self.signs.heap.store(0, Ordering::Relaxed);\n    }\n\n    pub fn has_room", "    }\n\n    pub fn has_room"))
fault("sweep-forgets-the-new-part", "ways messages-of-helpers messages-of-two-steps",
      ("eval/src/collect/mark.rs", "                self.spans.push(number);\n", ""))
fault("sweep-forgets-the-old-part", "ways messages-of-helpers messages-of-two-steps",
      ("eval/src/collect/mark.rs", "            self.spans.extend(span_in(state));\n", "            _ = span_in(state);\n"))
fault("sweep-forgets-a-span-in-a-span", "unit nixeval --lib a_sweep_keeps_what_live_thunks_need",
      ("eval/src/effects.rs", "                        if !has_bit(&self.spans, number as usize) {\n                            self.add_span(number);\n                        }\n", "                        _ = number;\n"))
fault("span-from-before-a-sweep", "ways messages-of-helpers messages-of-two-steps",
      ("eval/src/early.rs", "            (self.next, self.end, self.last_span) = (0, 0, None);\n            self.known.fill(Known::default());\n", ""))
