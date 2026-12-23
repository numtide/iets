//! Looks up store paths in the database of a local store. The format is in https://www.sqlite.org/fileformat2.html and the
//! tables are in N/../libstore/schema.sql.
//!
//! SQLite lets a reader lock the file. This reader does not. It compares the state of the files before and after a search,
//! and searches again if something changed. A page can only change in the file after a longer log has it.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Error, ErrorKind, Result};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::time::Duration;

use crate::files::joined;
use crate::sys;

/// How often a search starts again, and the time between two of them. A transaction of Nix takes some milliseconds.
const ATTEMPTS: u32 = 200;
const PAUSE: Duration = Duration::from_millis(5);

const SCHEMA: &[u8] = b"10";

/// SQLite has the same limit for the levels of a tree. While a transaction runs, a search can also meet a circle.
const MAX_LEVELS: u32 = 20;
/// The longest content of a cell. Those of Nix are much shorter.
const MAX_CONTENT: usize = 1 << 20;

const INDEX_NODE: u8 = 2;
const TABLE_NODE: u8 = 5;
const INDEX_LEAF: u8 = 10;
const TABLE_LEAF: u8 = 13;

const LOG_HEADER: usize = 32;
const FRAME_HEADER: usize = 24;

/// Size, seconds and nanoseconds of the last change.
type Stamp = Option<(u64, i64, i64)>;

pub struct Database {
    file: File,
    folder: Vec<u8>,
    state: State,
}

/// What a search reads.
#[derive(Default)]
struct State {
    stamps: [Stamp; 3],
    log: Option<File>,
    /// By number of a page: the place of its newest content in the log.
    changed: HashMap<u32, u64>,
    page_size: usize,
    /// The bytes of a page without those that an extension of SQLite keeps for itself.
    usable: usize,
    paths: u32,
    path_index: u32,
    reference_index: u32,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Column<'a> {
    Number(i64),
    Bytes(&'a [u8]),
    Other,
}

fn damaged() -> Error {
    Error::other("the database of the store has a format that this evaluator does not know")
}

fn stamp(path: &[u8]) -> Stamp {
    let data = std::fs::metadata(sys::path_of(path)).ok()?;
    Some((data.size(), data.mtime(), data.mtime_nsec()))
}

impl Database {
    /// `None` if there is no database. Nix makes an empty one then.
    pub fn open(folder: &[u8]) -> Result<Option<Database>> {
        match sys::read_file(&joined(folder, b"schema")) {
            Ok(schema) if schema.trim_ascii() == SCHEMA => {}
            Ok(_) => return Err(damaged()),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
        let file = File::open(sys::path_of(&joined(folder, b"db.sqlite")))?;
        Ok(Some(Database { file, folder: folder.to_vec(), state: State::default() }))
    }

    /// The references of a store path, or `None` if it is not valid.
    pub fn references(&mut self, path: &[u8]) -> Result<Option<Vec<Vec<u8>>>> {
        for _ in 0..ATTEMPTS {
            let stamps = self.stamps();
            let is_busy = matches!(stamps[2], Some((1.., ..))) && self.has_journal();
            if !is_busy {
                let found = self.refresh(stamps).and_then(|()| self.search(path));
                if self.stamps() == stamps {
                    return found;
                }
                self.state = State::default();
            }
            std::thread::sleep(PAUSE);
        }
        Err(Error::other("the database of the store changes all the time"))
    }

    /// Whether the file with the old pages of a transaction is in use. SQLite can write zeros to its start at the end.
    fn has_journal(&self) -> bool {
        let mut start = [0; 1];
        let journal = File::open(sys::path_of(&joined(&self.folder, b"db.sqlite-journal")));
        journal.and_then(|journal| journal.read_exact_at(&mut start, 0)).is_ok() && start != [0]
    }

    fn stamps(&self) -> [Stamp; 3] {
        [&b"db.sqlite"[..], b"db.sqlite-wal", b"db.sqlite-journal"].map(|name| stamp(&joined(&self.folder, name)))
    }

    fn refresh(&mut self, stamps: [Stamp; 3]) -> Result<()> {
        if self.state.stamps == stamps && self.state.page_size != 0 {
            return Ok(());
        }
        self.state = State { stamps, ..State::default() };
        self.read_log()?;
        let mut header = [0; 100];
        match self.state.changed.get(&1) {
            Some(&at) => self.state.log.as_ref().ok_or_else(damaged)?.read_exact_at(&mut header, at)?,
            None => self.file.read_exact_at(&mut header, 0)?,
        }
        let is_known = header.starts_with(b"SQLite format 3\0") && header[19] <= 2 && header[56..60] == [0, 0, 0, 1];
        let page_size = match u16::from_be_bytes([header[16], header[17]]) {
            1 => 1 << 16,
            size => size as usize,
        };
        if !is_known || !page_size.is_power_of_two() || page_size < 512 {
            return Err(damaged());
        }
        self.state.page_size = page_size;
        self.state.usable = page_size - header[20] as usize;
        let mut roots = [0; 3];
        self.each_row(1, MAX_LEVELS, &mut |row| {
            let columns = columns(row)?;
            let names: [(&[u8], &[u8]); 3] = [
                (b"table", b"ValidPaths"),
                (b"index", b"sqlite_autoindex_ValidPaths_1"),
                (b"index", b"sqlite_autoindex_Refs_1"),
            ];
            for (root, (kind, name)) in roots.iter_mut().zip(names) {
                if let [first, second, _, Column::Number(page), ..] = columns[..]
                    && [first, second] == [Column::Bytes(kind), Column::Bytes(name)]
                {
                    *root = page as u32;
                }
            }
            Ok(())
        })?;
        if roots.contains(&0) {
            return Err(damaged());
        }
        [self.state.paths, self.state.path_index, self.state.reference_index] = roots;
        Ok(())
    }

    /// Finds the pages of all complete transactions in the log.
    fn read_log(&mut self) -> Result<()> {
        let Ok(log) = File::open(sys::path_of(&joined(&self.folder, b"db.sqlite-wal"))) else { return Ok(()) };
        let mut header = [0; LOG_HEADER];
        if log.read_exact_at(&mut header, 0).is_err() {
            return Ok(());
        }
        let order = match word(&header, 0) {
            0x377f_0682 => u32::from_le_bytes,
            0x377f_0683 => u32::from_be_bytes,
            _ => return Ok(()),
        };
        let mut sum = checksum(order, (0, 0), &header[..24]);
        let size = word(&header, 8) as usize;
        if sum != (word(&header, 24), word(&header, 28)) || !(512..=1 << 16).contains(&size) {
            return Ok(());
        }
        let mut frame = vec![0; FRAME_HEADER + size];
        let mut open = Vec::new();
        let mut at = LOG_HEADER as u64;
        while log.read_exact_at(&mut frame, at).is_ok() {
            sum = checksum(order, checksum(order, sum, &frame[..8]), &frame[FRAME_HEADER..]);
            if frame[8..16] != header[16..24] || sum != (word(&frame, 16), word(&frame, 20)) {
                break;
            }
            open.push((word(&frame, 0), at + FRAME_HEADER as u64));
            let is_end = word(&frame, 4) != 0;
            if is_end {
                self.state.changed.extend(open.drain(..));
            }
            at += frame.len() as u64;
        }
        self.state.log = Some(log);
        Ok(())
    }

    fn search(&self, path: &[u8]) -> Result<Option<Vec<Vec<u8>>>> {
        let mut found = Vec::new();
        self.each_key(
            self.state.path_index,
            MAX_LEVELS,
            &|first| column_order(first, Column::Bytes(path)),
            &mut found,
        )?;
        let Some(number) = found.pop() else { return Ok(None) };
        let mut references = Vec::new();
        self.each_key(
            self.state.reference_index,
            MAX_LEVELS,
            &|first| column_order(first, Column::Number(number)),
            &mut references,
        )?;
        references.into_iter().map(|number| self.path_of(number)).collect::<Result<_>>().map(Some)
    }

    fn page(&self, number: u32) -> Result<Vec<u8>> {
        let size = self.state.page_size;
        let mut page = vec![0; size];
        match (self.state.changed.get(&number), &self.state.log) {
            (Some(&at), Some(log)) => log.read_exact_at(&mut page, at)?,
            _ => self.file.read_exact_at(&mut page, number.wrapping_sub(1) as u64 * size as u64)?,
        }
        Ok(page)
    }

    /// The kind of a node of a tree, and the places of its cells. For an inner node, the last number is its last child.
    fn node(&self, number: u32) -> Result<(Vec<u8>, u8, Vec<usize>, u32)> {
        let page = self.page(number)?;
        let start = if number == 1 { 100 } else { 0 };
        let kind = page[start];
        let is_inner = kind == INDEX_NODE || kind == TABLE_NODE;
        let first = start + if is_inner { 12 } else { 8 };
        let count = half(&page, start + 3)?;
        let cells = (0..count).map(|i| half(&page, first + 2 * i)).collect::<Result<Vec<_>>>()?;
        if cells.iter().any(|&cell| cell + 4 > page.len()) {
            return Err(damaged());
        }
        let last = if is_inner { word(&page, start + 8) } else { 0 };
        Ok((page, kind, cells, last))
    }

    /// The content of a cell, whose size is at `at`.
    fn payload(&self, page: &[u8], mut at: usize, is_table: bool) -> Result<Vec<u8>> {
        let size = varint(page, &mut at)? as usize;
        if size > MAX_CONTENT {
            return Err(damaged());
        }
        if is_table {
            varint(page, &mut at)?;
        }
        let usable = self.state.usable;
        let most = if is_table { usable - 35 } else { (usable - 12) * 64 / 255 - 23 };
        let least = (usable - 12) * 32 / 255 - 23;
        let here = match least + size.saturating_sub(least) % (usable - 4) {
            _ if size <= most => size,
            part if part <= most => part,
            _ => least,
        };
        let mut content = page.get(at..at + here).ok_or_else(damaged)?.to_vec();
        let mut next = if here < size { word(page.get(at + here..at + here + 4).ok_or_else(damaged)?, 0) } else { 0 };
        while content.len() < size {
            let page = if next == 0 { return Err(damaged()) } else { self.page(next)? };
            let more = (size - content.len()).min(usable - 4);
            content.extend_from_slice(&page[4..4 + more]);
            next = word(&page, 0);
        }
        Ok(content)
    }

    fn each_row(&self, number: u32, levels: u32, take: &mut dyn FnMut(&[u8]) -> Result<()>) -> Result<()> {
        let levels = levels.checked_sub(1).ok_or_else(damaged)?;
        let (page, kind, cells, last) = self.node(number)?;
        for cell in cells {
            match kind {
                TABLE_LEAF => take(&self.payload(&page, cell, true)?)?,
                TABLE_NODE => self.each_row(word(&page, cell), levels, take)?,
                _ => return Err(damaged()),
            }
        }
        if kind == TABLE_NODE { self.each_row(last, levels, take) } else { Ok(()) }
    }

    /// Finds the keys of an index whose first column is `Equal`, and gives their second columns. The result says whether
    /// the last key is `Greater`.
    fn each_key(
        &self,
        number: u32,
        levels: u32,
        order: &dyn Fn(Column) -> Result<Ordering>,
        found: &mut Vec<i64>,
    ) -> Result<bool> {
        let levels = levels.checked_sub(1).ok_or_else(damaged)?;
        let (page, kind, cells, last) = self.node(number)?;
        let is_inner = kind == INDEX_NODE;
        if !is_inner && kind != INDEX_LEAF {
            return Err(damaged());
        }
        let content = |cell: usize| self.payload(&page, if is_inner { cell + 4 } else { cell }, false);
        let first = |content: &[u8]| order(*columns(content)?.first().ok_or_else(damaged)?);
        let (mut low, mut high) = (0, cells.len());
        while low < high {
            let middle = (low + high) / 2;
            if first(&content(cells[middle])?)?.is_lt() { low = middle + 1 } else { high = middle }
        }
        for &cell in &cells[low..] {
            if is_inner && self.each_key(word(&page, cell), levels, order, found)? {
                return Ok(true);
            }
            let content = content(cell)?;
            if first(&content)?.is_gt() {
                return Ok(true);
            }
            match columns(&content)?[..] {
                [_, Column::Number(second), ..] => found.push(second),
                _ => return Err(damaged()),
            }
        }
        if is_inner { self.each_key(last, levels, order, found) } else { Ok(false) }
    }

    fn path_of(&self, number: i64) -> Result<Vec<u8>> {
        let mut at = self.state.paths;
        for _ in 0..MAX_LEVELS {
            let (page, kind, cells, last) = self.node(at)?;
            let mut child = last;
            for cell in cells {
                let mut place = cell;
                if kind == TABLE_LEAF {
                    varint(&page, &mut place)?;
                } else {
                    place += 4;
                }
                let key = varint(&page, &mut place)? as i64;
                if kind == TABLE_LEAF && key == number {
                    return match columns(&self.payload(&page, cell, true)?)?[..] {
                        [_, Column::Bytes(path), ..] => Ok(path.to_vec()),
                        _ => Err(damaged()),
                    };
                }
                if kind == TABLE_NODE && number <= key {
                    child = word(&page, cell);
                    break;
                }
            }
            if kind != TABLE_NODE {
                return Err(damaged());
            }
            at = child;
        }
        Err(damaged())
    }
}

fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn half(bytes: &[u8], at: usize) -> Result<usize> {
    match bytes.get(at..at + 2) {
        Some(&[high, low]) => Ok((high as usize) << 8 | low as usize),
        _ => Err(damaged()),
    }
}

fn column_order(column: Column, wanted: Column) -> Result<Ordering> {
    match (column, wanted) {
        (Column::Bytes(column), Column::Bytes(wanted)) => Ok(column.cmp(wanted)),
        (Column::Number(column), Column::Number(wanted)) => Ok(column.cmp(&wanted)),
        _ => Err(damaged()),
    }
}

/// The checksum of the log. `bytes` has a multiple of 8 bytes.
fn checksum(order: fn([u8; 4]) -> u32, (mut a, mut b): (u32, u32), bytes: &[u8]) -> (u32, u32) {
    for pair in bytes.as_chunks::<8>().0 {
        let [first, second] = [[pair[0], pair[1], pair[2], pair[3]], [pair[4], pair[5], pair[6], pair[7]]].map(order);
        a = a.wrapping_add(first).wrapping_add(b);
        b = b.wrapping_add(second).wrapping_add(a);
    }
    (a, b)
}

/// 7 bits in each byte, the high ones first. The ninth byte has 8 bits.
fn varint(bytes: &[u8], at: &mut usize) -> Result<u64> {
    let mut number = 0;
    for i in 0..9 {
        let byte = *bytes.get(*at).ok_or_else(damaged)?;
        *at += 1;
        if i == 8 {
            return Ok(number << 8 | byte as u64);
        }
        number = number << 7 | (byte & 0x7f) as u64;
        if byte < 0x80 {
            break;
        }
    }
    Ok(number)
}

fn columns(record: &[u8]) -> Result<Vec<Column<'_>>> {
    let mut at = 0;
    let end = varint(record, &mut at)? as usize;
    let mut place = end;
    let mut columns = Vec::new();
    while at < end {
        let kind = varint(record, &mut at)?;
        let size = match kind {
            0 | 8 | 9 => 0,
            1..=4 => kind as usize,
            5 => 6,
            6 | 7 => 8,
            12.. => (kind as usize - 12) / 2,
            _ => return Err(damaged()),
        };
        let bytes = place.checked_add(size).and_then(|end| record.get(place..end)).ok_or_else(damaged)?;
        place += size;
        columns.push(match kind {
            8 => Column::Number(0),
            9 => Column::Number(1),
            1..=6 => {
                let sign = if bytes[0] >= 0x80 { -1 } else { 0 };
                Column::Number(bytes.iter().fold(sign, |number, &byte| number << 8 | byte as i64))
            }
            12.. => Column::Bytes(bytes),
            _ => Column::Other,
        });
    }
    Ok(columns)
}

#[cfg(all(test, not(miri)))]
mod tests {
    use super::*;

    /// SQLite 3 made these two files, with pages of 512 bytes. The log has the paths from 20 on. A line with one number is
    /// the size of the next file, and the others are a place and its bytes. All other bytes are zeros.
    fn files() -> [Vec<u8>; 2] {
        let mut files = [Vec::new(), Vec::new()];
        let mut lines = include_str!("cases/store.hex").lines().peekable();
        for file in &mut files {
            file.resize(lines.next().unwrap().parse().unwrap(), 0);
            while let Some((at, digits)) = lines.peek().and_then(|line| line.split_once(' ')) {
                let at: usize = at.parse().unwrap();
                for i in 0..digits.len() / 2 {
                    file[at + i] = u8::from_str_radix(&digits[2 * i..2 * i + 2], 16).unwrap();
                }
                lines.next();
            }
        }
        files
    }

    /// The numbers of the references, or `None`. The names of the paths end with their numbers, and some are long.
    fn references(name: &str, [file, log]: [&[u8]; 2], numbers: &[usize]) -> Vec<Option<Vec<usize>>> {
        let folder = std::env::temp_dir().join(format!("nixeval-store-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        for (file, content) in [("schema", &b"10"[..]), ("db.sqlite", file), ("db.sqlite-wal", log)] {
            std::fs::write(folder.join(file), content).unwrap();
        }
        let mut database = Database::open(folder.as_os_str().as_encoded_bytes()).unwrap().unwrap();
        let path = |number: usize| {
            let digit = b"0123456789abcdfghijklmnpqrsvwxyz"[number * 7 % 32] as char;
            let more = if number % 9 == 4 { "x".repeat(200) } else { String::new() };
            format!("/nix/store/{}-{number}{more}", digit.to_string().repeat(32))
        };
        let number = |path: Vec<u8>| -> usize {
            let name = String::from_utf8_lossy(&path[44..]).into_owned();
            name.trim_end_matches('x').parse().unwrap()
        };
        let mut ask = |of: usize| database.references(path(of).as_bytes()).unwrap();
        let found = numbers.iter().map(|&of| ask(of).map(|paths| paths.into_iter().map(number).collect())).collect();
        std::fs::remove_dir_all(&folder).unwrap();
        found
    }

    #[test]
    fn references_of_paths() {
        let [file, log] = files();
        let both = [&file[..], &log];
        let some = |numbers: &[usize]| Some(numbers.to_vec());
        let old = [some(&[0]), some(&[0, 3]), some(&[]), some(&[0, 3, 6, 9, 12, 15, 18])];
        assert_eq!(references("old", both, &[0, 4, 13, 18]), old);
        let new = [some(&[]), Some((0..20).collect()), Some((0..25).collect()), None];
        assert_eq!(references("new", both, &[2, 20, 25, 26]), new);
        for log in [&b""[..], &log[..log.len() - 1]] {
            assert_eq!(
                references("without-log", [&file, log], &[2, 4, 20, 25]),
                [some(&[0]), some(&[0, 3]), None, None]
            );
        }
    }
}
