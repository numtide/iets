//! Provenance: store paths back to the local trees they came from, and
//! derivations back to the attribute and the source position that defined
//! them. See docs/explanation/provenance.md.
//!
//! `IETS_PROVENANCE=0` turns every rewrite off, so a byte comparison against
//! the real nix sees the plain store paths.

use std::collections::HashMap;

use crate::eval::{Evaluator, Known, Pos};
use crate::parallel::shared::{Files, SharedMap};
use crate::session::Session;
use crate::store::path::{StorePath, drv_name, is_name_byte, store_dir};
use crate::store::source::SourceOrigin;

pub fn enabled() -> bool {
    Session::current().settings().provenance
}

/// How many times a mapping may point at another mapped tree.
const MAX_HOPS: usize = 8;

/// `path` mapped by `entry`, then mapped again from where it lands, up to
/// [`MAX_HOPS`] more times: a tree copied from a tree that is itself in the
/// store (`./.` inside a flake already in the store) lands on the local
/// directory, not on the store path in between. Each hop maps the longest
/// prefix of the whole path so far, so a built map and a live one of the
/// same entries give the same answer.
fn chase(path: &[u8], entry: impl Fn(&[u8]) -> Option<(usize, Vec<u8>)>) -> Option<Vec<u8>> {
    let (len, mut local) = entry(path)?;
    local.extend_from_slice(&path[len..]);
    for _ in 0..MAX_HOPS {
        let Some((at, mut next)) = entry(&local) else {
            break;
        };
        next.extend_from_slice(&local[at..]);
        if next == local {
            break;
        }
        local = next;
    }
    Some(local)
}

/// A pseudo-file (`«derivation-internal»`, `«arg»`) rather than a real path.
fn is_pseudo(path: &[u8]) -> bool {
    path.starts_with("\u{ab}".as_bytes())
}

#[derive(Clone, Debug)]
struct Entry {
    prefix: Vec<u8>,
    local: Vec<u8>,
}

/// Store-path prefix to local directory, longest match first.
#[derive(Clone, Debug, Default)]
pub struct SourceMap {
    /// Sorted by prefix, descending: the longest match of any prefix of a
    /// path is the first entry that matches.
    entries: Vec<Entry>,
    /// The position of each prefix in `entries`, once `sort` has run: a
    /// path is looked up at its own few boundaries instead of against every
    /// entry, which [`chase`] does once per hop.
    index: HashMap<Vec<u8>, usize>,
    /// Locked input trees by lock node name, for positions only: the name
    /// is not a path, so text rewrites never use it.
    inputs: Vec<Entry>,
}

impl SourceMap {
    /// Adds one mapping. Call `sort` once every mapping is in.
    pub fn insert(&mut self, prefix: &[u8], local: &[u8]) {
        if prefix.is_empty() {
            return;
        }
        self.entries.push(Entry {
            prefix: prefix.to_vec(),
            local: local.to_vec(),
        });
    }

    /// Orders the entries for matching, the first of equal prefixes kept.
    /// Their chains are followed as a path is located (`chase`).
    pub fn sort(&mut self) {
        self.entries.sort_by(|a, b| b.prefix.cmp(&a.prefix));
        self.entries.dedup_by(|a, b| a.prefix == b.prefix);
        self.index = (self.entries.iter().enumerate())
            .map(|(i, e)| (e.prefix.clone(), i))
            .collect();
    }

    /// `pairs` as a map ordered for matching.
    fn of<'b>(pairs: impl IntoIterator<Item = (&'b [u8], &'b [u8])>) -> SourceMap {
        let mut m = SourceMap::default();
        for (prefix, local) in pairs {
            m.insert(prefix, local);
        }
        m.sort();
        m
    }

    fn mapped(entries: &[Entry], path: &[u8]) -> Option<Vec<u8>> {
        let e = entries.iter().find(|e| {
            path.strip_prefix(&e.prefix[..]).is_some_and(|rest| {
                rest.is_empty() || rest.starts_with(b"/") || e.prefix.ends_with(b"/")
            })
        })?;
        let mut out = e.local.clone();
        out.extend_from_slice(&path[e.prefix.len()..]);
        Some(out)
    }

    /// The local path `path` came from, with the tail below the mapped
    /// prefix kept.
    pub fn locate(&self, path: &[u8]) -> Option<Vec<u8>> {
        chase(path, |p| {
            self.entry(p).map(|(len, local)| (len, local.to_vec()))
        })
    }

    /// The entry [`Self::locate`] maps `path` by: the length of its prefix,
    /// and the local path that prefix stands for.
    fn entry(&self, path: &[u8]) -> Option<(usize, &[u8])> {
        // the prefixes `mapped` accepts end where `path` does, before a `/`,
        // or with one; the longest is the one sorted first
        let e = (1..=path.len())
            .rev()
            .filter(|&end| end == path.len() || path[end] == b'/' || path[end - 1] == b'/')
            .find_map(|end| self.index.get(&path[..end]))
            .map(|&i| &self.entries[i])?;
        Some((e.prefix.len(), &e.local))
    }

    /// `<input>/<tail>` for a file inside a locked input no local
    /// directory stands for.
    pub fn label(&self, path: &[u8]) -> Option<Vec<u8>> {
        Self::mapped(&self.inputs, path)
    }

    /// Every store path this map knows, replaced by its local path. Only
    /// the `/nix/store/<base>` segments are looked at, so a long log line
    /// costs one search per store path in it.
    pub fn rewrite(&self, text: &[u8]) -> Vec<u8> {
        if self.entries.is_empty() {
            return text.to_vec();
        }
        let store = store_dir().as_bytes();
        let mut out = Vec::with_capacity(text.len());
        let mut i = 0;
        while i < text.len() {
            if text[i] == store[0]
                && text[i..].starts_with(store)
                && text[i..].len() > store.len()
                && text[i + store.len()] == b'/'
            {
                let start = i + store.len() + 1;
                let end = start
                    + text[start..]
                        .iter()
                        .position(|&b| !is_name_byte(b))
                        .unwrap_or(text.len() - start);
                if let Some(local) = self.locate(&text[i..end]) {
                    out.extend_from_slice(&local);
                    i = end;
                    continue;
                }
            }
            out.push(text[i]);
            i += 1;
        }
        out
    }

    /// The trees this evaluation copied, plus the `source-map` setting.
    pub fn from_eval(ev: &Evaluator) -> SourceMap {
        let mut m = SourceMap::from_sources(&ev.known.origins());
        for (p, name) in ev.known.inputs() {
            m.inputs.push(Entry {
                prefix: p.to_string().into_bytes(),
                local: name.into_bytes(),
            });
        }
        m
    }

    /// The same map from a set of source records, for a run that replayed
    /// them from the cache instead of evaluating.
    pub fn from_sources(sources: &HashMap<StorePath, SourceOrigin>) -> SourceMap {
        let mut m = SourceMap::default();
        for (p, o) in sources.iter() {
            if let Some(local) = o.at.local() {
                m.insert(
                    p.to_string().as_bytes(),
                    local.as_os_str().as_encoded_bytes(),
                );
            }
        }
        for (store, local) in &Session::current().settings().source_map {
            m.insert(store.as_bytes(), local.as_bytes());
        }
        m.sort();
        m
    }
}

/// Store paths back to local paths, for [`resolve_pos`].
pub trait Locate {
    /// [`SourceMap::locate`].
    fn locate(&self, path: &[u8]) -> Option<Vec<u8>>;
    /// [`SourceMap::label`].
    fn label(&self, path: &[u8]) -> Option<Vec<u8>>;
}

impl Locate for SourceMap {
    fn locate(&self, path: &[u8]) -> Option<Vec<u8>> {
        SourceMap::locate(self, path)
    }

    fn label(&self, path: &[u8]) -> Option<Vec<u8>> {
        SourceMap::label(self, path)
    }
}

/// The [`SourceMap`] of a live `known` table, looked up for each path
/// instead of built: a stream that maps positions while trees keep being
/// copied would otherwise build the whole map again after each new copy. It
/// answers as [`SourceMap::from_eval`] would at that moment.
pub struct LiveSourceMap<'a> {
    known: &'a SharedMap<StorePath, Known>,
    /// The `source-map` setting alone ([`LiveSourceMap::settings`]), which
    /// does not change during a run. Each hop weighs the copies against it
    /// ([`LiveSourceMap::entry`]).
    settings: &'a SourceMap,
}

impl<'a> LiveSourceMap<'a> {
    pub fn new(known: &'a SharedMap<StorePath, Known>, settings: &'a SourceMap) -> Self {
        LiveSourceMap { known, settings }
    }

    /// The `source-map` setting of `session` as a map, for
    /// [`LiveSourceMap::new`].
    pub fn settings(session: &Session) -> SourceMap {
        let settings = session.settings();
        SourceMap::of(
            (settings.source_map.iter()).map(|(store, local)| (store.as_bytes(), local.as_bytes())),
        )
    }

    /// The longest mapped prefix of `path` and the local path it stands for:
    /// the store path `path` is under, when the table copied it from a local
    /// tree, or a `source-map` entry. On equal prefixes the copy wins, as
    /// [`SourceMap::sort`] keeps the first, and the copies go in first.
    fn entry(&self, path: &[u8]) -> Option<(usize, Vec<u8>)> {
        let copy = self.known.under(path).and_then(|(len, k)| {
            let local = k.origin?.at.local()?;
            Some((len, local.as_os_str().as_encoded_bytes().to_vec()))
        });
        let set = (self.settings.entry(path)).map(|(len, local)| (len, local.to_vec()));
        match (copy, set) {
            (Some(c), Some(s)) if s.0 > c.0 => Some(s),
            (Some(c), _) => Some(c),
            (None, s) => s,
        }
    }
}

impl Locate for LiveSourceMap<'_> {
    fn locate(&self, path: &[u8]) -> Option<Vec<u8>> {
        chase(path, |p| self.entry(p))
    }

    fn label(&self, path: &[u8]) -> Option<Vec<u8>> {
        let (len, k) = self.known.under(path)?;
        // a lock node name stands for a tree no local directory does
        if k.origin.as_ref().and_then(|o| o.at.local()).is_some() {
            return None;
        }
        let mut out = k.flake?.into_bytes();
        out.extend_from_slice(&path[len..]);
        Some(out)
    }
}

/// The map for the commands that cannot build one at a known point: the
/// eval-jobs walk and `report`, which both run while the evaluation is live.
/// Built on first use, so a tree copied later is not in it.
fn lazy_map(ev: &Evaluator) -> &SourceMap {
    ev.session()
        .source_map
        .get_or_init(|| SourceMap::from_eval(ev))
}

/// `file:line:col` of `pos`, the local path when the file is a copy of one.
/// `None` when the position is unknown or inside a pseudo-file.
pub fn describe_pos(ev: &Evaluator, pos: Pos) -> Option<String> {
    describe_pos_with(ev, lazy_map(ev), pos)
}

/// Structured `(file, line, column)` for `pos`, rewriting store paths back to
/// local paths through `map` (`None` with provenance off) and filtering
/// pseudo-files.
pub fn resolve_pos(
    files: &Files,
    map: Option<&impl Locate>,
    pos: Pos,
) -> Option<(String, u32, u32)> {
    let (f, off) = files.file_of(pos)?;
    if is_pseudo(&f.path) {
        return None;
    }
    let (l, c) = f.line_col(off);
    let path = map
        .and_then(|map| map.locate(&f.path).or_else(|| map.label(&f.path)))
        .unwrap_or_else(|| f.path.clone());
    Some((String::from_utf8_lossy(&path).into_owned(), l, c))
}

pub fn describe_pos_with(ev: &Evaluator, map: &SourceMap, pos: Pos) -> Option<String> {
    let (file, l, c) = resolve_pos(&ev.files, enabled().then_some(map), pos)?;
    Some(format!("{file}:{l}:{c}"))
}

/// Store paths in `s` replaced by local paths, for an error message printed
/// while the evaluation is live.
pub fn rewrite_msg(ev: &Evaluator, s: &str) -> String {
    if !enabled() {
        return s.to_string();
    }
    String::from_utf8_lossy(&lazy_map(ev).rewrite(s.as_bytes())).into_owned()
}

/// `pos` unless it is unknown or in a pseudo-file.
pub fn real_pos(ev: &Evaluator, pos: Pos) -> Option<Pos> {
    let (f, _) = ev.file_of(pos)?;
    (!is_pseudo(&f.path)).then_some(pos)
}

/// Where one derivation was defined.
#[derive(Clone, Debug, Default)]
pub struct Site {
    /// The attribute path the cli walked to it.
    pub attr: Option<String>,
    /// `file:line:col` of the `derivation` call, already mapped.
    pub pos: Option<String>,
    /// Another derivation of the evaluation has the same position, so it
    /// tells them apart only on a failure line.
    pub shared: bool,
}

impl Site {
    /// The position when it names this derivation alone.
    pub fn own_pos(&self) -> Option<&str> {
        self.pos.as_deref().filter(|_| !self.shared)
    }
}

/// Everything the build side needs after the evaluator is gone: the source
/// map and one `Site` per derivation this evaluation created.
#[derive(Clone, Debug, Default)]
pub struct Provenance {
    pub map: SourceMap,
    sites: HashMap<String, Site>,
    on: bool,
}

impl Provenance {
    /// Provenance that maps and names nothing.
    pub fn off() -> Provenance {
        Provenance::default()
    }

    /// Rewriting only: no derivation is named. This is what a run that hit
    /// the evaluation cache can offer, because the cache keeps no positions.
    pub fn from_map(map: SourceMap) -> Provenance {
        Provenance {
            map,
            sites: HashMap::new(),
            on: enabled(),
        }
    }

    pub fn snapshot(ev: &Evaluator) -> Provenance {
        if !enabled() {
            return Provenance::off();
        }
        let map = SourceMap::from_eval(ev);
        let drvs = ev.drv.drvs.lock();
        let mut uses: HashMap<Pos, usize> = HashMap::new();
        for info in drvs.values() {
            if let Some(pos) = info.pos {
                *uses.entry(pos).or_default() += 1;
            }
        }
        let mut sites = HashMap::new();
        for (p, info) in drvs.iter() {
            if info.attr.is_none() && info.pos.is_none() {
                continue;
            }
            sites.insert(
                p.to_string(),
                Site {
                    attr: info.attr.clone(),
                    pos: info.pos.and_then(|pos| describe_pos_with(ev, &map, pos)),
                    shared: info.pos.is_some_and(|pos| uses[&pos] > 1),
                },
            );
        }
        Provenance {
            map,
            sites,
            on: true,
        }
    }

    pub fn site(&self, drv_path: &str) -> Option<&Site> {
        if !self.on {
            return None;
        }
        self.sites.get(drv_path)
    }

    pub fn rewrite(&self, text: &[u8]) -> Vec<u8> {
        if !self.on {
            return text.to_vec();
        }
        self.map.rewrite(text)
    }

    pub fn rewrite_str(&self, s: &str) -> String {
        if !self.on {
            return s.to_string();
        }
        String::from_utf8_lossy(&self.map.rewrite(s.as_bytes())).into_owned()
    }

    /// The attribute alone, for a caller that shows the position itself.
    pub fn attr_of(&self, drv_path: &str) -> Option<String> {
        self.site(drv_path)?.attr.clone()
    }

    /// What is being built: `<attr> (<file>:<line>:<col>)`, as much as is
    /// known. `None` when nothing is.
    pub fn name_of(&self, drv_path: &str) -> Option<String> {
        let s = self.site(drv_path)?;
        let what = s
            .attr
            .clone()
            .unwrap_or_else(|| drv_name(drv_path).to_string());
        match s.own_pos() {
            Some(p) => Some(format!("{what} ({p})")),
            None => Some(what),
        }
    }

    /// The `building ...` line, when provenance is known.
    pub fn started(&self, drv_path: &str) -> Option<String> {
        Some(format!("building {}", self.name_of(drv_path)?))
    }

    /// The `error: build of ... failed` line, when provenance is known.
    pub fn failed(&self, drv_path: &str, reason: &str) -> Option<String> {
        let s = self.site(drv_path)?;
        let base = drv_path.rsplit('/').next().unwrap_or(drv_path);
        let what = s
            .attr
            .clone()
            .unwrap_or_else(|| drv_name(drv_path).to_string());
        let mut line = format!("error: build of {what} failed ({base})");
        if let Some(p) = &s.pos {
            line.push_str(&format!(", defined at {p}"));
        }
        if !reason.is_empty() {
            line.push_str(&format!(": {}", self.rewrite_str(reason)));
        }
        Some(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::hash::{HashAlgo, hash_bytes};
    use crate::store::source::SrcPath;
    use std::path::PathBuf;

    fn map() -> SourceMap {
        let mut m = SourceMap::default();
        m.insert(b"/nix/store/aaaa-source", b"/home/u/repo");
        m.insert(b"/nix/store/bbbb-source", b"/home/u/nixpkgs");
        m.insert(b"/nix/store/aaaa-source-extra", b"/home/u/other");
        m.sort();
        m
    }

    #[test]
    fn locate_takes_the_longest_prefix() {
        let m = map();
        assert_eq!(
            m.locate(b"/nix/store/aaaa-source/default.nix").unwrap(),
            b"/home/u/repo/default.nix".to_vec()
        );
        assert_eq!(
            m.locate(b"/nix/store/aaaa-source-extra/x").unwrap(),
            b"/home/u/other/x".to_vec()
        );
        assert_eq!(
            m.locate(b"/nix/store/aaaa-source").unwrap(),
            b"/home/u/repo".to_vec()
        );
    }

    #[test]
    fn locate_without_a_match_is_none() {
        let m = map();
        assert!(m.locate(b"/nix/store/cccc-source/x").is_none());
        assert!(m.locate(b"/home/u/repo/default.nix").is_none());
        assert!(
            SourceMap::default()
                .locate(b"/nix/store/aaaa-source")
                .is_none()
        );
    }

    #[test]
    fn source_map_requires_a_directory_boundary() {
        let mut m = map();
        m.insert(b"", b"/unused");
        m.sort();
        let sibling = b"/nix/store/aaaa-source-other/x.nix";
        assert!(m.locate(sibling).is_none());
        assert_eq!(m.rewrite(sibling), sibling);

        m.insert(b"/nix/store/aaaa-source/sub/", b"/work/");
        m.sort();
        assert_eq!(
            m.locate(b"/nix/store/aaaa-source/sub/x.nix").unwrap(),
            b"/work/x.nix"
        );
    }

    #[test]
    fn a_tree_copied_from_a_store_tree_resolves_to_the_local_one() {
        // `./.` inside a flake that is already in the store copies the store
        // tree again; the log line names the second copy.
        let mut m = SourceMap::default();
        m.insert(b"/nix/store/aaaa-source", b"/home/u/repo");
        m.insert(b"/nix/store/bbbb-aaaa-source", b"/nix/store/aaaa-source");
        m.sort();
        assert_eq!(
            m.locate(b"/nix/store/bbbb-aaaa-source/flake.nix").unwrap(),
            b"/home/u/repo/flake.nix".to_vec()
        );
        assert_eq!(
            String::from_utf8(m.rewrite(b"tree is /nix/store/bbbb-aaaa-source")).unwrap(),
            "tree is /home/u/repo"
        );
    }

    #[test]
    fn a_path_followed_by_a_colour_escape_still_matches() {
        let m = map();
        let line = b"at \x1b[35;1m/nix/store/aaaa-source/x.nix\x1b[0m!";
        assert_eq!(
            m.rewrite(line),
            b"at \x1b[35;1m/home/u/repo/x.nix\x1b[0m!".to_vec()
        );
    }

    #[test]
    fn rewrite_replaces_every_known_path_in_a_line() {
        let m = map();
        let line = b"cc: /nix/store/aaaa-source/src/a.c and '/nix/store/bbbb-source/x.h', \
                     not /nix/store/cccc-out/lib";
        let got = m.rewrite(line);
        assert_eq!(
            String::from_utf8(got).unwrap(),
            "cc: /home/u/repo/src/a.c and '/home/u/nixpkgs/x.h', \
             not /nix/store/cccc-out/lib"
        );
    }

    #[test]
    fn rewrite_leaves_unknown_text_alone() {
        let m = map();
        for line in [
            &b"no store path here"[..],
            b"/nix/store",
            b"/nix/store/",
            b"/nix/storeaaaa-source",
        ] {
            assert_eq!(m.rewrite(line), line.to_vec());
        }
        assert_eq!(
            SourceMap::default()
                .rewrite(b"/nix/store/aaaa-source/a")
                .len(),
            24
        );
    }

    #[test]
    fn failed_line_names_the_attribute_and_the_position() {
        let mut p = Provenance {
            map: map(),
            sites: HashMap::new(),
            on: true,
        };
        p.sites.insert(
            "/nix/store/dddd-x.drv".into(),
            Site {
                attr: Some("packages.x86_64-linux.hello".into()),
                pos: Some("/home/u/repo/default.nix:3:5".into()),
                shared: false,
            },
        );
        assert_eq!(
            p.failed("/nix/store/dddd-x.drv", "builder failed").unwrap(),
            "error: build of packages.x86_64-linux.hello failed (dddd-x.drv), \
             defined at /home/u/repo/default.nix:3:5: builder failed"
        );
        assert_eq!(
            p.started("/nix/store/dddd-x.drv").unwrap(),
            "building packages.x86_64-linux.hello (/home/u/repo/default.nix:3:5)"
        );
        assert!(p.failed("/nix/store/eeee-y.drv", "x").is_none());
        assert!(
            Provenance::off()
                .failed("/nix/store/dddd-x.drv", "x")
                .is_none()
        );
    }

    #[test]
    fn an_input_file_is_labelled_by_its_lock_node() {
        let mut m = map();
        m.inputs.push(Entry {
            prefix: b"/nix/store/cccc-source".to_vec(),
            local: b"nixpkgs".to_vec(),
        });
        assert_eq!(
            m.label(b"/nix/store/cccc-source/pkgs/a.nix").unwrap(),
            b"nixpkgs/pkgs/a.nix".to_vec()
        );
        assert!(m.label(b"/nix/store/cccc-source-x/a.nix").is_none());
        assert_eq!(
            m.rewrite(b"/nix/store/cccc-source/a.nix"),
            b"/nix/store/cccc-source/a.nix".to_vec()
        );
    }

    #[test]
    fn a_shared_position_is_left_off_the_started_line_only() {
        let mut p = Provenance {
            map: map(),
            sites: HashMap::new(),
            on: true,
        };
        p.sites.insert(
            "/nix/store/dddd-unit-x.service.drv".into(),
            Site {
                attr: Some("unit-x.service".into()),
                pos: Some("nixpkgs/pkgs/stdenv/generic/make-derivation.nix:651:11".into()),
                shared: true,
            },
        );
        assert_eq!(
            p.started("/nix/store/dddd-unit-x.service.drv").unwrap(),
            "building unit-x.service"
        );
        assert!(
            p.failed("/nix/store/dddd-unit-x.service.drv", "")
                .unwrap()
                .ends_with("defined at nixpkgs/pkgs/stdenv/generic/make-derivation.nix:651:11")
        );
    }

    /// A copy of a store tree that `source-map` maps too wins at every hop,
    /// in a live map as in a built one: `A` is set to `B`, and `B` is both
    /// copied from `/checkout` and set to `/configured`. A chain of settings
    /// alone still resolves.
    #[test]
    fn a_live_map_weighs_copies_at_every_hop() {
        let nar = hash_bytes(HashAlgo::Sha256, b"");
        let sp = |s: &str| StorePath::parse(&format!("/nix/store/{s}")).unwrap();
        let a = sp("1g5giqf764p3y3zv7a8rqsy9sqqq5kw4-a").to_string();
        let b = sp("2g5giqf764p3y3zv7a8rqsy9sqqq5kw4-b");
        let known: SharedMap<StorePath, Known> = Default::default();
        known.add(
            b.clone(),
            SourceOrigin::tree(SrcPath::fs(PathBuf::from("/checkout"), None), nar, 0),
        );
        let b = b.to_string();
        let chain = [
            (a.as_bytes(), b.as_bytes()),
            (b.as_bytes(), &b"/configured"[..]),
        ];
        let settings = SourceMap::of(chain);
        let live = LiveSourceMap::new(&known, &settings);
        // the copies go in first, then the setting, as `from_sources` does
        let mut built = SourceMap::default();
        built.insert(b.as_bytes(), b"/checkout");
        for (prefix, local) in chain {
            built.insert(prefix, local);
        }
        built.sort();
        for path in [format!("{a}/file.nix"), format!("{b}/file.nix")] {
            let path = path.as_bytes();
            assert_eq!(Locate::locate(&live, path), built.locate(path), "{path:?}");
        }
        assert_eq!(
            Locate::locate(&live, format!("{a}/file.nix").as_bytes()).unwrap(),
            b"/checkout/file.nix"
        );
        let none: SharedMap<StorePath, Known> = Default::default();
        let only = LiveSourceMap::new(&none, &settings);
        assert_eq!(
            Locate::locate(&only, format!("{a}/file.nix").as_bytes()).unwrap(),
            b"/configured/file.nix"
        );
    }

    /// A built map and a live one follow a chain alike: hop by hop, each by
    /// the longest prefix of the whole path so far, so a deeper prefix met
    /// on the way wins, and with the same number of hops.
    #[test]
    fn a_built_map_and_a_live_one_follow_chains_alike() {
        let none: SharedMap<StorePath, Known> = Default::default();
        let agree = |pairs: &[(&str, &str)], path: &str| {
            let pairs: Vec<(&[u8], &[u8])> = (pairs.iter())
                .map(|(p, l)| (p.as_bytes(), l.as_bytes()))
                .collect();
            let settings = SourceMap::of(pairs.iter().copied());
            let live = Locate::locate(&LiveSourceMap::new(&none, &settings), path.as_bytes());
            let mut built = SourceMap::default();
            for (prefix, local) in &pairs {
                built.insert(prefix, local);
            }
            built.sort();
            assert_eq!(built.locate(path.as_bytes()), live, "{path}");
            String::from_utf8(live.unwrap()).unwrap()
        };
        let overlap = [
            ("/a", "/x"),
            ("/x", "/b/sub"),
            ("/b", "/c"),
            ("/c", "/d"),
            ("/c/sub", "/special"),
        ];
        assert_eq!(agree(&overlap, "/a/file.nix"), "/special/file.nix");
        let chain: Vec<(String, String)> = (0..10)
            .map(|i| (format!("/d{i}"), format!("/d{}", i + 1)))
            .collect();
        let chain: Vec<(&str, &str)> = (chain.iter())
            .map(|(p, l)| (p.as_str(), l.as_str()))
            .collect();
        // the first mapping and MAX_HOPS more, however long the chain
        assert_eq!(agree(&chain, "/d0/file.nix"), "/d9/file.nix");
        assert_eq!(agree(&chain[..9], "/d0/file.nix"), "/d9/file.nix");
    }

    /// A live map gives what a map built from the same table gives: a copy,
    /// a copy of a store tree resolved to the local one, a locked input by
    /// its name, and nothing for a path the table does not hold.
    #[test]
    fn a_live_map_answers_as_the_built_one() {
        let nar = hash_bytes(HashAlgo::Sha256, b"");
        let sp = |s: &str| StorePath::parse(&format!("/nix/store/{s}")).unwrap();
        let repo = sp("7g5giqf764p3y3zv7a8rqsy9sqqq5kw4-source");
        let copy = sp("8g5giqf764p3y3zv7a8rqsy9sqqq5kw4-sub");
        let input = sp("9g5giqf764p3y3zv7a8rqsy9sqqq5kw4-source");
        let known: SharedMap<StorePath, Known> = Default::default();
        let tree = |at: String| SourceOrigin::tree(SrcPath::fs(at, None), nar, 0);
        known.add(repo.clone(), tree("/home/u/repo".into()));
        known.add(copy.clone(), tree(format!("{repo}/sub")));
        known.add_on_disk(input.clone());
        known.name_flake(&input, "nixpkgs".into());

        let mut built = SourceMap::from_sources(&known.origins());
        for (p, name) in known.inputs() {
            built.inputs.push(Entry {
                prefix: p.to_string().into_bytes(),
                local: name.into_bytes(),
            });
        }
        let settings = LiveSourceMap::settings(&Session::current());
        let live = LiveSourceMap::new(&known, &settings);
        for path in [
            format!("{repo}/default.nix"),
            format!("{repo}"),
            format!("{copy}/x.nix"),
            format!("{input}/lib/default.nix"),
            "/nix/store/0g5giqf764p3y3zv7a8rqsy9sqqq5kw4-other/x.nix".to_string(),
        ] {
            let path = path.as_bytes();
            assert_eq!(Locate::locate(&live, path), built.locate(path), "{path:?}");
            assert_eq!(Locate::label(&live, path), built.label(path), "{path:?}");
        }
        assert_eq!(
            Locate::locate(&live, format!("{copy}/x.nix").as_bytes()).unwrap(),
            b"/home/u/repo/sub/x.nix"
        );
    }
}
