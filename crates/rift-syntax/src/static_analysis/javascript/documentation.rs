//! Types written in JavaScript documentation comments.
//!
//! Type names in `@param`, `@type`, `@returns` and `@typedef` bodies are reference
//! sites in the type namespace. Simple documented parameter, value and return types
//! also supply receiver inference; a top-level imported typedef binds its alias.

use crate::EcmaScriptNodeKind;
use crate::EcmaScriptToken;
use crate::EcmaScriptWellKnownName;
use crate::{EcmaScriptDocTag, EcmaScriptKeyword};
use rift_error::RiftError;
use tree_sitter::Node;

use super::super::{StaticBindingKind, StaticDeclaredReturn, StaticFactsParts, StaticReference};
use super::{Kinds, byte_range};
use crate::ByteRange;
use crate::extract::Visited;

/// The documentation comment last seen, waiting for the function written after it.
#[derive(Default)]
pub(in crate::static_analysis) struct Documentation {
    pending: Option<ByteRange>,
    parser: Option<tree_sitter::Parser>,
}

/// One tag that types a value: the tag's kind, the named type and the written name.
struct Tag<'text> {
    kind: EcmaScriptDocTag,
    written: Option<ByteRange>,
    name: Option<&'text str>,
    name_after: u64,
}

impl Kinds {
    /// Records a documentation comment: its type imports now, its parameter and result
    /// types when the function written after it is visited.
    pub(in crate::static_analysis) fn record_comment(
        &self,
        visited: Visited<'_, '_>,
        source: &str,
        documentation: &mut Documentation,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let comment = visited.syntax_element();
        if self.type_shapes.is_some() || comment.kind() != EcmaScriptNodeKind::Comment.as_str() {
            return Ok(());
        }
        let range = byte_range(comment)?;
        let Some(text) = range_text(source, range)
            .filter(|text| text.starts_with(EcmaScriptToken::JsDocOpen.as_str()))
        else {
            return Ok(());
        };
        documentation.pending = Some(range);
        let program = visited
            .parent()
            .map(Visited::syntax_element)
            .filter(|parent| parent.kind_id() == self.scopes[0]);
        let template_scope = tags(text, range.start)
            .any(|tag| tag.kind == EcmaScriptDocTag::Template)
            .then(|| template_scope(comment, text, range))
            .transpose()?;
        for tag in tags(text, range.start) {
            let scope = match tag.kind {
                EcmaScriptDocTag::Template => template_scope,
                EcmaScriptDocTag::Typedef | EcmaScriptDocTag::Callback => {
                    program.map(byte_range).transpose()?
                }
                _ => None,
            };
            if let Some(scope) = scope {
                for name in tag
                    .name
                    .into_iter()
                    .flat_map(|names| names.split(','))
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                {
                    if let Some(name) = name_range(source, range, name, tag.name_after) {
                        facts.bindings.push(super::super::StaticBinding {
                            name,
                            scope,
                            available_from: scope.start,
                            kind: if tag.kind == EcmaScriptDocTag::Typedef {
                                tag.written
                                    .and_then(|written| type_import(source, written))
                                    .map_or(
                                        StaticBindingKind::JavaScriptTypeDeclaration,
                                        |(module, export)| {
                                            StaticBindingKind::JavaScriptTypeImport {
                                                module,
                                                export,
                                            }
                                        },
                                    )
                            } else {
                                StaticBindingKind::JavaScriptTypeDeclaration
                            },
                        });
                    }
                }
            }
        }
        if documentation.parser.is_none() {
            documentation.parser = Some(crate::ecmascript::documented_type_parser()?);
        }
        for tag in tags(text, range.start) {
            if let Some(written) = tag.written {
                record_type_references(
                    source,
                    written,
                    documentation.parser.as_mut().expect("documentation parser"),
                    facts,
                )?;
            }
        }
        Ok(())
    }

    /// Types the parameters and the result of a function, or the value a `@type` tag
    /// names, from the documentation comment written right before it. Only spaces, names,
    /// line comments, `.`, `=` and `:` may stand between the comment and what it types, as
    /// in `exports.name = function`, `key: function` or `let name =`.
    pub(in crate::static_analysis) fn record_documented_function(
        &self,
        element: Node<'_>,
        source: &str,
        documentation: &mut Documentation,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        if self.type_shapes.is_some() {
            return Ok(());
        }
        let function = element.kind_id() == self.arrow
            || element.kind_id() == self.function_scopes[6]
            || self.function.contains(&element.kind_id())
            || self.named_expression[..2].contains(&element.kind_id());
        let typed = if function {
            None
        } else {
            self.documented_value(element)
        };
        if !function && typed.is_none() {
            return Ok(());
        }
        let Some(comment) = documentation.pending else {
            return Ok(());
        };
        let element_range = byte_range(element)?;
        let Some(text) = range_text(source, comment)
            .filter(|_| adjacent(source, comment.end, element_range.start))
        else {
            documentation.pending = None;
            return Ok(());
        };
        let tags = tags(text, comment.start).collect::<Vec<_>>();
        if let Some(name) = typed {
            // A value takes the comment only when it carries a `@type` tag; a function
            // written as the value keeps the comment otherwise.
            let mut written = tags.iter().filter(|tag| tag.kind == EcmaScriptDocTag::Type);
            let Some(tag) = written.next() else {
                return Ok(());
            };
            documentation.pending = None;
            if written.next().is_none()
                && let Some(written) = tag.written
            {
                record_written(source, byte_range(name)?, written, facts);
            }
            return Ok(());
        }
        documentation.pending = None;
        let parameters = self.documented_parameters(element, source);
        for (name, range) in &parameters {
            let names = |tag: &&Tag<'_>| {
                matches!(
                    tag.kind,
                    EcmaScriptDocTag::Param | EcmaScriptDocTag::Arg | EcmaScriptDocTag::Argument
                ) && tag.name == Some(*name)
            };
            // A `@type` tag of a function types each of its parameters.
            let parameter_types = tags
                .iter()
                .filter(|tag| tag.kind == EcmaScriptDocTag::Type || names(tag))
                .filter_map(|tag| tag.written)
                .collect::<Vec<_>>();
            let mut written = tags.iter().filter(names);
            if !parameter_types.is_empty() {
                facts.written_lists.push((
                    *range,
                    crate::StaticListKind::DocumentedType,
                    parameter_types,
                ));
            }
            if let (Some(tag), None) = (written.next(), written.next())
                && let Some(written) = tag.written
            {
                record_written(source, *range, written, facts);
            }
        }
        let mut returns = tags.iter().filter(|tag| {
            matches!(
                tag.kind,
                EcmaScriptDocTag::Returns | EcmaScriptDocTag::Return
            )
        });
        if let (Some(tag), None) = (returns.next(), returns.next())
            && let Some(written) = tag.written
            && let Some(owner) = self.function_owner(element)?
        {
            if let Some(named) = named_type(source, written) {
                facts.return_types.push((element_range, named));
                facts.declared_returns.push(StaticDeclaredReturn {
                    owner,
                    function: element_range,
                    member: None,
                    annotation: named,
                });
            } else if let Some(element) = element_type(source, written) {
                facts.element_returns.push((owner, element));
            }
        }
        Ok(())
    }

    /// The name a `@type` tag types: a variable, or the field `this.name` assigns.
    fn documented_value<'tree>(&self, element: Node<'tree>) -> Option<Node<'tree>> {
        if element.kind_id() == self.variable {
            return element
                .child_by_field_id(self.name)
                .filter(|name| name.kind_id() == self.identifier);
        }
        if element.kind_id() != self.assignment[0] {
            return None;
        }
        let left = element
            .child_by_field_id(self.left)
            .filter(|left| left.kind_id() == self.member)?;
        left.child_by_field_id(self.object)
            .filter(|object| object.kind_id() == self.receivers[0])?;
        left.child_by_field_id(self.property)
            .filter(|property| property.kind_id() == self.property_identifier)
    }

    /// The simple parameters of a function: a name, or a name with a default value.
    fn documented_parameters<'text>(
        &self,
        element: Node<'_>,
        source: &'text str,
    ) -> Vec<(&'text str, ByteRange)> {
        let mut names = Vec::new();
        if let Some(single) = element
            .child_by_field_id(self.parameter)
            .filter(|parameter| parameter.kind_id() == self.identifier)
        {
            names.extend(super::text(single, source).zip(byte_range(single).ok()));
            return names;
        }
        let mut cursor = element.walk();
        let Some(list) = element
            .named_children(&mut cursor)
            .find(|child| child.kind_id() == self.parameters)
        else {
            return names;
        };
        let mut cursor = list.walk();
        for parameter in list.named_children(&mut cursor) {
            let name = if parameter.kind_id() == self.identifier {
                Some(parameter)
            } else if self.default_patterns.contains(&parameter.kind_id()) {
                parameter
                    .child_by_field_id(self.left)
                    .filter(|name| name.kind_id() == self.identifier)
            } else {
                None
            };
            if let Some(name) = name {
                names.extend(super::text(name, source).zip(byte_range(name).ok()));
            }
        }
        names
    }
}

/// A type alias owns its templates; other templates include the following declaration when present.
fn template_scope(comment: Node<'_>, text: &str, range: ByteRange) -> Result<ByteRange, RiftError> {
    if tags(text, range.start).any(|tag| {
        matches!(
            tag.kind,
            EcmaScriptDocTag::Typedef | EcmaScriptDocTag::Callback
        )
    }) {
        return Ok(range);
    }
    Ok(comment
        .next_named_sibling()
        .filter(|next| {
            matches!(
                EcmaScriptNodeKind::parse(next.kind()),
                Some(
                    EcmaScriptNodeKind::FunctionDeclaration
                        | EcmaScriptNodeKind::GeneratorFunctionDeclaration
                        | EcmaScriptNodeKind::ClassDeclaration
                        | EcmaScriptNodeKind::MethodDefinition
                        | EcmaScriptNodeKind::LexicalDeclaration
                        | EcmaScriptNodeKind::VariableDeclaration
                        | EcmaScriptNodeKind::ExportStatement
                        | EcmaScriptNodeKind::ExpressionStatement
                )
            )
        })
        .map(|next| {
            byte_range(next).map(|next| ByteRange {
                start: range.start,
                end: next.end,
            })
        })
        .transpose()?
        .unwrap_or(range))
}

/// Reads type names with the TypeScript grammar, retaining the comment's byte ranges.
/// Import qualifiers receive a binding visible only at that written qualifier, so
/// another name in the same expression still uses the file's own bindings.
fn record_type_references(
    source: &str,
    written: ByteRange,
    parser: &mut tree_sitter::Parser,
    facts: &mut StaticFactsParts,
) -> Result<(), RiftError> {
    const PREFIX: &str = "type _ = ";
    let Some(text) = range_text(source, written) else {
        return Ok(());
    };
    let comparison = format!("{PREFIX}{text};");
    let Some((tree, imports)) = crate::ecmascript::parse_documented_type(parser, &comparison)
    else {
        return Ok(());
    };
    facts.javascript_documented_types.push(written);
    let original_range = |range: ByteRange| -> Option<ByteRange> {
        let start = range.start.checked_sub(u64::try_from(PREFIX.len()).ok()?)?;
        let end = range.end.checked_sub(u64::try_from(PREFIX.len()).ok()?)?;
        (end <= written.end - written.start).then_some(ByteRange {
            start: written.start.checked_add(start)?,
            end: written.start.checked_add(end)?,
        })
    };
    for (module, export) in imports {
        if let Some((module, export)) = original_range(module).zip(original_range(export)) {
            facts.bindings.push(super::super::StaticBinding {
                name: export,
                scope: export,
                available_from: export.start,
                kind: StaticBindingKind::JavaScriptTypeImport { module, export },
            });
        }
    }
    let kinds = super::edge_typescript_kinds(crate::TypeScriptDialect::TypeScript);
    let mut pending = vec![tree.root_node()];
    let mut cursor = tree.walk();
    while let Some(element) = pending.pop() {
        let id = element.kind_id();
        if (kinds.type_identifier == Some(id) || kinds.nested_type == Some(id))
            && let Some(target) = original_range(byte_range(element)?)
        {
            let declared = element.parent().is_some_and(|parent| {
                parent.child_by_field_id(kinds.name) == Some(element)
                    && (kinds.type_parameter == Some(parent.kind_id())
                        || kinds.infer == Some(parent.kind_id()))
            });
            if !declared {
                facts.references.push(StaticReference {
                    target,
                    role: rift_core::ReferenceRole::Type,
                });
            }
            // A qualified type is one site, as in TypeScript annotations.
            continue;
        }
        crate::extract::push_named_children(&mut pending, &mut cursor, element, |child| child);
    }
    Ok(())
}

/// The characters that end a line, and a line comment with it.
const LINE_ENDS: [char; 4] = ['\n', '\r', '\u{2028}', '\u{2029}'];

/// Whether a documentation comment still describes the function after `character`.
pub(crate) fn keeps_documentation(character: char) -> bool {
    character.is_whitespace()
        || character.is_alphanumeric()
        || matches!(character, '_' | '$' | '.' | '=' | ':')
}

/// Whether only spaces, names, line comments, `.`, `=` and `:` stand between `from` and
/// `to`.
fn adjacent(source: &str, from: u64, to: u64) -> bool {
    let gap = usize::try_from(from)
        .ok()
        .zip(usize::try_from(to).ok())
        .and_then(|(start, end)| source.get(start..end));
    gap.is_some_and(|gap| {
        gap.split(LINE_ENDS).all(|line| {
            let code = line.find("//").map_or(line, |comment| &line[..comment]);
            code.chars().all(keeps_documentation) && !code.contains(EcmaScriptToken::Arrow.as_str())
        })
    })
}

/// Records the type a tag writes for `name`: a named type, or an array's element type.
fn record_written(source: &str, name: ByteRange, written: ByteRange, facts: &mut StaticFactsParts) {
    if let Some(named) = named_type(source, written) {
        facts.declared_types.push((name, named));
    } else if let Some(element) = element_type(source, written) {
        facts.element_types.push((name, element));
    }
}

/// The named element type an array type writes: `T[]`, `Array<T>`, `Array.<T>` or
/// `ReadonlyArray<T>`, optionally in parentheses and with `null` or `undefined` members.
fn element_type(source: &str, written: ByteRange) -> Option<ByteRange> {
    let text = range_text(source, written)?;
    let mut found = None;
    let mut offset = 0_usize;
    for member in text.split('|') {
        let trimmed = member.trim_matches(|character: char| {
            character.is_whitespace() || "()?!=".contains(character)
        });
        let at = offset + member.find(trimmed)?;
        offset += member.len() + 1;
        if EcmaScriptKeyword::Null.matches(trimmed)
            || EcmaScriptWellKnownName::Undefined.matches(trimmed)
        {
            continue;
        }
        let (inner, inner_at) = if let Some(inner) =
            trimmed.strip_suffix(EcmaScriptToken::ArraySuffix.as_str())
        {
            (inner.trim(), at)
        } else {
            let open = trimmed.find('<')?;
            let head = trimmed[..open].trim_end_matches('.');
            if !matches!(
                EcmaScriptWellKnownName::parse(head),
                Some(EcmaScriptWellKnownName::ArrayType | EcmaScriptWellKnownName::ReadonlyArray)
            ) {
                return None;
            }
            let inner = trimmed[open + 1..].strip_suffix('>')?;
            (inner.trim(), at + open + 1)
        };
        if found.is_some() {
            return None;
        }
        let start = written
            .start
            .checked_add(u64::try_from(inner_at + trimmed[inner_at - at..].find(inner)?).ok()?)?;
        found = Some(ByteRange {
            start,
            end: start.checked_add(u64::try_from(inner.len()).ok()?)?,
        });
    }
    let found = found?;
    named_type(source, found).filter(|named| *named == found)
}

fn range_text(source: &str, range: ByteRange) -> Option<&str> {
    source.get(usize::try_from(range.start).ok()?..usize::try_from(range.end).ok()?)
}

/// The range of `name` written after `after` inside the comment.
fn name_range(source: &str, comment: ByteRange, name: &str, after: u64) -> Option<ByteRange> {
    let from = usize::try_from(after.max(comment.start)).ok()?;
    let end = usize::try_from(comment.end).ok()?;
    let offset = source.get(from..end)?.find(name)?;
    let start = u64::try_from(from + offset).ok()?;
    Some(ByteRange {
        start,
        end: start.checked_add(u64::try_from(name.len()).ok()?)?,
    })
}

/// The tags of a comment with a type: `@tag {written} name`. `written` is the range inside
/// the braces; `name` is the next word, without the brackets of an optional parameter and
/// its default value.
fn tags(text: &str, start: u64) -> impl Iterator<Item = Tag<'_>> {
    text.match_indices('@').filter_map(move |(at, _)| {
        let rest = &text[at + 1..];
        let tag_length = rest
            .find(|character: char| !character.is_ascii_alphabetic())
            .unwrap_or(rest.len());
        let tag = EcmaScriptDocTag::parse(&rest[..tag_length])?;
        let after_tag = &rest[tag_length..];
        let open = after_tag.len() - after_tag.trim_start().len();
        if !after_tag[open..].starts_with('{') {
            if !matches!(tag, EcmaScriptDocTag::Template | EcmaScriptDocTag::Callback) {
                return None;
            }
            let after = after_tag.trim_start();
            let name = if let Some(optional) = after.strip_prefix('[') {
                optional[..optional.find(']')?].split('=').next()?.trim()
            } else {
                &after[..declaration_names_length(after)]
            };
            return Some(Tag {
                kind: tag,
                written: None,
                name_after: start.checked_add(u64::try_from(at + 1 + tag_length).ok()?)?,
                name: Some(name).filter(|name| !name.is_empty()),
            });
        }
        let body_start = at + 1 + tag_length + open + 1;
        let mut depth = 1_u32;
        let mut close = None;
        for (offset, character) in text[body_start..].char_indices() {
            match character {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        close = Some(body_start + offset);
                        break;
                    }
                }
                _ => {}
            }
        }
        let close = close?;
        let written = Some(ByteRange {
            start: start.checked_add(u64::try_from(body_start).ok()?)?,
            end: start.checked_add(u64::try_from(close).ok()?)?,
        });
        let after = text[close + 1..].trim_start();
        let name = if let Some(optional) = after.strip_prefix('[') {
            let inner = &optional[..optional.find(']')?];
            inner.split('=').next().map(str::trim)
        } else {
            let length = after
                .find(|character: char| !(character.is_alphanumeric() || "_$.".contains(character)))
                .unwrap_or(after.len());
            Some(&after[..length])
        }
        .filter(|name| !name.is_empty() && !name.contains('.'));
        Some(Tag {
            kind: tag,
            written,
            name,
            name_after: start.checked_add(u64::try_from(close + 1).ok()?)?,
        })
    })
}

/// The comma-separated names of a template declaration, allowing spaces after commas.
fn declaration_names_length(text: &str) -> usize {
    let mut end = 0;
    loop {
        let rest = &text[end..];
        let leading = rest.len() - rest.trim_start().len();
        let name = &rest[leading..];
        let length = name
            .find(|c: char| !(c.is_alphanumeric() || "_$".contains(c)))
            .unwrap_or(name.len());
        if length == 0 {
            return end;
        }
        end += leading + length;
        let rest = &text[end..];
        let leading = rest.len() - rest.trim_start().len();
        if !rest[leading..].starts_with(',') {
            return end;
        }
        end += leading + 1;
    }
}

/// The single named type a written type states: one name, possibly in parentheses, with
/// `?`, `!` or `=` marks and union members `null` and `undefined`.
fn named_type(source: &str, written: ByteRange) -> Option<ByteRange> {
    // The exported name has a type import binding at its place in the comment.
    if let Some((_, export)) = type_import(source, written) {
        return Some(export);
    }
    let text = range_text(source, written)?;
    let mut named = None;
    let mut offset = 0_usize;
    for member in text.split('|') {
        let trimmed = member.trim_matches(|character: char| {
            character.is_whitespace() || "()?!=".contains(character)
        });
        let at = offset + member.find(trimmed)?;
        offset += member.len() + 1;
        if EcmaScriptKeyword::Null.matches(trimmed)
            || EcmaScriptWellKnownName::Undefined.matches(trimmed)
        {
            continue;
        }
        let identifier = trimmed.chars().enumerate().all(|(index, character)| {
            character == '_'
                || character == '$'
                || character.is_alphabetic()
                || (index > 0 && character.is_alphanumeric())
        });
        if named.is_some() || trimmed.is_empty() || !identifier {
            return None;
        }
        let start = written.start.checked_add(u64::try_from(at).ok()?)?;
        named = Some(ByteRange {
            start,
            end: start.checked_add(u64::try_from(trimmed.len()).ok()?)?,
        });
    }
    named
}

/// The unquoted module and the export a written `import("module").Name` type names.
fn type_import(source: &str, written: ByteRange) -> Option<(ByteRange, ByteRange)> {
    let text = range_text(source, written)?;
    let leading = text.len() - text.trim_start().len();
    let rest = text[leading..].strip_prefix(EcmaScriptKeyword::Import.as_str())?;
    let open = rest.find('(')?;
    if !rest[..open].trim().is_empty() {
        return None;
    }
    let inner = &rest[open + 1..];
    let quoted = inner.trim_start();
    let quote = quoted
        .chars()
        .next()
        .filter(|quote| matches!(quote, '"' | '\''))?;
    let module_length = quoted[1..].find(quote)?;
    let module_at = leading
        + EcmaScriptKeyword::Import.as_str().len()
        + open
        + 1
        + (inner.len() - quoted.len())
        + 1;
    let after = &quoted[1 + module_length + 1..];
    let close = after.find(')')?;
    if !after[..close].trim().is_empty() {
        return None;
    }
    let export = after[close + 1..].trim_end().strip_prefix('.')?;
    let identifier = !export.is_empty()
        && export
            .chars()
            .all(|character| character.is_alphanumeric() || matches!(character, '_' | '$'));
    if !identifier {
        return None;
    }
    let export_end = text.trim_end().len();
    let base = written.start;
    let module = ByteRange {
        start: base.checked_add(u64::try_from(module_at).ok()?)?,
        end: base.checked_add(u64::try_from(module_at + module_length).ok()?)?,
    };
    let export = ByteRange {
        start: base.checked_add(u64::try_from(export_end - export.len()).ok()?)?,
        end: base.checked_add(u64::try_from(export_end).ok()?)?,
    };
    Some((module, export))
}
