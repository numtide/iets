//! Asks the Nix daemon for the references of a store path. The protocol is in N/../libstore/worker-protocol*.cc.

use std::io::{Error, ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;

use crate::store::Trouble;
use crate::sys;

const CLIENT_MAGIC: u64 = 0x6e697863;
const DAEMON_MAGIC: u64 = 0x6478696f;
/// 1.35
const VERSION: u64 = 0x123;
const OLDEST_VERSION: u64 = 0x112;
const QUERY_PATH_INFO: u64 = 26;

/// The kinds of messages before an answer.
const LAST: u64 = 0x616c7473;
const ERROR: u64 = 0x63787470;
const NEXT: u64 = 0x6f6c6d67;
const START_ACTIVITY: u64 = 0x53545254;
const STOP_ACTIVITY: u64 = 0x53544f50;
const RESULT: u64 = 0x52534c54;
/// The longest text that this client accepts.
const MAX_TEXT: u64 = 16 << 20;

type Result<T> = std::result::Result<T, Trouble>;

pub struct Daemon {
    stream: UnixStream,
    version: u64,
    /// Whether the last answer is complete, so that the daemon waits for the next request.
    pub is_ready: bool,
}

fn wrong<T>(text: &str) -> Result<T> {
    Err(Trouble::Same(text.to_string()))
}

fn from_read(error: Error) -> Trouble {
    Trouble::Same(match error.kind() {
        ErrorKind::UnexpectedEof => "Nix daemon disconnected unexpectedly (maybe it crashed?)".to_string(),
        _ => format!("read of 32768 bytes: {}", sys::reason(&error)),
    })
}

impl Daemon {
    /// `name` is the name of the store in messages.
    pub fn connect(socket: &[u8], name: &str, said: &mut Vec<Vec<u8>>) -> Result<Daemon> {
        let stream = UnixStream::connect(sys::path_of(socket)).map_err(|error| {
            let socket = String::from_utf8_lossy(socket);
            match error.raw_os_error() {
                Some(_) => Trouble::Same(format!("cannot connect to socket at \"{socket}\": {}", sys::reason(&error))),
                None => Trouble::Own(format!("cannot use the socket \"{socket}\": {error}")),
            }
        })?;
        let mut daemon = Daemon { stream, version: 0, is_ready: true };
        daemon.greet(said).map_err(|trouble| match trouble {
            Trouble::Same(text) => {
                Trouble::Same(format!("cannot open connection to remote store '{name}': error: {text}"))
            }
            own => own,
        })?;
        Ok(daemon)
    }

    fn greet(&mut self, said: &mut Vec<Vec<u8>>) -> Result<()> {
        self.send(&[CLIENT_MAGIC, VERSION])?;
        if self.number()? != DAEMON_MAGIC {
            return wrong("nix-daemon protocol mismatch from");
        }
        let version = self.number()?;
        if version >> 8 != VERSION >> 8 {
            return wrong("Nix daemon protocol version not supported");
        }
        self.version = version.min(VERSION);
        if self.version < OLDEST_VERSION {
            return wrong("the Nix daemon version is too old");
        }
        // No CPU affinity, no reserved space.
        self.send(&[0, 0])?;
        if self.version >= 0x121 {
            self.text()?;
        }
        if self.version >= 0x123 {
            self.number()?;
        }
        self.skip_messages(said)
    }

    /// The references of a store path, or `None` if it is not valid. `said` gets the texts for the user.
    pub fn references(&mut self, path: &[u8], said: &mut Vec<Vec<u8>>) -> Result<Option<Vec<Vec<u8>>>> {
        self.is_ready = false;
        let mut request = Vec::with_capacity(path.len() + 24);
        request.extend_from_slice(&QUERY_PATH_INFO.to_le_bytes());
        request.extend_from_slice(&(path.len() as u64).to_le_bytes());
        request.extend_from_slice(path);
        request.resize(request.len().next_multiple_of(8), 0);
        self.write(&request)?;
        match self.skip_messages(said) {
            Err(Trouble::Same(text)) if text.contains("is not valid") => return Ok(None),
            result => result?,
        }
        if self.number()? == 0 {
            self.is_ready = true;
            return Ok(None);
        }
        let (_deriver, _nar_hash) = (self.text()?, self.text()?);
        let references = self.texts()?;
        let (_time, _nar_size, _ultimate) = (self.number()?, self.number()?, self.number()?);
        let (_signatures, _content_address) = (self.texts()?, self.text()?);
        self.is_ready = true;
        Ok(Some(references))
    }

    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.stream.write_all(bytes).map_err(|error| Trouble::Same(format!("writing to file: {}", sys::reason(&error))))
    }

    fn send(&mut self, numbers: &[u64]) -> Result<()> {
        let bytes: Vec<u8> = numbers.iter().flat_map(|number| number.to_le_bytes()).collect();
        self.write(&bytes)
    }

    fn number(&mut self) -> Result<u64> {
        let mut bytes = [0; 8];
        self.stream.read_exact(&mut bytes).map_err(from_read)?;
        Ok(u64::from_le_bytes(bytes))
    }

    fn text(&mut self) -> Result<Vec<u8>> {
        let size = self.number()?;
        if size > MAX_TEXT {
            return Err(Trouble::Own("the Nix daemon sent a text that is too long".to_string()));
        }
        let mut text = vec![0; (size as usize).next_multiple_of(8)];
        self.stream.read_exact(&mut text).map_err(from_read)?;
        text.truncate(size as usize);
        Ok(text)
    }

    fn texts(&mut self) -> Result<Vec<Vec<u8>>> {
        (0..self.number()?).map(|_| self.text()).collect()
    }

    fn skip_messages(&mut self, said: &mut Vec<Vec<u8>>) -> Result<()> {
        loop {
            match self.number()? {
                LAST => return Ok(()),
                NEXT => {
                    let text = self.text()?;
                    said.push(text.trim_ascii_end().to_vec());
                }
                START_ACTIVITY => {
                    let (_id, _level, _kind) = (self.number()?, self.number()?, self.number()?);
                    self.text()?;
                    self.skip_fields()?;
                    self.number()?;
                }
                STOP_ACTIVITY => drop(self.number()?),
                RESULT => {
                    let (_id, _kind) = (self.number()?, self.number()?);
                    self.skip_fields()?;
                }
                ERROR => return Err(self.error()?),
                kind => return wrong(&format!("got unknown message type {kind:x} from Nix daemon")),
            }
        }
    }

    fn skip_fields(&mut self) -> Result<()> {
        for _ in 0..self.number()? {
            match self.number()? {
                0 => drop(self.number()?),
                _ => drop(self.text()?),
            }
        }
        Ok(())
    }

    fn error(&mut self) -> Result<Trouble> {
        let mut text = self.text()?;
        if self.version >= 0x11a {
            let (_level, _name) = (self.number()?, self.text()?);
            text = self.text()?;
            let _has_place = self.number()?;
            for _ in 0..self.number()? {
                let (_has_place, _trace) = (self.number()?, self.text()?);
            }
        } else {
            self.number()?;
        }
        self.is_ready = true;
        Ok(Trouble::Same(String::from_utf8_lossy(&text).into_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// It needs a running daemon, so a sandbox does not run it.
    #[test]
    fn asks_a_daemon_if_there_is_one() {
        let Ok(mut daemon) = Daemon::connect(b"/nix/var/nix/daemon-socket/socket", "daemon", &mut Vec::new()) else {
            return;
        };
        let none = daemon.references(b"/nix/store/00000000000000000000000000000000-none", &mut Vec::new());
        assert!(matches!(none, Ok(None)));
        // The first is there on NixOS, and the second on each other system.
        let places = ["/run/current-system", "/nix/var/nix/profiles/default"];
        let own = places.iter().find_map(|place| std::fs::canonicalize(place).ok()).unwrap();
        let references = daemon.references(own.as_os_str().as_encoded_bytes(), &mut Vec::new());
        let references = references.ok().flatten().unwrap();
        assert!(references.len() > 1 && references.iter().all(|path| path.starts_with(b"/nix/store/")));
    }
}
