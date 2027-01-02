//! Named field labels in Rust struct expressions and patterns.

use rift_core::ReferenceRole;
use rift_protocol::read::{EdgeKind, SymbolKind};
use rift_syntax::{RustKeyword, RustSymbolKind, StaticCallee, StaticRustFieldSite};

use super::{Namespace, Namespaces, TableName, path_segments, record_declaration};
use crate::static_resolution::{File, Index, StaticResolution, Target, Work};

impl<'source> Index<'source> {
    pub(in crate::static_resolution) fn rust_field_sites(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        for site in file.facts.rust_field_sites() {
            work.charge();
            if file.conditional(site.field) || file.blocked(site.field.start) {
                continue;
            }
            let (role, kind) = if site.literal.is_some() {
                (ReferenceRole::Write, EdgeKind::Writes)
            } else {
                (ReferenceRole::Read, EdgeKind::Reads)
            };
            let occurrence = self
                .rust()
                .field_site_target(file, *site, work)
                .and_then(|target| self.occurrence(file, site.field, site.field, role, target));
            result.record_unit_kind(file.document.placement.unit(), occurrence, kind);
        }
    }
}

impl<'source> Namespaces<'source> {
    pub(super) fn field_site_target(
        &self,
        file: &File<'source>,
        site: StaticRustFieldSite,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let position = site.owner.start;
        let parts = path_segments(file.text(site.owner)?, work)?;
        let head = *parts.first()?;
        if parts.len() > 1
            && !(RustKeyword::Crate.matches(head)
                || RustKeyword::SelfValue.matches(head)
                || RustKeyword::Super.matches(head)
                || RustKeyword::SelfType.matches(head))
            && Self::local_named(file, position, head, work, |target| {
                target.symbol.kinds.contains(&SymbolKind::Type)
                    || target.symbol.kinds.contains(&SymbolKind::Module)
            })
            .is_some()
        {
            return None;
        }
        let owner = if let Some(literal) = site.literal {
            let call = self.initializer(file, literal).unique()?;
            if call.callee != StaticCallee::Qualified || call.callee_range != site.owner {
                return None;
            }
            self.call_in_crate(file, call, work)
                .map(|(owner, _)| owner)
                .filter(|owner| {
                    RustSymbolKind::Struct.matches(owner.symbol.kind)
                        || RustSymbolKind::Union.matches(owner.symbol.kind)
                        || RustSymbolKind::Variant.matches(owner.symbol.kind)
                })?
        } else {
            self.pattern_field_owner(file, site, &parts, work)?
        };
        let name = owner.symbol.name_range?;
        // The stored local declaration is usable only in its actual textual block.
        // A same-name declaration from a sibling block must not supply its fields.
        record_declaration(owner);
        if owner.file.facts.static_facts().is_some_and(|facts| {
            facts.rust_local_types().iter().any(|(item, scope)| {
                item.encloses(name)
                    && (owner.file.path != file.document.path || !scope.contains(position))
            })
        }) {
            return None;
        }
        let mut path = self.key_path(owner)?;
        path.push(file.text(site.field)?.to_owned());
        self.stated(TableName::Fields, &path)
            .target()
            .filter(|field| {
                field.file.path == owner.file.path
                    && field.symbol.container.as_deref()
                        == Some(owner.symbol.qualified_name.as_str())
                    && self.available(*field)
                    && (RustSymbolKind::Variant.matches(owner.symbol.kind)
                        || self.declaration_visible(file, position, *field, work))
            })
    }

    pub(super) fn pattern_field_owner(
        &self,
        file: &File<'source>,
        site: StaticRustFieldSite,
        parts: &[&str],
        work: &mut Work,
    ) -> Option<Target<'source>> {
        if let Some(ty) = self.edge_type_target(file, site.owner, work)
            && (RustSymbolKind::Struct.matches(ty.symbol.kind)
                || RustSymbolKind::Union.matches(ty.symbol.kind))
        {
            return Some(ty);
        }
        let position = site.owner.start;
        let path = self.resolved_path(file, position, parts, work)?;
        let (name, parent) = path.split_last()?;
        let enumeration = self
            .lookup(file, position, parent, Namespace::Type, work)
            .filter(|target| RustSymbolKind::Enum.matches(target.symbol.kind))?;
        let mut variant = self.reader_path(file, position, enumeration)?;
        variant.push(name.clone());
        self.item(TableName::Values, &variant)
            .target()
            .filter(|target| {
                RustSymbolKind::Variant.matches(target.symbol.kind) && self.available(*target)
            })
    }
}
