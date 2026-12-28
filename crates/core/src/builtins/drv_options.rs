//! The options of a derivation, as Nix 2.36 reads them when it makes one
//! (derivation-options.cc:derivationOptionsFromStructuredAttrs). iets reads
//! them only to refuse what Nix refuses: an option of the wrong type, and an
//! `exportReferencesGraph` that names no store path.

use std::cell::RefCell;
use std::ops::Range;

use serde_json::{Map, Value};

use crate::store::drv::Derivation;
use crate::store::json::members;
use crate::store::path::{StorePath, store_dir};
use crate::syntax::symbol::{FxHashMap, FxHashSet};

type R<T = ()> = Result<T, String>;

/// nlohmann's `type_name`.
fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// json-utils.cc:ensureType.
fn expect<'a>(v: &'a Value, want: &str) -> R<&'a Value> {
    match type_name(v) == want {
        true => Ok(v),
        false => Err(format!(
            "Expected JSON value to be of type '{want}' but it is of type '{}': {v}",
            type_name(v)
        )),
    }
}

fn string_list(v: &Value) -> R {
    let items = expect(v, "array")?.as_array().expect("an array");
    items.iter().try_for_each(|s| expect(s, "string").map(drop))
}

/// derivation-options.cc:parseSingleDerivedPath: a store path, with or
/// without a path below it, or the placeholder of an output that has no
/// path yet.
fn store_object(path: &str) -> R {
    let placeholder = path.strip_prefix('/').is_some_and(|rest| {
        let hash = rest.split('/').next().unwrap_or("");
        hash.len() == 52 && hash.bytes().all(|b| b.is_ascii_alphanumeric())
    });
    if placeholder {
        return Ok(());
    }
    let dir = store_dir();
    let Some(rest) = path.strip_prefix(dir).and_then(|r| r.strip_prefix('/')) else {
        return Err(format!("path '{path}' is not in the Nix store"));
    };
    let name = rest.split('/').next().unwrap_or("");
    StorePath::parse(&format!("{dir}/{name}"))
        .map(drop)
        .map_err(|e| e.to_string())
}

/// derivation-options.cc:flatten.
fn graph_paths(v: &Value) -> R {
    match v {
        Value::Array(items) => items.iter().try_for_each(graph_paths),
        Value::String(s) => store_object(s),
        _ => Err("'exportReferencesGraph' value is not an array or a string".into()),
    }
}

/// `key` when `structured` reads it.
pub(super) fn name(key: &str) -> Option<&'static str> {
    Some(match key {
        "outputChecks" => "outputChecks",
        "unsafeDiscardReferences" => "unsafeDiscardReferences",
        "exportReferencesGraph" => "exportReferencesGraph",
        "__sandboxProfile" => "__sandboxProfile",
        "__noChroot" => "__noChroot",
        "__impureHostDeps" => "__impureHostDeps",
        "impureEnvVars" => "impureEnvVars",
        "__darwinAllowLocalNetworking" => "__darwinAllowLocalNetworking",
        "requiredSystemFeatures" => "requiredSystemFeatures",
        "preferLocalBuild" => "preferLocalBuild",
        "allowSubstitutes" => "allowSubstitutes",
        _ => return None,
    })
}

fn structured(attrs: &Map<String, Value>) -> R {
    if let Some(checks) = attrs.get("outputChecks") {
        for output in expect(checks, "object")?
            .as_object()
            .expect("an object")
            .values()
        {
            let output = expect(output, "object")?.as_object().expect("an object");
            for name in ["maxSize", "maxClosureSize"] {
                if let Some(v) = output.get(name).filter(|v| !v.is_number()) {
                    return Err(format!(
                        "[json.exception.type_error.302] type must be number, but is {}",
                        type_name(v)
                    ));
                }
            }
            for name in [
                "allowedReferences",
                "disallowedReferences",
                "allowedRequisites",
                "disallowedRequisites",
            ] {
                output.get(name).map_or(Ok(()), string_list)?;
            }
        }
    }
    if let Some(v) = attrs.get("unsafeDiscardReferences") {
        let outputs = expect(v, "object")?.as_object().expect("an object");
        for flag in outputs.values() {
            expect(flag, "boolean")?;
        }
    }
    // not an object: Nix warns and reads no graph
    if let Some(graphs) = attrs
        .get("exportReferencesGraph")
        .and_then(Value::as_object)
    {
        graphs.values().try_for_each(graph_paths)?;
    }
    if let Some(v) = attrs.get("__sandboxProfile") {
        expect(v, "string")?;
    }
    if let Some(v) = attrs.get("__noChroot") {
        expect(v, "boolean")?;
    }
    for name in ["__impureHostDeps", "impureEnvVars"] {
        attrs.get(name).map_or(Ok(()), string_list)?;
    }
    if let Some(v) = attrs.get("__darwinAllowLocalNetworking") {
        expect(v, "boolean")?;
    }
    attrs
        .get("requiredSystemFeatures")
        .map_or(Ok(()), string_list)?;
    for name in ["preferLocalBuild", "allowSubstitutes"] {
        if let Some(v) = attrs.get(name) {
            expect(v, "boolean")?;
        }
    }
    Ok(())
}

/// The `exportReferencesGraph` of a derivation without structured
/// attributes: pairs of a file name and a store path.
fn graph_pairs(text: &str) -> R {
    let tokens: Vec<&str> = text.split_ascii_whitespace().collect();
    if !tokens.len().is_multiple_of(2) {
        return Err(format!(
            "odd number of tokens in 'exportReferencesGraph': '{text}'"
        ));
    }
    for pair in tokens.chunks(2) {
        let name = pair[0].as_bytes();
        let first = name[0].is_ascii_alphabetic() || name[0] == b'_';
        let rest = |b: &u8| b.is_ascii_alphanumeric() || b"_.-".contains(b);
        if !first || !name[1..].iter().all(rest) {
            return Err(format!(
                "invalid file name '{}' in 'exportReferencesGraph'",
                pair[0]
            ));
        }
        store_object(pair[1])?;
    }
    Ok(())
}

/// What Nix refuses in the options of `drv`. `made` is where the option
/// values are in a `__json` text that `derivationStrict` wrote, and `None`
/// for a text the caller gave. Only the options are parsed: to parse the
/// whole text of each nixpkgs derivation costs 5 % of a NixOS evaluation.
pub(super) fn check(drv: &Derivation, made: Option<&[(&'static str, Range<usize>)]>) -> R {
    let Some(json) = &drv.structured_attrs else {
        // lossy: bytes that are not UTF-8 name no store path, as in Nix
        return (drv.env_get("exportReferencesGraph"))
            .map_or(Ok(()), |bytes| graph_pairs(&String::from_utf8_lossy(bytes)));
    };
    match made {
        Some(options) => {
            (options.iter()).try_for_each(|(name, at)| option(name, &json[at.clone()]))
        }
        None => {
            (members(json.as_bytes(), name).iter()).try_for_each(|(name, text)| option(name, text))
        }
    }
}

#[inline(never)]
fn option(name: &'static str, text: &str) -> R {
    if RIGHT.with_borrow(|right| right.get(name).is_some_and(|texts| texts.contains(text))) {
        return Ok(());
    }
    // serde_json stops at 128 levels and nlohmann does not; to let the
    // value pass is to skip the check (docs/reference/divergences.md)
    let value = serde_json::from_str(text)
        .map_err(|_| format!("the '{name}' attribute is nested deeper than 128 levels"))?;
    structured(&Map::from_iter([(name.to_string(), value)]))?;
    if text.len() <= SHORT {
        RIGHT.with_borrow_mut(|right| {
            let texts = right.entry(name).or_default();
            if texts.len() < KEPT {
                texts.insert(text.into());
            }
        });
    }
    Ok(())
}

const SHORT: usize = 4096;
const KEPT: usize = 32;

thread_local! {
    /// The option values that passed. Most derivations of nixpkgs give the
    /// same few, such as the `impureEnvVars` of `fetchurl`, and to parse
    /// each one again costs 1.5 % of a NixOS evaluation. At most `KEPT`
    /// texts of `SHORT` bytes are kept for each option.
    static RIGHT: RefCell<FxHashMap<&'static str, FxHashSet<Box<str>>>> = RefCell::default();
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    fn with(json: &str) -> R {
        check(
            &Derivation {
                structured_attrs: Some(json.into()),
                ..Derivation::default()
            },
            None,
        )
    }

    #[test]
    fn only_the_given_places_are_parsed() {
        let json = r#"{"a":not json,"allowSubstitutes":0}"#;
        let drv = Derivation {
            structured_attrs: Some(json.into()),
            ..Derivation::default()
        };
        let at = json.find('0').unwrap();
        let e = check(&drv, Some(&[("allowSubstitutes", at..at + 1)])).unwrap_err();
        assert!(e.contains("of type 'boolean'"), "{e}");
        check(&drv, Some(&[])).unwrap();
    }

    #[test]
    fn depth_outside_an_option_is_no_way_past_the_check() {
        let nest = |n: usize| format!("{}0{}", "[".repeat(n), "]".repeat(n));
        let e = with(&format!(
            r#"{{"allowSubstitutes":0,"nested":{}}}"#,
            nest(300)
        ))
        .unwrap_err();
        assert!(e.contains("of type 'boolean'"), "{e}");
        let e = with(&format!(r#"{{"impureEnvVars":{}}}"#, nest(300))).unwrap_err();
        assert!(e.contains("nested deeper than 128 levels"), "{e}");
    }

    #[rstest]
    #[case(
        r#"{"allowSubstitutes":0}"#,
        "of type 'boolean' but it is of type 'number': 0"
    )]
    #[case(
        r#"{"preferLocalBuild":"x"}"#,
        "of type 'boolean' but it is of type 'string': \"x\""
    )]
    #[case(
        r#"{"__noChroot":null}"#,
        "of type 'boolean' but it is of type 'null': null"
    )]
    #[case(r#"{"__sandboxProfile":1}"#, "of type 'string'")]
    #[case(r#"{"a":[{"b":1}],"\u005f_noChroot":1,"z":null}"#, "of type 'boolean'")]
    #[case(r#"{"impureEnvVars":1}"#, "of type 'array'")]
    #[case(r#"{"__impureHostDeps":[1]}"#, "of type 'string'")]
    #[case(r#"{"unsafeDiscardReferences":1}"#, "of type 'object'")]
    #[case(r#"{"unsafeDiscardReferences":{"out":1}}"#, "of type 'boolean'")]
    #[case(r#"{"outputChecks":1}"#, "of type 'object'")]
    #[case(r#"{"outputChecks":{"out":1}}"#, "of type 'object'")]
    #[case(
        r#"{"outputChecks":{"out":{"maxSize":"x"}}}"#,
        "type must be number, but is string"
    )]
    #[case(
        r#"{"outputChecks":{"out":{"maxSize":true}}}"#,
        "type must be number, but is boolean"
    )]
    #[case(
        r#"{"outputChecks":{"out":{"allowedReferences":1}}}"#,
        "of type 'array'"
    )]
    #[case(r#"{"exportReferencesGraph":{"a":1}}"#, "is not an array or a string")]
    #[case("\u{feff}{\"allowSubstitutes\":0}\0}", "of type 'boolean'")]
    #[case(
        r#"{"exportReferencesGraph":{"a":["/x"]}}"#,
        "path '/x' is not in the Nix store"
    )]
    fn a_wrong_option_is_refused(#[case] json: &str, #[case] why: &str) {
        let e = with(json).unwrap_err();
        assert!(e.contains(why), "{e}");
    }

    #[rstest]
    #[case("{}")]
    #[case(r#"{"allowSubstitutes":false,"__noChroot":true}"#)]
    #[case(r#"{"exportReferencesGraph":1}"#)]
    #[case(r#"{"outputChecks":{"zz":{}}}"#)]
    #[case(r#"{"outputChecks":{"out":{"maxSize":1.5,"maxClosureSize":-1,"ignoreSelfRefs":1}}}"#)]
    #[case(r#"{"outputChecks":{"out":{"allowedReferences":["zz","/x"]}}}"#)]
    #[case(r#"{"allowedReferences":1}"#)]
    fn what_nix_takes_is_taken(#[case] json: &str) {
        with(json).unwrap();
    }

    #[rstest]
    #[case("a", "odd number of tokens")]
    #[case("1a /x", "invalid file name '1a'")]
    #[case("a b", "path 'b' is not in the Nix store")]
    #[case("a \u{fffd}", "is not in the Nix store")]
    fn a_graph_without_structured_attrs(#[case] text: &str, #[case] why: &str) {
        let e = graph_pairs(text).unwrap_err();
        assert!(e.contains(why), "{e}");
    }
}
