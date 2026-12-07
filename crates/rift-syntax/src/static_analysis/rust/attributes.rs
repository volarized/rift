//! Attribute expansion hazards, independent of textual macro scope barriers.

use tree_sitter::Node;

use crate::{
    RustAttribute as A, RustGrammarSyntaxKind as K, RustPreludeMacros, RustStandardDerive,
    RustToolNamespace,
};

const ATTRIBUTE_DEPTH_MAX: usize = 32;

pub(super) fn is_tool_attribute(mut name: Node<'_>, source: &str) -> bool {
    if name.kind_id() != K::ScopedIdentifier.id() {
        return false;
    }
    while name.kind_id() == K::ScopedIdentifier.id() {
        let Some(path) = name.child_by_field_name("path") else {
            return false;
        };
        name = path;
    }
    name.kind_id() == K::Identifier.id()
        && source
            .get(name.byte_range())
            .and_then(RustToolNamespace::parse)
            .is_some()
}

/// Whether the attribute can expand into new items. A non-expanding answer adds the
/// prelude macros it relied on to `prelude`.
pub(super) fn expands(
    attribute: Option<A>,
    arguments: Option<Node<'_>>,
    source: &str,
    depth: usize,
    prelude: &mut RustPreludeMacros,
) -> bool {
    if depth >= ATTRIBUTE_DEPTH_MAX {
        return true;
    }
    match attribute {
        Some(A::Derive) => arguments.is_none_or(|arguments| {
            prelude.insert(RustPreludeMacros::attribute(A::Derive));
            !standard_derives(arguments, source, prelude)
        }),
        Some(A::CfgAttr | A::Unsafe) => arguments.is_none_or(|arguments| {
            let mut start = 1;
            // The first cfg_attr argument is a predicate, not an applied attribute.
            if attribute == Some(A::CfgAttr) {
                while start + 1 < arguments.child_count()
                    && arguments
                        .child(start)
                        .is_none_or(|node| node.kind_id() != K::Comma.id())
                {
                    start += 1;
                }
                start += 1;
            }
            let end = arguments.child_count().saturating_sub(1);
            while start < end {
                let mut next = start;
                while next < end
                    && arguments
                        .child(next)
                        .is_none_or(|node| node.kind_id() != K::Comma.id())
                {
                    next += 1;
                }
                if meta_expands(arguments, start, next, source, depth + 1, prelude) {
                    return true;
                }
                start = next + 1;
            }
            false
        }),
        Some(
            inert @ (A::Allow
            | A::Warn
            | A::Deny
            | A::Forbid
            | A::Expect
            | A::Cfg
            | A::Doc
            | A::Deprecated
            | A::NonExhaustive
            | A::TrackCaller
            | A::Cold
            | A::Inline
            | A::MustUse
            | A::Repr
            | A::NoMangle
            | A::ExportName
            | A::LinkSection
            | A::Used
            | A::Test
            | A::Ignore
            | A::ShouldPanic
            | A::Path
            | A::MacroUse
            | A::MacroExport
            | A::RawMacroExport
            | A::AutomaticallyDerived
            | A::NoImplicitPrelude
            | A::NoStd
            | A::NoMain
            | A::ProcMacro
            | A::ProcMacroDerive
            | A::ProcMacroAttribute
            | A::Feature
            | A::Link
            | A::LinkName
            | A::LinkOrdinal
            | A::NoLink
            | A::CrateName
            | A::CrateType
            | A::RecursionLimit
            | A::TypeLengthLimit
            | A::InstructionSet
            | A::TargetFeature
            | A::GlobalAllocator
            | A::PanicHandler
            | A::WindowsSubsystem
            | A::RegisterTool
            | A::CollapseDebuginfo
            | A::DebuggerVisualizer
            | A::Naked
            | A::NoBuiltins
            | A::Bench),
        ) => {
            prelude.insert(RustPreludeMacros::attribute(inert));
            false
        }
        _ => true,
    }
}

fn standard_derives(arguments: Node<'_>, source: &str, prelude: &mut RustPreludeMacros) -> bool {
    let mut cursor = arguments.walk();
    let mut expect_name = true;
    for node in arguments
        .children(&mut cursor)
        .filter(|node| !node.is_extra())
    {
        if node.kind_id() == K::OpenParen.id() || node.kind_id() == K::CloseParen.id() {
            continue;
        }
        if expect_name {
            let Some(derive) = source
                .get(node.byte_range())
                .and_then(RustStandardDerive::parse)
                .filter(|_| node.kind_id() == K::Identifier.id())
            else {
                return false;
            };
            prelude.insert(RustPreludeMacros::derive(derive));
        } else if node.kind_id() != K::Comma.id() {
            return false;
        }
        expect_name = !expect_name;
    }
    true
}

fn meta_expands(
    arguments: Node<'_>,
    start: u32,
    end: u32,
    source: &str,
    depth: usize,
    prelude: &mut RustPreludeMacros,
) -> bool {
    let mut index = start;
    let mut token = || {
        while index < end {
            let node = arguments.child(index)?;
            index += 1;
            if !node.is_extra() {
                return Some(node);
            }
        }
        None
    };
    let Some(name) = token() else {
        return false;
    };
    let attribute = source.get(name.byte_range()).and_then(A::parse);
    let next = token();
    // cfg_attr payloads are token trees rather than scoped_identifier nodes.
    if name.kind_id() == K::Identifier.id()
        && next.is_some_and(|node| node.kind_id() == K::PathSeparator.id())
        && source
            .get(name.byte_range())
            .and_then(RustToolNamespace::parse)
            .is_some()
    {
        return false;
    }
    if next.is_some_and(|node| node.kind_id() == K::Equals.id()) {
        return expands(attribute, None, source, depth, prelude);
    }
    if next.is_some_and(|node| node.kind_id() != K::TokenTree.id()) || token().is_some() {
        return true;
    }
    expands(attribute, next, source, depth, prelude)
}
