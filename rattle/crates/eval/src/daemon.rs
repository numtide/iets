//! Asks the Nix daemon for the references of a store path. The protocol is in N/../libstore/worker-protocol*.cc.

use std::io::{Error, Read, Result, Write};
use std::os::unix::net::UnixStream;

const SOCKET: &str = "/nix/var/nix/daemon-socket/socket";
const CLIENT_MAGIC: u64 = 0x6e697863;
const DAEMON_MAGIC: u64 = 0x6478696f;
/// 1.35
const VERSION: u64 = 0x123;
const OLDEST_VERSION: u64 = 0x115;
const QUERY_PATH_INFO: u64 = 26;

/// The kinds of messages before an answer.
const LAST: u64 = 0x616c7473;
const ERROR: u64 = 0x63787470;
const NEXT: u64 = 0x6f6c6d67;
/// The longest text that this client accepts.
const MAX_TEXT: u64 = 16 << 20;

pub struct Daemon {
    stream: UnixStream,
    version: u64,
}

impl Daemon {
    pub fn connect() -> Result<Daemon> {
        let mut daemon = Daemon { stream: UnixStream::connect(SOCKET)?, version: 0 };
        daemon.send(&[CLIENT_MAGIC])?;
        if daemon.number()? != DAEMON_MAGIC {
            return Err(Error::other("the Nix daemon does not speak its protocol"));
        }
        daemon.version = daemon.number()?.min(VERSION);
        if daemon.version < OLDEST_VERSION {
            return Err(Error::other("the Nix daemon is too old"));
        }
        // The two zeros: no CPU affinity, no reserved space.
        daemon.send(&[VERSION, 0, 0])?;
        if daemon.version >= 0x121 {
            daemon.text()?;
        }
        if daemon.version >= 0x123 {
            daemon.number()?;
        }
        daemon.skip_messages()?;
        Ok(daemon)
    }

    /// The references of a store path, or `None` if it is not valid.
    pub fn references(&mut self, path: &[u8]) -> Result<Option<Vec<Vec<u8>>>> {
        let mut request = Vec::with_capacity(path.len() + 24);
        request.extend_from_slice(&QUERY_PATH_INFO.to_le_bytes());
        request.extend_from_slice(&(path.len() as u64).to_le_bytes());
        request.extend_from_slice(path);
        request.resize(request.len().next_multiple_of(8), 0);
        self.stream.write_all(&request)?;
        self.skip_messages()?;
        if self.number()? == 0 {
            return Ok(None);
        }
        let (_deriver, _nar_hash) = (self.text()?, self.text()?);
        let references = self.texts()?;
        let (_time, _nar_size, _ultimate) = (self.number()?, self.number()?, self.number()?);
        let (_signatures, _content_address) = (self.texts()?, self.text()?);
        Ok(Some(references))
    }

    fn send(&mut self, numbers: &[u64]) -> Result<()> {
        let bytes: Vec<u8> = numbers.iter().flat_map(|number| number.to_le_bytes()).collect();
        self.stream.write_all(&bytes)
    }

    fn number(&mut self) -> Result<u64> {
        let mut bytes = [0; 8];
        self.stream.read_exact(&mut bytes)?;
        Ok(u64::from_le_bytes(bytes))
    }

    fn text(&mut self) -> Result<Vec<u8>> {
        let size = self.number()?;
        if size > MAX_TEXT {
            return Err(Error::other("the Nix daemon sent a text that is too long"));
        }
        let mut text = vec![0; (size as usize).next_multiple_of(8)];
        self.stream.read_exact(&mut text)?;
        text.truncate(size as usize);
        Ok(text)
    }

    fn texts(&mut self) -> Result<Vec<Vec<u8>>> {
        (0..self.number()?).map(|_| self.text()).collect()
    }

    fn skip_messages(&mut self) -> Result<()> {
        loop {
            match self.number()? {
                LAST => return Ok(()),
                NEXT => drop(self.text()?),
                ERROR => return Err(Error::other("the Nix daemon refused the request")),
                _ => return Err(Error::other("the Nix daemon sent an unknown message")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// It needs a running daemon, so a sandbox does not run it.
    #[test]
    fn asks_a_daemon_if_there_is_one() {
        let Ok(mut daemon) = Daemon::connect() else { return };
        let none = daemon.references(b"/nix/store/00000000000000000000000000000000-none");
        assert_eq!(none.unwrap(), None);
        let own = std::fs::canonicalize("/run/current-system").unwrap();
        let references = daemon.references(own.as_os_str().as_encoded_bytes()).unwrap().unwrap();
        assert!(references.len() > 1 && references.iter().all(|path| path.starts_with(b"/nix/store/")));
    }
}
