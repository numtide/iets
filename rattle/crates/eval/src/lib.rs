//! A Nix evaluator, written for rustc and for Rattle.
//!
//! `INTERFACES.md` in this folder tells which module does what.

mod assert;
pub mod builtins;
pub mod check;
pub mod code;
pub mod ctx;
mod details;
pub mod drv;
pub mod error;
pub mod files;
pub mod flake;
#[path = "gen.rs"]
pub mod r#gen;
pub mod hash;
pub mod heap;
pub mod json;
#[cfg(feature = "rattle")]
mod lanes;
#[cfg(not(feature = "rattle"))]
#[path = "lanes_rustc.rs"]
mod lanes;
pub mod lex;
pub mod nar;
pub mod ops;
pub mod origin;
pub mod parse;
pub mod pos;
pub mod print;
pub mod regex;
mod report;
pub mod run;
pub mod set;
pub mod shape;
pub mod skip;
pub mod slow;
pub mod spath;
pub mod sym;
pub mod sys;
pub mod table;
#[cfg(test)]
mod testing;
pub mod toml;
mod tree_text;
pub mod version;
pub mod vm;
pub mod word;
pub mod xml;
