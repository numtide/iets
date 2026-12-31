/* eval_core.h: the border between Nix (the host) and an evaluator (the core). C11 and C++17.
 *
 * The core only evaluates. Nix reads files, fetches, builds, writes to the store and prints. SPEC.md has the reasons.
 *
 * Words used here
 *   asking thread   the thread of Nix that is inside a function of ec_core
 *   any thread      also threads that the core made
 *
 * Rules for both sides
 *   1. No C++ exception, longjmp or panic goes through a function of this file.
 *   2. What a pointer in an answer points to belongs to the side that answered. It stays until the asking thread calls
 *      `release` of that side, or a function of it that can evaluate: force, call, file, text, attribute, json, walk, builtin,
 *      realise. The receiver copies what it needs, and can call `name`, `source` and `place` while it does that. Arguments stay
 *      until the function returns.
 *   3. A function that can fail returns 0, or the number of an error. `error` describes it. An error stays until `release` or
 *      `end`.
 *   4. Fields and arguments with the name `zero` are 0. A later version can use them.
 *   5. Texts are bytes with a size. They have no zero byte at the end, and they need not be UTF-8.
 *   6. A function for any thread can read files, take memory, and hold a lock for a short time. It does not connect, start a
 *      program, write to the outside, delete, or wait for a thread that does. If it must, it returns EC_LATER and changes
 *      nothing. The core then calls the same function on the asking thread, where everything is allowed. */
#ifndef EVAL_CORE_H
#define EVAL_CORE_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* It changes with each change of this file. Each side compares `version` and `size` of the tables of the other side for
 * equality. If one is different, there is no core. */
#define EC_VERSION 13

typedef struct ec_text {
  const char *data;
  size_t size;
} ec_text;

/* ---- Numbers ------------------------------------------------------------------------------------------------------- */

/* A value of one side. Each side has its own numbers, and 0 is no value.
 * One value has one number while anybody can compare it: two equal numbers of one side are the same cell.
 * A number is good until `release` or `end`. */
enum ec_side { EC_CORE = 1, EC_HOST = 2 };
typedef struct ec_ref {
  uint64_t id;
  uint32_t side;
  uint32_t zero;
} ec_ref;

/* A place in a source text.
 *   0              no place
 *   EC_ASKER       only in an error of the core: the place where Nix asked for the value, if Nix gave the place 0.
 *   EC_THUNK_POS   only as `pos` of `force`: the place of the call that the thunk waits for.
 *   EC_ALL_ATTRS   only as `pos` of `force`, for a set that the core gave without its attributes: all of them.
 *   EC_PEEK        only as `pos` of `force`, for a value in the state EC_LATE: the value, or the kind 0 if Nix has a thunk
 *                  here. It evaluates nothing.
 *   EC_TRY         only as `pos` of `force`: Nix ignores an error of the classes EC_ASSERTION and EC_THROWN. For such an error,
 *                  the core can return EC_CAUGHT. The next `force` without EC_TRY gives the error with all of its text.
 *   EC_HOST_POS|n  a place of the host, n < 2^32. The core gives it back, or asks `place` where it is.
 *   else           a place of the core: EC_CORE_POS(file, byte). `file` starts at 1, and `byte` at 0. */
typedef uint64_t ec_pos;
#define EC_ASKER ((ec_pos)1)
#define EC_THUNK_POS ((ec_pos)2)
#define EC_ALL_ATTRS ((ec_pos)3)
#define EC_PEEK ((ec_pos)4)
#define EC_TRY ((ec_pos)5)
#define EC_HOST_POS ((ec_pos)1 << 63)
#define EC_CORE_POS(file, byte) ((ec_pos)(file) << 32 | (uint32_t)(byte))

/* The number of an error. */
typedef uint64_t ec_failure;
#define EC_OK ((ec_failure)0)
/* Nix does this itself. Only from the core: from `file` and `text` before it evaluated or printed anything, and from `json` and
 * `walk` before the first call of `put`. */
#define EC_NOT_MINE (~(ec_failure)0)
/* Only from a function of the host for any thread: rule 6. */
#define EC_LATER (~(ec_failure)1)
/* Only from the core, for a `force` with EC_TRY. It has no text, and `error` does not know it. */
#define EC_CAUGHT (~(ec_failure)2)

/* ---- Values -------------------------------------------------------------------------------------------------------- */

enum ec_kind {
  EC_NULL = 1,
  EC_BOOL,     /* number */
  EC_INT,      /* number */
  EC_FLOAT,    /* real */
  EC_STRING,   /* text, contexts */
  EC_PATH,     /* text: absolute, without "." and ".."; tree */
  EC_LIST,     /* items */
  EC_SET,      /* attrs; pos. Two answers with the same `self` are the same set, and the receiver makes one set of them.
                * With EC_LATE_SETS, `attrs` of an answer of the core can be NULL although `count` is not 0. Then `attribute` of
                * `self` gives one of them, and `force` of `self` with EC_ALL_ATTRS all. Both evaluate nothing. */
  EC_FUNCTION, /* a function of the language: function; pos */
  EC_BUILTIN,  /* text: the name as in `builtins`; items: the arguments that it has already */
  EC_EXTERNAL, /* only from the host, for values of plugins */
};

/* The order of attrs from the core: the order in which Nix would have made the symbols, if the core knows it and the
 * set has at most 2,000 names. Else the order of the bytes. `nix flake check` shows this order. */
typedef struct ec_attr {
  uint32_t name; /* ask `name` */
  uint32_t zero;
  ec_pos pos;
  ec_ref value;
} ec_attr;

typedef struct ec_formal {
  uint32_t name;
  uint32_t has_default;
  ec_pos pos;
} ec_formal;

/* The host fills it for its functions too: the core needs the formals for `functionArgs` and for a call with a set. */
typedef struct ec_function {
  uint64_t code;         /* functions with the same number have the same name, formals and places */
  uint32_t name;         /* for messages, 0 if it has none */
  uint32_t argument;     /* `x` of `x: ...` and of `{ ... } @ x: ...`, 0 if absent */
  uint32_t has_formals;
  uint32_t has_ellipsis;
  size_t formal_count;   /* in the order of their names as bytes */
  const ec_formal *formals;
  ec_pos doc_begin, doc_end; /* the comment that `:doc` shows, or 0 */
} ec_function;

#define EC_LONG_LIST ((size_t)64)

/* A value whose outermost level is evaluated. Only the fields that enum ec_kind names have a meaning. */
typedef struct ec_value {
  uint32_t kind;
  uint32_t tree;         /* EC_PATH: 0 is the file system of the evaluation; 1 is "<nix/...>"; others belong to the host */
  ec_ref self;           /* the value itself, so that the receiver can give it back. If its side is the side of the receiver,
                          * the value is one of its own, and the receiver needs no other field.
                          * The receiver keeps it only for EC_SET, EC_FUNCTION and EC_BUILTIN, and for EC_LIST with at least
                          * EC_LONG_LIST items. The core keeps it for each EC_LIST. */
  ec_pos pos;
  int64_t number;
  double real;
  ec_text text;
  size_t count;          /* of contexts, items or attrs */
  const ec_text *contexts; /* as `NixStringContextElem::to_string`, without the store folder: "P", "=D.drv", "!out!D.drv" */
  const ec_ref *items;
  const ec_attr *attrs;  /* If `count` is 0: NULL for the one set that all `{ }` are, and not NULL for another empty set. `nix eval` shows
                          * the second one of the same set as «repeated» */
  const ec_function *function;
} ec_value;

enum ec_state {
  EC_WAITING,
  EC_DONE,
  EC_RUNNING,
  EC_LATE, /* only of the core: as EC_WAITING, but Nix perhaps has no thunk here, as for a literal. A printer asks with EC_PEEK */
};

/* ---- Errors and messages ------------------------------------------------------------------------------------------- */

/* The class of C++ that callers in Nix catch. `tryEval` catches EC_THROWN and EC_ASSERTION. The eval cache keeps an
 * EvalError for ever, so the difference between EC_EVAL (also an integer overflow) and EC_STACK_OVERFLOW (the depth) is
 * important. */
enum ec_class {
  EC_ERROR,              /* Error: files, store, builds, and all that is not below */
  EC_EVAL_BASE,
  EC_EVAL,
  EC_ASSERTION,
  EC_THROWN,
  EC_ABORT,
  EC_TYPE,
  EC_UNDEFINED_VARIABLE,
  EC_MISSING_ARGUMENT,
  EC_INFINITE_RECURSION,
  EC_STACK_OVERFLOW,
  EC_IFD,
  EC_RECOVERABLE,
  EC_INVALID_PATH,
  EC_PARSE,
  EC_RESTRICTED_PATH,
  EC_FILE_NOT_FOUND,
  EC_INTERRUPTED,
  EC_USAGE,              /* Nix adds "Try 'nix --help' for more information." */
  /* The core cannot go on. No other question of this session has an answer.
   * EC_CAREFUL: a new session with EC_IN_ORDER can do it, or needs less memory. EC_DEAD: only Nix can do it. */
  EC_CAREFUL = 100,
  EC_DEAD,
};

typedef struct ec_trace {
  ec_text text;
  ec_pos pos;
  uint32_t always;       /* TracePrint::Always */
  uint32_t zero;
} ec_trace;

typedef struct ec_error {
  uint32_t error_class;
  uint32_t status;       /* exit status, 1 if nobody set it */
  uint32_t is_from_expression;
  uint32_t zero;
  /* Not 0: the receiver made this error, and this is its number. Then only `traces` and `pos` have a meaning. */
  ec_failure origin;
  ec_text text;          /* without "error: " and without colors of its own, except those that Nix puts into it */
  ec_pos pos;
  size_t trace_count;    /* the outermost first, as in ErrorInfo; only those that the receiver does not have yet */
  const ec_trace *traces;
  size_t suggestion_count;
  const ec_text *suggestions; /* the best one first */
  const int32_t *distances;
  /* Not 0: this error began as a copy of an earlier one of the sender with this number. An exception keeps the text that
   * somebody asked it for, and so does its copy. */
  ec_failure copy_of;
} ec_error;

enum ec_message_kind {
  EC_TRACE,              /* `builtins.trace`: text is all after "trace: " */
  EC_WARNING,            /* text, pos and traces of an ErrorInfo with the level lvlWarn */
  EC_EVALUATION_WARNING, /* `builtins.warn` */
  EC_PATH_IN_TEXT,       /* only with EC_TELL_PATHS: a path became text. text: the path; pos */
};

typedef struct ec_message {
  uint32_t kind;
  uint32_t zero;
  ec_text text;
  ec_pos pos;
  size_t trace_count;
  const ec_trace *traces;
} ec_message;

/* ---- What both sides have ------------------------------------------------------------------------------------------ */

/* Only the asking thread calls these. While the host runs one of its functions for the core, it can ask the core again.
 *
 * pos: the place that asks, in the numbers of any side. Nix gives 0 if it does not know it.
 * depth: the nested calls of the language up to here, on both sides together. The receiver goes on counting from it, and
 * fails with EC_STACK_OVERFLOW above `max_call_depth`.
 * call: in both directions, Nix checks the arguments, counts the call, and adds the traces "while calling 'f'" and "from
 * call site". The core does none of this for a function that it calls in Nix, or that Nix calls in the core. */
typedef struct ec_values {
  ec_failure (*force)(void *self, uint64_t value, ec_pos pos, uint32_t depth, ec_value *out);
  ec_failure (*call)(void *self, uint64_t function, const ec_ref *argument, ec_pos pos, uint32_t depth, ec_value *out);
  /* enum ec_state. It never evaluates. For printers. */
  int (*look)(void *self, uint64_t value);
  /* The text of a name. It stays until `end`. */
  ec_text (*name)(void *self, uint32_t name);
  void (*error)(void *self, ec_failure number, ec_error *out);
  /* The caller has no use for these numbers and errors any more, and never gives them again. If a value gets a number again
   * after that, it is a new one. Without any number and error, the caller needs memory: the other side looks which numbers it
   * does not need itself.
   * Both sides can call it at the start of a question, also inside of other questions. The core also calls it inside of
   * `release`. It ends the pointers of the last answer.
   * It can be NULL: then this side keeps all of them until `end`. */
  void (*release)(void *self, const uint64_t *values, size_t value_count, const ec_failure *errors, size_t error_count);
} ec_values;

/* ---- What Nix offers ----------------------------------------------------------------------------------------------- */

enum ec_file_type { EC_MISSING, EC_REGULAR, EC_EXECUTABLE, EC_FOLDER, EC_LINK, EC_SPECIAL, EC_UNKNOWN };

#define EC_LINK_TEXT ((uint64_t)1 << 63) /* see `read` */

typedef void (*ec_put)(void *to, ec_text part);
typedef void (*ec_put_entry)(void *to, ec_text name, uint32_t type); /* EC_REGULAR: it can be executable; EC_UNKNOWN: ask `type` */

enum ec_object_kind {
  EC_DERIVATION = 1,     /* text */
  EC_TEXT,               /* text: `toFile` */
  EC_TREE,               /* source, by its NAR hash */
  EC_FLAT,               /* source, by the hash of its bytes */
};

enum ec_masked_kind {      /* what `masked` is. 0: there is none */
  EC_MASKED_DERIVATION = 1, /* the hash of the text with a hash in place of each input derivation */
  EC_MASKED_OUTPUT,         /* of a derivation with a fixed output: the hash that stands for this output */
};

/* A store object that the core computed. */
typedef struct ec_object {
  uint32_t kind;
  uint32_t is_filtered;
  ec_text path;          /* the store path with the store folder */
  ec_text text;
  ec_text source;        /* a path in the file system of the evaluation, without links above its last part */
  size_t reference_count;
  const ec_text *references;
  size_t kept_count;     /* if is_filtered: what stays of the tree, as "/a" and "/a/b" */
  const ec_text *kept;
  uint32_t is_early;     /* the core works ahead, and perhaps nothing needs this object. The host writes it after `need` */
  uint32_t masked_kind;  /* ec_masked_kind */
  uint64_t source_size;  /* of a source that the core has read: the bytes of its archive or of the file */
  ec_text source_hash;   /* and their SHA-256, 32 bytes. Empty: the core did not read the source */
  ec_text masked;        /* of a derivation: what stands for it in the hashes of others, 32 bytes. The host then need not read it */
} ec_object;

enum ec_read_kind {
  EC_READ_FILE = 1,
  EC_READ_FOLDER,        /* the list of its names */
  EC_READ_TYPE,          /* also of a path that is not there */
  EC_READ_TREE,          /* a source that went into the store */
};

typedef struct ec_read {
  uint32_t kind;
  uint32_t zero;
  ec_text path;
} ec_read;

/* The memory of the system at this moment. */
typedef struct ec_memory {
  uint64_t free;         /* how many bytes this process can still take, with all that the system can take back, such as the
                          * pages of files. ~0: nobody knows it */
  uint64_t most;         /* how many bytes all processes with this limit can have together */
  uint32_t can_end;      /* 1: the evaluation can begin again. So the core ends before the system ends a process that has too
                          * much: with EC_CAREFUL if it has several threads, and with EC_DEAD if not. 0: it goes on, as Nix does */
  uint32_t zero;
} ec_memory;

typedef struct ec_host {
  uint32_t version;      /* EC_VERSION */
  uint32_t size;         /* sizeof(ec_host) */
  void *self;
  ec_values values;

  /* ---- Any thread, several at the same time. They do not touch a value of Nix or its garbage collector. ---- */

  /* Files of the evaluation: with its access rules, and with trees that exist only in memory. A path is absolute and has no
   * "." or "..". No function follows a link in the last part of a path; the core walks through links itself.
   * type: *out is an ec_file_type. EC_MISSING is no error. If the evaluation needs the file, the core then calls `read` or
   * `list`, so that Nix makes the message: "Path 'x' in the repository ... is not tracked by Git".
   * read: *size, and then the bytes of a file in parts. If they are more than `most`, there is no part. A link is an error, as in Nix. With
   * EC_LINK_TEXT as `most`, it is the text of a link, and a file is an error. So a file that becomes a link does not give this text. */
  ec_failure (*type)(void *self, ec_text path, uint32_t *out);
  ec_failure (*read)(void *self, ec_text path, uint64_t most, uint64_t *size, void *to, ec_put put);
  ec_failure (*list)(void *self, ec_text path, void *to, ec_put_entry put);
  /* May the core read all below this store path itself? Then `put` gets the real path. Else `put` is not called. The core may keep a yes
   * until `forget_files`. If the evaluation has forbidden files, `put` gets an empty text after the path. Then the core must not go through
   * a link, also if one comes there at any moment. If it finds one, it asks the host. */
  ec_failure (*locate)(void *self, ec_text folder, void *to, ec_put put);

  /* Is this store object valid? Then *is_valid is 1 and `put` gets its references. An object that `add` got is valid. So is
   * a tree that Nix shows at a store path and did not copy yet, such as an input of a flake; it has no references, and
   * *is_valid is 2 if the store does not have it. */
  ec_failure (*references)(void *self, ec_text path, uint32_t *is_valid, void *to, ec_put put);
  /* A new object. The host copies all and returns at once. It writes later. With EC_READ_ONLY it writes nothing and keeps
   * the texts of derivations, because a derivation of Nix can need them. The core gives an object one time, and before it
   * gives any other object, value or question that has its path.
   * If the program cannot begin again, the host writes a source at once, because it can change. Then `put` gets the path of
   * what the store has now, if it is another one. For an early source, `put` gets an empty text: the host did not take it.
   * It returns 0 or EC_LATER. If the store cannot take an object, the host tells it at the end of the question. */
  ec_failure (*add)(void *self, const ec_object *object, void *to, ec_put put);
  /* The evaluation needs an early object, and with it all of its references. The core says so before it gives a value or a
   * question that has the path, and in the end for each object that Nix would have written, but for no other one. */
  void (*need)(void *self, ec_text path);

  /* ---- The asking thread, while it waits for the core, in the order of a sequential evaluation. ---- */

  /* The core never prints. It calls this for each message as often as Nix prints it, with one thread also in the same order. */
  void (*message)(void *self, const ec_message *message);
  /* Runs a builtin of Nix. The core calls it for each builtin that it does not have, or whose effect belongs to Nix:
   * downloads, fetchTree, getFlake, outputOf, exec, plugins; and `derivationStrict` for a derivation that uses
   * __contentAddressed, __impure, outputHashMode "text" or "git", or that has an input that the core did not make itself.
   * pos: the place of the call; fetchTree puts it into its result. The core adds "while calling the '...' builtin". */
  ec_failure (*builtin)(void *self, ec_text name, ec_pos pos, const ec_ref *arguments, size_t count, uint32_t depth,
                        ec_value *out);
  /* `EvalState::realiseContext` for import from derivation: checks the objects, builds the outputs, allows to read them.
   * The core calls it for each context with an output, also if the output is there: a setting can forbid it.
   * The core keeps the answer or the failure: a second pass for the traces must not build again.
   * `put` gets the text with the real output paths, one time. */
  ec_failure (*realise)(void *self, ec_text text, const ec_text *contexts, size_t count, void *to, ec_put put);
  /* Where a place of the host is, for `unsafeGetAttrPos` and for the text of messages. `put` gets the path of the file, or
   * nothing if the place is in no file. */
  void (*place)(void *self, ec_pos pos, void *to, ec_put put, uint32_t *line, uint32_t *column);
  /* Nix evaluates a file that the core refuses. The path has no links, and no folder: "/x/default.nix". */
  ec_failure (*file)(void *self, ec_text path, uint32_t depth, ec_value *out);

  /* ---- Can be NULL. The core works without them. ---- */

  /* The asking thread. A path as Nix shows it, for the text of an error: "while adding path". `put` gets it, one time. */
  void (*shown)(void *self, ec_text path, void *to, ec_put put);
  /* The asking thread. What the evaluation has read, for a cache of its result. The core calls it at the end of each question
   * that is no part of another one and that read something new, also if it failed. Each entry comes one time until
   * `forget_files`. What the core reads itself below a folder of `locate` is there, too.
   * The list can have more than Nix would read, because the core works ahead. With EC_IN_ORDER it is exact. */
  void (*reads)(void *self, const ec_read *reads, size_t count);
  /* Bytes that stay between two processes. A key has 32 bytes. Both functions never fail: with a full disk, nothing is there.
   * The core tests the bytes, because anybody can have written them.
   * recall: any thread. It writes up to `size` bytes from `offset` on to `to`, and returns how many. 0: nothing is there. The
   * bytes for a key stay the same until `end`.
   * keep: the asking thread, only inside `end`. `write(from, to, put)` gives the bytes to `put`, in parts, and returns 0 if it
   * gave all of them. The host calls it one time or never, before `keep` returns or in a copy of the process that it made
   * inside `keep`. In a copy, only `recall` can follow, and the copy must end without the end of the core. */
  size_t (*recall)(void *self, const unsigned char *key, uint64_t offset, void *to, size_t size);
  void (*keep)(void *self, const unsigned char *key, void *from, int (*write)(void *from, void *to, ec_put put));
  /* The asking thread. It calls `run(state)` one time and then returns. `run` goes on with another stack, which has no value of
   * the host. So a collector of the host that runs in this time looks at the stack as it was here. NULL: `run` needs no help. */
  void (*aside)(void *self, void (*run)(void *state), void *state);
  /* Any thread. Whether an earlier evaluation has written down the hash of this source, and the source cannot have changed. Then the
   * core does not read it. kind: EC_TREE or EC_FLAT. `hash` gets 32 bytes. */
  int (*known)(void *self, ec_text source, uint32_t kind, unsigned char *hash);
  /* Any thread, also in the middle of an operation of the core. It only asks the system. The core asks again and again:
   * with little free memory, it collects more. NULL: nobody knows the memory. */
  void (*memory)(void *self, ec_memory *out);
} ec_host;

/* ---- The start ----------------------------------------------------------------------------------------------------- */

enum ec_flag {
  EC_PURE = 1 << 0,
  EC_READ_ONLY = 1 << 1,         /* the store gets nothing. `add` still comes, because pure evaluation needs the names */
  EC_SHOW_TRACE = 1 << 2,        /* loggerSettings.showTrace: also "from call site" and "while calling ..." */
  EC_TRACE_VERBOSE = 1 << 3,
  EC_ABORT_ON_WARN = 1 << 4,
  EC_WARNINGS_ARE_SHOWN = 1 << 5, /* else the core need not make the texts of warnings */
  EC_IN_ORDER = 1 << 6,          /* one thread, in the order of Nix from the start. Never fails with EC_CAREFUL */
  EC_TELL_PATHS = 1 << 7,        /* the core gives EC_PATH_IN_TEXT to `message`. Nix never sets it */
  EC_LATE_SETS = 1 << 8,         /* the core gives a derivation or a large set without its attributes: see EC_SET */
};

enum ec_lint { EC_LINT_IGNORE, EC_LINT_WARN, EC_LINT_FATAL };

/* A member of `builtins` of this evaluation, or a builtin that only Nix itself can name. */
typedef struct ec_builtin {
  ec_text name;          /* as in `builtins` */
  uint32_t arity;        /* 0: a constant. `value` has it */
  uint32_t is_internal;  /* fetchFinalTree and the like: no expression can name it */
  uint32_t is_global;    /* also a name without `builtins.` */
  uint32_t is_external;  /* it comes from a plugin or a setting, so the core must use the one of Nix */
  ec_ref value;
} ec_builtin;

typedef struct ec_options {
  uint32_t version;      /* EC_VERSION */
  uint32_t size;         /* sizeof(ec_options) */
  uint32_t flags;
  uint32_t threads;      /* that evaluate. 0: the core decides, at most as many as this process may use */
  uint32_t max_call_depth;
  uint32_t lint_url_literals, lint_short_paths, lint_absolute_paths;
  int64_t now;           /* the time for the core itself. `currentTime` is a constant in `builtins` */
  uint64_t max_bytes;    /* of addresses for values. Above it the core fails with EC_DEAD. 0: as many as it can have. The first
                          * core of a process decides for all later ones. For the free memory, see `memory` of ec_host */
  ec_text store_folder;  /* "/nix/store" */
  ec_text home;          /* for "~/", empty in pure evaluation */
  size_t feature_count;
  const ec_text *features; /* experimental features that are on. The core does not start if it does not know one that
                            * changes the language or a derivation */
  size_t builtin_count;
  const ec_builtin *builtins; /* all of them. The core defines no other name */
} ec_options;

/* What the core wants from the host. */
enum ec_wish {
  EC_WISH_RELEASE = 1 << 0,      /* the numbers that the host does not need any more. `release` ends this wish */
};

enum ec_found { EC_FOUND = 1, EC_ABSENT, EC_NO_SET };

typedef struct ec_attribute {
  uint32_t found;        /* enum ec_found. The other fields have a meaning only for EC_FOUND */
  uint32_t zero;
  ec_ref value;          /* not evaluated */
  ec_pos pos;            /* where the set defines it */
} ec_attribute;

enum ec_json_flag {
  EC_JSON_COPY = 1 << 0,         /* a path becomes its copy in the store: `copyToStore` of Nix */
  EC_JSON_META = 1 << 1,         /* the `meta` of a package, as `PackageInfo::queryMetaJSON`: only the attributes that `checkMeta`
                                  * allows, and null without one. Each error is EC_NOT_MINE: the host then asks for one attribute
                                  * after the other */
};

enum ec_walk {
  EC_WALK_STRICT = 1,    /* the order of `forceValueDeep`. A failure comes before the first event */
  EC_WALK_PRINT,         /* the order of `ValuePrinter`. A failure inside a set is an event, and one at the top is the result */
};

/* The other kinds of an event are those of enum ec_kind. EC_LIST and EC_SET: number is the count. Then come the items, and then
 * EC_LEAVE. EC_FUNCTION: number is its place. */
enum ec_event_kind {
  EC_LEAVE = 32,
  EC_REPEATED,           /* «repeated» */
  EC_DRV,                /* a derivation. text: its path */
  EC_FAILED,             /* number: an ec_failure */
};

typedef struct ec_event {
  uint32_t kind;
  uint32_t name;         /* of the attribute that has this value, or 0. Ask `name` */
  uint64_t number;
  double real;
  ec_text text;
} ec_event;

typedef void (*ec_put_events)(void *to, const ec_event *events, size_t count);

/* What the host will ask for. Each path leads from `value` to something that the host needs: names of attributes with a NUL
 * between them. Without a path, that is `value` itself. Only EC_NEED_SMALL can have more than one. */
typedef struct ec_soon {
  uint64_t value;
  size_t path_count;
  const ec_text *paths;
} ec_soon;

enum ec_need {
  EC_NEED_VALUE = 1,     /* the outermost level */
  EC_NEED_DERIVATION,    /* and the path of the derivation, if it is one */
  EC_NEED_JSON,          /* all of it, as in `json` */
  EC_NEED_SMALL,         /* the outermost level of many small values, such as packages. A failure does not end this, because the
                          * host ignores many of them, and no other call ends it: the parts of one of the values come first, and
                          * then the others go on. */
};

typedef struct ec_core ec_core;
struct ec_core {
  uint32_t version;      /* EC_VERSION */
  uint32_t size;         /* sizeof(ec_core) */
  void *self;
  ec_values values;

  /* ---- The asking thread. One thread at a time. ---- */

  /* The value of a file, evaluated to its outermost level. The core adds the trace "while evaluating the file '...':" for
   * this file and for those that it imports. Nix has no such trace for an error that its parser finds: grammar, double
   * names, free names. The core finds these at the import, before anything of the file runs.
   * text NULL: the core reads `path` through the host. `path` has no links and names a file.
   * else: this is the text, `path` is only its name in messages, and a relative path in it is EC_NOT_MINE. */
  ec_failure (*file)(void *self, ec_text path, const ec_text *text, uint32_t depth, ec_value *out);
  /* The file of a place: its path as `file` got it or as the core imported it, and its size in bytes. A name without "/" at
   * its start is a text of `file` or "derivation-internal.nix" of the core. The host maps it to its own text. */
  void (*source)(void *self, uint32_t file, ec_text *path, size_t *size);
  /* Nix has made these names since the last call, in this order. It calls this before `file`. Nix keeps the attributes of a
   * set in the order of their symbols, so the order decides which error comes first. With `symbol`, it is one call before the
   * first question, for all names of Nix: they have the numbers from 1 on. */
  void (*names)(void *self, const ec_text *names, size_t count);
  /* Files can have changed. The next import reads them again. Values that exist stay as they are. */
  void (*forget_files)(void *self);
  /* `:te` in the repl changes EC_SHOW_TRACE. All other flags stay. */
  void (*set_flags)(void *self, uint32_t flags);
  /* "files", "values", "bytes", "starts" and others, for tests and statistics. */
  void (*statistics)(void *self, void *to, void (*put)(void *to, ec_text name, uint64_t number));

  /* ---- Any thread, also a handler of a signal. ---- */

  /* The question that runs now fails with EC_INTERRUPTED, also if it is in its second pass for the traces or in a `force`
   * that the asking thread answers itself. Later questions work. */
  void (*stop)(void *self);

  /* ---- The asking thread, not inside another question. ---- */

  /* The end. No thread runs code of the host after it. The memory is free soon after it, or at the next eval_core_open. */
  void (*end)(void *self);

  /* ---- The asking thread. They can be NULL: then the host uses `file`, `force` and `call`. ---- */

  /* A text without a file. `first` is the place of its first byte, and relative paths start at `folder`. */
  ec_failure (*text)(void *self, ec_text text, ec_pos first, ec_text folder, uint32_t depth, ec_value *out);
  /* Between two questions: bits of enum ec_wish. It only reads a number. */
  uint32_t (*wishes)(void *self);
  /* `force` of `value`, and then one attribute of it, which is not evaluated. EC_ABSENT and EC_NO_SET are no failures: Nix then
   * makes the message. */
  ec_failure (*attribute)(void *self, uint64_t value, ec_text name, ec_pos pos, uint32_t depth, ec_attribute *out);
  /* As `printValueAsJSON` with `strict`, also `pos`: 0 is no place. flags: enum ec_json_flag. `put` gets the text in parts of at most 1 MiB, and `context`
   * gets each context, as in ec_value. If a text is not UTF-8, `wrong` gets the first one of them, and `put` gets only what the
   * JSON library writes before its error. If it fails, it has called none of the three. EC_NOT_MINE: only Nix knows the text,
   * for example that of a value of a plugin. */
  ec_failure (*json)(void *self, uint64_t value, uint32_t flags, ec_pos pos, uint32_t depth, void *to, ec_put put,
                     ec_put context, ec_put wrong);
  /* All of a value, one level after the other. how: enum ec_walk. `put` gets at most 4,096 events. It can call `name` and
   * nothing else, and the pointers stay until it returns. */
  ec_failure (*walk)(void *self, uint64_t value, uint32_t how, ec_pos pos, uint32_t depth, void *to, ec_put_events put);
  /* Nix will ask for all of these after the return, one after the other, if none of them fails. So the other threads of the core
   * begin with them. It changes no answer, and nobody can see what they do before the question for it. `need`: enum ec_need.
   * `depth` is that of the questions. The next call ends this one, and so does a failure, but see EC_NEED_SMALL. */
  void (*soon)(void *self, const ec_soon *values, size_t count, uint32_t need, uint32_t depth);
  /* The number for a new symbol of Nix. The names that the parser of Nix would have made before this one have lower numbers, also if
   * Nix asks for them later. Most names stay in the core, so between the numbers are holes. 0: from now on, Nix gives the numbers
   * after the largest one itself, and does not ask again. Only on the asking thread, also inside of a function of the host. */
  uint32_t (*symbol)(void *self, ec_text name);
};

/* Starts the core, or returns NULL and writes a reason: another version, an old processor, no room in the address space
 * (`ulimit -v`), an unknown feature, or as many cores in this process as there can be. It never waits for ever. `host` and
 * what `options` points to stay until `end`. Any thread. */
const ec_core *eval_core_open(const ec_host *host, const ec_options *options, char *why, size_t room);

#ifdef __cplusplus
}
#endif
#endif
