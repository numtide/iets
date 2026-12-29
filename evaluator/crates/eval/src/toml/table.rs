//! Tables while a document is read, and the rules for what can be added to them.

#[cfg(not(target_os = "macos"))]
use super::cxx_map::order_of_names;
use super::problem::{Problem, Source};
use crate::sym::Syms;
use crate::word::*;
#[cfg(target_os = "macos")]
use native::cxx::order_of_names;
use std::collections::BTreeMap;

/// The items have numbers in the order in which they came.
pub struct Table(BTreeMap<Sym, (u32, Item)>);

impl Table {
    pub fn new() -> Table {
        Table(BTreeMap::new())
    }

    fn get(&self, key: Sym) -> Option<&Item> {
        self.0.get(&key).map(|(_, item)| item)
    }

    fn get_or_add(&mut self, key: Sym, item: impl FnOnce() -> Item) -> &mut Item {
        let number = self.0.len() as u32;
        &mut self.0.entry(key).or_insert_with(|| (number, item())).1
    }

    /// The items in the order in which Nix takes them.
    pub fn into_items(self, syms: &Syms) -> Vec<(Sym, Item)> {
        let mut names: Vec<&[u8]> = vec![b""; self.0.len()];
        for (&name, &(number, _)) in &self.0 {
            names[number as usize] = syms.text(name);
        }
        let mut places = vec![0; names.len()];
        for (place, number) in order_of_names(&names).into_iter().enumerate() {
            places[number as usize] = place;
        }
        let mut items: Vec<_> = self.0.into_iter().collect();
        items.sort_unstable_by_key(|(_, (number, _))| places[*number as usize]);
        items.into_iter().map(|(name, (_, item))| (name, item)).collect()
    }
}

pub type Parsed<T> = Result<T, Box<Problem>>;

/// A part of the source: start and end.
pub type Region = (u32, u32);

#[derive(Clone, Copy, PartialEq)]
pub enum TableKind {
    /// It has its own line `[name]`.
    Explicit,
    /// Only a table inside of it has a line.
    Implicit,
    /// From a key with dots.
    Dotted,
    Inline,
}

pub enum Content {
    Value(Word),
    /// A string that no value can have.
    WithNul(Vec<u8>),
    Time(String),
    Array(Vec<Item>),
    /// From lines `[[name]]`.
    TableArray(Vec<Item>),
    Table(TableKind, Table),
}

pub struct Item {
    pub content: Content,
    pub region: Region,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Addition {
    Table,
    TableItem,
    Key,
}

const NO_INSERT: &str = "toml::insert_value: failed to insert a value, value already exists";
const TABLE_EXISTS: &str = "toml::insert_value: failed to insert a table, table already defined";

struct Adding<'t> {
    source: Source<'t>,
    what: Addition,
    region: Region,
}

/// Adds an item at the path `keys`, whose place is `region`. Gives the item, or for `TableItem` the new table.
pub fn insert<'a>(
    source: Source,
    what: Addition,
    table: &'a mut Table,
    keys: &[Sym],
    region: Region,
    item: Item,
) -> Parsed<&'a mut Item> {
    let adding = Adding { source, what, region };
    let (&last, path) = keys.split_last().expect("a key");
    let mut table = table;
    for &key in path {
        table = adding.enter(table, key)?;
    }
    match what {
        Addition::Key => adding.add_value(table, last, item),
        Addition::Table => adding.add_table(table, last, item),
        Addition::TableItem => adding.add_table_item(table, last, item),
    }
}

impl Adding<'_> {
    fn problem(&self, title: &str, text: &str, other: &Item, other_text: &str) -> Box<Problem> {
        let place = |region: Region| self.source.place(region.0 as usize, region.1 as usize);
        Box::new(Problem::new(title, place(self.region), text).and(place(other.region), other_text))
    }

    fn enter<'a>(&self, table: &'a mut Table, key: Sym) -> Parsed<&'a mut Table> {
        let is_key = self.what == Addition::Key;
        let item = table.get_or_add(key, || {
            let kind = if is_key { TableKind::Dotted } else { TableKind::Implicit };
            Item { content: Content::Table(kind, Table::new()), region: self.region }
        });
        let problem = match &item.content {
            Content::Table(TableKind::Inline, _) => self.problem(
                "toml::insert_value: failed to insert a value: inline table is immutable",
                "inserting this",
                item,
                "to this table",
            ),
            Content::Table(kind, _) if is_key && *kind != TableKind::Dotted => self.problem(
                "toml::insert_value: reopening a table using dotted keys",
                "dotted key cannot reopen a table",
                item,
                "this table is already closed",
            ),
            Content::TableArray(_) if is_key => self.problem(
                "toml::insert_value:dotted key cannot reopen an array-of-tables",
                "inserting this",
                item,
                "to this array-of-tables.",
            ),
            Content::Array(items) if has_only_tables(items) => self.problem(
                "toml::insert_value:inline array of tables are immutable",
                "inserting this",
                item,
                "inline array of tables",
            ),
            Content::Table(..) | Content::TableArray(_) => {
                return Ok(match &mut item.content {
                    Content::Table(_, table) => table,
                    Content::TableArray(items) => table_of(items.last_mut().expect("a table")),
                    _ => unreachable!(),
                });
            }
            _ => self.problem(NO_INSERT, "while inserting this", item, "non-table value already exists"),
        };
        Err(problem)
    }

    fn add_value<'a>(&self, table: &'a mut Table, key: Sym, item: Item) -> Parsed<&'a mut Item> {
        if let Some(old) = table.get(key) {
            return Err(self.problem(NO_INSERT, "inserting this", old, "but value already exists"));
        }
        Ok(table.get_or_add(key, || item))
    }

    fn add_table<'a>(&self, table: &'a mut Table, key: Sym, item: Item) -> Parsed<&'a mut Item> {
        let found = table.get_or_add(key, || Item {
            content: Content::Table(TableKind::Implicit, Table::new()),
            region: self.region,
        });
        match &mut found.content {
            Content::Table(kind @ TableKind::Implicit, _) => *kind = TableKind::Explicit,
            _ => return Err(self.problem(TABLE_EXISTS, "inserting this", found, "this table is explicitly defined")),
        }
        found.region = item.region;
        Ok(found)
    }

    fn add_table_item<'a>(&self, table: &'a mut Table, key: Sym, item: Item) -> Parsed<&'a mut Item> {
        let found = table.get_or_add(key, || Item { content: Content::TableArray(Vec::new()), region: self.region });
        let problem = match &found.content {
            Content::TableArray(_) => None,
            Content::Array(items) if has_only_tables(items) => Some(self.problem(
                "toml::insert_value: failed to insert a table, inline array of tables is immutable",
                "while inserting this",
                found,
                "this is inline array-of-tables",
            )),
            _ => Some(self.problem(
                "toml::insert_value: failed to insert an array of tables, value already exists",
                "while inserting this",
                found,
                "non-table value already exists",
            )),
        };
        match (problem, &mut found.content) {
            (None, Content::TableArray(items)) => {
                items.push(item);
                Ok(items.last_mut().expect("just added"))
            }
            (problem, _) => Err(problem.expect("no array of tables")),
        }
    }
}

fn has_only_tables(items: &[Item]) -> bool {
    !items.is_empty() && items.iter().all(|item| matches!(item.content, Content::Table(..)))
}

pub fn table_of(item: &mut Item) -> &mut Table {
    match &mut item.content {
        Content::Table(_, table) => table,
        _ => unreachable!("no table"),
    }
}
