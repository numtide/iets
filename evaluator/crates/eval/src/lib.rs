//! A Nix evaluator.
//!
//! `../../../ARCHITECTURE.md` tells which module does what.

pub mod added;
pub mod ahead;
mod alias;
mod assert;
pub mod builtins;
mod by_word;
pub mod check;
pub mod code;
pub mod collect;
mod colors;
pub mod ctx;
mod daemon;
mod depth;
mod details;
mod disasm;
pub mod drv;
mod dynamic_function;
mod early;
mod effects;
mod equal;
pub mod error;
mod escape;
pub mod exact;
pub mod files;
pub mod flake;
#[cfg(test)]
mod fronttest;
#[path = "gen.rs"]
pub mod r#gen;
pub mod git;
pub mod grammar;
pub mod hash;
pub mod heap;
mod height;
pub mod host;
pub mod image;
pub mod internal;
pub mod json;
#[cfg(target_feature = "avx2")]
mod lanes;
#[cfg(not(target_feature = "avx2"))]
mod lanes_16;
#[cfg(not(target_feature = "avx2"))]
use lanes_16::{plain as lanes, scan as lanes_scan};
#[cfg(target_feature = "avx2")]
mod lanes_scan;
mod lanes_text;
pub mod lex;
mod maps;
pub mod nar;
mod offer;
pub mod ops;
pub mod origin;
pub mod padded;
pub mod par;
pub mod parse;
pub mod passed;
mod pipe;
pub mod pos;
pub mod print;
pub mod print_xml;
pub mod quick;
pub mod rank;
pub mod regex;
mod report;
mod room;
pub mod run;
pub mod scan;
pub mod set;
pub mod settings;
pub mod shape;
pub mod show;
pub mod skip;
pub mod slow;
pub mod source;
pub mod spath;
mod sqlite;
pub mod store;
pub mod strings;
pub mod sym;
pub mod sys;
pub mod table;
pub mod team;
#[cfg(test)]
mod testing;
pub mod toml;
mod tree_text;
mod verify;
pub mod version;
pub mod vm;
pub mod word;
pub mod words;
