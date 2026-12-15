//! `iets eval`: evaluate an expression and print it.

use std::collections::HashSet;
use std::time::Instant;

use crate::api::build::{self as apibuild, Options};
use crate::cli::classic::local;
use crate::cli::{self, EvalArgs, render, report, run_for};
use crate::eval::{Error, ErrorKind, Evaluator, Pos};
use crate::trace::run::Cache;
use crate::trace::store::Part;
use crate::{config, print, treestore};

pub fn run_eval(a: EvalArgs) -> i32 {
    let mut run = run_for(&a);
    let read_write = a.read_write && a.builds;
    if !read_write {
        run = run.cached(&a, "eval");
    }
    if run.hit(|c| replay(c, a.attrs.len())).is_some() {
        run.cfg.prefetch_search_path();
        return 0;
    }
    // only the cache, --dump-drvs, and --read-write-mode read the ATerm text after evaluation.
    // An import from derivation renders the ones it uploads again
    let ifd = config::import_from_derivation(run.cfg.configured_session()).0;
    let keep = read_write || run.cache.is_some() || a.dump_drvs.is_some();
    run.cfg = (run.cfg.keep_aterm(keep))
        .keep_drv_source(ifd && !keep)
        .keep_site(false);
    let before = run.cfg.configured_session().log.diagnostic_lines();
    match cli::run_parallel(run, move |ev, cache| {
        let finish = cache.map(|c| c.finish_eval(ev, before));
        let out = eval_and_print(ev, a, finish.is_some(), read_write)?;
        Ok((finish, out))
    }) {
        Ok((Some(write), (out, sizes))) => write(&out, &sizes),
        Ok((None, _)) => {}
        Err(code) => return code,
    }
    0
}

fn replay(c: &Cache, selections: usize) -> Option<()> {
    let mut rest = c.part_bytes(Part::Result)?;
    let sizes = if selections > 1 {
        c.part_bytes(Part::OutputSizes)?
    } else {
        &[]
    };
    let (sizes, tail) = sizes.as_chunks::<8>();
    if !tail.is_empty() || sizes.len() != selections.saturating_sub(1) {
        return None;
    }
    // Validate all lengths before writing. Empty and multiline raw selections
    // cannot be recovered from separators in the result.
    let lengths = sizes.iter().map(|n| u64::from_le_bytes(*n));
    lengths
        .clone()
        .try_fold(rest.len() as u64, u64::checked_sub)?;
    c.replay_warnings();
    for len in lengths {
        let (value, next) = rest.split_at(len as usize);
        render::bytes(value);
        rest = next;
    }
    render::bytes(rest);
    Some(())
}

fn eval_and_print(
    ev: &mut Evaluator,
    a: EvalArgs,
    cache: bool,
    read_write: bool,
) -> Result<(Vec<u8>, Vec<u8>), i32> {
    let strict = a.strict;
    let json = a.json;
    let raw = a.raw;
    let t0 = Instant::now();
    let timings = a.timings;
    let evaluating = cli::evaluating(&a);
    let mut out: Vec<u8> = Vec::new();
    let mut complete = 0;
    let mut sizes = Vec::new();
    let mut boundaries = a.attrs.len().saturating_sub(1);
    let r = cli::evaluate_each(ev, &a, |ev, v| {
        let start = out.len();
        if raw {
            // nix eval --raw: coerce without copying to the store, no newline
            let mut ctx = Vec::new();
            let s = ev.coerce_to_string(
                v,
                &mut ctx,
                Pos::NONE,
                "while generating the eval command output",
                false,
                false,
                true,
            )?;
            out.extend_from_slice(&s);
        } else if json {
            // nix eval --json forces the whole value, --strict or not (eval.cc)
            let mut ctx = Vec::new();
            print::print_json(ev, v, &mut out, &mut ctx, true, Pos::NONE)?;
        } else {
            let v = if strict {
                ev.force_deep(v)?
            } else {
                ev.force(v)?
            };
            let mut seen = HashSet::default();
            print::print_ambiguous(ev, v, 1, &mut out, &mut seen, 0)?;
        }
        if !raw {
            out.push(b'\n');
        }
        if read_write {
            complete = out.len();
            return Ok(());
        }
        // each value goes out as it is made, as in nix-instantiate --eval
        render::try_bytes(&out[start..])
            .map_err(|e| Error::boxed(ErrorKind::Io, e.to_string(), Pos::NONE))?;
        if !cache {
            out.clear();
        } else if boundaries > 0 {
            sizes.extend_from_slice(&((out.len() - start) as u64).to_le_bytes());
            boundaries -= 1;
        }
        Ok(())
    });
    drop(evaluating);
    if ev.session().settings().stats >= 1 {
        ev.print_stats();
    }
    let written = if read_write {
        apibuild::register(ev, &local(), &Options::default())
            .and_then(|()| render::try_bytes(&out[..complete]))
    } else {
        Ok(())
    };
    let r = r.map_err(|e| report(ev, &e));
    let written = written.map_err(|e| e.report());
    r?;
    written?;
    if timings {
        eprintln!("eval: {:.3}s", t0.elapsed().as_secs_f64());
        treestore::report_timings();
    }
    Ok((out, sizes))
}
