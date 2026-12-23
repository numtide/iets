//! A Nix evaluator, written for rustc and for Rattle.
//!
//! `INTERFACES.md` in this folder tells which module does what.

mod assert;
pub mod builtins;
pub mod check;
pub mod code;
mod disasm;
pub mod ctx;
mod details;
pub mod drv;
pub mod error;
pub mod exact;
pub mod files;
pub mod flake;
#[path = "gen.rs"]
pub mod r#gen;
#[cfg(test)]
mod fronttest;
pub mod grammar;
pub mod hash;
pub mod heap;
pub mod json;
#[cfg(feature = "rattle")]
mod lanes;
#[cfg(not(feature = "rattle"))]
#[path = "lanes_rustc.rs"]
mod lanes;
#[cfg(feature = "rattle")]
mod lanes_scan;
#[cfg(not(feature = "rattle"))]
#[path = "lanes_scan_rustc.rs"]
mod lanes_scan;
pub mod lex;
pub mod nar;
pub mod ops;
pub mod origin;
pub mod parse;
pub mod pos;
pub mod print;
pub mod quick;
pub mod regex;
mod report;
pub mod run;
pub mod scan;
pub mod set;
pub mod shape;
pub mod skip;
pub mod slow;
pub mod source;
pub mod spath;
pub mod show;
pub mod strings;
pub mod sym;
pub mod sys;
pub mod table;
#[cfg(test)]
mod testing;
pub mod toml;
mod verify;
mod tree_text;
pub mod version;
pub mod vm;
pub mod word;
pub mod xml;
