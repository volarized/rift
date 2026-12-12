use std::borrow::Cow;

use percent_encoding::utf8_percent_encode;
use rift_error::RiftError;

use super::{
    SYMBOL_COMPONENT_ESCAPE_SET, SYMBOL_FQDN_BYTES_MAX, SymbolFqdnViolation, decode_component,
    valid_component,
};

const FILE_MODULE: &str = "@file";
const FILE_MODULE_PREFIX: &str = "@file/";
const ESCAPED_FILE_MODULE: &str = "%40file";

/// The module path and declaration path of one symbol.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct SymbolPath {
    components: Vec<String>,
    module_len: usize,
    file: bool,
}

impl SymbolPath {
    /// Builds the path of a logical module itself.
    #[must_use]
    pub fn from_module(module: Vec<String>) -> Self {
        Self::declaration(module, Vec::new())
    }

    /// Builds a declaration path in a logical module.
    #[must_use]
    pub fn declaration(mut module: Vec<String>, declarations: Vec<String>) -> Self {
        let module_len = module.len();
        module.extend(declarations);
        Self {
            components: module,
            module_len,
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

    /// Builds a path in a module supplied by a relative source file.
    #[must_use]
    pub fn file(path: &str, declarations: Vec<String>) -> Self {
        let module = path.split('/').map(str::to_owned).collect();
        Self {
            file: true,
            ..Self::declaration(module, declarations)
        }
    }

    /// Returns the decoded module components, including the filename for a file module.
    #[must_use]
    pub fn module(&self) -> &[String] {
        &self.components[..self.module_len]
    }

    /// Returns the decoded declaration components, empty for the module itself.
    #[must_use]
    pub fn declarations(&self) -> &[String] {
        &self.components[self.module_len..]
    }

    /// Returns the decoded module and declaration components in path order.
    #[must_use]
    pub fn as_components(&self) -> &[String] {
        &self.components
    }

    /// Whether the module names a relative source file.
    #[must_use]
    pub const fn is_file(&self) -> bool {
        self.file
    }

    /// Returns the module as an ECMAScript module specifier.
    #[must_use]
    pub fn specifier(&self) -> String {
        let mut specifier = if self.file {
            String::from("./")
        } else {
            String::new()
        };
        specifier.push_str(&self.module().join("/"));
        specifier
    }

    /// Replaces the declaration path within the same module.
    #[must_use]
    pub fn with_declarations(&self, declarations: Vec<String>) -> Self {
        Self {
            file: self.file,
            ..Self::declaration(self.module().to_vec(), declarations)
        }
    }

    /// Places a member below this declaration in the same module.
    #[must_use]
    pub fn child(mut self, name: String) -> Self {
        self.components.push(name);
        self
    }

    /// Returns the enclosing declaration or logical module.
    #[must_use]
    pub fn parent(&self) -> Option<Self> {
        let mut parent = self.clone();
        if parent.declarations().is_empty() {
            if parent.file || parent.module_len <= 1 {
                return None;
            }
            parent.module_len -= 1;
        }
        parent.components.pop()?;
        Some(parent)
    }

    pub(super) fn parse(path: &str) -> Result<Self, RiftError> {
        if path.len() > SYMBOL_FQDN_BYTES_MAX {
            return Err(SymbolFqdnViolation::Length.into());
        }
        let (module, fragment) = path
            .split_once('#')
            .map_or((path, None), |(module, fragment)| (module, Some(fragment)));
        let file = module.starts_with(FILE_MODULE_PREFIX);
        let module = module.strip_prefix(FILE_MODULE_PREFIX).unwrap_or(module);
        let mut components = module
            .split('/')
            .map(decode_component)
            .collect::<Result<Vec<_>, _>>()?;
        let module_len = components.len();
        if let Some(fragment) = fragment {
            for component in fragment.split('/') {
                components.push(decode_component(component)?);
            }
        }
        let parsed = Self {
            components,
            module_len,
            file,
        };
        if parsed.wire()? != path {
            return Err(SymbolFqdnViolation::Noncanonical.into());
        }
        Ok(parsed)
    }

    /// Parses the module and member paths of a public symbol address.
    /// Empty modules and empty member names remain distinct from an absent fragment.
    pub(super) fn parse_logical(path: &str) -> Result<Self, RiftError> {
        // SymbolAddress bounds the complete URI before splitting this path.
        let (module, members) = path
            .split_once('#')
            .map_or((path, None), |(module, members)| (module, Some(members)));
        let module = if module.is_empty() {
            Vec::new()
        } else {
            module
                .split('/')
                .map(decode_component)
                .collect::<Result<Vec<_>, _>>()?
        };
        let members = members
            .map(|members| {
                members
                    .split('/')
                    .map(decode_component)
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?
            .unwrap_or_default();
        let path_value = Self::declaration(module, members);
        if path_value.logical_wire()? != path {
            return Err(SymbolFqdnViolation::Noncanonical.into());
        }
        Ok(path_value)
    }

    /// Renders a logical path without interpreting a source file as a module name.
    pub(super) fn logical_wire(&self) -> Result<String, RiftError> {
        if self.file
            || self.module().iter().any(|part| !valid_component(part))
            || self
                .declarations()
                .iter()
                .any(|part| part.chars().any(char::is_control))
        {
            return Err(SymbolFqdnViolation::QualifiedPath.into());
        }
        let input_bytes = self
            .components
            .iter()
            .try_fold(0usize, |bytes, part| {
                bytes.checked_add(part.len())?.checked_add(1)
            })
            .filter(|bytes| *bytes <= SYMBOL_FQDN_BYTES_MAX + 1)
            .ok_or(SymbolFqdnViolation::Length)?;
        let mut wire = String::with_capacity(input_bytes);
        for (index, component) in self.module().iter().enumerate() {
            if index != 0 {
                wire.push('/');
            }
            wire.push_str(&encode_symbol_component(component));
        }
        for (index, member) in self.declarations().iter().enumerate() {
            wire.push(if index == 0 { '#' } else { '/' });
            wire.push_str(&encode_symbol_component(member));
        }
        if wire.len() > SYMBOL_FQDN_BYTES_MAX {
            return Err(SymbolFqdnViolation::Length.into());
        }
        Ok(wire)
    }

    pub(super) fn wire(&self) -> Result<String, RiftError> {
        let (first, module_tail) = self
            .module()
            .split_first()
            .ok_or(SymbolFqdnViolation::QualifiedPath)?;
        let prefix = if self.file { FILE_MODULE_PREFIX } else { "" };
        let input_bytes = module_tail
            .iter()
            .chain(self.declarations())
            .try_fold(prefix.len().saturating_add(first.len()), |bytes, part| {
                bytes.checked_add(1)?.checked_add(part.len())
            })
            .filter(|bytes| *bytes <= SYMBOL_FQDN_BYTES_MAX)
            .ok_or(SymbolFqdnViolation::Length)?;
        if self.components.iter().any(|part| !valid_component(part))
            || (self.file && self.module().iter().any(|part| part.contains(['/', '\\'])))
        {
            return Err(SymbolFqdnViolation::QualifiedPath.into());
        }

        let mut wire = String::with_capacity(input_bytes);
        wire.push_str(prefix);
        if !self.file && first == FILE_MODULE {
            wire.push_str(ESCAPED_FILE_MODULE);
        } else {
            wire.push_str(&encode_symbol_component(first));
        }
        for (components, first_delimiter) in [(module_tail, '/'), (self.declarations(), '#')] {
            let mut delimiter = first_delimiter;
            for component in components {
                wire.push(delimiter);
                wire.push_str(&encode_symbol_component(component));
                delimiter = '/';
            }
        }
        if wire.len() > SYMBOL_FQDN_BYTES_MAX {
            return Err(SymbolFqdnViolation::Length.into());
        }
        Ok(wire)
    }
}

fn encode_symbol_component(value: &str) -> Cow<'_, str> {
    utf8_percent_encode(value, SYMBOL_COMPONENT_ESCAPE_SET).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_file_logical_and_escaped_components() {
        for (path, expected) in [
            (
                SymbolPath::from_module(vec!["@scope".into(), "parser".into()]),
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
        assert!(SymbolPath::from_module(Vec::new()).wire().is_err());
        assert!(SymbolPath::parse(&"a".repeat(SYMBOL_FQDN_BYTES_MAX + 1)).is_err());
        assert!(
            SymbolPath::from_module(vec!["é".repeat(SYMBOL_FQDN_BYTES_MAX / 3)])
                .wire()
                .is_err()
        );
    }
}
