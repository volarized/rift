//! What both sides of an unfinished merge state in a Cargo manifest.

use toml::{Table, Value};

use super::DEPENDENCY_SECTIONS;
use super::recovery::UNREAD;

/// The two texts that `text` holds between the conflict markers of Git, each with all that is
/// outside them. `None` without such a marker.
pub(super) fn sides(text: &str) -> Option<(String, String)> {
    let mut place = Place::Outside;
    let mut is_marked = false;
    let (mut one, mut other) = (String::new(), String::new());
    for line in text.split_inclusive('\n') {
        if let Some(next) = place.after(line) {
            place = next;
            is_marked = true;
            continue;
        }
        if matches!(place, Place::Outside | Place::One) {
            one.push_str(line);
        }
        if matches!(place, Place::Outside | Place::Other) {
            other.push_str(line);
        }
    }
    is_marked.then_some((one, other))
}

/// Where a line is in a text with conflict markers.
#[derive(Clone, Copy)]
enum Place {
    Outside,
    One,
    /// Between the sides, in the text that both began from.
    Base,
    Other,
}

impl Place {
    /// Where the lines below `line` are when it is the marker that ends this place.
    fn after(self, line: &str) -> Option<Self> {
        let line = line.trim_end();
        let mark = line.chars().next()?;
        let name = line.strip_prefix(mark.to_string().repeat(7).as_str())?;
        if !name.is_empty() && !name.starts_with(' ') {
            return None;
        }
        match (self, mark) {
            (Self::Outside, '<') => Some(Self::One),
            (Self::One, '|') => Some(Self::Base),
            (Self::One | Self::Base, '=') => Some(Self::Other),
            (Self::Other, '>') => Some(Self::Outside),
            _ => None,
        }
    }
}

/// How many tables are below one another between a manifest and a list of dependencies in it, as
/// in `target.'cfg(unix)'.dependencies`. Tables below that are compared as a whole.
const TABLES_MAX: usize = 3;

/// What `one` and `other` both state. A key that has two values, or is on one side alone, is
/// unread: an absent key states something too. A dependency on one side alone stays, as it names
/// its package there and the other side has no other package for that name.
pub(super) fn united(one: Table, other: Table) -> Table {
    united_tables(one, other, TABLES_MAX, false)
}

fn united_tables(one: Table, mut other: Table, tables_max: usize, are_dependencies: bool) -> Table {
    let mut both = Table::new();
    for (key, held) in one {
        let is_list = DEPENDENCY_SECTIONS.contains(&key.as_str());
        let value = match (held, other.remove(&key)) {
            (held, Some(value)) if held == value => held,
            (Value::Table(held), Some(Value::Table(value)))
                if tables_max > 0 && !are_dependencies =>
            {
                Value::Table(united_tables(held, value, tables_max - 1, is_list))
            }
            (held, None) if is_list || are_dependencies => held,
            _ => UNREAD,
        };
        both.insert(key, value);
    }
    for (key, value) in other {
        let is_list = DEPENDENCY_SECTIONS.contains(&key.as_str());
        let stays = is_list || are_dependencies;
        both.insert(key, if stays { value } else { UNREAD });
    }
    both
}

#[cfg(test)]
mod tests {
    use super::sides;

    #[test]
    fn each_side_has_the_text_outside_the_markers() {
        for (text, expected) in [
            (
                "a\n<<<<<<< x\nb\n=======\nc\n>>>>>>> y\nd\n",
                Some(("a\nb\nd\n", "a\nc\nd\n")),
            ),
            (
                "<<<<<<<\r\nb\r\n||||||| base\r\na\r\n=======\r\n>>>>>>> y\r\n",
                Some(("b\r\n", "")),
            ),
            ("a\n<<<<<<< x\nb\n", Some(("a\nb\n", "a\n"))),
            ("<<<<<<<< x\n=======\n<<<<<< y\n#<<<<<<<\n", None),
        ] {
            let expected = expected.map(|(one, other)| (one.to_owned(), other.to_owned()));
            assert_eq!(sides(text), expected, "{text}");
        }
    }
}
