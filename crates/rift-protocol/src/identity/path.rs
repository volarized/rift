use rift_error::RiftError;

use super::{
    SYMBOL_ID_BYTES_MAX, SymbolIdentityViolation, decode_component, encode_component,
    valid_component,
};

const FILE_NAMESPACE: &str = "@file";
const FILE_NAMESPACE_PREFIX: &str = "@file/";
const ESCAPED_FILE_NAMESPACE: &str = "%40file";

/// The namespace path and declaration path of one symbol.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct SymbolPath {
    components: Vec<String>,
    namespace_len: usize,
    file: bool,
}

impl SymbolPath {
    /// Builds the path of a logical namespace itself.
    #[must_use]
    pub fn module(namespace: Vec<String>) -> Self {
        Self::declaration(namespace, Vec::new())
    }

    /// Builds a declaration path in a logical namespace.
    #[must_use]
    pub fn declaration(mut namespace: Vec<String>, declarations: Vec<String>) -> Self {
        let namespace_len = namespace.len();
        namespace.extend(declarations);
        Self {
            components: namespace,
            namespace_len,
            file: false,
        }
    }

    /// Builds a symbol path from an ECMAScript module specifier and declaration components.
    #[must_use]
    pub fn module_specifier(specifier: &str, declarations: Vec<String>) -> Self {
        match specifier.strip_prefix("./") {
            Some(path) => Self::file(path, declarations),
            None => Self::declaration(
                specifier.split('/').map(str::to_owned).collect(),
                declarations,
            ),
        }
    }

    /// Builds a path in a namespace supplied by a relative source file.
    #[must_use]
    pub fn file(path: &str, declarations: Vec<String>) -> Self {
        let namespace = path.split('/').map(str::to_owned).collect();
        Self {
            file: true,
            ..Self::declaration(namespace, declarations)
        }
    }

    /// Returns the decoded namespace components, including the filename for a file namespace.
    #[must_use]
    pub fn namespace(&self) -> &[String] {
        &self.components[..self.namespace_len]
    }

    /// Returns the decoded declaration components, empty for the namespace itself.
    #[must_use]
    pub fn declarations(&self) -> &[String] {
        &self.components[self.namespace_len..]
    }

    /// Returns the decoded namespace and declaration components in path order.
    #[must_use]
    pub fn as_components(&self) -> &[String] {
        &self.components
    }

    /// Whether the namespace names a relative source file.
    #[must_use]
    pub const fn is_file(&self) -> bool {
        self.file
    }

    /// Returns the namespace as an ECMAScript module specifier.
    #[must_use]
    pub fn specifier(&self) -> String {
        let mut specifier = if self.file {
            String::from("./")
        } else {
            String::new()
        };
        specifier.push_str(&self.namespace().join("/"));
        specifier
    }

    /// Replaces the declaration path within the same namespace.
    #[must_use]
    pub fn with_declarations(&self, declarations: Vec<String>) -> Self {
        Self {
            file: self.file,
            ..Self::declaration(self.namespace().to_vec(), declarations)
        }
    }

    /// Places a member below this declaration in the same namespace.
    #[must_use]
    pub fn child(mut self, name: String) -> Self {
        self.components.push(name);
        self
    }

    /// Returns the enclosing declaration or logical namespace.
    #[must_use]
    pub fn parent(&self) -> Option<Self> {
        let mut parent = self.clone();
        if parent.declarations().is_empty() {
            if parent.file || parent.namespace_len <= 1 {
                return None;
            }
            parent.namespace_len -= 1;
        }
        parent.components.pop()?;
        Some(parent)
    }

    pub(super) fn parse(path: &str) -> Result<Self, RiftError> {
        if path.len() > SYMBOL_ID_BYTES_MAX {
            return Err(SymbolIdentityViolation::Length.into());
        }
        let (namespace, fragment) = path
            .split_once('#')
            .map_or((path, None), |(namespace, fragment)| {
                (namespace, Some(fragment))
            });
        let file = namespace.starts_with(FILE_NAMESPACE_PREFIX);
        let namespace = namespace
            .strip_prefix(FILE_NAMESPACE_PREFIX)
            .unwrap_or(namespace);
        let mut components = namespace
            .split('/')
            .map(decode_component)
            .collect::<Result<Vec<_>, _>>()?;
        let namespace_len = components.len();
        if let Some(fragment) = fragment {
            for component in fragment.split('/') {
                components.push(decode_component(component)?);
            }
        }
        let parsed = Self {
            components,
            namespace_len,
            file,
        };
        if parsed.wire()? != path {
            return Err(SymbolIdentityViolation::Noncanonical.into());
        }
        Ok(parsed)
    }

    pub(super) fn wire(&self) -> Result<String, RiftError> {
        let (first, namespace_tail) = self
            .namespace()
            .split_first()
            .ok_or(SymbolIdentityViolation::QualifiedPath)?;
        let prefix = if self.file { FILE_NAMESPACE_PREFIX } else { "" };
        let input_bytes = namespace_tail
            .iter()
            .chain(self.declarations())
            .try_fold(prefix.len().saturating_add(first.len()), |bytes, part| {
                bytes.checked_add(1)?.checked_add(part.len())
            })
            .filter(|bytes| *bytes <= SYMBOL_ID_BYTES_MAX)
            .ok_or(SymbolIdentityViolation::Length)?;
        if self.components.iter().any(|part| !valid_component(part))
            || (self.file
                && self
                    .namespace()
                    .iter()
                    .any(|part| part.contains(['/', '\\'])))
        {
            return Err(SymbolIdentityViolation::QualifiedPath.into());
        }

        let mut wire = String::with_capacity(input_bytes);
        wire.push_str(prefix);
        if !self.file && first == FILE_NAMESPACE {
            wire.push_str(ESCAPED_FILE_NAMESPACE);
        } else {
            wire.push_str(&encode_component(first));
        }
        for (components, first_delimiter) in [(namespace_tail, '/'), (self.declarations(), '#')] {
            let mut delimiter = first_delimiter;
            for component in components {
                wire.push(delimiter);
                wire.push_str(&encode_component(component));
                delimiter = '/';
            }
        }
        if wire.len() > SYMBOL_ID_BYTES_MAX {
            return Err(SymbolIdentityViolation::Length.into());
        }
        Ok(wire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_file_logical_and_escaped_components() {
        for (path, expected) in [
            (
                SymbolPath::module(vec!["@scope".into(), "parser".into()]),
                "@scope/parser",
            ),
            (
                SymbolPath::declaration(
                    vec!["@scope".into(), "parser".into(), "sub".into()],
                    vec!["default".into()],
                ),
                "@scope/parser/sub#default",
            ),
            (
                SymbolPath::file("src/main.ts", vec!["Task".into(), "run".into()]),
                "@file/src/main.ts#Task/run",
            ),
            (
                SymbolPath::declaration(vec!["@file".into()], vec!["café/part#1".into()]),
                "%40file#caf%C3%A9%2Fpart%231",
            ),
        ] {
            assert_eq!(path.wire().expect("canonical path"), expected);
            assert_eq!(SymbolPath::parse(expected).expect("canonical path"), path);
        }
    }

    #[test]
    fn refuses_invalid_paths_and_noncanonical_escapes() {
        for invalid in [
            "",
            "#value",
            "app#",
            "app#x#y",
            "app//core#value",
            "app/../core#value",
            "app#./value",
            "app#x/%2E%2E",
            "app#caf%c3%a9",
            "app#%FF",
            "@file/",
            "@file/src%2Fmain.ts#run",
            "@file/src%5Cmain.ts#run",
        ] {
            assert!(SymbolPath::parse(invalid).is_err(), "{invalid}");
        }
        assert!(SymbolPath::module(Vec::new()).wire().is_err());
        assert!(SymbolPath::parse(&"a".repeat(SYMBOL_ID_BYTES_MAX + 1)).is_err());
        assert!(
            SymbolPath::module(vec!["é".repeat(SYMBOL_ID_BYTES_MAX / 3)])
                .wire()
                .is_err()
        );
    }
}
