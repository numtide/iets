//! Names, numbers and texts for the generator.

pub const NAMES: [&str; 18] =
    ["a", "b", "c", "d", "e", "f", "g", "x", "y", "z", "foo", "bar", "type'", "a-b", "_x", "name", "value", "type"];

/// Names of attributes that need quotes.
pub const ODD_NAMES: [&str; 8] = ["foo bar", "1x", "é", "", "if", "a.b", "or", "/a/b"];

pub const INTS: [&str; 26] = [
    "0",
    "1",
    "2",
    "3",
    "4",
    "5",
    "7",
    "10",
    "12",
    "42",
    "100",
    "255",
    "1000",
    "65536",
    "268435455",
    "268435456",
    "536870912",
    "2147483647",
    "4294967296",
    "4611686018427387904",
    "9007199254740993",
    "9223372036854775807",
    "(-1)",
    "(-2)",
    "(-268435457)",
    "(-9223372036854775807)",
];

pub const FLOATS: [&str; 16] = [
    "0.0",
    "1.0",
    "1.5",
    "2.0",
    "0.1",
    ".5",
    "3.14159265",
    "1.0e10",
    "1.0e300",
    "123456789.0",
    "9007199254740993.0",
    "1.0e-7",
    "(-0.0)",
    "(-2.5)",
    "4611686018427387904.0",
    "9.3e18",
];

/// In the form of the source of `"…"`.
pub const TEXTS: [&str; 31] = [
    "",
    "a",
    "b",
    "abc",
    "foo",
    "bar",
    "a b",
    "a.b",
    "1",
    "1.2.3",
    "x-1.0pre2",
    "é",
    "€uro",
    "\\n",
    "a\\tb",
    "\\${x}",
    "$",
    "$$",
    "\\\\",
    "\\\"",
    "/",
    "/a/b/",
    "/a/./b/../c",
    "name",
    "out",
    "drv-2.3a",
    "a,b,c",
    "A",
    "{ }",
    "0",
    "a text that is so long that the evaluator does not make a symbol from it before somebody reads it",
];

/// In the form of the source of `''…''`.
pub const LINES: [&str; 14] =
    ["a", "\n", "\n  ", "\n    ", "b c", "'''", "''$", "''\\n", "$", "$$", " ", "\\", "\"", "\n\t"];

pub const REGEXES: [&str; 22] = [
    "a",
    "(a)(b)?",
    "[a-z]+",
    "(.*)-([0-9.]+)",
    ".*",
    "",
    "a|b",
    "([^.]*)\\\\.(.*)",
    "(a|(b))*",
    "[[:space:]]+",
    "[[:alpha:]]",
    "^a$",
    "(x?)(y?)",
    "a{2}",
    "(",
    "[",
    "*a",
    "a**",
    "(a+)+",
    "[^a]",
    "([a-c])([0-9])?",
    "\\\\$",
];

pub const JSONS: [&str; 16] = [
    "null",
    "[1,2.0,true,{\\\"a\\\":[]}]",
    "{\\\"b\\\":1,\\\"a\\\":{\\\"c\\\":null},\\\"b\\\":2}",
    "\\\"x\\\\n\\\\u00e9\\\"",
    "1e3",
    "-0",
    "-0.0",
    "12345678901234567890",
    "[",
    "{\\\"a\\\":}",
    "\\\"a",
    "tru",
    " [ ] ",
    "[1,]",
    "{\\\"\\\":\\\"\\\"}",
    "1 2",
];

pub const TOMLS: [&str; 10] = [
    "a = 1",
    "a.b = 1\\na.c = 2.5",
    "[a]\\nb = [1,2]\\n[c.d]\\ne = true",
    "[[x]]\\ny = 1\\n[[x]]\\ny = 2",
    "a = 1\\na = 2",
    "a = ",
    "",
    "s = 'x'\\nt = \\\"\\\"\\\"a\\nb\\\"\\\"\\\"",
    "i = { k = 1, l = \\\"m\\\" }",
    "d = 1979-05-27",
];

/// Files and folders of `files`.
pub const PATHS: [&str; 15] = [
    "./a.txt",
    "./dir",
    "./dir/b.txt",
    "./.",
    "./absent",
    "./dir/../a.txt",
    "./empty",
    "./text.json",
    "./text.toml",
    "/absent/x",
    "./dir/default.nix",
    "./function.nix",
    "./broken.nix",
    "<nix/fetchurl.nix>",
    "<nix/x>",
];

pub const NIX_FILES: [&str; 7] =
    ["./dir", "./function.nix", "./set.nix", "./recursive.nix", "./broken.nix", "./absent.nix", "./free.nix"];

pub const HASHES: [&str; 6] = [
    "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=",
    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
    "0mdqa9w1p6cmli6976v4wi0sw9r4p5prkj7lzfd1877wk11c9c73",
    "sha256:0mdqa9w1p6cmli6976v4wi0sw9r4p5prkj7lzfd1877wk11c9c73",
    "d41d8cd98f00b204e9800998ecf8427e",
    "sha256-abc",
];

/// Values that no type gives.
pub const RARE: [&str; 16] = [
    "builtins.nixVersion",
    "builtins.langVersion",
    "builtins.storeDir",
    "builtins.currentSystem",
    "builtins.nixPath",
    "https://a.b/c?d=e",
    "__curPos",
    "(rec { a = 1; b = a; __overrides = { a = 2; c = a; }; })",
    "(rec { a = 1; f = x: a; __overrides = { f = 3; }; }).f",
    "{ a.b = 1; a = { c = 2; }; }",
    "(let or = 1; in [ or ])",
    "<a/b>",
    "~/x",
    "[ (x: x) (x: x) ]",
    "(let f = x: x; in f == f)",
    "({ f = x: x; } == { f = x: x; })",
];

/// Names that the parser uses for operators and for `<a>`.
pub const HIDDEN_FUNCTIONS: [&str; 6] = ["__sub", "__lessThan", "__mul", "__div", "__findFile", "__nixPath"];

pub const SEARCH_PATHS: [&str; 6] = [
    "[ { prefix = \"a\"; path = ./dir; } ]",
    "[ { path = ./dir; } { prefix = \"a\"; path = ./.; } ]",
    "[ { prefix = \"a/b.txt\"; path = ./a.txt; } { prefix = \"a\"; path = ./absent; } ]",
    "[ { prefix = \"\"; path = \"${./dir}\"; } ]",
    "[ { path = 1; } ]",
    "[ ]",
];

pub const SEARCHED: [&str; 6] = ["a", "a/b.txt", "b.txt", "dir/b.txt", "nix/fetchurl.nix", "absent"];

pub const FLAKE_REFS: [&str; 10] = [
    "github:a/b",
    "github:a/b/c?dir=d",
    "github:a/b?ref=c&rev=0123456789012345678901234567890123456789",
    "git+https://a.b/c?ref=d&shallow=1",
    "path:/a/b?lastModified=1",
    "nixpkgs/x",
    "nixpkgs",
    "https://a.b/c.tar.gz",
    "tarball+https://a.b/c",
    "a:b",
];

/// Attributes that change what a derivation is.
pub const DERIVATION_OPTIONS: [(&str, &str); 14] = [
    ("passAsFile", "[ \"a\" \"name\" ]"),
    ("allowedReferences", "[ \"out\" ]"),
    ("disallowedRequisites", "[ ./a.txt ]"),
    ("exportReferencesGraph", "[ \"x\" ./a.txt ]"),
    ("outputChecks", "{ out = { maxSize = 1; }; }"),
    ("__contentAddressed", "true"),
    ("__contentAddressed", "false"),
    ("__impure", "true"),
    ("impureEnvVars", "[ \"a\" ]"),
    ("requiredSystemFeatures", "[ \"kvm\" ]"),
    ("preferLocalBuild", "true"),
    ("meta", "{ a = throw \"meta\"; }"),
    ("__json", "\"{}\""),
    ("outputHash", "\"\""),
];
