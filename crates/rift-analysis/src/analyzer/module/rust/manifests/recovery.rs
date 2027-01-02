//! What a Cargo manifest with syntax errors still states.
//!
//! A key that is absent states something: the library has the name of its package, the edition
//! is 2015, a dependency comes from the registry. So a part that cannot be read stays in the
//! table with [`UNREAD`] as its value, and a reader knows nothing in place of something wrong.

use toml::{Table, Value};

use super::statements::{Statement, bare_length, begins_table, leading_keys, statements};
use super::{DEPENDENCY_SECTIONS, conflicts, read_rows};

#[cfg(test)]
mod tests;

/// The value of a key whose own value cannot be read.
///
/// Cargo gives no key of a manifest that Rift reads an integer: names and paths are strings,
/// switches are booleans, lists are arrays, and sections are tables. So every reader refuses this
/// value as it refuses any other of a wrong type. A reader for which such a value and an absent
/// key are the same has to ask for it by name.
pub(super) const UNREAD: Value = Value::Integer(0);

/// The tables that name a crate or its targets, or decide its conditional items.
const DECIDING: [&str; 8] = [
    "package",
    "lib",
    "features",
    "workspace",
    "bin",
    "example",
    "test",
    "bench",
];

/// What `text` states without the parts that cannot be read, and with conflict markers what both
/// sides state.
pub(super) fn read(text: &str) -> Table {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    match conflicts::sides(text) {
        Some((one, other)) => conflicts::united(read_rows(&side(&one)), read_rows(&side(&other))),
        None => side(text),
    }
}

/// What `text` states on its own. When lost text can hold any table, this is a package and a
/// workspace of which nothing is known.
fn side(text: &str) -> Table {
    let readable = toml::from_str(text).ok().or_else(|| stated(text));
    readable.unwrap_or_else(|| {
        let names = ["package", "workspace"];
        Table::from_iter(names.map(|name| (name.to_owned(), UNREAD)))
    })
}

/// `None` when lost text can hold any table.
fn stated(text: &str) -> Option<Table> {
    let mut manifest = Table::new();
    let mut section = Vec::new();
    let mut is_hidden = false;
    for statement in statements(text)? {
        match statement {
            Statement::Header(line) if is_hidden && toml::from_str::<Table>(line).is_err() => {
                return None;
            }
            Statement::Header(line) => is_hidden = open(&mut manifest, &mut section, line),
            Statement::Entry(_) | Statement::Below(_) if is_hidden => return None,
            Statement::Entry(text) => match toml::from_str(text) {
                Ok(entry) => enter(&mut manifest, &section, (text, entry)),
                Err(_) if hides_table(text) => return None,
                Err(_) => lose(&mut manifest, &section, (text, false)),
            },
            Statement::Below(text) if hides_table(text) => return None,
            Statement::Below(text) => lose(&mut manifest, &section, (text, true)),
        }
    }
    Some(manifest)
}

/// Whether a line that cannot be read has the start of a [`DECIDING`] table in it, as when the
/// line break before that table is lost.
fn hides_table(text: &str) -> bool {
    let mut names = text.split('[').skip(1);
    names.any(|name| {
        let name = &name[..bare_length(name)];
        !name.is_empty() && DECIDING.iter().any(|whole| whole.starts_with(name))
    })
}

/// Makes the table that the header `line` names the `section` of the entries below it. Whether
/// the line cannot be read and can be a part of a [`DECIDING`] name that [`mark`] does not reach.
fn open(manifest: &mut Table, section: &mut Vec<String>, line: &str) -> bool {
    let header = toml::from_str::<Table>(line);
    // Any other line can be a part of an entry of the table above it, but brackets alone are not.
    let is_begun = line.trim().chars().all(|letter| letter == '[');
    if !(is_begun || begins_table(line.trim())) || (header.is_err() && line.contains('=')) {
        mark(manifest, section);
    }
    if let Ok(header) = header {
        *section = only_path(&header);
        begin(manifest, section, line.trim_start().starts_with("[["));
        return false;
    }
    let line = line.trim_start_matches(['[', ' ', '\t']);
    *section = leading_keys(line).0;
    mark(manifest, section);
    let name = section.first().map_or("", String::as_str);
    let mut deciding = DECIDING.iter();
    hides_table(line) || deciding.any(|whole| whole.contains(name) && *whole != name)
}

/// The path of the one table in `header`.
fn only_path(mut header: &Table) -> Vec<String> {
    let mut path = Vec::new();
    while let Some((key, value)) = header.iter().next() {
        path.push(key.clone());
        let row = match value {
            Value::Array(rows) => rows.last(),
            value => Some(value),
        };
        let Some(Value::Table(child)) = row else {
            break;
        };
        header = child;
    }
    path
}

/// Adds the `entry` that `text` states to the table at `section`.
fn enter(manifest: &mut Table, section: &[String], (text, entry): (&str, Table)) {
    let mut path = section.to_vec();
    let mut value = Value::Table(entry);
    for _ in leading_keys(text).0 {
        let Value::Table(row) = value else {
            return;
        };
        let Some((key, held)) = row.into_iter().next() else {
            return;
        };
        path.push(key);
        value = held;
    }
    let clashes = parent(manifest, &path).is_some_and(|(table, key)| {
        if let Some(held) = table.get(key) {
            *held != value
        } else {
            table.insert(key.clone(), value);
            false
        }
    });
    if clashes {
        mark(manifest, &path);
    }
}

/// Marks what `text` in the table at `section`, which cannot be read, may state: the value of its
/// key, and the whole table where it may have another key or the start of one.
fn lose(manifest: &mut Table, section: &[String], (text, is_in_value): (&str, bool)) {
    let (keys, rest) = leading_keys(text);
    let has_value = !keys.is_empty() && rest.starts_with('=');
    // A dependency is a table of its own, and one that is lost has no wrong owner.
    let is_dependency = !keys.is_empty() && section.iter().any(|key| lists_dependencies(key));
    if has_value || is_dependency {
        mark(manifest, &[section, &keys].concat());
    }
    let has_more = text.matches('=').count() > usize::from(has_value);
    if !is_dependency && (has_more || !(has_value || is_in_value)) {
        mark(manifest, section);
    }
}

/// Adds the table at `path`, as one more row of an array when `is_row` holds.
fn begin(manifest: &mut Table, path: &[String], is_row: bool) {
    let clashes = parent(manifest, path).is_some_and(|(table, key)| {
        let empty = Value::Table(Table::new());
        match table.get_mut(key) {
            Some(Value::Array(rows)) if is_row => rows.push(empty),
            Some(Value::Table(_)) if !is_row => {}
            Some(_) => return true,
            None => {
                let rows = is_row.then(|| Value::Array(vec![empty.clone()]));
                table.insert(key.clone(), rows.unwrap_or(empty));
            }
        }
        false
    });
    if clashes {
        mark(manifest, path);
    }
}

fn lists_dependencies(key: &str) -> bool {
    DEPENDENCY_SECTIONS.contains(&key)
}

/// Makes the value at `path` unread, or the whole dependency it belongs to: which package that
/// is follows from all its keys together.
fn mark(manifest: &mut Table, path: &[String]) {
    let list = path.iter().position(|key| lists_dependencies(key));
    let end = list.map_or(path.len(), |at| path.len().min(at + 2));
    if let Some((table, key)) = parent(manifest, &path[..end]) {
        table.insert(key.clone(), UNREAD);
    }
}

/// The table that holds the last key of `path`, with that key. `None` where a key before it has
/// a value that holds no table; that value is unread from then on.
fn parent<'path, 'table>(
    mut table: &'table mut Table,
    path: &'path [String],
) -> Option<(&'table mut Table, &'path String)> {
    let (last, parents) = path.split_last()?;
    for key in parents {
        let held = table
            .entry(key.clone())
            .or_insert_with(|| Value::Table(Table::new()));
        if !matches!(held, Value::Table(_) | Value::Array(_)) {
            *held = UNREAD;
            return None;
        }
        let row = match held {
            Value::Array(rows) => rows.last_mut(),
            held => Some(held),
        };
        let Some(Value::Table(child)) = row else {
            return None;
        };
        table = child;
    }
    Some((table, last))
}
