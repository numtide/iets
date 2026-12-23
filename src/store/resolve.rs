//! A derivation with its input derivations replaced by the paths they built
//! (derivation/resolution.cc). A content-addressed output has no path before
//! its build, so a derivation that reads one holds a placeholder for it, and
//! cannot name its own input-addressed outputs. Once the inputs are built
//! both are known: the result has only source inputs, like a derivation that
//! never had any other.

use std::collections::HashMap;

use super::drv::{Derivation, DrvError, DrvHashCache, InputNode, finalize_input_addressed_outputs};
use super::hash::Hash;
use super::path::{StorePath, render_placeholder, unknown_ca_output, unknown_derivation};

/// derivations.hh:drvFeatureBuilderRpcV0.
pub const BUILDER_RPC_V0: &str = "builder-rpc-v0";

/// What `output` of the derivation at a path built, or will build: a path
/// the derivation names, or the one its build reported.
pub type OutputOf<'a> = dyn Fn(&StorePath, &str) -> Option<StorePath> + 'a;

/// derivation/resolution.cc:shouldResolve. `static_output` is the path a
/// derivation itself names for an output. Nix also resolves a fixed-output
/// derivation whose inputs all have such paths when `ca-derivations` is on,
/// which only spares rebuilds; that one stays as it is here.
pub fn should_resolve(drv: &Derivation, static_output: &OutputOf<'_>) -> bool {
    if drv.input_drvs.is_empty() {
        return false;
    }
    let own = (drv.outputs.iter()).any(|(name, o)| !matches!(o.path(&drv.name, name), Ok(Some(_))));
    own || drv.input_drvs.iter().any(|(dep, node)| {
        !node.children.is_empty() || node.outputs.iter().any(|o| static_output(dep, o).is_none())
    })
}

/// derivation/resolution.cc:tryResolve. Every input derivation output becomes
/// the source path `output_of` gives, and the placeholder that stood for it
/// becomes that path in the builder, the arguments, the environment and the
/// structured attributes. A deferred output then gets its path.
pub fn resolve(drv: &Derivation, output_of: &OutputOf<'_>) -> Result<Derivation, DrvError> {
    let mut resolved = drv.clone();
    resolved.input_drvs.clear();
    let mut rewrites = Rewrites::default();
    for (dep, node) in &drv.input_drvs {
        let name = Derivation::name_from_path(dep)?;
        let placeholder = |output: &str| unknown_ca_output(dep, name, output);
        resolve_node(
            dep,
            node,
            &placeholder,
            output_of,
            &mut resolved,
            &mut rewrites,
        )?;
    }
    rewrites.apply(&mut resolved);
    // derivations.cc:processDerivationOutputPaths: such a builder registers
    // its outputs itself, and its environment names none
    if !drv.declared_system_features().contains(BUILDER_RPC_V0) {
        let mut no_inputs = |p: &StorePath| -> Result<Derivation, DrvError> {
            Err(DrvError(format!("resolved derivation reads '{p}'")))
        };
        finalize_input_addressed_outputs(&mut resolved, &mut DrvHashCache::new(), &mut no_inputs)?;
    }
    Ok(resolved)
}

/// One node of the inputs: `drv_path` is the derivation whose outputs `node`
/// names, and `placeholder` the hash that stands for one of them.
fn resolve_node(
    drv_path: &StorePath,
    node: &InputNode,
    placeholder: &dyn Fn(&str) -> Hash,
    output_of: &OutputOf<'_>,
    resolved: &mut Derivation,
    rewrites: &mut Rewrites,
) -> Result<(), DrvError> {
    let built = |output: &str| {
        output_of(drv_path, output)
            .ok_or_else(|| DrvError(format!("output '{output}' of '{drv_path}' is not built")))
    };
    for output in &node.outputs {
        let path = built(output)?;
        rewrites.add(&placeholder(output), &path);
        resolved.input_srcs.insert(path);
    }
    for (output, child) in &node.children {
        // the output is a derivation, and `child` names outputs of that one
        let produced = built(output)?;
        let parent = placeholder(output);
        let nested = |output: &str| unknown_derivation(&parent, output);
        resolve_node(&produced, child, &nested, output_of, resolved, rewrites)?;
    }
    Ok(())
}

/// derivations.cc:applyRewrites over placeholders only: each is a slash and
/// the Nix32 digits of a SHA-256, so one pass finds them all, and no store
/// path that replaces one holds another.
#[derive(Default)]
struct Rewrites(HashMap<Vec<u8>, String>);

impl Rewrites {
    fn add(&mut self, placeholder: &Hash, path: &StorePath) {
        self.0.insert(
            render_placeholder(placeholder).into_bytes(),
            path.to_full_string(),
        );
    }

    fn bytes(&self, s: &[u8]) -> Option<Vec<u8>> {
        let len = self.0.keys().next()?.len();
        let mut out: Option<Vec<u8>> = None;
        let mut copied = 0;
        let mut i = 0;
        while i + len <= s.len() {
            if s[i] == b'/'
                && let Some(to) = self.0.get(&s[i..i + len])
            {
                let out = out.get_or_insert_with(|| Vec::with_capacity(s.len()));
                out.extend_from_slice(&s[copied..i]);
                out.extend_from_slice(to.as_bytes());
                i += len;
                copied = i;
            } else {
                i += 1;
            }
        }
        out.map(|mut out| {
            out.extend_from_slice(&s[copied..]);
            out
        })
    }

    fn string(&self, s: &mut String) -> bool {
        // a placeholder and the path in its place are ASCII
        match self.bytes(s.as_bytes()).map(String::from_utf8) {
            Some(Ok(new)) => {
                *s = new;
                true
            }
            _ => false,
        }
    }

    fn apply(&self, drv: &mut Derivation) {
        self.string(&mut drv.builder);
        for arg in &mut drv.args {
            if let Some(new) = self.bytes(arg) {
                *arg = new;
            }
        }
        let mut renamed = false;
        for (key, value) in &mut drv.env {
            renamed |= self.string(key);
            if let Some(new) = self.bytes(value) {
                *value = new;
            }
        }
        if renamed {
            // Nix fills a map in the old key order, so the first of two
            // names that became equal stays
            drv.env.sort_by(|a, b| a.0.cmp(&b.0));
            drv.env.dedup_by(|later, first| later.0 == first.0);
        }
        // Nix rewrites the text it read, not a normal form of it
        if let Some(json) = &mut drv.structured_attrs {
            self.string(json);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::*;
    use crate::store::drv::DerivationOutput;
    use crate::store::hash::HashAlgo;
    use crate::store::path::{IngestionMethod, hash_placeholder};

    fn path(base: &str) -> StorePath {
        StorePath::from_base_name(base).unwrap()
    }

    fn floating() -> DerivationOutput {
        DerivationOutput::CaFloating {
            method: IngestionMethod::Recursive,
            algo: HashAlgo::Sha256,
        }
    }

    fn consumer(input: InputNode, text: &str) -> (StorePath, Derivation) {
        let dep = path("gggggggggggggggggggggggggggggggg-dep.drv");
        let drv = Derivation {
            name: "top".into(),
            outputs: [("out".to_string(), DerivationOutput::Deferred)].into(),
            input_srcs: [path("cccccccccccccccccccccccccccccccc-src")].into(),
            input_drvs: [(dep.clone(), input)].into(),
            platform: "x86_64-linux".into(),
            builder: "/bin/sh".into(),
            args: vec![b"-c".to_vec(), text.as_bytes().to_vec()],
            env: vec![("out".into(), Vec::new()), ("dep".into(), text.into())],
            structured_attrs: None,
        };
        let mut drv = drv;
        drv.env.sort();
        (dep, drv)
    }

    /// A derivation that used the placeholder of a floating output gets the
    /// path in its place, the path as a source, and a path of its own.
    #[test]
    fn a_placeholder_becomes_the_built_path() {
        let dep = path("gggggggggggggggggggggggggggggggg-dep.drv");
        let ph = render_placeholder(&unknown_ca_output(&dep, "dep", "out"));
        let built = path("dddddddddddddddddddddddddddddddd-dep");
        let (_, drv) = consumer(
            InputNode::of(["out".to_string()].into()),
            &format!("cat {ph}/a {ph}"),
        );
        assert!(should_resolve(&drv, &|_, _| None));
        let r = resolve(&drv, &|p, o| {
            (*p == dep && o == "out").then(|| built.clone())
        })
        .unwrap();

        assert!(r.input_drvs.is_empty());
        let srcs: BTreeSet<_> =
            [path("cccccccccccccccccccccccccccccccc-src"), built.clone()].into();
        assert_eq!(r.input_srcs, srcs);
        let text = format!("cat {built}/a {built}");
        assert_eq!(r.args[1], text.as_bytes());
        assert_eq!(r.env_get("dep"), Some(text.as_bytes()));
        let DerivationOutput::InputAddressed(out) = &r.outputs["out"] else {
            panic!("still deferred: {:?}", r.outputs);
        };
        assert_eq!(r.env_get("out"), Some(out.to_full_string().as_bytes()));
        // the path of a derivation that names the same sources from the start
        let mut plain = r.clone();
        plain
            .outputs
            .insert("out".into(), DerivationOutput::Deferred);
        plain.env_set("out", Vec::new());
        let mut none = |p: &StorePath| Err(DrvError(p.to_string()));
        finalize_input_addressed_outputs(&mut plain, &mut DrvHashCache::new(), &mut none).unwrap();
        assert_eq!(plain, r);
    }

    #[test]
    fn an_input_that_is_not_built_is_an_error() {
        let (_, drv) = consumer(InputNode::of(["out".to_string()].into()), "true");
        let e = resolve(&drv, &|_, _| None).unwrap_err();
        assert!(e.0.contains("output 'out' of"), "{e}");
        assert!(e.0.contains("is not built"), "{e}");
    }

    /// A floating output stays floating, and its own placeholder stays.
    #[test]
    fn a_floating_output_stays_floating() {
        let dep = path("gggggggggggggggggggggggggggggggg-dep.drv");
        let ph = render_placeholder(&unknown_ca_output(&dep, "dep", "out"));
        let own = hash_placeholder("out");
        let (_, mut drv) = consumer(
            InputNode::of(["out".to_string()].into()),
            &format!("cp {ph} {own}"),
        );
        drv.outputs.insert("out".into(), floating());
        drv.env_set("out", own.clone().into_bytes());
        let built = path("dddddddddddddddddddddddddddddddd-dep");
        let r = resolve(&drv, &|_, _| Some(built.clone())).unwrap();
        assert_eq!(r.outputs["out"], floating());
        assert_eq!(r.env_get("out"), Some(own.as_bytes()));
        assert_eq!(r.args[1], format!("cp {built} {own}").as_bytes());
    }

    /// `dep^out` is a derivation, and the consumer reads the `out` and `dev`
    /// of that one, and the `bin` of the derivation its `lib` output is.
    #[test]
    fn the_outputs_of_a_dynamic_derivation_are_resolved() {
        let dep = path("gggggggggggggggggggggggggggggggg-dep.drv");
        let produced = path("hhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhh-made.drv");
        let nested = path("iiiiiiiiiiiiiiiiiiiiiiiiiiiiiiii-deep.drv");
        let top = unknown_ca_output(&dep, "dep", "out");
        let lib = unknown_derivation(&top, "lib");
        let ph = |h: &Hash| render_placeholder(h);
        let text = format!(
            "{} {} {}",
            ph(&unknown_derivation(&top, "out")),
            ph(&unknown_derivation(&top, "dev")),
            ph(&unknown_derivation(&lib, "bin")),
        );
        let node = InputNode {
            outputs: BTreeSet::new(),
            children: [(
                "out".to_string(),
                InputNode {
                    outputs: ["out".to_string(), "dev".to_string()].into(),
                    children: [("lib".to_string(), InputNode::of(["bin".to_string()].into()))]
                        .into(),
                },
            )]
            .into(),
        };
        let (_, mut drv) = consumer(node, &text);
        drv.structured_attrs = Some(format!(r#"{{ "x" : ["{text}"] }}"#));
        assert!(should_resolve(&drv, &|_, _| Some(path(
            "dddddddddddddddddddddddddddddddd-x"
        ))));

        let built: BTreeMap<(StorePath, &str), StorePath> = [
            ((dep.clone(), "out"), produced.clone()),
            (
                (produced.clone(), "out"),
                path("jjjjjjjjjjjjjjjjjjjjjjjjjjjjjjjj-made"),
            ),
            (
                (produced.clone(), "dev"),
                path("kkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkk-made-dev"),
            ),
            ((produced.clone(), "lib"), nested.clone()),
            (
                (nested.clone(), "bin"),
                path("llllllllllllllllllllllllllllllll-deep-bin"),
            ),
        ]
        .into();
        let r = resolve(&drv, &|p, o| {
            built
                .iter()
                .find(|((d, n), _)| d == p && *n == o)
                .map(|(_, v)| v.clone())
        })
        .unwrap();

        let want = format!(
            "{} {} {}",
            path("jjjjjjjjjjjjjjjjjjjjjjjjjjjjjjjj-made"),
            path("kkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkk-made-dev"),
            path("llllllllllllllllllllllllllllllll-deep-bin"),
        );
        assert_eq!(r.args[1], want.as_bytes());
        assert_eq!(
            r.structured_attrs,
            Some(format!(r#"{{ "x" : ["{want}"] }}"#))
        );
        // the derivations themselves are no inputs: only what they built
        let names: Vec<&str> = r.input_srcs.iter().map(StorePath::name).collect();
        assert_eq!(names, ["src", "made", "made-dev", "deep-bin"]);
        assert!(r.unparse().unwrap().starts_with(b"Derive(["));
    }

    #[test]
    fn a_derivation_with_static_inputs_and_outputs_is_left_alone() {
        let (_, mut drv) = consumer(InputNode::of(["out".to_string()].into()), "true");
        let out = path("mmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmm-top");
        drv.outputs
            .insert("out".into(), DerivationOutput::InputAddressed(out));
        let known = |_: &StorePath, _: &str| Some(path("dddddddddddddddddddddddddddddddd-dep"));
        assert!(!should_resolve(&drv, &known));
        assert!(should_resolve(&drv, &|_, _| None));
        drv.input_drvs.clear();
        drv.outputs.insert("out".into(), floating());
        assert!(!should_resolve(&drv, &known));
    }

    #[test]
    fn two_env_names_that_become_equal_keep_the_first() {
        let dep = path("gggggggggggggggggggggggggggggggg-dep.drv");
        let ph = render_placeholder(&unknown_ca_output(&dep, "dep", "out"));
        let built = path("dddddddddddddddddddddddddddddddd-dep");
        let (_, mut drv) = consumer(InputNode::of(["out".to_string()].into()), "true");
        drv.outputs.insert("out".into(), floating());
        drv.env = vec![
            (ph, b"placeholder".to_vec()),
            (built.to_full_string(), b"path".to_vec()),
        ];
        drv.env.sort();
        let r = resolve(&drv, &|_, _| Some(built.clone())).unwrap();
        assert_eq!(r.env, [(built.to_full_string(), b"placeholder".to_vec())]);
    }

    /// What Nix 2.36.1 wrote once it had built `a`, before and after
    /// resolution. `a` floats: `echo a > $out`, recursive sha256. `c` has
    /// `a` and `json = toJSON { inherit a; }` in its environment. `s` has
    /// `__structuredAttrs` and `deps = [ a "${a}/x" ]`. Both run
    /// `/bin/sh -c 'read -r x < ${a}; echo c-$x > $out'`.
    #[test]
    fn a_resolved_derivation_is_the_one_nix_writes() {
        const A_DRV: &str = "kqq0650mfwh34ra8fgq8hj67gvva68s9-gold-a.drv";
        const A_OUT: &str = "j443d93jqa4axnrxl9vhfgip2nqvz81z-gold-a";
        let cases = [
            (
                "gold-c",
                r#"Derive([("out","","","")],[("/nix/store/kqq0650mfwh34ra8fgq8hj67gvva68s9-gold-a.drv",["out"])],[],"x86_64-linux","/bin/sh",["-c","read -r x < /16wkw0dbvsdl92qmyiczbzwz258vms27jr7j34dnji8906f82j0m; echo c-$x > $out"],[("a","/16wkw0dbvsdl92qmyiczbzwz258vms27jr7j34dnji8906f82j0m"),("builder","/bin/sh"),("json","{\"a\":\"/16wkw0dbvsdl92qmyiczbzwz258vms27jr7j34dnji8906f82j0m\"}"),("name","gold-c"),("out",""),("system","x86_64-linux")])"#,
                "c543m80d2bla5xls6g42y0fybxnqgxg5-gold-c.drv",
                r#"Derive([("out","/nix/store/bs78qdiklpki8fzw8gd359ras5g7id92-gold-c","","")],[],["/nix/store/j443d93jqa4axnrxl9vhfgip2nqvz81z-gold-a"],"x86_64-linux","/bin/sh",["-c","read -r x < /nix/store/j443d93jqa4axnrxl9vhfgip2nqvz81z-gold-a; echo c-$x > $out"],[("a","/nix/store/j443d93jqa4axnrxl9vhfgip2nqvz81z-gold-a"),("builder","/bin/sh"),("json","{\"a\":\"/nix/store/j443d93jqa4axnrxl9vhfgip2nqvz81z-gold-a\"}"),("name","gold-c"),("out","/nix/store/bs78qdiklpki8fzw8gd359ras5g7id92-gold-c"),("system","x86_64-linux")])"#,
            ),
            (
                "gold-s",
                r#"Derive([("out","","","")],[("/nix/store/kqq0650mfwh34ra8fgq8hj67gvva68s9-gold-a.drv",["out"])],[],"x86_64-linux","/bin/sh",["-c","read -r x < /16wkw0dbvsdl92qmyiczbzwz258vms27jr7j34dnji8906f82j0m; echo c-$x > $out"],[("__json","{\"builder\":\"/bin/sh\",\"deps\":[\"/16wkw0dbvsdl92qmyiczbzwz258vms27jr7j34dnji8906f82j0m\",\"/16wkw0dbvsdl92qmyiczbzwz258vms27jr7j34dnji8906f82j0m/x\"],\"name\":\"gold-s\",\"system\":\"x86_64-linux\"}"),("out","")])"#,
                "38xiw6366dhw6mh04ff8yr81lv4xxjml-gold-s.drv",
                r#"Derive([("out","/nix/store/908ws30s3ld2gpz9lvg4lba8hkyiaxgl-gold-s","","")],[],["/nix/store/j443d93jqa4axnrxl9vhfgip2nqvz81z-gold-a"],"x86_64-linux","/bin/sh",["-c","read -r x < /nix/store/j443d93jqa4axnrxl9vhfgip2nqvz81z-gold-a; echo c-$x > $out"],[("__json","{\"builder\":\"/bin/sh\",\"deps\":[\"/nix/store/j443d93jqa4axnrxl9vhfgip2nqvz81z-gold-a\",\"/nix/store/j443d93jqa4axnrxl9vhfgip2nqvz81z-gold-a/x\"],\"name\":\"gold-s\",\"system\":\"x86_64-linux\"}"),("out","/nix/store/908ws30s3ld2gpz9lvg4lba8hkyiaxgl-gold-s")])"#,
            ),
        ];
        for (name, unresolved, resolved_path, resolved) in cases {
            let drv = Derivation::parse(unresolved.as_bytes(), name).unwrap();
            let r = resolve(&drv, &|p, o| {
                assert_eq!((p.base_name(), o), (A_DRV, "out"));
                Some(path(A_OUT))
            })
            .unwrap();
            let aterm = r.unparse().unwrap();
            assert_eq!(
                String::from_utf8(aterm.clone()).unwrap(),
                resolved,
                "{name}"
            );
            assert_eq!(
                r.drv_path_for(&aterm).unwrap(),
                path(resolved_path),
                "{name}"
            );
        }
    }
}
