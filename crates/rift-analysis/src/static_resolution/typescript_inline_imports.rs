//! Type references at checked same-package inline import qualifiers.

use rift_core::ReferenceRole;
use rift_protocol::language::ShippedLanguage;
use rift_protocol::read::SymbolKind;
use rift_provider::NormalizedTarget;
use rift_syntax::EcmaScriptKeyword;
use rift_syntax::{
    ByteRange, CheckedInlineTypeImport, TypeScriptDialect, TypeScriptSyntaxProvider,
};

use super::javascript::ModuleMode;
use super::javascript_exports::{Exports, ResolvedExport, is_declaration_file};
use super::{File, Index, StaticOccurrence, StaticResolution, Work};

impl<'source> Index<'source> {
    /// Records the types at the checked inline imports of a declaration file, and returns the
    /// module references of the same sites for their own stage.
    pub(super) fn typescript_inline_import_types(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) -> Vec<StaticOccurrence> {
        let mut modules = Vec::new();
        let document = file.document;
        let facts = document.facts;
        if !file.language.is_some_and(ShippedLanguage::is_typescript)
            || !is_declaration_file(document.path.as_str())
            || facts.left_out_declaration_count() != 0
            || !document.source.contains(EcmaScriptKeyword::Import.as_str())
        {
            return modules;
        }
        work.charge();
        let provider = TypeScriptSyntaxProvider::new(TypeScriptDialect::TypeScript);
        let imports = facts.syntax_limits().and_then(|limits| {
            let source = document.syntax_source();
            provider.checked_inline_import_types(source, limits).ok()
        });
        for import in imports.into_iter().flatten() {
            work.charge();
            if let Some((reference, module)) =
                self.typescript_inline_import_type(file, import, work)
            {
                result.record(Some(reference));
                modules.extend(module);
            }
        }
        modules
    }

    fn typescript_inline_import_type(
        &self,
        file: &File<'source>,
        import: CheckedInlineTypeImport,
        work: &mut Work,
    ) -> Option<(StaticOccurrence, Option<StaticOccurrence>)> {
        let owner = file.target_at(import.owner_name)?;
        let mut owners = file.named(owner.symbol.qualified_name.as_str());
        let (Some(checked_owner), None) = (owners.next(), owners.next()) else {
            return None;
        };
        if !std::ptr::eq(checked_owner, owner.symbol)
            || owner.symbol.syntax_element_kind != Some(import.owner_kind)
        {
            return None;
        }
        let from = self.javascript_identity(owner)?;
        let exports = Exports {
            files: &self.files,
            modes: &self.javascript,
            names: None,
        };
        let imported = exports.imported(file, file.text(import.module)?, work)?;
        if !is_declaration_file(imported.document.path.as_str()) {
            return None;
        }
        let ResolvedExport::Declaration {
            target,
            member: None,
        } = exports.resolve_file(
            imported,
            file.text(import.qualifier)?,
            ModuleMode::Esm,
            ReferenceRole::Type,
            work,
        )?
        else {
            return None;
        };
        if target.file.path != imported.document.path
            || !target.symbol.kinds.contains(&SymbolKind::Type)
        {
            return None;
        }
        let mut occurrence = self.occurrence(
            file,
            import.qualifier,
            import.qualifier,
            ReferenceRole::Type,
            target,
        )?;
        if !matches!(occurrence.target, NormalizedTarget::Symbol(_)) {
            return None;
        }
        occurrence.edge_from = Some(from);
        let module = self.typescript_inline_import_module(file, imported, import.module, work);
        Some((occurrence, module))
    }

    fn typescript_inline_import_module(
        &self,
        file: &File<'source>,
        imported: &File<'source>,
        module: ByteRange,
        work: &mut Work,
    ) -> Option<StaticOccurrence> {
        // The syntax check proved the quotes and the declaration resolver selected this file.
        imported.document.placement.logical_identity(".")?;
        let from = file.document.placement.logical_identity(".")?.clone();
        let quoted = ByteRange {
            start: module.start.checked_sub(1)?,
            end: module.end.checked_add(1)?,
        };
        let mut occurrence =
            self.javascript_module_occurrence(file, quoted, imported, ReferenceRole::Import, work)?;
        occurrence.edge_from = Some(from);
        Some(occurrence)
    }
}
