//! Which store Nix would open, and what this store says about a path. The sources in Nix are store-reference.cc and
//! store-registration.cc in N/../libstore.

use native::files::{is_root, is_writable};

use crate::daemon::Daemon;
use crate::files::joined;
use crate::parse::canonical_path;
use crate::sqlite::Database;
use crate::sys;

/// Why a store has no answer.
pub enum Trouble {
    /// Nix has the same error.
    Same(String),
    /// Nix can have an answer.
    Own(String),
    /// An error of the host, with its number.
    Host(u64),
}

/// Why Nix does not open a store.
pub enum Refused {
    /// The name of the store is wrong.
    Usage(String),
    Failure(String),
}

/// The references of a path, or `None` if it is not valid.
pub type References = Result<Option<Vec<Vec<u8>>>, Trouble>;

/// The parameters of a store that change where its database or its socket is.
#[derive(Clone, Default, Debug, PartialEq)]
pub struct Places {
    root: Vec<u8>,
    state: Vec<u8>,
}

/// A store as the settings name it.
#[derive(Clone, Debug, PartialEq)]
pub enum Reference {
    /// No path is valid, if this evaluation did not add it.
    Dummy,
    Auto(Places),
    Daemon(Places),
    Socket(Vec<u8>),
    Local(Places),
    Other(String),
}

impl Reference {
    pub fn parse(text: &str) -> Result<Reference, Refused> {
        let (base, query) = text.split_once('?').unwrap_or((text, ""));
        let mut places = Places::default();
        for pair in query.split('&').filter(|pair| !pair.is_empty()) {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            match name {
                "root" => places.root = decoded(value),
                "state" => places.state = decoded(value),
                "store" => return Ok(Reference::Other(text.to_string())),
                _ => {}
            }
        }
        let scheme = base.split_once(':').map(|(scheme, rest)| (scheme, rest.strip_prefix("//").unwrap_or(rest)));
        Ok(match (base, scheme) {
            ("" | "auto", _) => Reference::Auto(places),
            ("daemon", _) | (_, Some(("unix", ""))) => Reference::Daemon(places),
            ("local", _) | (_, Some(("local", ""))) => Reference::Local(places),
            (_, Some(("unix", path))) => Reference::Socket(canonical_path(&decoded(path))),
            (_, Some(("local", path))) if path.starts_with('/') => Reference::Local(places.or_root(decoded(path))),
            (_, Some(("local", path))) => return Err(Refused::Failure(format!("not an absolute path: \"{path}\""))),
            (_, Some(("dummy", ""))) => Reference::Dummy,
            (_, Some(("dummy", rest))) => {
                return Err(Refused::Usage(format!("`dummy` store URIs must not contain an authority part {rest}")));
            }
            (
                _,
                Some(("ssh" | "ssh-ng" | "mounted-ssh-ng" | "local-overlay" | "http" | "https" | "file" | "s3", _)),
            ) => Reference::Other(text.to_string()),
            (_, Some((scheme, _))) => {
                return Err(Refused::Failure(format!("don't know how to open Nix store with scheme '{scheme}'")));
            }
            (path, None) if path.starts_with('/') => Reference::Local(places.or_root(path.into())),
            (path, None) if path.contains('/') => {
                let here = sys::current_dir().unwrap_or_else(|_| b"/".to_vec());
                Reference::Local(places.or_root(joined(&here, path.as_bytes())))
            }
            _ => return Err(Refused::Usage(format!("Cannot parse Nix store '{text}'"))),
        })
    }
}

impl Places {
    fn or_root(self, root: Vec<u8>) -> Places {
        if self.root.is_empty() { Places { root: canonical_path(&root), ..self } } else { self }
    }

    fn state(&self) -> Vec<u8> {
        if !self.state.is_empty() {
            self.state.clone()
        } else if !self.root.is_empty() {
            [&self.root[..], b"/nix/var/nix"].concat()
        } else {
            variable(b"NIX_STATE_DIR").unwrap_or(b"/nix/var/nix".to_vec())
        }
    }

    fn socket(&self) -> Vec<u8> {
        variable(b"NIX_DAEMON_SOCKET_PATH").unwrap_or_else(|| [&self.state()[..], b"/daemon-socket/socket"].concat())
    }
}

fn variable(name: &[u8]) -> Option<Vec<u8>> {
    sys::env(name).filter(|value| !value.is_empty())
}

/// Replaces `%XX`.
fn decoded(text: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let Some((&first, more)) = rest.split_first() {
        let digit = |i: usize| more.get(i).and_then(|&c| (c as char).to_digit(16));
        match (first, digit(0), digit(1)) {
            (b'%', Some(high), Some(low)) => {
                bytes.push((high << 4 | low) as u8);
                rest = &more[2..];
            }
            _ => {
                bytes.push(first);
                rest = more;
            }
        }
    }
    bytes
}

/// The connection to a store. The first question opens it, because most evaluations have no question.
#[derive(Default)]
pub enum Store {
    #[default]
    Closed,
    Empty,
    Daemon {
        socket: Vec<u8>,
        name: String,
        connection: Option<Daemon>,
        has_failed: bool,
        /// The database of the same store, if this user can read it. See `Store::known_references`.
        database: Option<Database>,
    },
    Local(Database),
    Unusable(String),
}

impl Store {
    /// `said` gets what a daemon says to the user.
    pub fn references(&mut self, reference: &Reference, path: &[u8], said: &mut Vec<Vec<u8>>) -> References {
        if matches!(self, Store::Closed) {
            *self = Store::open(reference);
        }
        if let Some(references) = self.known_references(path) {
            return Ok(Some(references));
        }
        match self {
            Store::Closed | Store::Empty => Ok(None),
            Store::Unusable(why) => Err(Trouble::Own(why.clone())),
            Store::Local(database) => database.references(path).map_err(|error| Trouble::Own(sys::reason(&error))),
            Store::Daemon { socket, name, connection, has_failed, .. } => {
                if *has_failed {
                    return Err(Trouble::Same(format!(
                        "opening a connection to remote store '{name}' previously failed"
                    )));
                }
                let mut daemon = match connection.take() {
                    Some(daemon) => daemon,
                    None => Daemon::connect(socket, name, said).inspect_err(|_| *has_failed = true)?,
                };
                let references = daemon.references(path, said);
                *connection = daemon.is_ready.then_some(daemon);
                references
            }
        }
    }

    /// The same for a helper thread: only what the files of the store say, without a message or an error. `None`: ask the main thread.
    pub fn known(&mut self, reference: &Reference, path: &[u8]) -> Option<Option<Vec<Vec<u8>>>> {
        if matches!(self, Store::Closed) {
            *self = Store::open(reference);
        }
        match self {
            Store::Empty => Some(None),
            Store::Local(database) => database.references(path).ok(),
            Store::Daemon { .. } => self.known_references(path).map(Some),
            Store::Closed | Store::Unusable(_) => None,
        }
    }

    /// What the database says about a path of a daemon, whose answer can take 20 ms. The references of a valid path never
    /// change. A path that is not there can be a new one, so only the daemon can say that it is not valid.
    fn known_references(&mut self, path: &[u8]) -> Option<Vec<Vec<u8>>> {
        match self {
            Store::Daemon { database: Some(database), .. } => database.references(path).ok().flatten(),
            _ => None,
        }
    }

    fn open(reference: &Reference) -> Store {
        match reference {
            Reference::Dummy => Store::Empty,
            Reference::Daemon(places) => Store::daemon(places.socket(), None),
            Reference::Socket(socket) => {
                let is_usual = *socket == Places::default().socket();
                Store::daemon(socket.clone(), (!is_usual).then(|| String::from_utf8_lossy(socket).into_owned()))
            }
            Reference::Local(places) => Store::local(places),
            Reference::Auto(places) => {
                let state = places.state();
                if !is_writable(&state) {
                    if sys::stat(&places.socket()).is_ok() {
                        return Store::daemon(places.socket(), None).with_database(places);
                    }
                    if let Some(root) = own_root(places, &state) {
                        return Store::local(&Places { root, ..Places::default() });
                    }
                }
                Store::local(places)
            }
            Reference::Other(text) => Store::Unusable(format!("the store '{text}' is not supported yet")),
        }
    }

    fn daemon(socket: Vec<u8>, path: Option<String>) -> Store {
        let name = path.map_or("daemon".to_string(), |path| format!("unix://{path}"));
        Store::Daemon { socket, name, connection: None, has_failed: false, database: None }
    }

    /// Another socket can belong to another store.
    fn with_database(mut self, places: &Places) -> Store {
        if let Store::Daemon { database, .. } = &mut self
            && variable(b"NIX_DAEMON_SOCKET_PATH").is_none()
        {
            *database = Database::open(&joined(&places.state(), b"db")).ok().flatten();
        }
        self
    }

    fn local(places: &Places) -> Store {
        match Database::open(&joined(&places.state(), b"db")) {
            Ok(Some(database)) => Store::Local(database),
            Ok(None) => Store::Empty,
            Err(error) => Store::Unusable(sys::reason(&error)),
        }
    }
}

/// The store that Nix makes in the folder of a user, if the machine has none.
fn own_root(places: &Places, state: &[u8]) -> Option<Vec<u8>> {
    let is_usual = *places == Places::default();
    let has_variable = [&b"NIX_STORE_DIR"[..], b"NIX_STATE_DIR"].iter().any(|name| sys::env(name).is_some());
    if !is_usual || has_variable || sys::stat(state).is_ok() || is_root() {
        return None;
    }
    let data = sys::env(b"NIX_DATA_HOME")
        .or_else(|| variable(b"XDG_DATA_HOME").map(|folder| joined(&folder, b"nix")))
        .or_else(|| Some(joined(&variable(b"HOME")?, b".local/share/nix")))?;
    Some(joined(&data, b"root"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_of_stores() {
        let places = |root: &str, state: &str| Places { root: root.into(), state: state.into() };
        for (text, expected) in [
            ("", Reference::Auto(places("", ""))),
            ("auto?root=/a", Reference::Auto(places("/a", ""))),
            ("daemon", Reference::Daemon(places("", ""))),
            ("unix://?state=/a%20b", Reference::Daemon(places("", "/a b"))),
            ("unix:////a//b", Reference::Socket("/a/b".into())),
            ("local", Reference::Local(places("", ""))),
            ("local:///a?root=/b&x=1", Reference::Local(places("/b", ""))),
            ("/a/../b", Reference::Local(places("/b", ""))),
            ("dummy://?read-only=false", Reference::Dummy),
            ("https://a.b/c", Reference::Other("https://a.b/c".into())),
        ] {
            assert_eq!(Reference::parse(text).ok(), Some(expected), "{text}");
        }
        for text in ["dummy", "a", "x y", "dummy://a"] {
            assert!(matches!(Reference::parse(text), Err(Refused::Usage(_))), "{text}");
        }
        for text in ["foo://", "daemon://", "local:a"] {
            assert!(matches!(Reference::parse(text), Err(Refused::Failure(_))), "{text}");
        }
    }
}
