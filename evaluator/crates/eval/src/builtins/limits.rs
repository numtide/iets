//! What limits a builtin in a helper: rule 3 in `ahead.rs`. `tests/ahead/table.py calls` gives large values to each of them.
//!
//! Before a builtin gets a set, a text or a number, these questions came already: a whole set (`ask_names_of`), a text as a
//! `Vec` or a symbol (`ask_room`), the call of a function (`safe_point!`), and a list of `list_of` (`ask_room`).

use super::BUILTINS;

/// The cost does not depend on the size of a value.
const FIXED: &str = "abort break elemAt functionArgs getAttr getEnv hasAttr hasContext head isAttrs isBool isFloat isFunction isInt \
    isList isNull isPath isString length parseDrvName seq stringLength substring tail throw typeOf unsafeGetAttrPos \
    unsafeDiscardStringContext add sub mul div bitAnd bitOr bitXor ceil floor lineOfPosition columnOfPosition storePath \
    placeholder convertHash pathExists readFileType tryEval addErrorContext aheadPart";

/// One pass over a set with at most `MOST_NAMES` names, a list or a text with at most `MOST_AT_ONCE` bytes.
const ONE_PASS: &str = "attrNames attrValues intersectAttrs mapAttrs removeAttrs map genList getContext appendContext \
    unsafeDiscardOutputDependency addDrvOutputDependencies compareVersions splitVersion baseNameOf dirOf toPath toString";

/// A loop with a question for each item, or with a `Pace`.
const LOOP: &str = "all any catAttrs concatLists concatMap concatStringsSep deepSeq derivationStrict elem filter foldl' fromJSON \
    fromTOML genericClosure groupBy hashString lessThan listToAttrs match partition replaceStrings sort split toJSON toXML \
    zipAttrsWith findFile aheadIsEqual aheadIsLikeItself aheadIsDeep aheadParts";

/// `ask_to_read`: only ordinary files, up to a limit, and the read and the hash have a `Pace`. The main thread does the rest.
const FILE: &str = "hashFile import scopedImport path filterSource readFile readDir toFile";

/// A helper leaves these to the main thread, because they print, wait or have an effect outside.
const MAIN: &str = "trace traceVerbose warn hostValue hostFunction hostBuiltin1 hostBuiltin2 hostBuiltin3 hostBuiltin4 hostBuiltin5 \
    hostBuiltin6 hostBuiltin7 hostBuiltin8 outputOf fetchurl fetchTarball fetchGit fetchTree \
    fetchFinalTree fetchMercurial fetchClosure unknownTreeAttribute countRevisions getFlake parseFlakeRef flakeRefToString";

#[test]
fn each_builtin_has_a_limit() {
    let known: Vec<&str> =
        [FIXED, ONE_PASS, LOOP, FILE, MAIN].iter().flat_map(|names| names.split_whitespace()).collect();
    let all: Vec<&str> = BUILTINS.iter().map(|builtin| super::short_name(builtin.name)).collect();
    let missing: Vec<&&str> =
        all.iter().filter(|name| known.iter().filter(|other| other == name).count() != 1).collect();
    assert!(missing.is_empty(), "without a limit, or with two: {missing:?}");
    let unknown: Vec<&&str> = known.iter().filter(|name| !all.contains(name)).collect();
    assert!(unknown.is_empty(), "no builtins: {unknown:?}");
}
