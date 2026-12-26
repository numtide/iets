use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::{env, error, fmt};

use super::hash::{self, Hash, HashAlgo, HashFormat, compress_hash, hash_bytes, is_nix32_char};

use crate::events::{self, Field};
use crate::sys;

struct StoreDir {
    /// As the hash and a derivation spell it
    native: String,
    /// As the evaluator spells a path
    internal: Vec<u8>,
}

/// The store directory, which every store path hash takes as input. `NIX_STORE_DIR`
/// or `NIX_STORE` name it, and the host decides otherwise: `/nix/store` on
/// Unix and `%PROGRAMDATA%\nix\store` on Windows, as Nix does.
pub fn store_dir() -> &'static str {
    &store_dir_info().native
}

static DIR: OnceLock<StoreDir> = OnceLock::new();

impl StoreDir {
    fn new(native: String) -> StoreDir {
        let internal = sys::path_to_internal(Path::new(&native));
        StoreDir { native, internal }
    }
}

/// Fixes the store directory before its first use, for code that compares
/// with paths under another one.
pub fn pin_store_dir(dir: &str) {
    let got = &DIR.get_or_init(|| StoreDir::new(dir.to_string())).native;
    assert_eq!(got, dir, "the store dir was already resolved");
}

fn store_dir_info() -> &'static StoreDir {
    DIR.get_or_init(|| {
        let var = |n| env::var(n).ok().filter(|v| !v.is_empty());
        let set = var("NIX_STORE_DIR").or_else(|| var("NIX_STORE"));
        // the unit tests compare with Nix's paths under /nix/store
        #[cfg(test)]
        let set = Some("/nix/store".to_string()).or(set);
        // so do those of the crates above, but cargo builds the binary for the
        // tests with this feature too, and that one must heed the variables
        #[cfg(all(not(test), feature = "testkit"))]
        let set = set.or_else(|| Some("/nix/store".to_string()));
        StoreDir::new(resolve_store_dir(
            set.as_deref(),
            var("PROGRAMDATA").as_deref(),
            cfg!(windows),
        ))
    })
}

/// A store directory is absolute and has no trailing separator. A Unix one
/// stays valid on Windows, where it hashes like Linux does.
fn resolve_store_dir(set: Option<&str>, program_data: Option<&str>, windows: bool) -> String {
    let default = || match windows {
        true => format!(r"{}\nix\store", program_data.unwrap_or(r"C:\ProgramData")),
        false => "/nix/store".to_string(),
    };
    let Some(set) = set else {
        return default();
    };
    let absolute = set.starts_with('/') || windows && (set.as_bytes().get(1) == Some(&b':'));
    if !absolute {
        eprintln!("warning: ignoring NIX_STORE_DIR '{set}', it is not an absolute path");
        return default();
    }
    let trimmed = set.trim_end_matches(|c| c == '/' || windows && c == '\\');
    match trimmed.is_empty() {
        true => set[..1].to_string(),
        false => trimmed.to_string(),
    }
}

/// What follows `<store dir>/` in `p`, whether `p` spells the directory as a
/// string does or as a path does.
pub fn strip_store_dir(p: &[u8]) -> Option<&[u8]> {
    let d = store_dir_info();
    [d.native.as_bytes(), &d.internal]
        .into_iter()
        .find_map(|dir| p.strip_prefix(dir)?.strip_prefix(b"/"))
}

/// `<store dir>/<base><rest>` as `base` and `rest`, which is empty or starts
/// with `/`.
pub fn split_store_path(p: &[u8]) -> Option<(&[u8], &[u8])> {
    let rest = strip_store_dir(p)?;
    let end = rest.iter().position(|&b| b == b'/').unwrap_or(rest.len());
    Some(rest.split_at(end))
}

/// The first store directory prefix in `text`, as its start and length.
/// Daemon messages name the default directory too, so both are matched.
pub fn find_store_prefix(text: &str) -> Option<(usize, usize)> {
    let own = format!("{}/", store_dir());
    ["/nix/store/", own.as_str()]
        .into_iter()
        .filter_map(|p| Some((text.find(p)?, p.len())))
        .min()
}

const STORE_PATH_HASH_BYTES: usize = 20;

/// Mirrors path.hh:StorePath::HashLen (base32 characters).
pub const HASH_PART_LEN: usize = 32;

/// Mirrors path.hh:StorePath::MaxPathLen.
pub const MAX_NAME_LEN: usize = 211;

pub const DRV_EXTENSION: &str = ".drv";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StorePathError(pub String);

impl fmt::Display for StorePathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl error::Error for StorePathError {}

/// A store path stored as its base name `<hash>-<name>`, like path.hh:StorePath.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StorePath {
    base_name: String,
}

impl fmt::Debug for StorePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "StorePath({})", self.base_name)
    }
}

impl fmt::Display for StorePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(store_dir())?;
        f.write_str("/")?;
        f.write_str(&self.base_name)
    }
}

/// A byte a store path's base name may hold (path.cc:checkName).
pub fn is_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.' | b'_' | b'?' | b'=')
}

/// Mirrors path.cc:checkName.
pub fn check_name(name: &str) -> Result<(), StorePathError> {
    if name.is_empty() {
        return Err(StorePathError("name must not be empty".into()));
    }
    if name.len() > MAX_NAME_LEN {
        return Err(StorePathError(format!(
            "name '{name}' must be no longer than {MAX_NAME_LEN} characters"
        )));
    }
    let b = name.as_bytes();
    if b[0] == b'.' {
        if b.len() == 1 {
            return Err(StorePathError(format!("name '{name}' is not valid")));
        }
        if b[1] == b'-' {
            return Err(StorePathError(format!(
                "name '{name}' is not valid: first dash-separated component must not be '.'"
            )));
        }
        if b[1] == b'.' {
            if b.len() == 2 {
                return Err(StorePathError(format!("name '{name}' is not valid")));
            }
            if b[2] == b'-' {
                return Err(StorePathError(format!(
                    "name '{name}' is not valid: first dash-separated component must not be '..'"
                )));
            }
        }
    }
    for &c in b {
        if !is_name_byte(c) {
            return Err(StorePathError(format!(
                "name '{name}' contains illegal character '{}'",
                c as char
            )));
        }
    }
    Ok(())
}

impl StorePath {
    /// Mirrors path.cc:StorePath::StorePath(const Hash &, std::string_view name).
    pub fn new(hash: &Hash, name: &str) -> Result<StorePath, StorePathError> {
        check_name(name)?;
        if hash.bytes().len() != STORE_PATH_HASH_BYTES {
            return Err(StorePathError(format!(
                "store path hash must be {STORE_PATH_HASH_BYTES} bytes, got {}",
                hash.bytes().len()
            )));
        }
        let mut base_name = String::with_capacity(HASH_PART_LEN + 1 + name.len());
        hash::nix32_encode_into(&mut base_name, hash.bytes());
        base_name.push('-');
        base_name.push_str(name);
        Ok(StorePath { base_name })
    }

    /// Mirrors path.cc:StorePath::StorePath(std::string_view baseName): `<hash>-<name>`.
    pub fn from_base_name(base_name: &str) -> Result<StorePath, StorePathError> {
        let bad = |why: &str| {
            StorePathError(format!(
                "path '{base_name}' is not a valid store path: {why}"
            ))
        };
        if base_name.len() < HASH_PART_LEN + 1 {
            return Err(bad("path too short"));
        }
        // the hash part first, as Nix does; once it is all base-32, byte 32 is
        // a char boundary. Nix never checks the dash (docs/reference/divergences.md)
        if let Some(&c) = base_name.as_bytes()[..HASH_PART_LEN]
            .iter()
            .find(|&&c| !is_nix32_char(c))
        {
            return Err(bad(&format!(
                "illegal base-32 character '{}' in the hash part",
                c as char
            )));
        }
        let Some(name) = base_name[HASH_PART_LEN..].strip_prefix('-') else {
            return Err(bad("missing dash"));
        };
        check_name(name).map_err(|e| bad(&e.0))?;
        Ok(StorePath {
            base_name: base_name.to_string(),
        })
    }

    /// Mirrors store-api.cc:StoreDirConfig::parseStorePath: `/nix/store/<hash>-<name>`.
    pub fn parse(path: &str) -> Result<StorePath, StorePathError> {
        let bad = || StorePathError(format!("path '{path}' is not in the Nix store"));
        let rest = path.strip_prefix(store_dir()).ok_or_else(bad)?;
        let rest = rest.strip_prefix('/').ok_or_else(bad)?;
        if rest.contains('/') {
            return Err(bad());
        }
        Self::from_base_name(rest)
    }

    pub fn base_name(&self) -> &str {
        &self.base_name
    }

    /// Where the host filesystem stores this path.
    pub fn on_disk(&self) -> PathBuf {
        sys::native_path(&store_dir_info().internal).join(self.base_name())
    }

    pub fn hash_part(&self) -> &str {
        &self.base_name[..HASH_PART_LEN]
    }

    pub fn name(&self) -> &str {
        &self.base_name[HASH_PART_LEN + 1..]
    }

    /// Mirrors path.hh:StorePath::isDerivation.
    pub fn is_derivation(&self) -> bool {
        self.name().ends_with(DRV_EXTENSION)
    }

    /// The full path `/nix/store/<hash>-<name>` (store-api.cc:printStorePath).
    /// Made at its size: `to_string` goes through `Display`, which grows
    /// the string over its three writes.
    pub fn to_full_string(&self) -> String {
        let dir = store_dir();
        let mut s = String::with_capacity(dir.len() + 1 + self.base_name.len());
        s.push_str(dir);
        s.push('/');
        s.push_str(&self.base_name);
        s
    }
}

impl Field for &StorePath {
    fn write(self, out: &mut Vec<u8>) {
        let start = out.len();
        out.extend_from_slice(store_dir().as_bytes());
        out.push(b'/');
        out.extend_from_slice(self.base_name().as_bytes());
        events::quote_in_place(out, start);
    }
}

/// `NAME` of `[/nix/store/]<hash>-NAME[.drv]`, the way a build log names a
/// derivation no attribute points at. Text without a hash part stays as it is.
pub fn drv_name(path: &str) -> &str {
    let base = path.rsplit('/').next().unwrap_or(path);
    let name = base.strip_suffix(".drv").unwrap_or(base);
    match name.split_once('-') {
        Some((hash, rest)) if hash.len() == HASH_PART_LEN => rest,
        _ => name,
    }
}

/// Mirrors store-dir-config.cc:makeStorePath(type, const Hash &, name). The
/// `<algo>:<base16>` of the hash goes straight into the payload.
pub fn make_store_path(ty: &str, hash: &Hash, name: &str) -> Result<StorePath, StorePathError> {
    let mut s = String::with_capacity(ty.len() + store_dir().len() + name.len() + 80);
    s.push_str(ty);
    s.push(':');
    hash.write_string_with(&mut s, HashFormat::Base16, true);
    s.push(':');
    s.push_str(store_dir());
    s.push(':');
    s.push_str(name);
    from_payload(&s, name)
}

fn from_payload(payload: &str, name: &str) -> Result<StorePath, StorePathError> {
    let h = compress_hash(
        &hash_bytes(HashAlgo::Sha256, payload.as_bytes()),
        STORE_PATH_HASH_BYTES,
    );
    StorePath::new(&h, name)
}

/// Mirrors derivations.cc:outputPathName: "out" keeps the name, others get `<name>-<id>`.
pub fn output_path_name(drv_name: &str, output_name: &str) -> String {
    if output_name == "out" {
        drv_name.to_string()
    } else {
        format!("{drv_name}-{output_name}")
    }
}

/// Mirrors store-dir-config.cc:makeOutputPath.
pub fn make_output_path(
    output_name: &str,
    hash: &Hash,
    drv_name: &str,
) -> Result<StorePath, StorePathError> {
    make_store_path(
        &format!("output:{output_name}"),
        hash,
        &output_path_name(drv_name, output_name),
    )
}

/// Mirrors content-address.hh:FileIngestionMethod (Git is not supported).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum IngestionMethod {
    Flat,
    Recursive,
    /// `outputHashMode = "text"`: the output is addressed as `.drv` files and
    /// `builtins.toFile` are. A derivation whose output is itself a `.drv`
    /// needs it, so it is the producer half of a dynamic derivation.
    Text,
}

impl IngestionMethod {
    /// Mirrors content-address.cc:ContentAddressMethod::renderPrefix.
    pub fn prefix(self) -> &'static str {
        match self {
            IngestionMethod::Flat => "",
            IngestionMethod::Recursive => "r:",
            IngestionMethod::Text => "text:",
        }
    }

    /// Mirrors primops.cc:derivationStrict `handleHashMode` ("flat", "recursive", "nar", "text").
    pub fn parse(s: &str) -> Option<IngestionMethod> {
        match s {
            "flat" => Some(IngestionMethod::Flat),
            "recursive" | "nar" => Some(IngestionMethod::Recursive),
            "text" => Some(IngestionMethod::Text),
            _ => None,
        }
    }
}

/// Mirrors store-dir-config.cc:makeType: references are appended to the type string.
fn make_type<'a>(
    mut ty: String,
    references: impl IntoIterator<Item = &'a StorePath> + Clone,
    self_ref: bool,
) -> String {
    let n: usize = (references.clone().into_iter())
        .map(|r| r.base_name().len() + store_dir().len() + 2)
        .sum();
    ty.reserve(n + 5);
    for r in references {
        ty.push(':');
        ty.push_str(store_dir());
        ty.push('/');
        ty.push_str(r.base_name());
    }
    if self_ref {
        ty.push_str(":self");
    }
    ty
}

/// Mirrors store-dir-config.cc:makeFixedOutputPath. Only recursive sha256 may carry references.
pub fn make_fixed_output_path(
    method: IngestionMethod,
    hash: &Hash,
    name: &str,
    references: &BTreeSet<StorePath>,
) -> Result<StorePath, StorePathError> {
    make_fixed_output_path_self(method, hash, name, references, false)
}

/// [`make_fixed_output_path`] where the path may also refer to itself, which
/// only recursive sha256 allows.
pub fn make_fixed_output_path_self(
    method: IngestionMethod,
    hash: &Hash,
    name: &str,
    references: &BTreeSet<StorePath>,
    self_ref: bool,
) -> Result<StorePath, StorePathError> {
    if self_ref && (method != IngestionMethod::Recursive || hash.algo != HashAlgo::Sha256) {
        return Err(StorePathError(format!(
            "'{name}' cannot refer to itself with this content address"
        )));
    }
    if method == IngestionMethod::Text {
        if hash.algo != HashAlgo::Sha256 {
            return Err(StorePathError(format!(
                "text content address of '{name}' must be sha256, not {}",
                hash.algo.name()
            )));
        }
        return make_text_path(name, hash, references);
    }
    if hash.algo == HashAlgo::Sha256 && method == IngestionMethod::Recursive {
        return make_store_path(
            &make_type("source".into(), references, self_ref),
            hash,
            name,
        );
    }
    if !references.is_empty() {
        return Err(StorePathError(format!(
            "fixed output derivation '{name}' is not allowed to refer to other store paths"
        )));
    }
    let mut payload = String::with_capacity(96);
    payload.push_str("fixed:out:");
    payload.push_str(method.prefix());
    hash.write_string_with(&mut payload, HashFormat::Base16, true);
    payload.push(':');
    let digest = hash_bytes(HashAlgo::Sha256, payload.as_bytes());
    make_store_path("output:out", &digest, name)
}

/// Mirrors store-dir-config.cc:makeFixedOutputPathFromCA for TextInfo (builtins.toFile, .drv files).
pub fn make_text_path(
    name: &str,
    hash: &Hash,
    references: &BTreeSet<StorePath>,
) -> Result<StorePath, StorePathError> {
    make_text_path_sorted(name, hash, references)
}

/// `references` sorted and deduplicated.
pub fn make_text_path_sorted<'a>(
    name: &str,
    hash: &Hash,
    references: impl IntoIterator<Item = &'a StorePath> + Clone,
) -> Result<StorePath, StorePathError> {
    assert_eq!(hash.algo, HashAlgo::Sha256);
    make_store_path(&make_type("text".into(), references, false), hash, name)
}

/// Mirrors derivations.cc:hashPlaceholder: the env value of a floating CA output.
pub fn hash_placeholder(output_name: &str) -> String {
    let h = hash_bytes(
        HashAlgo::Sha256,
        format!("nix-output:{output_name}").as_bytes(),
    );
    render_placeholder(&h)
}

/// Renders a placeholder hash as a slash followed by its Nix32 digits.
pub fn render_placeholder(h: &Hash) -> String {
    let mut s = String::with_capacity(1 + hash::nix32_encoded_len(HashAlgo::Sha256.size()));
    s.push('/');
    hash::nix32_encode_into(&mut s, h.bytes());
    s
}

/// Mirrors downstream-placeholder.cc:DownstreamPlaceholder::unknownCaOutput:
/// what stands for an output path that only the build of `drv_path` gives.
pub fn unknown_ca_output(drv_path: &StorePath, drv_name: &str, output: &str) -> Hash {
    let clear = format!(
        "nix-upstream-output:{}:{}",
        drv_path.hash_part(),
        output_path_name(drv_name, output)
    );
    hash_bytes(HashAlgo::Sha256, clear.as_bytes())
}

/// Mirrors downstream-placeholder.cc:DownstreamPlaceholder::unknownDerivation:
/// an output of a derivation that is itself the output of one.
pub fn unknown_derivation(parent: &Hash, output: &str) -> Hash {
    let clear = format!(
        "nix-computed-output:{}:{}",
        compress_hash(parent, 20).to_nix32(),
        output
    );
    hash_bytes(HashAlgo::Sha256, clear.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::resolve_store_dir as resolve;
    use rstest::rstest;

    #[test]
    fn store_path_hash_width_is_checked() {
        for algo in [HashAlgo::Md5, HashAlgo::Sha256] {
            assert!(StorePath::new(&hash_bytes(algo, b"x"), "x").is_err());
        }
        let sha256 = hash_bytes(HashAlgo::Sha256, b"x");
        for hash in [hash_bytes(HashAlgo::Sha1, b"x"), compress_hash(&sha256, 20)] {
            let path = StorePath::new(&hash, "x").unwrap();
            assert_eq!(path.hash_part(), hash.to_nix32());
            assert_eq!(path.name(), "x");
            assert_eq!(StorePath::from_base_name(path.base_name()).unwrap(), path);
        }
    }

    #[test]
    fn the_host_picks_the_store_directory() {
        assert_eq!(resolve(None, None, false), "/nix/store");
        assert_eq!(resolve(None, Some(r"D:\Data"), true), r"D:\Data\nix\store");
        assert_eq!(resolve(None, None, true), r"C:\ProgramData\nix\store");
    }

    #[test]
    fn the_directory_is_found_as_a_string_and_as_a_path() {
        let dir = store_dir();
        let internal = sys::path_to_internal(Path::new(dir));
        for spelled in [dir.as_bytes(), &internal] {
            let p = [spelled, b"/abc-x/sub"].concat();
            assert_eq!(strip_store_dir(&p), Some(&b"abc-x/sub"[..]));
            assert_eq!(strip_store_dir(spelled), None);
        }
        assert_eq!(strip_store_dir(b"/elsewhere/abc-x"), None);
    }

    #[test]
    fn an_override_is_absolute_and_has_no_trailing_separator() {
        assert_eq!(resolve(Some("/opt/store/"), None, false), "/opt/store");
        assert_eq!(resolve(Some("/"), None, false), "/");
        // a Unix directory stays usable on Windows, where it hashes like Linux
        assert_eq!(resolve(Some("/nix/store"), None, true), "/nix/store");
        assert_eq!(resolve(Some(r"E:\s\"), None, true), r"E:\s");
        // a relative one is refused
        assert_eq!(resolve(Some("store"), None, false), "/nix/store");
        assert_eq!(resolve(Some(r"E:\s"), None, false), "/nix/store");
    }
    use super::*;
    use crate::nar::nar_hash;
    use crate::nar::nar_hash_filtered;
    use crate::nar::tests::{Tree, tree};

    #[test]
    fn a_drv_name_has_no_hash_and_no_extension() {
        let h = "z4wkdlk69gck09s64a8ghpn6h7bxhkyy";
        assert_eq!(
            drv_name(&format!("/nix/store/{h}-hello-2.12.drv")),
            "hello-2.12"
        );
        assert_eq!(drv_name(&format!("{h}-source")), "source");
        assert_eq!(drv_name("plain"), "plain");
        assert_eq!(drv_name("short-hash.drv"), "short-hash");
    }

    fn set(paths: &[&str]) -> BTreeSet<StorePath> {
        paths.iter().map(|p| StorePath::parse(p).unwrap()).collect()
    }

    // nix-instantiate --eval -E 'builtins.toFile "foo" "bar"'
    #[test]
    fn to_file() {
        let h = hash_bytes(HashAlgo::Sha256, b"bar");
        let p = make_text_path("foo", &h, &BTreeSet::new()).unwrap();
        assert_eq!(
            p.to_string(),
            "/nix/store/vxjiwkjkn7x4079qvh1jkl5pn05j2aw0-foo"
        );
        assert_eq!(p.name(), "foo");
        assert_eq!(p.hash_part(), "vxjiwkjkn7x4079qvh1jkl5pn05j2aw0");
    }

    // nix-instantiate --eval -E 'let a = builtins.toFile "a" "x"; in builtins.toFile "b" "ref ${a}"'
    #[test]
    fn to_file_with_reference() {
        let a = make_text_path("a", &hash_bytes(HashAlgo::Sha256, b"x"), &BTreeSet::new()).unwrap();
        assert_eq!(
            a.to_string(),
            "/nix/store/12wigjpizrn8axaqxj288q1b751qmwya-a"
        );
        let contents = format!("ref {a}");
        let refs: BTreeSet<StorePath> = [a].into_iter().collect();
        let b = make_text_path(
            "b",
            &hash_bytes(HashAlgo::Sha256, contents.as_bytes()),
            &refs,
        )
        .unwrap();
        assert_eq!(
            b.to_string(),
            "/nix/store/kbnsdqvza4r1hzcr5vs2bhx8kv150g37-b"
        );
    }

    // nix-instantiate --eval -E '"${./tree}"' (tree from the nar.rs fixture)
    #[rstest]
    fn path_copy_directory(tree: Tree) {
        let h = nar_hash(&tree).unwrap();
        let p = make_fixed_output_path(IngestionMethod::Recursive, &h, "tree", &BTreeSet::new())
            .unwrap();
        // Windows has no executable bit, so `run.sh` archives as a plain file
        let want = match cfg!(unix) {
            true => "7achjqw6z8fr92f66lxll1lr3yzpqvc3-tree",
            false => "g0cpk0ypckagh7pql7dvnwl5sjzyc9yi-tree",
        };
        assert_eq!(p.to_string(), format!("{}/{want}", store_dir()));
    }

    // nix-instantiate --eval -E '"${./tree/a.txt}"'
    #[rstest]
    fn path_copy_file(tree: Tree) {
        let h = nar_hash(&tree.join("a.txt")).unwrap();
        let p = make_fixed_output_path(IngestionMethod::Recursive, &h, "a.txt", &BTreeSet::new())
            .unwrap();
        assert_eq!(
            p.to_string(),
            "/nix/store/zwki0nhs1pipypg3dgza58q0vyaa78pl-a.txt"
        );
    }

    // nix-instantiate --eval -E '"${builtins.filterSource (p: t: baseNameOf p != "sub") ./tree}"'
    #[rstest]
    fn filter_source(tree: Tree) {
        let (h, _) = nar_hash_filtered(&tree, HashAlgo::Sha256, None, &mut |p, _| {
            p.file_name().unwrap() != "sub"
        })
        .unwrap();
        let p = make_fixed_output_path(IngestionMethod::Recursive, &h, "tree", &BTreeSet::new())
            .unwrap();
        let want = match cfg!(unix) {
            true => "1rmqvsn4swz7n7vkjyvj6cldipi3gp8b-tree",
            false => "cyq83schjm526jx9m6y2irwmr82abpx5-tree",
        };
        assert_eq!(p.to_string(), format!("{}/{want}", store_dir()));
    }

    // nix-instantiate --eval --strict -E 'let d = builtins.derivation { name = "fx"; system = "x86_64-linux";
    //   builder = "/bin/sh"; outputHash = "ba78...15ad"; outputHashAlgo = "sha256"; }; in d.outPath'
    // and for "fr" the same with outputHashMode = "recursive"
    #[rstest]
    #[case::flat_sha256(
        IngestionMethod::Flat,
        "fx",
        "/nix/store/rfn4vzwhmb8r4k8gp16g27dqwjji5s37-fx"
    )]
    #[case::recursive_sha256(
        IngestionMethod::Recursive,
        "fr",
        "/nix/store/s05rl80bpix1186wb5f471k7fxwwp7lf-fr"
    )]
    fn fixed_output_path(#[case] method: IngestionMethod, #[case] name: &str, #[case] want: &str) {
        let h = Hash::parse_any(
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            Some(HashAlgo::Sha256),
        )
        .unwrap();
        let p = make_fixed_output_path(method, &h, name, &BTreeSet::new()).unwrap();
        assert_eq!(p.to_string(), want);
    }

    // same with outputHash = "a9993e364706816aba3e25717850c26c9cd0d89d"; outputHashAlgo = "sha1"; name "fs1"
    #[test]
    fn fixed_flat_sha1() {
        let h = Hash::parse_any(
            "a9993e364706816aba3e25717850c26c9cd0d89d",
            Some(HashAlgo::Sha1),
        )
        .unwrap();
        let p = make_fixed_output_path(IngestionMethod::Flat, &h, "fs1", &BTreeSet::new()).unwrap();
        assert_eq!(
            p.to_string(),
            "/nix/store/nawmi4lnsz5x8kk5pf3j4afk5smhklqr-fs1"
        );
        assert!(
            make_fixed_output_path(
                IngestionMethod::Flat,
                &h,
                "fs1",
                &set(&["/nix/store/12wigjpizrn8axaqxj288q1b751qmwya-a"])
            )
            .is_err()
        );
    }

    #[test]
    fn parse_and_accessors() {
        let p = StorePath::parse("/nix/store/vxjiwkjkn7x4079qvh1jkl5pn05j2aw0-foo.drv").unwrap();
        assert!(p.is_derivation());
        assert_eq!(p.name(), "foo.drv");
        assert_eq!(p.base_name(), "vxjiwkjkn7x4079qvh1jkl5pn05j2aw0-foo.drv");
        assert!(StorePath::parse("/nix/store/vxjiwkjkn7x4079qvh1jkl5pn05j2aw0-foo/bar").is_err());
        assert!(StorePath::parse("/nix/store/vxjiwkjkn7x4079qvh1jkl5pn05j2aw0foo").is_err());
        assert!(StorePath::parse("/nix/store/vxjiwkjkn7x4079qvh1jkl5pn05j2awe-foo").is_err());
        assert!(StorePath::parse("/tmp/vxjiwkjkn7x4079qvh1jkl5pn05j2aw0-foo").is_err());
    }

    #[rstest]
    #[case("hello-2.12", true)]
    #[case("a+b_c?d=e.f", true)]
    #[case(".hidden", true)]
    #[case("..x", true)]
    #[case("", false)]
    #[case(".", false)]
    #[case("..", false)]
    #[case(".-x", false)]
    #[case("..-x", false)]
    #[case("a b", false)]
    #[case("a/b", false)]
    #[case(&"a".repeat(211), true)]
    #[case(&"a".repeat(212), false)]
    fn check_name_rules(#[case] name: &str, #[case] ok: bool) {
        assert_eq!(check_name(name).is_ok(), ok);
    }

    #[test]
    fn output_names() {
        assert_eq!(output_path_name("hello", "out"), "hello");
        assert_eq!(output_path_name("hello", "dev"), "hello-dev");
    }

    // nix-instantiate --eval -E 'builtins.placeholder "out"'
    #[test]
    fn placeholder() {
        assert_eq!(
            hash_placeholder("out"),
            "/1rz4g4znpzjwh1xymhjpm42vipw92pr73vdgl6xs1hycac8kf2n9"
        );
    }

    #[test]
    fn a_multibyte_char_across_the_hash_part_is_an_error() {
        let p = format!("/nix/store/{}é-x", "a".repeat(31));
        assert!(StorePath::parse(&p).is_err());
    }
}
