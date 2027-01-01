/**
 * @file
 *
 * The place of each field of `eval_core.h`, as the core has it. The core has the same test, `native::host::layout`. At
 * the start, both sides compare only the version and the sizes, so a change here needs a new `EC_VERSION`.
 */

#include "eval_core.h"

#define SIZE(type, size) static_assert(sizeof(type) == size)
#define FIELD(type, field, offset, size) static_assert(offsetof(type, field) == offset && sizeof(type::field) == size)

static_assert(EC_VERSION == 13);

SIZE(ec_text, 16);
FIELD(ec_text, data, 0, 8);
FIELD(ec_text, size, 8, 8);

SIZE(ec_ref, 16);
FIELD(ec_ref, id, 0, 8);
FIELD(ec_ref, side, 8, 4);
FIELD(ec_ref, zero, 12, 4);

SIZE(ec_attr, 32);
FIELD(ec_attr, name, 0, 4);
FIELD(ec_attr, zero, 4, 4);
FIELD(ec_attr, pos, 8, 8);
FIELD(ec_attr, value, 16, 16);

SIZE(ec_formal, 16);
FIELD(ec_formal, name, 0, 4);
FIELD(ec_formal, has_default, 4, 4);
FIELD(ec_formal, pos, 8, 8);

SIZE(ec_function, 56);
FIELD(ec_function, code, 0, 8);
FIELD(ec_function, name, 8, 4);
FIELD(ec_function, argument, 12, 4);
FIELD(ec_function, has_formals, 16, 4);
FIELD(ec_function, has_ellipsis, 20, 4);
FIELD(ec_function, formal_count, 24, 8);
FIELD(ec_function, formals, 32, 8);
FIELD(ec_function, doc_begin, 40, 8);
FIELD(ec_function, doc_end, 48, 8);

SIZE(ec_value, 104);
FIELD(ec_value, kind, 0, 4);
FIELD(ec_value, tree, 4, 4);
FIELD(ec_value, self, 8, 16);
FIELD(ec_value, pos, 24, 8);
FIELD(ec_value, number, 32, 8);
FIELD(ec_value, real, 40, 8);
FIELD(ec_value, text, 48, 16);
FIELD(ec_value, count, 64, 8);
FIELD(ec_value, contexts, 72, 8);
FIELD(ec_value, items, 80, 8);
FIELD(ec_value, attrs, 88, 8);
FIELD(ec_value, function, 96, 8);

SIZE(ec_trace, 32);
FIELD(ec_trace, text, 0, 16);
FIELD(ec_trace, pos, 16, 8);
FIELD(ec_trace, always, 24, 4);
FIELD(ec_trace, zero, 28, 4);

SIZE(ec_error, 96);
FIELD(ec_error, error_class, 0, 4);
FIELD(ec_error, status, 4, 4);
FIELD(ec_error, is_from_expression, 8, 4);
FIELD(ec_error, zero, 12, 4);
FIELD(ec_error, origin, 16, 8);
FIELD(ec_error, text, 24, 16);
FIELD(ec_error, pos, 40, 8);
FIELD(ec_error, trace_count, 48, 8);
FIELD(ec_error, traces, 56, 8);
FIELD(ec_error, suggestion_count, 64, 8);
FIELD(ec_error, suggestions, 72, 8);
FIELD(ec_error, distances, 80, 8);
FIELD(ec_error, copy_of, 88, 8);

SIZE(ec_message, 48);
FIELD(ec_message, kind, 0, 4);
FIELD(ec_message, zero, 4, 4);
FIELD(ec_message, text, 8, 16);
FIELD(ec_message, pos, 24, 8);
FIELD(ec_message, trace_count, 32, 8);
FIELD(ec_message, traces, 40, 8);

SIZE(ec_values, 48);
FIELD(ec_values, force, 0, 8);
FIELD(ec_values, call, 8, 8);
FIELD(ec_values, look, 16, 8);
FIELD(ec_values, name, 24, 8);
FIELD(ec_values, error, 32, 8);
FIELD(ec_values, release, 40, 8);

SIZE(ec_object, 136);
FIELD(ec_object, kind, 0, 4);
FIELD(ec_object, is_filtered, 4, 4);
FIELD(ec_object, path, 8, 16);
FIELD(ec_object, text, 24, 16);
FIELD(ec_object, source, 40, 16);
FIELD(ec_object, reference_count, 56, 8);
FIELD(ec_object, references, 64, 8);
FIELD(ec_object, kept_count, 72, 8);
FIELD(ec_object, kept, 80, 8);
FIELD(ec_object, is_early, 88, 4);
FIELD(ec_object, masked_kind, 92, 4);
FIELD(ec_object, source_size, 96, 8);
FIELD(ec_object, source_hash, 104, 16);
FIELD(ec_object, masked, 120, 16);

SIZE(ec_read, 24);
FIELD(ec_read, kind, 0, 4);
FIELD(ec_read, zero, 4, 4);
FIELD(ec_read, path, 8, 16);

SIZE(ec_host, 216);
FIELD(ec_host, version, 0, 4);
FIELD(ec_host, size, 4, 4);
FIELD(ec_host, self, 8, 8);
FIELD(ec_host, values, 16, 48);
FIELD(ec_host, type, 64, 8);
FIELD(ec_host, read, 72, 8);
FIELD(ec_host, list, 80, 8);
FIELD(ec_host, locate, 88, 8);
FIELD(ec_host, references, 96, 8);
FIELD(ec_host, add, 104, 8);
FIELD(ec_host, need, 112, 8);
FIELD(ec_host, message, 120, 8);
FIELD(ec_host, builtin, 128, 8);
FIELD(ec_host, realise, 136, 8);
FIELD(ec_host, place, 144, 8);
FIELD(ec_host, file, 152, 8);
FIELD(ec_host, shown, 160, 8);
FIELD(ec_host, reads, 168, 8);
FIELD(ec_host, recall, 176, 8);
FIELD(ec_host, keep, 184, 8);
FIELD(ec_host, aside, 192, 8);
FIELD(ec_host, known, 200, 8);
FIELD(ec_host, memory, 208, 8);

SIZE(ec_memory, 24);
FIELD(ec_memory, free, 0, 8);
FIELD(ec_memory, most, 8, 8);
FIELD(ec_memory, can_end, 16, 4);
FIELD(ec_memory, zero, 20, 4);

SIZE(ec_builtin, 48);
FIELD(ec_builtin, name, 0, 16);
FIELD(ec_builtin, arity, 16, 4);
FIELD(ec_builtin, is_internal, 20, 4);
FIELD(ec_builtin, is_global, 24, 4);
FIELD(ec_builtin, is_external, 28, 4);
FIELD(ec_builtin, value, 32, 16);

SIZE(ec_options, 112);
FIELD(ec_options, version, 0, 4);
FIELD(ec_options, size, 4, 4);
FIELD(ec_options, flags, 8, 4);
FIELD(ec_options, threads, 12, 4);
FIELD(ec_options, max_call_depth, 16, 4);
FIELD(ec_options, lint_url_literals, 20, 4);
FIELD(ec_options, lint_short_paths, 24, 4);
FIELD(ec_options, lint_absolute_paths, 28, 4);
FIELD(ec_options, now, 32, 8);
FIELD(ec_options, max_bytes, 40, 8);
FIELD(ec_options, store_folder, 48, 16);
FIELD(ec_options, home, 64, 16);
FIELD(ec_options, feature_count, 80, 8);
FIELD(ec_options, features, 88, 8);
FIELD(ec_options, builtin_count, 96, 8);
FIELD(ec_options, builtins, 104, 8);

SIZE(ec_soon, 24);
FIELD(ec_soon, value, 0, 8);
FIELD(ec_soon, path_count, 8, 8);
FIELD(ec_soon, paths, 16, 8);
SIZE(ec_attribute, 32);
FIELD(ec_attribute, found, 0, 4);
FIELD(ec_attribute, zero, 4, 4);
FIELD(ec_attribute, value, 8, 16);
FIELD(ec_attribute, pos, 24, 8);

SIZE(ec_event, 40);
FIELD(ec_event, kind, 0, 4);
FIELD(ec_event, name, 4, 4);
FIELD(ec_event, number, 8, 8);
FIELD(ec_event, real, 16, 8);
FIELD(ec_event, text, 24, 16);

SIZE(ec_core, 184);
FIELD(ec_core, version, 0, 4);
FIELD(ec_core, size, 4, 4);
FIELD(ec_core, self, 8, 8);
FIELD(ec_core, values, 16, 48);
FIELD(ec_core, file, 64, 8);
FIELD(ec_core, source, 72, 8);
FIELD(ec_core, names, 80, 8);
FIELD(ec_core, forget_files, 88, 8);
FIELD(ec_core, set_flags, 96, 8);
FIELD(ec_core, statistics, 104, 8);
FIELD(ec_core, stop, 112, 8);
FIELD(ec_core, end, 120, 8);
FIELD(ec_core, text, 128, 8);
FIELD(ec_core, wishes, 136, 8);
FIELD(ec_core, attribute, 144, 8);
FIELD(ec_core, json, 152, 8);
FIELD(ec_core, walk, 160, 8);
FIELD(ec_core, soon, 168, 8);
FIELD(ec_core, symbol, 176, 8);
