//! The options of a derivation, as Nix 2.36 reads them when it makes one
//! (derivation-options.cc:derivationOptionsFromStructuredAttrs). iets reads
//! them only to refuse what Nix refuses: an option of the wrong type, and an
//! `exportReferencesGraph` that names no store path.

use serde_json::Value;

use crate::store::drv::Derivation;
use crate::store::json::document_of;
use crate::store::path::{StorePath, store_dir};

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

fn structured(attrs: &serde_json::Map<String, Value>) -> R {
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

/// What Nix refuses in the options of `drv`.
pub(super) fn check(drv: &Derivation) -> R {
    let Some(json) = &drv.structured_attrs else {
        return drv
            .env_str("exportReferencesGraph")
            .map_or(Ok(()), graph_pairs);
    };
    // text that is no JSON object was refused when the derivation took it
    match serde_json::from_str::<Value>(document_of(json)) {
        Ok(Value::Object(attrs)) => structured(&attrs),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    fn with(json: &str) -> R {
        check(&Derivation {
            structured_attrs: Some(json.into()),
            ..Derivation::default()
        })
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
    fn a_graph_without_structured_attrs(#[case] text: &str, #[case] why: &str) {
        let e = graph_pairs(text).unwrap_err();
        assert!(e.contains(why), "{e}");
    }
}
