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
pub const TEXTS: [&str; 30] = [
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
pub const PATHS: [&str; 13] = [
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
