//! The lock of a local flake, as `nix flake lock` computes it. An entry of
//! the old lock that still matches what `flake.nix` declares is kept without
//! a fetch, so a lock that is up to date costs a read and no network.

use std::path::Path;
use std::{fs, io, thread};

use crate::api::MAIN_STACK;
use crate::eval::{Error, ErrorKind, EvalConfig, Pos};
use crate::flake::locker::{self, Locker};
use crate::flake::original_of;
use crate::session;

/// Which inputs to lock again even when the old lock has them.
#[derive(Clone, Debug)]
pub enum Update {
    Nothing,
    All,
    /// Input paths, `a` or `a/b`; an input's own inputs come along.
    Only(Vec<String>),
}

pub struct Locked {
    /// The lock as Nix writes it, without the final newline.
    pub bytes: Vec<u8>,
    /// Whether it differs from the old lock.
    pub changed: bool,
    /// Whether an input had to be fetched to lock it.
    pub fetched: bool,
}

/// The lock of the flake in `dir`, starting from its `flake.lock` if it has
/// one. `overrides` are `--override-input` pairs: an input path such as
/// `a/b`, and a flake reference. Runs on a thread of its own with the
/// evaluator's stack, in the session the caller is in. An error of kind
/// `Unsupported` is a flake that Nix locks and iets does not.
pub fn lock_flake(
    cfg: EvalConfig,
    dir: &Path,
    overrides: &[(String, String)],
    update: Update,
) -> Result<Locked, Box<Error>> {
    let failed = |m: String| Error::boxed(ErrorKind::Eval, m, Pos::NONE);
    let overrides = overrides
        .iter()
        .map(|(path, r)| {
            let original = original_of(r, true)
                .map_err(|_| failed(format!("'{r}' is not a flake reference")))?;
            Ok((path.split('/').map(str::to_owned).collect(), original))
        })
        .collect::<Result<Vec<_>, Box<Error>>>()?;
    let split = |ps: Vec<String>| {
        ps.iter()
            .map(|p| p.split('/').map(str::to_owned).collect())
            .collect()
    };
    let opts = locker::Options {
        update: match update {
            Update::Nothing => locker::Update::Nothing,
            Update::All => locker::Update::All,
            Update::Only(ps) => locker::Update::Only(split(ps)),
        },
        unlocked_paths: false,
        base: dir.to_path_buf(),
        registry: true,
    };
    let old = match fs::read(dir.join("flake.lock")) {
        Ok(b) => Some(b),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(failed(format!("cannot read the lock file: {e}"))),
    };
    let dir = dir.to_path_buf();
    let run = move || {
        let locked = (|| {
            let locker = Locker::new(cfg, &opts, old.as_deref())?;
            let (text, fetched) = locker.lock_flake(&dir, overrides)?;
            let changed = old.as_deref() != Some(text.as_bytes());
            Ok(Locked {
                bytes: text.into_bytes(),
                changed,
                fetched,
            })
        })();
        locked.map_err(|e: locker::LockError| Error::boxed(e.kind(), e.msg(), Pos::NONE))
    };
    thread::Builder::new()
        .name("iets-lock".into())
        .stack_size(MAIN_STACK)
        .spawn(session::bind(run))
        .map_err(|e| failed(format!("cannot start the locker: {e}")))?
        .join()
        .map_err(|_| failed("the locker panicked".into()))?
}

/// Writes the lock to `target` when it differs from what is there, and
/// says whether it wrote.
pub fn write(target: &Path, lock: &[u8], in_git: bool) -> io::Result<bool> {
    locker::write(target, lock, in_git)
}
