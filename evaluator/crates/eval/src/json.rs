//! JSON texts and Nix values.

mod float;
mod read;
mod write;

pub use crate::escape::write_json_string as write_string;
pub use float::float_text;
pub(crate) use read::nul_message;

#[cfg(test)]
mod tests {
    use crate::testing::eval;

    #[test]
    fn there_and_back() {
        for (expression, expected) in [
            (
                "builtins.toJSON { b = [ 1 null \"\\n\" ]; a = { outPath = \"x\"; }; }",
                r#""{\"a\":\"x\",\"b\":[1,null,\"\\n\"]}""#,
            ),
            (
                "builtins.fromJSON \"{\\\"a\\\": [1, 2.5, \\\"\\\\u00e9\\\"], \\\"b\\\": {}}\"",
                "{ a = [ 1 2.5 \"é\" ]; b = { }; }",
            ),
            ("builtins.toJSON (x: x)", "error: cannot convert a function to JSON"),
        ] {
            assert_eq!(eval(expression), expected);
        }
    }
}
