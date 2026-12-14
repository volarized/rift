//! Uses locally selected Rust expansions to establish the identities of written name tokens.

use rift_syntax::ShippedLanguage;
use std::collections::{BTreeMap, BTreeSet};

use rift_core::{FileDigest, ProjectPath, SourceRange, SourceUnitId};
use rift_error::RiftError;
use rift_protocol::identity::{SymbolFqdn, SymbolNamespace, SymbolPath};
use rift_protocol::index::{PackagePublication, PackageSourceUnit, PackageSymbol};
use rift_protocol::producer::FactProducer;
use rift_protocol::read::{
    Digest, ExactKind, ExtensionKey, ExtensionValue, Extensions, SourceKind,
    SourceUnitId as PublishedUnitId, Symbol, SymbolKind, TextRange,
};
use rift_protocol::revision::Revision;
use rift_syntax::{
    ByteRange, RustGrammarSyntaxKind as K, RustKeyword, RustSymbolKind, RustSyntaxProvider,
    SyntaxDocument, SyntaxLimits, SyntaxProvider, SyntaxSource, SyntaxSymbol,
};

use super::{PackageAnalyzer, bound, digest_of, file_digest, line_of, line_starts};
use crate::ExactPackageLimits;

mod associated_members;
mod constants;
mod foreign_declarations;
mod trait_methods;
mod variant_fields;

/// A Rust macro invocation whose selected owner can be checked through a language server.
#[derive(Debug, Clone, Copy)]
pub struct RustLspMacroSite {
    /// Exact original identifier of the macro to expand.
    pub name: SourceRange,
    /// Complete invocation in the original source.
    pub invocation: SourceRange,
}

/// One singleton selected Rust macro definition in an admitted package unit.
#[derive(Debug, Clone, Copy)]
pub struct RustLspMacroDefinition<'source> {
    /// Path of the selected definition, which may differ from the invocation's path.
    pub path: &'source ProjectPath,
    /// Digest of the definition unit supplied to the language server.
    pub digest: FileDigest,
    /// Original name token reported by the server.
    pub range: SourceRange,
}

/// An independently admitted dependency unit addressed by a selected Rust macro definition.
#[derive(Debug, Clone, Copy)]
pub struct RustLspMacroDependency<'source> {
    /// Normalized locator that the caller assigned to the checked engine source.
    pub locator: &'source ProjectPath,
    /// Package-relative path in the dependency's retained publication.
    pub unit: &'source ProjectPath,
    /// Publication establishing the dependency's package identity and exported declaration.
    pub publication: &'source PackagePublication,
}

/// An emitted item shape and the independently confirmed original names it selected.
#[derive(Debug, Clone, Copy)]
pub struct RustLspMacroItems<'source> {
    /// Exact original location of the invocation and its name.
    pub site: RustLspMacroSite,
    /// Original token named by the server's definition response at the macro invocation.
    pub definition: RustLspMacroDefinition<'source>,
    /// Parsed only to establish emitted kind and relative owner.
    pub expansion: &'source str,
    /// Unique same-source definitions that point to their exact original input token.
    pub names: &'source [SourceRange],
}

/// One source file's Rust expansion observations.
#[derive(Debug, Clone, Copy)]
pub struct RustLspMacroFile<'source> {
    /// Path of the original source supplied to the language server.
    pub path: &'source ProjectPath,
    /// Digest of the original complete bytes.
    pub digest: FileDigest,
    /// Expansions tied to that source.
    pub expansions: &'source [RustLspMacroItems<'source>],
}

/// Which foreign declaration a macro-tagged native token names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RustLspForeignDeclarationRole {
    /// A foreign function name.
    Function,
    /// A written parameter of a foreign function.
    Parameter,
    /// A foreign static name.
    Static,
}

/// Macro-tagged native declaration evidence for one opened Rust unit.
#[derive(Debug, Clone, Copy)]
pub struct RustLspForeignDeclarationFile<'source> {
    /// Selected complete macro expansions in the same opened source bytes.
    pub macros: RustLspMacroFile<'source>,
    /// Exact original byte range and the declaration role the engine labeled there.
    pub declarations: &'source [(SourceRange, RustLspForeignDeclarationRole)],
}

/// Macro-tagged native constant evidence for one opened Rust unit.
#[derive(Debug, Clone, Copy)]
pub struct RustLspMacroConstantFile<'source> {
    /// Selected complete macro expansions tied to the original source.
    pub macros: RustLspMacroFile<'source>,
    /// Exact original byte range and whether the native constant is associated.
    pub declarations: &'source [(SourceRange, bool)],
}

/// Macro-tagged native default method names for one opened Rust unit.
#[derive(Debug, Clone, Copy)]
pub struct RustLspTraitMethodFile<'source> {
    /// Selected complete macro expansions tied to the original source.
    pub macros: RustLspMacroFile<'source>,
    /// Exact byte ranges independently labeled as authored associated trait methods.
    pub declarations: &'source [SourceRange],
}

/// Counts authored declaration contributions added under the existing limits.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RustLspMacroAdmission {
    /// Newly published written name contributions.
    pub admitted: usize,
    /// Otherwise verified names that did not fit the publication limits.
    pub dropped_at_limit: usize,
}

impl PackageAnalyzer {
    /// Finds direct module item Rust macro invocations with a bare written name.
    #[must_use]
    pub fn rust_lsp_macro_sites(
        path: &ProjectPath,
        source: &str,
        limits: SyntaxLimits,
    ) -> Vec<RustLspMacroSite> {
        macro_sites(path, source, limits, false)
    }

    /// Finds module-item macro sites for an independently selected dependency.
    ///
    /// Both a bare import and the terminal name of a qualified invocation can supply a
    /// definition position. The caller still has to verify its selected dependency source.
    #[must_use]
    pub fn rust_lsp_dependency_macro_sites(
        path: &ProjectPath,
        source: &str,
        limits: SyntaxLimits,
    ) -> Vec<RustLspMacroSite> {
        macro_sites(path, source, limits, true)
    }

    /// Finds Rust macro invocations inside a checked inherent implementation.
    ///
    /// An independently selected dependency definition and exact authored name remain
    /// necessary before any member can be published.
    #[must_use]
    pub fn rust_lsp_dependency_macro_member_sites(
        path: &ProjectPath,
        source: &str,
        limits: SyntaxLimits,
    ) -> Vec<RustLspMacroSite> {
        let scopes = associated_members::scopes(source, limits);
        if scopes.is_empty() || !source.contains('!') {
            return Vec::new();
        }
        let Some(document) = parse(path, source, limits) else {
            return Vec::new();
        };
        sites(
            &document,
            true,
            Some(MemberScopes::implementations(&scopes)),
        )
        .into_values()
        .collect()
    }

    /// Finds local Rust macro invocations directly inside retained trait syntax.
    ///
    /// An independently selected expansion and exact authored method name remain
    /// necessary before publishing a method.
    #[must_use]
    pub fn rust_lsp_trait_macro_sites(
        path: &ProjectPath,
        source: &str,
        limits: SyntaxLimits,
    ) -> Vec<RustLspMacroSite> {
        let Some(document) = parse(path, source, limits) else {
            return Vec::new();
        };
        let scopes = trait_methods::scopes(&document);
        sites_in_members(&document, MemberScopes::traits(&scopes))
            .into_values()
            .collect()
    }

    /// Finds exact written names in supported original Rust method signatures.
    ///
    /// The emitted signatures supply names and shapes. Definition checks must still
    /// establish the written member and its parameters at their own source positions.
    #[must_use]
    pub fn rust_lsp_macro_member_name_sites(
        path: &ProjectPath,
        source: &str,
        invocation: SourceRange,
        expansion: &str,
        limits: SyntaxLimits,
    ) -> Vec<SourceRange> {
        associated_members::candidates(path, source, invocation, expansion, limits)
            .into_keys()
            .collect()
    }

    /// Finds exact original candidate names for definition checks in one macro invocation.
    ///
    /// The engine expansion supplies item shapes. Only a name with one original spelling
    /// and one emitted declaration is considered.
    #[must_use]
    pub fn rust_lsp_macro_name_sites(
        path: &ProjectPath,
        source: &str,
        invocation: SourceRange,
        expansion: &str,
        limits: SyntaxLimits,
    ) -> Vec<SourceRange> {
        candidates(path, source, invocation, expansion, limits, false)
            .into_keys()
            .collect()
    }

    /// Finds exact written variant field names after their original enum and variant names
    /// are confirmed. A caller can reserve its remaining definition checks for these fields.
    #[must_use]
    pub fn rust_lsp_macro_variant_field_sites(
        path: &ProjectPath,
        source: &str,
        invocation: SourceRange,
        expansion: &str,
        limits: SyntaxLimits,
        confirmed: &[SourceRange],
    ) -> Vec<SourceRange> {
        if confirmed.is_empty() || confirmed.len() > limits.syntax_elements_max() {
            return Vec::new();
        }
        let names = unique_claims(confirmed);
        candidates(path, source, invocation, expansion, limits, true)
            .into_iter()
            .filter_map(|(range, candidate)| {
                candidate.variant_owner?.confirmed(&names).then_some(range)
            })
            .collect()
    }

    /// Publishes verified original Rust macro input names under their retained source owner.
    ///
    /// Both the selected macro definition and the name must be confirmed by the engine in
    /// the original complete source. Expanded text provides the item's kind and owner only.
    /// Established declarations consume capacity first.
    /// # Errors
    /// Returns an error if an admitted declaration cannot be represented canonically.
    pub fn admit_rust_lsp_macro_items(
        publication: &mut PackagePublication,
        observed: &[RustLspMacroFile<'_>],
        producer: &FactProducer,
        limits: ExactPackageLimits,
    ) -> Result<RustLspMacroAdmission, RiftError> {
        Self::admit_rust_lsp_macro_items_with_dependencies(
            publication,
            observed,
            &[],
            producer,
            limits,
        )
    }

    /// Adds verified authored expansion names with checked dependency definition sources.
    ///
    /// Dependency locators identify exact selected units. Their exported macro and the written
    /// name in the consuming unit are checked separately. Local admissions retain capacity first.
    /// # Errors
    /// Returns an error if an admitted declaration cannot be represented canonically.
    pub fn admit_rust_lsp_macro_items_with_dependencies(
        publication: &mut PackagePublication,
        observed: &[RustLspMacroFile<'_>],
        dependencies: &[RustLspMacroDependency<'_>],
        producer: &FactProducer,
        limits: ExactPackageLimits,
    ) -> Result<RustLspMacroAdmission, RiftError> {
        Self::admit_rust_lsp_expansions(
            publication,
            ExpansionFiles::Items(observed),
            dependencies,
            producer,
            limits,
        )
    }

    /// Adds checked original foreign signatures and parameters from selected local Rust macros.
    ///
    /// The original signature must independently match a complete emitted ABI signature.
    /// Exact same-source semantic declaration roles confirm the function and its written
    /// parameters. Call this after established macro and local declaration admissions.
    ///
    /// # Errors
    /// Returns an error if an admitted declaration cannot be represented canonically.
    pub fn admit_rust_lsp_foreign_declarations(
        publication: &mut PackagePublication,
        observed: &[RustLspForeignDeclarationFile<'_>],
        producer: &FactProducer,
        limits: ExactPackageLimits,
    ) -> Result<RustLspMacroAdmission, RiftError> {
        Self::admit_rust_lsp_expansions(
            publication,
            ExpansionFiles::Foreign(observed),
            &[],
            producer,
            limits,
        )
    }

    /// Publishes written constants in checked module-item expansions of selected local macros.
    ///
    /// Native declaration roles, original tokens and complete emitted declarations must agree.
    /// Associated constants also require a retained nominal owner in the same authored unit.
    /// Call this after established declaration admissions.
    ///
    /// # Errors
    /// Returns an error if an admitted declaration cannot be represented canonically.
    pub fn admit_rust_lsp_macro_constants(
        publication: &mut PackagePublication,
        observed: &[RustLspMacroConstantFile<'_>],
        producer: &FactProducer,
        limits: ExactPackageLimits,
    ) -> Result<RustLspMacroAdmission, RiftError> {
        Self::admit_rust_lsp_expansions(
            publication,
            ExpansionFiles::Constants(observed),
            &[],
            producer,
            limits,
        )
    }

    /// Publishes written default methods of checked local macros under their retained trait.
    ///
    /// The selected expansion proves the default method shape. Native roles must independently
    /// establish the exact original name token. Call this after established declarations.
    ///
    /// # Errors
    /// Returns an error if an admitted declaration cannot be represented canonically.
    pub fn admit_rust_lsp_trait_methods(
        publication: &mut PackagePublication,
        observed: &[RustLspTraitMethodFile<'_>],
        producer: &FactProducer,
        limits: ExactPackageLimits,
    ) -> Result<RustLspMacroAdmission, RiftError> {
        Self::admit_rust_lsp_expansions(
            publication,
            ExpansionFiles::TraitMethods(observed),
            &[],
            producer,
            limits,
        )
    }

    fn admit_rust_lsp_expansions(
        publication: &mut PackagePublication,
        observed: ExpansionFiles<'_>,
        dependencies: &[RustLspMacroDependency<'_>],
        producer: &FactProducer,
        limits: ExactPackageLimits,
    ) -> Result<RustLspMacroAdmission, RiftError> {
        if observed.len() == 0 {
            return Ok(RustLspMacroAdmission::default());
        }
        if observed.len() > bound(limits.files_max()) {
            return Ok(RustLspMacroAdmission {
                admitted: 0,
                dropped_at_limit: observed.len(),
            });
        }
        let mut selected = BTreeMap::new();
        for (file, tokens) in observed.files() {
            selected
                .entry(file.path.as_str())
                .and_modify(|row| *row = None)
                .or_insert(Some((file, tokens)));
        }
        let mut output = BTreeMap::new();
        let objects = publication
            .objects
            .iter()
            .filter_map(|row| Some((row.fqdn.as_ref()?, row)))
            .collect::<BTreeMap<_, _>>();
        let mut declarations = BTreeMap::<&str, Vec<_>>::new();
        for declaration in &publication.declarations {
            declarations
                .entry(declaration.unit.as_str())
                .or_default()
                .push(declaration);
        }
        let definitions = selected_macro_definitions(
            publication,
            selected.values().flatten().map(|(file, _)| *file),
            &declarations,
            dependencies,
            limits,
        );
        let imports = foreign_declarations::ImportedOwners::capture(
            publication,
            &declarations,
            limits.syntax(),
        );
        for unit in &publication.units {
            let Some((file, tokens)) = selected.get(unit.path.0.as_str()).copied().flatten() else {
                continue;
            };
            if !same_source(publication, file.path, file.digest, unit) {
                continue;
            }
            let Some(existing) = declarations.get(unit.unit.as_str()) else {
                continue;
            };
            collect_file(
                publication,
                file,
                unit,
                existing,
                (
                    &objects,
                    &definitions,
                    ExpansionLabels::new(tokens, limits.syntax()),
                    &imports,
                ),
                limits.syntax(),
                &mut output,
            );
        }
        let (objects, declarations, report) = records(publication, producer, limits, output)?;
        if report.admitted != 0 {
            publication.objects.extend(objects);
            publication
                .objects
                .sort_by(|left, right| left.fqdn.cmp(&right.fqdn));
            publication.declarations.extend(declarations);
            publication.declarations.sort_by(|left, right| {
                (&left.symbol, &left.unit, left.range.start, left.range.end).cmp(&(
                    &right.symbol,
                    &right.unit,
                    right.range.start,
                    right.range.end,
                ))
            });
        }
        Ok(report)
    }
}

type DeclarationTokens<'source> = &'source [(SourceRange, bool)];

#[derive(Clone, Copy)]
enum ExpansionFiles<'source> {
    Items(&'source [RustLspMacroFile<'source>]),
    Foreign(&'source [RustLspForeignDeclarationFile<'source>]),
    Constants(&'source [RustLspMacroConstantFile<'source>]),
    TraitMethods(&'source [RustLspTraitMethodFile<'source>]),
}

#[derive(Clone, Copy)]
enum ExpansionTokens<'source> {
    Definitions,
    Foreign(&'source [(SourceRange, RustLspForeignDeclarationRole)]),
    Constants(DeclarationTokens<'source>),
    TraitMethods(&'source [SourceRange]),
}

impl<'source> ExpansionFiles<'source> {
    fn len(&self) -> usize {
        match self {
            Self::Items(files) => files.len(),
            Self::Foreign(files) => files.len(),
            Self::Constants(files) => files.len(),
            Self::TraitMethods(files) => files.len(),
        }
    }

    fn files(
        &self,
    ) -> impl Iterator<Item = (&'source RustLspMacroFile<'source>, ExpansionTokens<'source>)> {
        let (items, foreign, constants, methods) = match self {
            Self::Items(files) => (*files, &[][..], &[][..], &[][..]),
            Self::Foreign(files) => (&[][..], *files, &[][..], &[][..]),
            Self::Constants(files) => (&[][..], &[][..], *files, &[][..]),
            Self::TraitMethods(files) => (&[][..], &[][..], &[][..], *files),
        };
        items
            .iter()
            .map(|file| (file, ExpansionTokens::Definitions))
            .chain(
                foreign
                    .iter()
                    .map(|file| (&file.macros, ExpansionTokens::Foreign(file.declarations))),
            )
            .chain(
                constants
                    .iter()
                    .map(|file| (&file.macros, ExpansionTokens::Constants(file.declarations))),
            )
            .chain(methods.iter().map(|file| {
                (
                    &file.macros,
                    ExpansionTokens::TraitMethods(file.declarations),
                )
            }))
    }
}

fn parse(path: &ProjectPath, source: &str, limits: SyntaxLimits) -> Option<SyntaxDocument> {
    let document = parse_item_source(SyntaxSource { path, text: source }, limits)?;
    (!document.facts().has_errors()).then_some(document)
}

fn parse_item_source(source: SyntaxSource<'_>, limits: SyntaxLimits) -> Option<SyntaxDocument> {
    let document = RustSyntaxProvider::default().analyze(source, limits).ok()?;
    (document.facts().left_out_declaration_count() == 0).then_some(document)
}

fn range(value: ByteRange) -> Option<SourceRange> {
    SourceRange::new(value.start, value.end).ok()
}

fn bytes(value: SourceRange) -> ByteRange {
    ByteRange {
        start: value.start(),
        end: value.end(),
    }
}

fn text_at(source: &str, value: SourceRange) -> Option<&str> {
    source.get(usize::try_from(value.start()).ok()?..usize::try_from(value.end()).ok()?)
}

fn macro_sites(
    path: &ProjectPath,
    source: &str,
    limits: SyntaxLimits,
    qualified: bool,
) -> Vec<RustLspMacroSite> {
    if !source.contains('!') {
        return Vec::new();
    }
    let Some(document) = parse(path, source, limits) else {
        return Vec::new();
    };
    sites(&document, qualified, None).into_values().collect()
}

#[derive(Clone, Copy)]
struct MemberScopes<'scope> {
    kind: K,
    spans: &'scope BTreeSet<ByteRange>,
}

impl<'scope> MemberScopes<'scope> {
    const fn implementations(spans: &'scope BTreeSet<ByteRange>) -> Self {
        Self {
            kind: K::ImplItem,
            spans,
        }
    }

    const fn traits(spans: &'scope BTreeSet<ByteRange>) -> Self {
        Self {
            kind: K::TraitItem,
            spans,
        }
    }
}

fn sites(
    document: &SyntaxDocument,
    qualified: bool,
    member_scopes: Option<MemberScopes<'_>>,
) -> BTreeMap<SourceRange, RustLspMacroSite> {
    let elements = document.syntax_elements();
    let mut sites = BTreeMap::new();
    for element in elements {
        if !K::Identifier.matches(element.kind) {
            continue;
        }
        let Some(parent) = element.parent.and_then(|index| elements.get(index)) else {
            continue;
        };
        let (invocation, head_start) = if qualified
            && K::ScopedIdentifier.matches(parent.kind)
            && parent.range.end == element.range.end
        {
            let Some(invocation) = parent.parent.and_then(|index| elements.get(index)) else {
                continue;
            };
            (invocation, parent.range.start)
        } else {
            (parent, element.range.start)
        };
        if !K::MacroInvocation.matches(invocation.kind) || invocation.range.start != head_start {
            continue;
        }
        let Some(mut scope) = invocation.parent.and_then(|index| elements.get(index)) else {
            continue;
        };
        if K::ExpressionStatement.matches(scope.kind) {
            let Some(parent) = scope.parent.and_then(|index| elements.get(index)) else {
                continue;
            };
            scope = parent;
        }
        if !site_scope(elements, scope, member_scopes) {
            continue;
        }
        let Some((name, invocation)) = range(element.range).zip(range(invocation.range)) else {
            continue;
        };
        sites.insert(invocation, RustLspMacroSite { name, invocation });
    }
    sites
}

fn site_scope(
    elements: &[rift_syntax::SyntaxElement],
    scope: &rift_syntax::SyntaxElement,
    member_scopes: Option<MemberScopes<'_>>,
) -> bool {
    if K::SourceFile.matches(scope.kind) {
        return member_scopes.is_none();
    }
    if !K::DeclarationList.matches(scope.kind) {
        return false;
    }
    let Some(owner) = scope.parent.and_then(|index| elements.get(index)) else {
        return false;
    };
    let Some(scopes) = member_scopes else {
        return K::ModItem.matches(owner.kind);
    };
    if !scopes.kind.matches(owner.kind) || !scopes.spans.contains(&owner.range) || owner.has_error {
        return false;
    }
    let Some(lexical) = owner.parent.and_then(|index| elements.get(index)) else {
        return false;
    };
    K::SourceFile.matches(lexical.kind)
        || (K::DeclarationList.matches(lexical.kind)
            && lexical
                .parent
                .and_then(|index| elements.get(index))
                .is_some_and(|parent| K::ModItem.matches(parent.kind)))
}

#[derive(Debug, Clone, Copy)]
struct ItemKind {
    exact: &'static str,
    kinds: &'static [SymbolKind],
    child: bool,
}

fn item_kind(symbol: &SyntaxSymbol) -> Option<ItemKind> {
    let (exact, kinds, child): (&str, &[SymbolKind], _) = match symbol.syntax_element_kind? {
        K::STRUCT_ITEM if symbol.container.is_none() => {
            (RustSymbolKind::STRUCT, &[SymbolKind::Type], false)
        }
        K::ENUM_ITEM if symbol.container.is_none() => {
            (RustSymbolKind::ENUM, &[SymbolKind::Type], false)
        }
        K::UNION_ITEM if symbol.container.is_none() => {
            (RustSymbolKind::UNION, &[SymbolKind::Type], false)
        }
        K::FIELD_DECLARATION if symbol.container.is_some() => (
            RustSymbolKind::FIELD,
            &[SymbolKind::Value, SymbolKind::Member],
            true,
        ),
        K::ENUM_VARIANT if symbol.container.is_some() => {
            (RustSymbolKind::VARIANT, &[SymbolKind::Variant], true)
        }
        _ => return None,
    };
    Some(ItemKind {
        exact,
        kinds,
        child,
    })
}

struct Candidate {
    name: String,
    relative: Vec<String>,
    kind: ItemKind,
    visibility: Option<String>,
    variant_owner: Option<VariantOwner>,
    member_owner: Option<SourceRange>,
}

struct VariantOwner {
    enumeration: SourceRange,
    name: SourceRange,
}

impl VariantOwner {
    fn confirmed(&self, names: &BTreeMap<SourceRange, bool>) -> bool {
        names.get(&self.enumeration) == Some(&true) && names.get(&self.name) == Some(&true)
    }
}

fn unique_claims(ranges: &[SourceRange]) -> BTreeMap<SourceRange, bool> {
    let mut claims = BTreeMap::new();
    for &range in ranges {
        claims
            .entry(range)
            .and_modify(|unique| *unique = false)
            .or_insert(true);
    }
    claims
}

fn candidates(
    path: &ProjectPath,
    source: &str,
    invocation: SourceRange,
    expansion: &str,
    limits: SyntaxLimits,
    include_variant_fields: bool,
) -> BTreeMap<SourceRange, Candidate> {
    let generated = SyntaxSource {
        path,
        text: expansion,
    };
    let Some(emitted) = parse_item_source(generated, limits) else {
        return BTreeMap::new();
    };
    // Other generated items may have unreadable bodies. Only individually checked
    // item declarations and their independently checked enclosing types supply names.
    let facts = emitted.facts();
    let invalid = if facts.has_errors() {
        let item_ranges = facts
            .symbols()
            .iter()
            .map(|symbol| symbol.item_range)
            .collect::<Vec<_>>();
        let Ok(invalid) =
            RustSyntaxProvider::default().incomplete_items(generated, limits, &item_ranges)
        else {
            return BTreeMap::new();
        };
        invalid
    } else {
        BTreeSet::new()
    };
    let output = primary_candidates(&emitted, &invalid);
    let mut written = BTreeMap::new();
    if !rift_syntax::tokens(source, bytes(invocation), limits, |token| {
        let Some(position) = range(token) else {
            return false;
        };
        if let Some(name) = text_at(source, position)
            && output.contains_key(name)
        {
            written
                .entry(name)
                .and_modify(|entry| *entry = None)
                .or_insert(Some(position));
        }
        true
    }) {
        return BTreeMap::new();
    }
    let mut output = output
        .into_iter()
        .filter_map(|(name, candidate)| Some((written.get(name).copied().flatten()?, candidate?)))
        .collect();
    if include_variant_fields {
        variant_fields::extend(
            path,
            &emitted,
            &invalid,
            source,
            invocation,
            limits,
            &mut output,
        );
    }
    output
}

fn primary_candidates<'source>(
    emitted: &'source SyntaxDocument,
    invalid: &BTreeSet<ByteRange>,
) -> BTreeMap<&'source str, Option<Candidate>> {
    let facts = emitted.facts();
    let clean = checked_emitted_items(emitted, invalid);
    let supported = |symbol: &SyntaxSymbol| {
        clean
            .contains(&(symbol.item_range, symbol.syntax_element_kind?))
            .then_some(item_kind(symbol))
            .flatten()
    };
    let types = facts
        .symbols()
        .iter()
        .filter_map(|symbol| (!supported(symbol)?.child).then_some(symbol.qualified_name.as_str()))
        .collect::<BTreeSet<_>>();
    let mut output = BTreeMap::new();
    for symbol in facts.symbols() {
        let Some(kind) = supported(symbol) else {
            continue;
        };
        if kind.child
            && !symbol
                .container
                .as_deref()
                .is_some_and(|owner| types.contains(owner))
        {
            continue;
        }
        let expected_parent = usize::from(kind.child);
        let relative = symbol
            .qualified_name
            .split("::")
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if relative.len() != expected_parent + 1 || relative.last() != Some(&symbol.name) {
            continue;
        }
        let candidate = Candidate {
            name: symbol.name.clone(),
            relative,
            kind,
            visibility: symbol.visibility.clone(),
            variant_owner: None,
            member_owner: None,
        };
        output
            .entry(symbol.name.as_str())
            .and_modify(|entry| *entry = None)
            .or_insert(Some(candidate));
    }
    output
}

fn checked_emitted_items(
    emitted: &SyntaxDocument,
    invalid: &BTreeSet<ByteRange>,
) -> BTreeSet<(ByteRange, &'static str)> {
    let elements = emitted.syntax_elements();
    elements
        .iter()
        .filter_map(|row| {
            let parent = elements.get(row.parent?)?;
            let kind = match (row.kind, parent.kind) {
                (K::STRUCT_ITEM | K::ENUM_ITEM | K::UNION_ITEM, K::SOURCE_FILE) => row.kind,
                (
                    K::FIELD_DECLARATION | K::ENUM_VARIANT,
                    K::FIELD_DECLARATION_LIST | K::ENUM_VARIANT_LIST,
                ) if parent
                    .parent
                    .and_then(|i| elements.get(i))
                    .is_some_and(|owner| {
                        matches!(owner.kind, K::STRUCT_ITEM | K::ENUM_ITEM | K::UNION_ITEM)
                            && owner.parent == Some(0)
                            && !invalid.contains(&owner.range)
                    }) =>
                {
                    row.kind
                }
                _ => return None,
            };
            (!row.has_error && !invalid.contains(&row.range)).then_some((row.range, kind))
        })
        .collect()
}

fn same_source(
    publication: &PackagePublication,
    path: &ProjectPath,
    digest: FileDigest,
    unit: &PackageSourceUnit,
) -> bool {
    let Ok(identity) = SourceUnitId::parse(unit.unit.as_str()) else {
        return false;
    };
    unit.source_complete
        && ShippedLanguage::of(&unit.language) == Some(ShippedLanguage::Rust)
        && identity.source_owner() == Some(&publication.namespace.address_namespace())
        && identity.key().as_str() == path.as_str()
        && digest.as_bytes() == &unit.file_digest
        && file_digest(digest) == unit.content_digest
}

struct Definition<'publication> {
    name: String,
    item_end: u64,
    unit: &'publication PackageSourceUnit,
    digest: FileDigest,
    identity: SymbolFqdn,
    revision: &'publication Revision,
    namespace: &'publication SymbolNamespace,
}

type Definitions<'publication> =
    BTreeMap<&'publication str, BTreeMap<SourceRange, Definition<'publication>>>;
type Objects<'publication> = BTreeMap<&'publication SymbolFqdn, &'publication Symbol>;
type DefinitionRequests<'source> =
    BTreeMap<&'source str, BTreeMap<SourceRange, BTreeSet<FileDigest>>>;
type Observations<'source> = BTreeMap<(bool, SymbolFqdn), Option<Observed<'source>>>;

fn selected_macro_definitions<'publication, 'source>(
    publication: &'publication PackagePublication,
    observed: impl Iterator<Item = &'source RustLspMacroFile<'source>>,
    declarations: &BTreeMap<&str, Vec<&PackageSymbol>>,
    dependencies: &[RustLspMacroDependency<'publication>],
    limits: ExactPackageLimits,
) -> Definitions<'publication> {
    let syntax = limits.syntax();
    let mut requested = DefinitionRequests::new();
    for file in observed {
        for observation in file.expansions.iter().take(syntax.syntax_elements_max()) {
            let site = observation.definition;
            let digests = requested.entry(site.path.as_str()).or_default();
            digests.entry(site.range).or_default().insert(site.digest);
        }
    }
    let mut output = BTreeMap::new();
    for unit in &publication.units {
        let Some(names) = requested.get(unit.path.0.as_str()) else {
            continue;
        };
        let Some(existing) = declarations.get(unit.unit.as_str()) else {
            continue;
        };
        output.insert(
            unit.path.0.as_str(),
            unit_definitions(publication, unit, existing, names, syntax),
        );
    }
    if !dependencies.is_empty() && dependencies.len() <= bound(limits.files_max()) {
        dependency_definitions(publication, dependencies, &requested, syntax, &mut output);
    }
    output
}

fn dependency_definitions<'publication>(
    primary: &PackagePublication,
    dependencies: &[RustLspMacroDependency<'publication>],
    requested: &DefinitionRequests<'_>,
    limits: SyntaxLimits,
    output: &mut Definitions<'publication>,
) {
    let mut selected = BTreeMap::new();
    for dependency in dependencies {
        let locator = dependency.locator.as_str();
        if requested.contains_key(locator) {
            selected
                .entry(locator)
                .and_modify(|entry| *entry = None)
                .or_insert(Some(dependency));
        }
    }
    let local_paths = primary
        .units
        .iter()
        .map(|unit| unit.path.0.as_str())
        .collect::<BTreeSet<_>>();
    for (locator, dependency) in selected {
        let Some(dependency) = dependency else {
            continue;
        };
        let publication = dependency.publication;
        if publication.namespace == primary.namespace
            || local_paths.contains(locator)
            || !matches!(&publication.namespace, SymbolNamespace::Package { manager, .. } if manager == "cargo")
            || publication.namespace.registry().is_none()
            || !publication.revision.answers_for(&publication.namespace)
            || publication.revision.release_version().is_none()
        {
            continue;
        }
        let mut units = publication
            .units
            .iter()
            .filter(|unit| unit.path.0 == dependency.unit.as_str());
        let (Some(unit), None) = (units.next(), units.next()) else {
            continue;
        };
        let Some(names) = requested.get(locator) else {
            continue;
        };
        let declarations = publication
            .declarations
            .iter()
            .filter(|row| row.public && row.unit == unit.unit)
            .collect::<Vec<_>>();
        output.insert(
            locator,
            unit_definitions(publication, unit, &declarations, names, limits),
        );
    }
}

fn unit_definitions<'publication>(
    publication: &'publication PackagePublication,
    unit: &'publication PackageSourceUnit,
    existing: &[&PackageSymbol],
    names: &BTreeMap<SourceRange, BTreeSet<FileDigest>>,
    limits: SyntaxLimits,
) -> BTreeMap<SourceRange, Definition<'publication>> {
    let Ok(path) = ProjectPath::new(&unit.path.0) else {
        return BTreeMap::new();
    };
    let digest = FileDigest::from_bytes(unit.file_digest);
    if !same_source(publication, &path, digest, unit) {
        return BTreeMap::new();
    }
    let Some(source) = parse(&path, &unit.source, limits) else {
        return BTreeMap::new();
    };
    let mut found = BTreeMap::new();
    for symbol in source.facts().symbols() {
        let Some(name) = symbol.name_range.and_then(range) else {
            continue;
        };
        if !RustSymbolKind::Macro.matches(symbol.kind)
            || symbol.syntax_element_kind != Some(K::MACRO_DEFINITION)
            || !names
                .get(&name)
                .is_some_and(|digests| digests.contains(&digest))
        {
            continue;
        }
        let Some(retained) = retained_macro(existing, symbol) else {
            continue;
        };
        let Ok(identity) = SymbolFqdn::parse(retained.symbol.as_str()) else {
            continue;
        };
        if !identity.matches_namespace(&publication.namespace)
            || identity.language() != unit.language
            || identity.qualified_path().last() != Some(&symbol.name)
        {
            continue;
        }
        found
            .entry(name)
            .and_modify(|entry| *entry = None)
            .or_insert(Some(Definition {
                name: symbol.name.clone(),
                item_end: symbol.item_range.end,
                unit,
                digest,
                identity,
                revision: &publication.revision,
                namespace: &publication.namespace,
            }));
    }
    found
        .into_iter()
        .filter_map(|(name, definition)| Some((name, definition?)))
        .collect()
}

struct Observed<'a> {
    unit: &'a PackageSourceUnit,
    owner: &'a PackageSymbol,
    name: Candidate,
    range: SourceRange,
    line: u64,
    invocation: SourceRange,
    definition: SourceRange,
    definition_unit: &'a PackageSourceUnit,
    dependency_definition: Option<(&'a Revision, &'a SymbolNamespace, FileDigest)>,
    expansion_digest: FileDigest,
    parent: SymbolFqdn,
    symbol: SymbolFqdn,
    only_type_witness: bool,
    needs_type_witness: bool,
}

fn collect_file<'a>(
    publication: &PackagePublication,
    file: &RustLspMacroFile<'_>,
    unit: &'a PackageSourceUnit,
    existing: &[&'a PackageSymbol],
    inventory: (
        &Objects<'_>,
        &Definitions<'a>,
        ExpansionLabels,
        &foreign_declarations::ImportedOwners<'_>,
    ),
    limits: SyntaxLimits,
    output: &mut Observations<'a>,
) {
    let (objects, definitions, labels, imports) = inventory;
    if labels.is_empty() {
        return;
    }
    let Some(original) = parse(file.path, &unit.source, limits) else {
        return;
    };
    let trait_mode = matches!(&labels, ExpansionLabels::TraitMethods(_));
    let scopes = MacroScopes::new(file, &original, &unit.source, trait_mode, limits);
    let starts = line_starts(&unit.source);
    let mut work = limits.source_bytes_max();
    for observation in file.expansions.iter().take(limits.syntax_elements_max()) {
        if observation.names.len() > limits.syntax_elements_max() {
            continue;
        }
        let Some((site, associated)) = scopes.select(observation.site) else {
            continue;
        };
        let selected = observation.definition;
        let Some(definition) = definitions
            .get(selected.path.as_str())
            .and_then(|unit| unit.get(&selected.range))
        else {
            continue;
        };
        if selected.digest != definition.digest
            || text_at(&unit.source, site.name) != Some(definition.name.as_str())
        {
            continue;
        }
        let Some(left) = work.checked_sub(observation.expansion.len()) else {
            break;
        };
        work = left;
        // Engine expansion text has no file capture or revision key.
        let expansion_digest = FileDigest::of(observation.expansion.as_bytes());
        let owner = scopes.owner(&original, site.invocation, associated, existing, objects);
        let Some(owner) = owner else {
            continue;
        };
        let Ok(module) = SymbolFqdn::parse(owner.symbol.as_str()) else {
            continue;
        };
        if !module.matches_namespace(&publication.namespace) || module.language() != unit.language {
            continue;
        }
        let scope = ObservedScope {
            unit,
            owner,
            dependency: definition.namespace != &publication.namespace,
            definition,
            expansion_digest,
            starts: &starts,
            needs_type_witness: associated
                && objects
                    .get(&owner.symbol)
                    .is_some_and(|object| RustSymbolKind::Impl.matches(&object.kind.0)),
        };
        let Some((names, confirmed)) = expansion_candidates(
            file.path,
            &original,
            observation,
            &module,
            scope,
            (&labels, existing, objects, imports),
            limits,
        ) else {
            continue;
        };
        let observation = RustLspMacroItems {
            names: match labels {
                ExpansionLabels::Definitions => observation.names,
                ExpansionLabels::Foreign(..)
                | ExpansionLabels::Constants(_)
                | ExpansionLabels::TraitMethods(_) => &confirmed,
            },
            ..*observation
        };
        collect_names(output, names, &observation, &module, objects, scope);
    }
}

type ForeignLabels = BTreeMap<SourceRange, Option<foreign_declarations::Role>>;
type ExpansionCandidates = (BTreeMap<SourceRange, Candidate>, Vec<SourceRange>);

enum ExpansionLabels {
    Definitions,
    Foreign(ForeignLabels),
    Constants(constants::Labels),
    TraitMethods(BTreeMap<SourceRange, bool>),
}

impl ExpansionLabels {
    fn new(tokens: ExpansionTokens<'_>, limits: SyntaxLimits) -> Self {
        match tokens {
            ExpansionTokens::Definitions => Self::Definitions,
            ExpansionTokens::Foreign(tokens) => {
                Self::Foreign(foreign_declarations::labels(tokens, limits))
            }
            ExpansionTokens::Constants(tokens) => {
                Self::Constants(constants::labels(tokens, limits))
            }
            ExpansionTokens::TraitMethods(tokens) => {
                Self::TraitMethods(if tokens.len() > limits.syntax_elements_max() {
                    BTreeMap::new()
                } else {
                    unique_claims(tokens)
                })
            }
        }
    }

    fn is_empty(&self) -> bool {
        match self {
            Self::Definitions => false,
            Self::Foreign(labels) => labels.is_empty(),
            Self::Constants(labels) => labels.is_empty(),
            Self::TraitMethods(labels) => labels.is_empty(),
        }
    }
}

fn expansion_candidates(
    path: &ProjectPath,
    original: &SyntaxDocument,
    observation: &RustLspMacroItems<'_>,
    module: &SymbolFqdn,
    scope: ObservedScope<'_, '_>,
    inventory: (
        &ExpansionLabels,
        &[&PackageSymbol],
        &Objects<'_>,
        &foreign_declarations::ImportedOwners<'_>,
    ),
    limits: SyntaxLimits,
) -> Option<ExpansionCandidates> {
    let ObservedScope {
        unit,
        owner,
        dependency,
        definition,
        ..
    } = scope;
    let (labels, existing, objects, imports) = inventory;
    let site = &observation.site;
    let associated = owner.syntax_element_kind.as_deref() == Some(K::IMPL_ITEM);
    let local_scope = selected_in_scope(definition, original, site, owner, dependency, imports);
    let mut confirmed = Vec::new();
    let names = match labels {
        ExpansionLabels::Foreign(labels) => {
            if associated
                || dependency
                || (!local_scope
                    && (!imports.allows(definition, site, owner)
                        || local_macro_shadows(original, definition, site.invocation)))
            {
                return None;
            }
            foreign_declarations::confirm(
                foreign_declarations::candidates(
                    path,
                    &unit.source,
                    site.invocation,
                    observation.expansion,
                    limits,
                ),
                labels,
                &mut confirmed,
            )
        }
        ExpansionLabels::Constants(labels)
            if local_scope
                && !associated
                && !dependency
                && definition
                    .identity
                    .qualified_path()
                    .split_last()
                    .is_some_and(|(_, parent)| module.qualified_path().starts_with(parent)) =>
        {
            let owners = constants::Owners {
                module,
                existing,
                objects,
            };
            let names =
                constants::candidates(path, &unit.source, observation, labels, &owners, limits);
            confirmed.extend(names.keys().copied());
            names
        }
        ExpansionLabels::TraitMethods(labels)
            if local_scope
                && !dependency
                && owner.syntax_element_kind.as_deref() == Some(K::TRAIT_ITEM)
                && definition
                    .identity
                    .qualified_path()
                    .split_last()
                    .is_some_and(|(_, parent)| {
                        module.qualified_path().starts_with(parent)
                            && module.qualified_path().len() > parent.len()
                    }) =>
        {
            let names = trait_methods::candidates(
                path,
                &unit.source,
                observation,
                labels,
                owner.public,
                limits,
            );
            confirmed.extend(names.keys().copied());
            names
        }
        ExpansionLabels::Definitions if local_scope && associated && dependency => {
            associated_members::candidates(
                path,
                &unit.source,
                site.invocation,
                observation.expansion,
                limits,
            )
        }
        ExpansionLabels::Definitions if local_scope && !associated => candidates(
            path,
            &unit.source,
            site.invocation,
            observation.expansion,
            limits,
            true,
        ),
        _ => return None,
    };
    Some((names, confirmed))
}

struct MacroScopes {
    trait_mode: bool,
    modules: BTreeMap<SourceRange, RustLspMacroSite>,
    members: BTreeMap<SourceRange, RustLspMacroSite>,
    member_spans: BTreeSet<ByteRange>,
}

impl MacroScopes {
    fn new(
        file: &RustLspMacroFile<'_>,
        original: &SyntaxDocument,
        source: &str,
        trait_mode: bool,
        limits: SyntaxLimits,
    ) -> Self {
        let (modules, member_spans) = if trait_mode {
            (BTreeMap::new(), trait_methods::scopes(original))
        } else {
            let modules = sites(original, true, None);
            let member_spans = member_scopes(file, source, &modules, limits);
            (modules, member_spans)
        };
        let spans = if trait_mode {
            MemberScopes::traits(&member_spans)
        } else {
            MemberScopes::implementations(&member_spans)
        };
        let members = sites_in_members(original, spans);
        Self {
            trait_mode,
            modules,
            members,
            member_spans,
        }
    }

    fn select(&self, claimed: RustLspMacroSite) -> Option<(&RustLspMacroSite, bool)> {
        let associated = self.members.contains_key(&claimed.invocation);
        let site = self
            .modules
            .get(&claimed.invocation)
            .or_else(|| self.members.get(&claimed.invocation))
            .filter(|site| site.name == claimed.name)?;
        Some((site, associated))
    }

    fn owner<'a>(
        &self,
        original: &SyntaxDocument,
        invocation: SourceRange,
        associated: bool,
        existing: &[&'a PackageSymbol],
        objects: &Objects<'_>,
    ) -> Option<&'a PackageSymbol> {
        if self.trait_mode {
            trait_methods::owner(original, invocation, &self.member_spans, existing, objects)
        } else if associated {
            associated_members::owner(original, invocation, &self.member_spans, existing, objects)
        } else {
            module_owner(original, invocation, existing, objects)
        }
    }
}

fn sites_in_members(
    original: &SyntaxDocument,
    scopes: MemberScopes<'_>,
) -> BTreeMap<SourceRange, RustLspMacroSite> {
    if scopes.spans.is_empty() {
        return BTreeMap::new();
    }
    sites(original, true, Some(scopes))
}

fn member_scopes(
    file: &RustLspMacroFile<'_>,
    source: &str,
    module_items: &BTreeMap<SourceRange, RustLspMacroSite>,
    limits: SyntaxLimits,
) -> BTreeSet<ByteRange> {
    if file
        .expansions
        .iter()
        .any(|row| !module_items.contains_key(&row.site.invocation))
    {
        return associated_members::scopes(source, limits);
    }
    BTreeSet::new()
}

#[derive(Clone, Copy)]
struct ObservedScope<'a, 'line> {
    unit: &'a PackageSourceUnit,
    owner: &'a PackageSymbol,
    dependency: bool,
    definition: &'line Definition<'a>,
    expansion_digest: FileDigest,
    starts: &'line [usize],
    needs_type_witness: bool,
}

fn collect_names<'a>(
    output: &mut Observations<'a>,
    mut names: BTreeMap<SourceRange, Candidate>,
    observation: &RustLspMacroItems<'_>,
    module: &SymbolFqdn,
    objects: &Objects<'_>,
    scope: ObservedScope<'a, '_>,
) {
    let ObservedScope {
        unit,
        owner,
        dependency,
        definition,
        expansion_digest,
        starts,
        needs_type_witness,
    } = scope;
    let claimed = unique_claims(observation.names);
    for (&range, &unique) in &claimed {
        if range.start() <= observation.site.name.end() || !unique {
            continue;
        }
        let Some(name) = names.remove(&range) else {
            continue;
        };
        if name
            .variant_owner
            .as_ref()
            .is_some_and(|owner| !owner.confirmed(&claimed))
            || name
                .member_owner
                .is_some_and(|owner| claimed.get(&owner) != Some(&true))
        {
            continue;
        }
        let Some((symbol, parent)) = item_identity(module, &name.relative) else {
            continue;
        };
        let only_type_witness = if let Some(object) = objects.get(&symbol) {
            if !RustSymbolKind::nominal(name.kind.exact)
                || !RustSymbolKind::Impl.matches(&object.kind.0)
            {
                continue;
            }
            true
        } else {
            false
        };
        output
            .entry((dependency, symbol.clone()))
            .and_modify(|entry| *entry = None)
            .or_insert(Some(Observed {
                unit,
                owner,
                name,
                range,
                line: line_of(starts, range.start()),
                invocation: observation.site.invocation,
                definition: observation.definition.range,
                definition_unit: definition.unit,
                dependency_definition: dependency.then_some((
                    definition.revision,
                    definition.namespace,
                    definition.digest,
                )),
                expansion_digest,
                parent,
                symbol,
                only_type_witness,
                needs_type_witness,
            }));
    }
}

fn local_macro_shadows(
    original: &SyntaxDocument,
    definition: &Definition<'_>,
    invocation: SourceRange,
) -> bool {
    let symbols = original.facts().symbols();
    symbols.iter().any(|macro_symbol| {
        macro_symbol.syntax_element_kind == Some(K::MACRO_DEFINITION)
            && macro_symbol.name == definition.name
            && macro_symbol.item_range.end <= invocation.start()
            && macro_symbol.container.as_deref().is_none_or(|container| {
                symbols.iter().any(|module| {
                    RustSymbolKind::Module.matches(module.kind)
                        && module.qualified_name == container
                        && module
                            .body_range
                            .is_some_and(|range| range.encloses(bytes(invocation)))
                })
            })
    })
}

fn selected_in_scope(
    definition: &Definition<'_>,
    original: &SyntaxDocument,
    site: &RustLspMacroSite,
    owner: &PackageSymbol,
    dependency: bool,
    imports: &foreign_declarations::ImportedOwners<'_>,
) -> bool {
    let bare = site.name.start() == site.invocation.start();
    if dependency {
        return !bare || !local_macro_shadows(original, definition, site.invocation);
    }
    if !bare {
        return false;
    }
    imports.allows_textual(definition, site, owner)
}

fn retained_macro<'publication>(
    existing: &[&'publication PackageSymbol],
    definition: &SyntaxSymbol,
) -> Option<&'publication PackageSymbol> {
    let mut matches = existing.iter().copied().filter(|declaration| {
        declaration.syntax_element_kind.as_deref() == Some(K::MACRO_DEFINITION)
            && declaration.range.start == definition.item_range.start
            && declaration.range.end == definition.item_range.end
            && declaration.origin.source_kind == SourceKind::Authored
    });
    let known = matches.next()?;
    matches.next().is_none().then_some(known)
}

fn module_owner<'a>(
    original: &SyntaxDocument,
    invocation: SourceRange,
    existing: &[&'a PackageSymbol],
    objects: &BTreeMap<&SymbolFqdn, &Symbol>,
) -> Option<&'a PackageSymbol> {
    let nearest = original
        .facts()
        .symbols()
        .iter()
        .filter(|symbol| {
            RustSymbolKind::Module.matches(symbol.kind)
                && symbol
                    .body_range
                    .is_some_and(|body| body.encloses(bytes(invocation)))
        })
        .min_by_key(|symbol| symbol.item_range.end - symbol.item_range.start);
    let mut matches = existing.iter().copied().filter(|declaration| {
        if declaration.origin.source_kind != SourceKind::Authored
            || !objects
                .get(&declaration.symbol)
                .is_some_and(|object| object.kinds.contains(&SymbolKind::Module))
        {
            return false;
        }
        if let Some(nearest) = nearest {
            declaration.syntax_element_kind.as_deref() == Some(K::MOD_ITEM)
                && declaration.range.start == nearest.item_range.start
                && declaration.range.end == nearest.item_range.end
        } else {
            declaration.syntax_element_kind.as_deref() == Some(K::SOURCE_FILE)
        }
    });
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

fn item_identity(owner: &SymbolFqdn, relative: &[String]) -> Option<(SymbolFqdn, SymbolFqdn)> {
    let (item, parent) = relative.split_last()?;
    let parent_path = parent
        .iter()
        .cloned()
        .fold(owner.path().clone(), SymbolPath::child);
    let symbol = owner
        .with_path(&parent_path.clone().child(item.clone()))
        .ok()?;
    let parent = owner.with_path(&parent_path).ok()?;
    Some((symbol.clone(), parent.clone()))
}

fn records(
    publication: &PackagePublication,
    producer: &FactProducer,
    limits: ExactPackageLimits,
    output: Observations<'_>,
) -> Result<(Vec<Symbol>, Vec<PackageSymbol>, RustLspMacroAdmission), RiftError> {
    let mut known = publication
        .objects
        .iter()
        .filter_map(|row| row.fqdn.clone())
        .collect::<BTreeSet<_>>();
    let mut declarations = Vec::new();
    let mut objects = Vec::new();
    let mut report = RustLspMacroAdmission::default();
    let symbols = bound(limits.publication().symbols);
    let mut remaining = symbols.saturating_sub(publication.objects.len()).min(
        symbols
            .min(limits.declarations_max())
            .saturating_sub(publication.declarations.len()),
    );
    let (mut bytes_left, record_max) = limits.retained_source().map_or(
        (
            u64::MAX,
            u64::from(rift_protocol::index::PACKAGE_SOURCE_BYTES_MAX),
        ),
        |limit| {
            (
                limit.total_bytes_max.saturating_sub(
                    super::rust_lsp_declarations::retained_source_bytes(publication),
                ),
                u64::from(limit.record_bytes_max),
            )
        },
    );
    let admitted = ordered_records(output);
    let has_fields = admitted.iter().any(|row| row.name.variant_owner.is_some());
    let mut variant_anchors = retained_variant_anchors(publication, has_fields);
    let type_anchors = admitted
        .iter()
        .filter(|row| row.only_type_witness)
        .map(|row| (row.symbol.clone(), row.unit.unit.clone()))
        .collect::<BTreeSet<_>>();
    let mut member_anchors = BTreeSet::new();
    for row in admitted {
        if row.only_type_witness
            || !known.contains(&row.parent)
            || (row.needs_type_witness
                && RustSymbolKind::Function.matches(row.name.kind.exact)
                && !type_anchors.contains(&(row.parent.clone(), row.unit.unit.clone())))
            || row.name.variant_owner.as_ref().is_some_and(|owner| {
                !variant_anchors.contains(&(row.parent.clone(), row.unit.unit.clone(), owner.name))
            })
            || row.name.member_owner.is_some_and(|owner| {
                !member_anchors.contains(&(row.parent.clone(), row.unit.unit.clone(), owner))
            })
        {
            continue;
        }
        let length = row.range.end() - row.range.start();
        if remaining == 0 || length > record_max || length > bytes_left {
            report.dropped_at_limit += 1;
            continue;
        }
        if has_fields && RustSymbolKind::Variant.matches(row.name.kind.exact) {
            variant_anchors.insert((row.symbol.clone(), row.unit.unit.clone(), row.range));
        }
        if RustSymbolKind::Function.matches(row.name.kind.exact) {
            member_anchors.insert((row.symbol.clone(), row.unit.unit.clone(), row.range));
        }
        append(
            publication,
            producer,
            row,
            &mut declarations,
            &mut objects,
            &mut known,
        )?;
        remaining -= 1;
        bytes_left -= length;
    }
    report.admitted = declarations.len();
    Ok((objects, declarations, report))
}

fn ordered_records(output: Observations<'_>) -> Vec<Observed<'_>> {
    let local_symbols = output
        .keys()
        .take_while(|(dependency, _)| !dependency)
        .map(|(_, symbol)| symbol.clone())
        .collect::<BTreeSet<_>>();
    let mut admitted = output
        .into_iter()
        .filter_map(|((dependency, symbol), row)| {
            (!dependency || !local_symbols.contains(&symbol)).then_some((dependency, row?))
        })
        .collect::<Vec<_>>();
    // Existing local and dependency items keep capacity before associated members.
    admitted.sort_by_key(|(dependency, row)| {
        (
            *dependency,
            RustSymbolKind::Function.matches(row.name.kind.exact)
                || row.name.member_owner.is_some(),
            row.name.variant_owner.is_some(),
            row.name.member_owner.is_some(),
        )
    });
    admitted.into_iter().map(|(_, row)| row).collect()
}

fn retained_variant_anchors(
    publication: &PackagePublication,
    has_fields: bool,
) -> BTreeSet<(SymbolFqdn, PublishedUnitId, SourceRange)> {
    if !has_fields {
        return BTreeSet::new();
    }
    let variants = publication
        .objects
        .iter()
        .filter(|object| object.kinds.contains(&SymbolKind::Variant))
        .filter_map(|object| object.fqdn.as_ref())
        .collect::<BTreeSet<_>>();
    publication
        .declarations
        .iter()
        .filter_map(|declaration| {
            if declaration.origin.source_kind != SourceKind::Authored
                || declaration.syntax_element_kind.as_deref() != Some(K::IDENTIFIER)
                || !variants.contains(&declaration.symbol)
            {
                return None;
            }
            let range = SourceRange::new(declaration.range.start, declaration.range.end).ok()?;
            Some((declaration.symbol.clone(), declaration.unit.clone(), range))
        })
        .collect()
}

fn append(
    publication: &PackagePublication,
    producer: &FactProducer,
    row: Observed<'_>,
    declarations: &mut Vec<PackageSymbol>,
    objects: &mut Vec<Symbol>,
    known: &mut BTreeSet<SymbolFqdn>,
) -> Result<(), RiftError> {
    let mut declaration = PackageSymbol {
        symbol: row.symbol.clone(),
        origin: row.owner.origin.clone(),
        unit: row.unit.unit.clone(),
        range: TextRange {
            start: row.range.start(),
            end: row.range.end(),
        },
        syntax_element_kind: Some(
            if RustSymbolKind::ParameterBinding.matches(row.name.kind.exact)
                && RustKeyword::SelfValue.matches(&row.name.name)
            {
                K::SELF_VALUE
            } else {
                K::IDENTIFIER
            }
            .to_owned(),
        ),
        line: row.line,
        signature_indices: Vec::new(),
        type_indices: Vec::new(),
        documentation_indices: Vec::new(),
        source: row.name.name.clone(),
        source_complete: true,
        public: row.name.visibility.as_deref() == Some(RustKeyword::PUB),
        digest: Digest(String::new()),
    };
    declaration.digest = digest_of(&declaration, &publication.namespace)?;
    known.insert(row.symbol.clone());
    let mut kinds = row.name.kind.kinds.to_vec();
    if declaration.public {
        kinds.push(SymbolKind::Public);
    }
    let mut provenance = serde_json::json!({
        "producer": producer,
        "invocation": [row.invocation.start(), row.invocation.end()],
        "definition": [row.definition.start(), row.definition.end()],
        "definition_unit": row.definition_unit.unit,
        "expansion_digest": row.expansion_digest.as_bytes(),
    });
    if let Some((revision, namespace, digest)) = row.dependency_definition {
        provenance["dependency_definition"] = serde_json::json!({
            "revision": revision,
            "origin": namespace.registry().map(rift_protocol::identity::ReleaseOrigin::from),
            "source_digest": digest.as_bytes(),
        });
    }
    objects.push(Symbol {
        registry: publication.namespace.registry(),
        fqdn: Some(row.symbol),
        language: row.unit.language.clone(),
        name: row.name.name,
        kind: ExactKind(row.name.kind.exact.to_owned()),
        kinds,
        origin: row.owner.origin.clone(),
        container: Some(row.parent),
        modifiers: Vec::new(),
        visibility: row.name.visibility,
        types: Vec::new(),
        signatures: Vec::new(),
        documentation: Vec::new(),
        extensions: Extensions(BTreeMap::from([(
            ExtensionKey("org.lsp.rust-macro-name".to_owned()),
            ExtensionValue { data: provenance },
        )])),
        document_local: false,
    });
    declarations.push(declaration);
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::test_capture::static_digest;
    use rift_protocol::producer::{ProducerName, ProducerRevision};
    use rift_syntax::ShippedLanguage;

    use super::*;
    use crate::analyzer::fixture;

    const SOURCE: &str = r"
pub mod api {
    macro_rules! define_type {
        ($name:ident $(,)?) => { pub struct $name { generated: u8 } };
    }
    define_type!(Produced);
    pub fn make() -> Produced { Produced { generated: 7 } }
}";
    const MANIFEST: &str = "[package]\nname='beacon'\nversion='1.0.0'\nedition='2024'\n";

    #[test]
    fn static_expansion_owns_a_single_identifier_macro_before_admission() {
        let source: &'static String = Box::leak(Box::new(
            SOURCE.replace("($name:ident $(,)?)", "($name:ident)"),
        ));
        let path = ProjectPath::new("src/lib.rs").expect("fixture path");
        let syntax = SyntaxLimits::DEFAULT;
        let digest = static_digest(source);
        let sites = PackageAnalyzer::rust_lsp_macro_sites(&path, source, syntax);
        assert_eq!(sites.len(), 1);
        let site = sites[0];
        let names = PackageAnalyzer::rust_lsp_macro_name_sites(
            &path,
            source,
            site.invocation,
            EXPANSION,
            syntax,
        );
        assert_eq!(names.len(), 1);
        let definition = source.find("define_type").expect("macro is written");
        let definition_range =
            SourceRange::new(definition as u64, (definition + "define_type".len()) as u64)
                .expect("macro definition range");
        let observation = RustLspMacroItems {
            site,
            definition: RustLspMacroDefinition {
                path: &path,
                digest,
                range: definition_range,
            },
            expansion: EXPANSION,
            names: &names,
        };
        let base = authored_macro_fixture(vec![("src/lib.rs", source.as_str())]);
        let producer = FactProducer {
            name: ProducerName::parse("rust-analyzer").expect("fixture producer"),
            revision: ProducerRevision::parse("1").expect("fixture producer revision"),
        };
        let mut combined = base.clone();
        let report = PackageAnalyzer::admit_rust_lsp_macro_items(
            &mut combined,
            &[RustLspMacroFile {
                path: &path,
                digest,
                expansions: &[observation],
            }],
            &producer,
            ExactPackageLimits::new(1024, 2 * 1024 * 1024),
        )
        .expect("typed admission");
        assert_eq!(report.admitted, 0);
        assert_eq!(combined, base);
        let identities = combined
            .objects
            .iter()
            .filter_map(|object| object.fqdn.as_ref())
            .collect::<Vec<_>>();
        assert_eq!(
            identities.len(),
            identities.iter().collect::<BTreeSet<_>>().len(),
            "no duplicate objects"
        );
        assert_static_expansion(&combined, source, definition_range);
    }

    /// Asserts one statically expanded struct and field, their provenance, and the field write.
    fn assert_static_expansion(
        combined: &PackagePublication,
        source: &str,
        definition_range: SourceRange,
    ) {
        let unit = combined
            .units
            .iter()
            .find(|unit| unit.path.0 == "src/lib.rs")
            .expect("library unit");
        let invocation = source.find("define_type!(Produced)").expect("invocation") as u64;
        for suffix in ["/api#Produced", "/api#Produced/generated"] {
            let contributions = combined
                .declarations
                .iter()
                .filter(|row| row.symbol.as_str().ends_with(suffix))
                .collect::<Vec<_>>();
            assert_eq!(contributions.len(), 1, "one contribution for {suffix}");
            let object = combined
                .objects
                .iter()
                .find(|object| object.fqdn.as_ref() == Some(&contributions[0].symbol))
                .expect("generated object");
            assert!(
                !object
                    .extensions
                    .0
                    .contains_key(&ExtensionKey("org.lsp.rust-macro-name".to_owned()))
            );
            assert_eq!(
                object.extensions.0
                    [&ExtensionKey(crate::analyzer::module::RUST_MACRO_EXPANSION.to_owned())]
                    .data,
                serde_json::json!({
                    "invocation": [invocation, invocation + "define_type!(Produced)".len() as u64],
                    "definition": [definition_range.start(), definition_range.end()],
                    "definition_unit": unit.unit,
                })
            );
        }
        let written = source.find("generated: 7").expect("field use") as u64;
        let field_edges = combined
            .edges
            .iter()
            .filter(|edge| edge.to.as_str().ends_with("/api#Produced/generated"))
            .filter(|edge| edge.kinds != [rift_protocol::read::EdgeKind::Contains])
            .map(|edge| {
                let range = &edge.occurrence.as_ref().expect("written use").range;
                (
                    edge.kinds.clone(),
                    edge.from.as_str().to_owned(),
                    range.start,
                    range.end,
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(field_edges.len(), 1);
        assert_eq!(field_edges[0].0, [rift_protocol::read::EdgeKind::Writes]);
        assert!(field_edges[0].1.ends_with("/api#make"));
        assert_eq!(
            (field_edges[0].2, field_edges[0].3),
            (written, written + "generated".len() as u64)
        );
        combined
            .validate_facts()
            .expect("valid combined publication");
    }
    const EXPANSION: &str = "pub struct Produced { generated: u8 }\nfn damaged() { let =; }";

    #[test]
    fn local_expansion_keeps_the_authored_name_and_refuses_unproved_names() {
        let path = ProjectPath::new("src/lib.rs").expect("fixture path");
        let syntax = SyntaxLimits::DEFAULT;
        let digest = static_digest(SOURCE);
        let sites = PackageAnalyzer::rust_lsp_macro_sites(&path, SOURCE, syntax);
        assert_eq!(sites.len(), 1);
        let site = sites[0];
        let names = PackageAnalyzer::rust_lsp_macro_name_sites(
            &path,
            SOURCE,
            site.invocation,
            EXPANSION,
            syntax,
        );
        assert_eq!(names.len(), 1);
        assert_eq!(text_at(SOURCE, names[0]), Some("Produced"));
        let definition = SOURCE.find("define_type").expect("macro is written");
        let definition =
            SourceRange::new(definition as u64, (definition + "define_type".len()) as u64)
                .expect("macro definition range");
        let observation = RustLspMacroItems {
            site,
            definition: RustLspMacroDefinition {
                path: &path,
                digest,
                range: definition,
            },
            expansion: EXPANSION,
            names: &names,
        };
        let base = authored_macro_fixture(vec![("src/lib.rs", SOURCE)]);
        let producer = FactProducer {
            name: ProducerName::parse("rust-analyzer").expect("fixture producer"),
            revision: ProducerRevision::parse("1").expect("fixture producer revision"),
        };
        let apply = |publication: &mut PackagePublication, digest, observation, limits| {
            PackageAnalyzer::admit_rust_lsp_macro_items(
                publication,
                &[RustLspMacroFile {
                    path: &path,
                    digest,
                    expansions: &[observation],
                }],
                &producer,
                limits,
            )
            .expect("typed admission")
        };
        let limits = ExactPackageLimits::new(1024, 2 * 1024 * 1024);
        let mut accepted = base.clone();
        assert_eq!(
            apply(&mut accepted, digest, observation, limits).admitted,
            1
        );
        assert_authored_contribution(&accepted, &base, names[0]);
        assert_eq!(
            apply(&mut accepted, digest, observation, limits).admitted,
            0
        );

        let mut refused = base.clone();
        assert_eq!(
            apply(&mut refused, static_digest("other"), observation, limits).admitted,
            0
        );
        let mut refused_observation = |observation| {
            assert_eq!(apply(&mut refused, digest, observation, limits).admitted, 0);
        };
        let duplicates = [names[0], names[0]];
        let duplicate = RustLspMacroItems {
            names: &duplicates,
            ..observation
        };
        refused_observation(duplicate);
        let wrong_macro = RustLspMacroItems {
            definition: RustLspMacroDefinition {
                range: site.name,
                ..observation.definition
            },
            ..observation
        };
        refused_observation(wrong_macro);
        let malformed_owner = RustLspMacroItems {
            expansion: "pub struct Produced { generated: }",
            ..observation
        };
        refused_observation(malformed_owner);
        let bound = limits
            .with_declarations(u32::try_from(base.declarations.len()).expect("fixture bound"))
            .expect("positive bound");
        assert_eq!(
            apply(&mut refused, digest, observation, bound).dropped_at_limit,
            1
        );
        assert_eq!(refused, base);
    }
    #[test]
    fn selected_cross_file_macro_requires_the_exact_ancestor_definition() {
        const MACRO: &str = "macro_rules! declare_type { ($name:ident) => { pub struct $name; }; }";
        const INVOCATION: &str = "declare_type!(Produced);";
        let source: &'static String =
            Box::leak(Box::new(format!("{MACRO}\npub mod api; pub mod sibling;")));
        let root = ProjectPath::new("src/lib.rs").expect("root path");
        let child = ProjectPath::new("src/api.rs").expect("invocation path");
        let sibling = ProjectPath::new("src/sibling.rs").expect("other module path");
        let limits = ExactPackageLimits::new(16, 2 * 1024 * 1024);
        let macro_name_start =
            u64::try_from(MACRO.find("declare_type").expect("macro name")).expect("offset fits");
        let macro_name =
            SourceRange::new(macro_name_start, macro_name_start + 12).expect("definition range");
        let site = PackageAnalyzer::rust_lsp_macro_sites(&child, INVOCATION, limits.syntax())[0];
        let expansion = "pub struct Produced;";
        let names = PackageAnalyzer::rust_lsp_macro_name_sites(
            &child,
            INVOCATION,
            site.invocation,
            expansion,
            limits.syntax(),
        );
        let producer = FactProducer {
            name: ProducerName::parse("rust-analyzer").expect("producer"),
            revision: ProducerRevision::parse("1").expect("producer revision"),
        };
        let base = authored_macro_fixture(vec![
            ("src/lib.rs", source),
            ("src/api.rs", INVOCATION),
            ("src/sibling.rs", MACRO),
        ]);
        for (path, digest, accepted) in [
            (&root, static_digest(source), 1),
            (&root, static_digest("changed"), 0),
            (&sibling, static_digest(MACRO), 0),
        ] {
            let mut publication = base.clone();
            let report = PackageAnalyzer::admit_rust_lsp_macro_items(
                &mut publication,
                &[RustLspMacroFile {
                    path: &child,
                    digest: static_digest(INVOCATION),
                    expansions: &[RustLspMacroItems {
                        site,
                        definition: RustLspMacroDefinition {
                            path,
                            digest,
                            range: macro_name,
                        },
                        expansion,
                        names: &names,
                    }],
                }],
                &producer,
                limits,
            )
            .expect("bounded admission");
            assert_eq!(report.admitted, accepted);
            if accepted == 1 {
                assert_authored_contribution(&publication, &base, names[0]);
            } else {
                assert_eq!(publication, base);
            }
        }
    }

    const VARIANT_SOURCE: &str = r"
macro_rules! describe {
    (pub enum $name:ident<$l:lifetime> {
        $($variant:ident { $field:ident : $ty:ty } : [$inputs:expr] => [$outputs:expr]),*
    }) => {
        pub enum $name<$l> { $($variant { $field: $ty, generated: u8 }),* }
    };
}
describe! {
    pub enum Node<'a> {
        Leaf { value: &'a str } : [generated] => [1],
        Branch { value: u16 } : [0] => [1]
    }
}";
    const VARIANT_EXPANSION: &str = r"
pub enum Node<'a> {
    Leaf { value: &'a str, generated: u8 },
    Branch { value: u16, generated: u8 }
}";

    #[test]
    fn variant_field_proof_requires_original_group_and_confirmed_owner() {
        let path = ProjectPath::new("src/lib.rs").expect("fixture path");
        let limits = SyntaxLimits::DEFAULT;
        let source = VARIANT_SOURCE;
        let site = PackageAnalyzer::rust_lsp_macro_sites(&path, source, limits)[0];
        let fields = |confirmed| {
            PackageAnalyzer::rust_lsp_macro_variant_field_sites(
                &path,
                source,
                site.invocation,
                VARIANT_EXPANSION,
                limits,
                confirmed,
            )
        };
        let names = PackageAnalyzer::rust_lsp_macro_name_sites(
            &path,
            source,
            site.invocation,
            VARIANT_EXPANSION,
            limits,
        );
        assert_eq!(
            names
                .iter()
                .filter_map(|&name| text_at(source, name))
                .collect::<Vec<_>>(),
            ["Node", "Leaf", "Branch"]
        );
        assert!(fields(&names[..1]).is_empty());
        assert_eq!(fields(&names[..2]).len(), 1);
        assert_eq!(fields(&names).len(), 2);
        assert_eq!(fields(&[names[0], names[1], names[1], names[2]]).len(), 1);

        for malformed in ["value: u16, value: u16", "value: "] {
            let source = source.replace("value: u16", malformed);
            let site = PackageAnalyzer::rust_lsp_macro_sites(&path, &source, limits)[0];
            let confirmed = PackageAnalyzer::rust_lsp_macro_name_sites(
                &path,
                &source,
                site.invocation,
                VARIANT_EXPANSION,
                limits,
            );
            let remaining = PackageAnalyzer::rust_lsp_macro_variant_field_sites(
                &path,
                &source,
                site.invocation,
                VARIANT_EXPANSION,
                limits,
                &confirmed,
            );
            assert_eq!(remaining.len(), 1);
            assert_eq!(text_at(&source, remaining[0]), Some("value"));
            assert!(remaining[0].start() < confirmed[2].start());
        }
    }

    #[test]
    fn local_expansion_keeps_repeated_field_names_under_their_written_variants() {
        let path = ProjectPath::new("src/lib.rs").expect("fixture path");
        let limits = ExactPackageLimits::new(1024, 2 * 1024 * 1024);
        let site = PackageAnalyzer::rust_lsp_macro_sites(&path, VARIANT_SOURCE, limits.syntax())[0];
        let mut names = PackageAnalyzer::rust_lsp_macro_name_sites(
            &path,
            VARIANT_SOURCE,
            site.invocation,
            VARIANT_EXPANSION,
            limits.syntax(),
        );
        names.extend(PackageAnalyzer::rust_lsp_macro_variant_field_sites(
            &path,
            VARIANT_SOURCE,
            site.invocation,
            VARIANT_EXPANSION,
            limits.syntax(),
            &names,
        ));
        let definition = VARIANT_SOURCE.find("describe").expect("macro name");
        let definition = u64::try_from(definition).expect("source offset");
        let digest = static_digest(VARIANT_SOURCE);
        let observation = RustLspMacroItems {
            site,
            definition: RustLspMacroDefinition {
                path: &path,
                digest,
                range: SourceRange::new(definition, definition + 8).expect("macro range"),
            },
            expansion: VARIANT_EXPANSION,
            names: &names,
        };
        let producer = FactProducer {
            name: ProducerName::parse("rust-analyzer").expect("producer"),
            revision: ProducerRevision::parse("1").expect("revision"),
        };
        let base = authored_macro_fixture(vec![("src/lib.rs", VARIANT_SOURCE)]);
        let apply = |publication: &mut PackagePublication, observation, limits| {
            PackageAnalyzer::admit_rust_lsp_macro_items(
                publication,
                &[RustLspMacroFile {
                    path: &path,
                    digest,
                    expansions: &[observation],
                }],
                &producer,
                limits,
            )
            .expect("bounded scoped field admission")
        };

        let mut complete = base.clone();
        assert_eq!(apply(&mut complete, observation, limits).admitted, 5);
        assert_variant_field_publication(&complete);

        let mut capped = base.clone();
        let bound = limits
            .with_declarations(u32::try_from(base.declarations.len() + 3).expect("fixture count"))
            .expect("fixture bound");
        let report = apply(&mut capped, observation, bound);
        assert_eq!((report.admitted, report.dropped_at_limit), (3, 2));
        assert!(
            capped
                .declarations
                .iter()
                .any(|row| row.symbol.as_str().ends_with("#Node/Leaf"))
        );
        assert!(
            capped
                .declarations
                .iter()
                .any(|row| row.symbol.as_str().ends_with("#Node/Branch"))
        );
        assert_eq!(apply(&mut capped, observation, limits).admitted, 2);
        assert_eq!(capped, complete);

        let mut incomplete = base.clone();
        let subset = names
            .iter()
            .copied()
            .filter(|&name| text_at(VARIANT_SOURCE, name) != Some("Branch"))
            .collect::<Vec<_>>();
        assert_eq!(
            apply(
                &mut incomplete,
                RustLspMacroItems {
                    names: &subset,
                    ..observation
                },
                limits
            )
            .admitted,
            3
        );
        assert!(
            incomplete
                .declarations
                .iter()
                .all(|row| !row.symbol.as_str().contains("#Node/Branch"))
        );
    }

    fn assert_variant_field_publication(complete: &PackagePublication) {
        for (variant, written) in [("Leaf", "value: &'a str"), ("Branch", "value: u16")] {
            let start = u64::try_from(VARIANT_SOURCE.find(written).expect("written field"))
                .expect("source offset");
            let suffix = format!("#Node/{variant}/value");
            let field = complete
                .declarations
                .iter()
                .find(|row| row.symbol.as_str().ends_with(&suffix))
                .expect("variant field declaration");
            assert_eq!(field.source, "value");
            assert_eq!((field.range.start, field.range.end), (start, start + 5));
            assert!(field.signature_indices.is_empty());
        }
        assert!(
            complete
                .declarations
                .iter()
                .all(|row| !row.symbol.as_str().ends_with("/generated"))
        );
        complete.validate_facts().expect("validated publication");
    }

    const DEPENDENCY_SOURCE: &str = r"
#[macro_export]
macro_rules! define { ($name:ident) => { pub struct $name; }; }
";
    const CONSUMER_SOURCE: &str = r"
use support::define;
define!(Bare);
support::define!(Qualified);
pub mod shadow {
    macro_rules! define { ($name:ident $(,)?) => { pub struct $name; }; }
    define!(Shadowed);
    support::define!(StillQualified);
}
";

    struct DependencyCase {
        base: PackagePublication,
        dependency: PackagePublication,
        unit: ProjectPath,
        locator: ProjectPath,
        limits: ExactPackageLimits,
    }

    impl DependencyCase {
        fn new() -> Self {
            Self::with_package("support", "crates.io")
        }

        fn with_package(name: &str, registry: &str) -> Self {
            let mut package = fixture::identity();
            package.name = name.to_owned();
            package.registry = registry.to_owned();
            let owner = package.namespace().expect("fixture owner");
            let origin = fixture::origin(&package);
            let language = fixture::language(ShippedLanguage::Rust);
            let unit = ProjectPath::new("src/lib.rs").expect("fixture unit");
            let manifest = ProjectPath::new("Cargo.toml").expect("fixture manifest");
            let manifest_source =
                format!("[package]\nname='{name}'\nversion='1.0.0'\nedition='2024'\n");
            let metadata = [crate::PackageSource::new(&manifest, &manifest_source)
                .with_file_digest(crate::test_capture::digest(&manifest_source))];
            let sources = [crate::PackageSource::new(&unit, DEPENDENCY_SOURCE)
                .with_file_digest(static_digest(DEPENDENCY_SOURCE))];
            let limits = ExactPackageLimits::new(8, 16_384);
            let input = crate::ExactPackageInput::new(&owner, &language, &origin, &sources, limits)
                .expect("checked dependency input")
                .with_framework_context(&metadata, &[])
                .expect("checked dependency metadata");
            let dependency = PackageAnalyzer::analyze_with_syntax(input, 1, |_| None)
                .expect("authored dependency")
                .publication()
                .clone();
            Self {
                base: authored_macro_fixture(vec![("src/lib.rs", CONSUMER_SOURCE)]),
                dependency,
                unit,
                locator: ProjectPath::new("support/src/lib.rs").expect("engine locator"),
                limits,
            }
        }

        fn authority(&self) -> RustLspMacroDependency<'_> {
            RustLspMacroDependency {
                locator: &self.locator,
                unit: &self.unit,
                publication: &self.dependency,
            }
        }

        fn observe(
            &self,
            dependencies: &[RustLspMacroDependency<'_>],
            digest: FileDigest,
            limits: ExactPackageLimits,
            select_local: bool,
        ) -> PackagePublication {
            let sites = PackageAnalyzer::rust_lsp_dependency_macro_sites(
                &self.unit,
                CONSUMER_SOURCE,
                limits.syntax(),
            );
            assert_eq!(sites.len(), 4);
            assert_eq!(PackageAnalyzer::rust_lsp_macro_sites(
                &self.unit, CONSUMER_SOURCE, limits.syntax(),
            ).len(), 2);
            let generated = [
                "pub struct Bare;",
                "pub struct Qualified;",
                "pub struct Shadowed;",
                "pub struct StillQualified;",
            ];
            let names = sites
                .iter()
                .zip(generated)
                .map(|(site, expansion)| {
                    let names = PackageAnalyzer::rust_lsp_macro_name_sites(
                        &self.unit,
                        CONSUMER_SOURCE,
                        site.invocation,
                        expansion,
                        limits.syntax(),
                    );
                    assert_eq!(names.len(), 1);
                    names
                })
                .collect::<Vec<_>>();
            let start = DEPENDENCY_SOURCE.find("define").expect("export name") as u64;
            let mut observations = sites
                .iter()
                .copied()
                .zip(generated)
                .zip(&names)
                .map(|((site, expansion), names)| RustLspMacroItems {
                    site,
                    definition: RustLspMacroDefinition {
                        path: &self.locator,
                        digest,
                        range: SourceRange::new(start, start + 6).expect("export range"),
                    },
                    expansion,
                    names,
                })
                .collect::<Vec<_>>();
            if select_local {
                let local = CONSUMER_SOURCE
                    .find("macro_rules! define")
                    .expect("shadowing macro") as u64
                    + 13;
                observations.push(RustLspMacroItems {
                    definition: RustLspMacroDefinition {
                        path: &self.unit,
                        digest: static_digest(CONSUMER_SOURCE),
                        range: SourceRange::new(local, local + 6).expect("local macro range"),
                    },
                    ..observations[2]
                });
            }
            let producer = FactProducer {
                name: ProducerName::parse("rust-analyzer").expect("fixture producer"),
                revision: ProducerRevision::parse("1").expect("fixture revision"),
            };
            let mut result = self.base.clone();
            PackageAnalyzer::admit_rust_lsp_macro_items_with_dependencies(
                &mut result,
                &[RustLspMacroFile {
                    path: &self.unit,
                    digest: static_digest(CONSUMER_SOURCE),
                    expansions: &observations,
                }],
                dependencies,
                &producer,
                limits,
            )
            .expect("checked macro admissions");
            result
        }
    }

    #[test]
    fn dependency_macro_names_keep_consumer_identity_and_definition_provenance() {
        let fixture = DependencyCase::new();
        let digest = static_digest(DEPENDENCY_SOURCE);
        let accepted = fixture.observe(&[fixture.authority()], digest, fixture.limits, true);
        for name in ["Bare", "Qualified", "StillQualified", "Shadowed"] {
            let declaration = accepted
                .declarations
                .iter()
                .find(|row| row.source == name)
                .expect("authored macro name");
            assert!(declaration.unit.as_str().contains("/beacon/~/src/lib.rs"));
            let object = accepted
                .objects
                .iter()
                .find(|object| object.fqdn.as_ref() == Some(&declaration.symbol))
                .expect("consumer object");
            let provenance =
                &object.extensions.0[&ExtensionKey("org.lsp.rust-macro-name".to_owned())].data;
            let expected_owner = if name == "Shadowed" {
                "beacon"
            } else {
                "support"
            };
            assert!(
                provenance["definition_unit"]
                    .as_str()
                    .expect("definition provenance")
                    .ends_with(&format!("/{expected_owner}/~/src/lib.rs"))
            );
            if name == "Shadowed" {
                assert!(provenance.get("dependency_definition").is_none());
            } else {
                assert_eq!(
                    provenance["dependency_definition"],
                    serde_json::json!({
                        "revision": fixture.dependency.revision,
                        "origin": fixture.dependency.namespace.registry().map(rift_protocol::identity::ReleaseOrigin::from),
                        "source_digest": digest.as_bytes(),
                    })
                );
            }
        }
        assert_eq!(
            accepted.declarations.len(),
            fixture.base.declarations.len() + 4
        );
        assert_eq!(accepted.edges, fixture.base.edges);
        accepted
            .validate_facts()
            .expect("published source and owned identities");
        let dependency_only =
            fixture.observe(&[fixture.authority()], digest, fixture.limits, false);
        assert_eq!(
            dependency_only.declarations.len(),
            fixture.base.declarations.len() + 3
        );
        assert!(
            dependency_only
                .declarations
                .iter()
                .all(|row| row.source != "Shadowed")
        );
    }

    #[test]
    fn dependency_macro_definitions_keep_the_registry_when_coordinates_match() {
        let fixture = DependencyCase::with_package("beacon", "mirror.example");
        let digest = static_digest(DEPENDENCY_SOURCE);
        let accepted = fixture.observe(&[fixture.authority()], digest, fixture.limits, true);
        assert_eq!(
            accepted.declarations.len(),
            fixture.base.declarations.len() + 4
        );
        let qualified = accepted
            .objects
            .iter()
            .find(|object| object.name == "Qualified")
            .expect("macro from the selected registry");
        let proof =
            &qualified.extensions.0[&ExtensionKey("org.lsp.rust-macro-name".to_owned())].data;
        assert_eq!(
            proof["dependency_definition"]["revision"],
            serde_json::json!(fixture.dependency.revision)
        );
        assert_eq!(qualified.registry, fixture.base.namespace.registry());
    }

    #[test]
    fn dependency_definition_refusals_and_caps_preserve_local_macro_names() {
        let fixture = DependencyCase::new();
        let digest = static_digest(DEPENDENCY_SOURCE);
        let local = fixture.observe(&[], digest, fixture.limits, true);
        assert_eq!(
            local.declarations.len(),
            fixture.base.declarations.len() + 1
        );
        for (dependencies, asserted_digest) in [
            (vec![fixture.authority(), fixture.authority()], digest),
            (vec![fixture.authority()], static_digest("changed")),
            (
                vec![RustLspMacroDependency {
                    locator: &fixture.unit,
                    ..fixture.authority()
                }],
                digest,
            ),
        ] {
            assert_eq!(
                fixture.observe(&dependencies, asserted_digest, fixture.limits, true),
                local
            );
        }
        let limits = fixture
            .limits
            .with_declarations(
                u32::try_from(fixture.base.declarations.len() + 1)
                    .expect("fixture declaration count"),
            )
            .expect("one supplemental record");
        assert_eq!(
            fixture.observe(&[fixture.authority()], digest, limits, true),
            local
        );
    }

    const MEMBERS_SOURCE: &str = r"
use support::define;
pub struct First;
pub struct Second;
impl First {
    define! {
        #[doc = stringify!(score)]
        fn score(&self, amount: u32) -> u32;
    }
}
impl First {
    support::define!(fn check(&self, delta: u32) -> u32;);
}
impl Second {
    support::define!(fn score(&self, ticket: u32) -> u32;);
}
trait Other {}
impl Other for First {
    support::define!(fn refused(&self););
}
mod shadow {
    pub struct Third;
    macro_rules! define { ($name:ident) => { pub struct $name; }; }
    impl Third { define!(fn refused(&self);); }
}
";

    const MEMBER_EXPANSIONS: [&str; 4] = [
        "pub fn score(&self, amount: u32) -> u32 { amount }",
        "pub fn check(&self, delta: u32) -> u32 { delta }",
        "pub fn score(&self, ticket: u32) -> u32 { ticket }",
        "pub fn refused(&self) {}",
    ];

    struct MemberFixture {
        dependency: DependencyCase,
        publication: PackagePublication,
        sites: Vec<RustLspMacroSite>,
        names: Vec<Vec<SourceRange>>,
        definition: SourceRange,
    }

    impl MemberFixture {
        fn new() -> Self {
            let dependency = DependencyCase::new();
            let sites = PackageAnalyzer::rust_lsp_dependency_macro_member_sites(
                &dependency.unit,
                MEMBERS_SOURCE,
                dependency.limits.syntax(),
            );
            assert_eq!(
                sites.len(),
                4,
                "trait implementations remain outside this route"
            );
            let names = sites
                .iter()
                .zip(MEMBER_EXPANSIONS)
                .map(|(site, expansion)| {
                    PackageAnalyzer::rust_lsp_macro_member_name_sites(
                        &dependency.unit,
                        MEMBERS_SOURCE,
                        site.invocation,
                        expansion,
                        dependency.limits.syntax(),
                    )
                })
                .collect::<Vec<_>>();
            assert_eq!(names.iter().map(Vec::len).collect::<Vec<_>>(), [3, 3, 3, 2]);
            let start = u64::try_from(DEPENDENCY_SOURCE.find("define").expect("export"))
                .expect("export byte position");
            Self {
                dependency,
                publication: authored_macro_fixture(vec![("src/lib.rs", MEMBERS_SOURCE)]),
                sites,
                names,
                definition: SourceRange::new(start, start + 6).expect("export name"),
            }
        }

        fn collect(
            &self,
            dependencies: &[RustLspMacroDependency<'_>],
            limits: ExactPackageLimits,
        ) -> PackagePublication {
            let observations = self
                .sites
                .iter()
                .copied()
                .zip(MEMBER_EXPANSIONS)
                .zip(&self.names)
                .map(|((site, expansion), names)| RustLspMacroItems {
                    site,
                    definition: RustLspMacroDefinition {
                        path: &self.dependency.locator,
                        digest: static_digest(DEPENDENCY_SOURCE),
                        range: self.definition,
                    },
                    expansion,
                    names,
                })
                .collect::<Vec<_>>();
            let mut result = self.publication.clone();
            PackageAnalyzer::admit_rust_lsp_macro_items_with_dependencies(
                &mut result,
                &[RustLspMacroFile {
                    path: &self.dependency.unit,
                    digest: static_digest(MEMBERS_SOURCE),
                    expansions: &observations,
                }],
                dependencies,
                &FactProducer {
                    name: ProducerName::parse("rust-analyzer").expect("producer"),
                    revision: ProducerRevision::parse("1").expect("revision"),
                },
                limits,
            )
            .expect("checked macro members");
            result
        }
    }

    #[test]
    fn dependency_impl_members_keep_written_type_scope_and_parameters() {
        let fixture = MemberFixture::new();
        let result = fixture.collect(&[fixture.dependency.authority()], fixture.dependency.limits);
        for (relative, argument) in [
            ("#First/score", "amount"),
            ("#First/check", "delta"),
            ("#Second/score", "ticket"),
        ] {
            let method = result
                .declarations
                .iter()
                .find(|row| row.symbol.as_str().ends_with(relative))
                .expect("written method declaration");
            let names = [
                format!("{relative}/self%23parameter0"),
                format!("{relative}/{argument}%23parameter0"),
            ];
            for name in names {
                let object = result
                    .objects
                    .iter()
                    .find(|row| {
                        row.fqdn
                            .as_ref()
                            .is_some_and(|symbol| symbol.as_str().ends_with(&name))
                    })
                    .expect("written parameter");
                assert_eq!(object.container.as_ref(), Some(&method.symbol));
            }
            let start = usize::try_from(method.range.start).expect("source offset");
            assert!(MEMBERS_SOURCE[..start].ends_with("fn "));
        }
        assert_eq!(
            result.declarations.len(),
            fixture.publication.declarations.len() + 9
        );
        assert_eq!(result.edges, fixture.publication.edges);
        result
            .validate_facts()
            .expect("checked owners and source witnesses");
    }

    #[test]
    fn dependency_impl_members_refuse_missing_authority_and_uncorroborated_parameters() {
        let mut fixture = MemberFixture::new();
        assert_eq!(
            fixture.collect(&[], fixture.dependency.limits),
            fixture.publication
        );
        assert_eq!(
            fixture.collect(
                &[
                    fixture.dependency.authority(),
                    fixture.dependency.authority()
                ],
                fixture.dependency.limits,
            ),
            fixture.publication
        );
        let count = u32::try_from(fixture.publication.declarations.len() + 1)
            .expect("fixture declaration count");
        let capped = fixture.collect(
            &[fixture.dependency.authority()],
            fixture
                .dependency
                .limits
                .with_declarations(count)
                .expect("one member"),
        );
        assert_eq!(
            capped.declarations.len(),
            fixture.publication.declarations.len() + 1
        );
        let unconfirmed = fixture.names[0].remove(0);
        assert_eq!(text_at(MEMBERS_SOURCE, unconfirmed), Some("score"));
        let reduced = fixture.collect(&[fixture.dependency.authority()], fixture.dependency.limits);
        assert_eq!(
            reduced.declarations.len(),
            fixture.publication.declarations.len() + 6
        );
        assert!(
            !reduced
                .declarations
                .iter()
                .any(|row| row.symbol.as_str().contains("#First/score"))
        );
    }

    #[test]
    fn macro_members_publish_under_every_retained_nominal_owner() {
        let fixture = DependencyCase::new();
        let path = &fixture.unit;
        let limits = fixture.limits;
        let producer = FactProducer {
            name: ProducerName::parse("rust-analyzer").expect("producer"),
            revision: ProducerRevision::parse("1").expect("revision"),
        };
        for declaration in [
            "pub struct SomeUnion;",
            "pub union SomeUnion { value: u8 }",
            "unsafe extern { pub type SomeUnion; }",
        ] {
            let source: &'static String = Box::leak(Box::new(format!(
                "{declaration}\n\
                 macro_rules! publish {{ ($name:ident) => {{}}; }}\n\
                 impl SomeUnion {{ support::define!(fn f(&self);); }}\n\
                 publish!(C);"
            )));
            let digest = static_digest(source);
            let token = |text: &str, name: &str| {
                let offset = text.find(name).expect("written token");
                SourceRange::new(offset as u64, (offset + name.len()) as u64).expect("token range")
            };
            let member_site = PackageAnalyzer::rust_lsp_dependency_macro_member_sites(
                path,
                source,
                limits.syntax(),
            )[0];
            let expansion = "fn f(&self) {}";
            let names = PackageAnalyzer::rust_lsp_macro_member_name_sites(
                path,
                source,
                member_site.invocation,
                expansion,
                limits.syntax(),
            );
            let member = RustLspMacroItems {
                site: member_site,
                definition: RustLspMacroDefinition {
                    path: &fixture.locator,
                    digest: static_digest(DEPENDENCY_SOURCE),
                    range: token(DEPENDENCY_SOURCE, "define"),
                },
                expansion,
                names: &names,
            };
            let mut graph = authored_macro_fixture(vec![(path.as_str(), source)]);
            let members = PackageAnalyzer::admit_rust_lsp_macro_items_with_dependencies(
                &mut graph,
                &[RustLspMacroFile {
                    path,
                    digest,
                    expansions: &[member],
                }],
                &[fixture.authority()],
                &producer,
                limits,
            )
            .expect("checked member publication");
            let constant = RustLspMacroItems {
                site: PackageAnalyzer::rust_lsp_macro_sites(path, source, limits.syntax())[0],
                definition: RustLspMacroDefinition {
                    path,
                    digest,
                    range: token(source, "publish"),
                },
                expansion: "impl SomeUnion { fn f(&self) {} const C: u8 = 0; }",
                names: &[],
            };
            let constants = PackageAnalyzer::admit_rust_lsp_macro_constants(
                &mut graph,
                &[RustLspMacroConstantFile {
                    macros: RustLspMacroFile {
                        path,
                        digest,
                        expansions: &[constant],
                    },
                    declarations: &[(token(source, "C"), true)],
                }],
                &producer,
                limits,
            )
            .expect("checked constant publication");
            assert_eq!(
                (members.admitted, constants.admitted),
                (2, 1),
                "method, receiver, and associated constant: {declaration}"
            );
            assert_nominal_member_publication(&graph, declaration.contains("value"));
        }
    }

    fn assert_nominal_member_publication(graph: &PackagePublication, field: bool) {
        let owner = graph
            .objects
            .iter()
            .find(|row| row.name == "SomeUnion")
            .expect("retained nominal owner");
        for name in ["f", "C"] {
            let object = graph
                .objects
                .iter()
                .find(|row| row.name == name)
                .expect("published associated member");
            assert_eq!(object.container, owner.fqdn);
        }
        let mut declared = graph
            .declarations
            .iter()
            .map(|row| row.symbol.as_str())
            .filter(|symbol| {
                symbol.starts_with("rift://symbol/cargo/beacon/~/rust/beacon#SomeUnion/")
            })
            .collect::<Vec<_>>();
        declared.sort_unstable();
        let mut expected = vec![
            "rift://symbol/cargo/beacon/~/rust/beacon#SomeUnion/C",
            "rift://symbol/cargo/beacon/~/rust/beacon#SomeUnion/f",
            "rift://symbol/cargo/beacon/~/rust/beacon#SomeUnion/f/self%23parameter0",
        ];
        if field {
            expected.push("rift://symbol/cargo/beacon/~/rust/beacon#SomeUnion/value");
        }
        assert_eq!(declared, expected);
        graph
            .validate_facts()
            .expect("valid nominal member publication");
    }

    #[test]
    fn dependency_impl_requires_a_concrete_nominal_type_or_an_independent_written_witness() {
        for written_type in ["pub struct Product;", "pub union Product { field: u8 }"] {
            assert_dependency_impl_type_witness(written_type);
        }
    }

    fn assert_dependency_impl_type_witness(written_type: &str) {
        let source =
            "support::define!(Product);\nimpl Product { support::define!(fn show(&self);); }";
        let fixture = DependencyCase::new();
        let scope = fixture.limits.syntax();
        let root = PackageAnalyzer::rust_lsp_dependency_macro_sites(&fixture.unit, source, scope);
        let members =
            PackageAnalyzer::rust_lsp_dependency_macro_member_sites(&fixture.unit, source, scope);
        let written_method = "pub fn show(&self) {}";
        let type_names = PackageAnalyzer::rust_lsp_macro_name_sites(
            &fixture.unit,
            source,
            root[0].invocation,
            written_type,
            scope,
        );
        let member_names = PackageAnalyzer::rust_lsp_macro_member_name_sites(
            &fixture.unit,
            source,
            members[0].invocation,
            written_method,
            scope,
        );
        let start = u64::try_from(DEPENDENCY_SOURCE.find("define").expect("macro name"))
            .expect("export byte position");
        let definition = RustLspMacroDefinition {
            path: &fixture.locator,
            digest: static_digest(DEPENDENCY_SOURCE),
            range: SourceRange::new(start, start + 6).expect("exact export token"),
        };
        let root_row = RustLspMacroItems {
            site: root[0],
            definition,
            expansion: written_type,
            names: &type_names,
        };
        let member_row = RustLspMacroItems {
            site: members[0],
            definition,
            expansion: written_method,
            names: &member_names,
        };
        let base = authored_macro_fixture(vec![("src/lib.rs", source)]);
        let Some(placeholder) = base.objects.iter().find(|row| row.name == "Product") else {
            panic!("retained authored implementation");
        };
        assert!(RustSymbolKind::Impl.matches(&placeholder.kind.0));
        let producer = FactProducer {
            name: ProducerName::parse("rust-analyzer").expect("producer"),
            revision: ProducerRevision::parse("1").expect("revision"),
        };
        for (observed, admitted) in [
            (vec![member_row], 0),
            (vec![root_row, member_row], 2),
            (vec![root_row, root_row, member_row], 0),
        ] {
            let mut graph = base.clone();
            let report = PackageAnalyzer::admit_rust_lsp_macro_items_with_dependencies(
                &mut graph,
                &[RustLspMacroFile {
                    path: &fixture.unit,
                    digest: static_digest(source),
                    expansions: &observed,
                }],
                &[fixture.authority()],
                &producer,
                fixture.limits,
            )
            .expect("checked owner scope");
            assert_eq!(report.admitted, admitted);
            assert_eq!(
                graph.objects.iter().find(|row| row.name == "Product"),
                Some(placeholder),
            );
        }
    }

    #[test]
    fn typed_trait_methods_require_the_checked_owner_and_complete_default_head() {
        assert_typed_trait_method_admission("");
        assert_typed_trait_method_admission("/// A checked reader.\n#[allow(dead_code)]\n");
    }

    const TRAIT_METHOD_SOURCE: &str = r"
        macro_rules! methods {
            ($first:ident, $second:ident, $ty:ty) => {
                fn $first(&self) -> Option<$ty> { None }
                fn $second(&self) -> Option<$ty> { None }
            };
        }
        pub struct Local;
        pub trait Reader {
            methods!(written_first, written_second, u16);
            fn explicit(&self) -> u8 { 2 }
        }
        impl Local { methods!(other_first, other_second, u16); }
    ";
    const TRAIT_METHOD_EXPANSION: &str = "fn written_first(&self) -> Option<u16> { None }
                             fn written_second(&self) -> Option<u16> { None }";

    fn assert_typed_trait_method_admission(prefix: &str) {
        let source: &'static String = Box::leak(Box::new(
            TRAIT_METHOD_SOURCE.replace("pub trait Reader", &format!("{prefix}pub trait Reader")),
        ));
        let path = ProjectPath::new("src/lib.rs").expect("fixture unit");
        let limits = ExactPackageLimits::new(16, 2 * 1024 * 1024);
        let digest = static_digest(source);
        let token = |name: &str| {
            let offset = source.find(name).expect("written fixture token");
            SourceRange::new(offset as u64, (offset + name.len()) as u64).expect("range")
        };
        let sites = PackageAnalyzer::rust_lsp_trait_macro_sites(&path, source, limits.syntax());
        assert_eq!(sites.len(), 1);
        let observation = RustLspMacroItems {
            site: sites[0],
            definition: RustLspMacroDefinition {
                path: &path,
                digest,
                range: token("methods"),
            },
            expansion: TRAIT_METHOD_EXPANSION,
            names: &[],
        };
        let producer = FactProducer {
            name: ProducerName::parse("rust-analyzer").expect("producer"),
            revision: ProducerRevision::parse("1").expect("revision"),
        };
        let base = authored_macro_fixture(vec![(path.as_str(), source.as_str())]);
        let good = [
            token("written_first"),
            token("written_second"),
            token("other_first"),
        ];
        let claimed = |graph: &mut PackagePublication, declarations: &[_], expansion, limits| {
            PackageAnalyzer::admit_rust_lsp_trait_methods(
                graph,
                &[RustLspTraitMethodFile {
                    macros: RustLspMacroFile {
                        path: &path,
                        digest,
                        expansions: &[RustLspMacroItems {
                            expansion,
                            ..observation
                        }],
                    },
                    declarations,
                }],
                &producer,
                limits,
            )
            .expect("bounded trait method proof")
        };
        let mut graph = base.clone();
        assert_eq!(
            claimed(&mut graph, &good, TRAIT_METHOD_EXPANSION, limits).admitted,
            2
        );
        assert_typed_trait_contributions(&graph, &base, &good[..2]);
        let mut shifted = base.clone();
        let trait_row = shifted
            .declarations
            .iter_mut()
            .find(|row| row.symbol.as_str().ends_with("#Reader"))
            .expect("retained trait");
        trait_row.range.start += 1;
        assert_eq!(
            claimed(&mut shifted, &good, TRAIT_METHOD_EXPANSION, limits).admitted,
            0
        );
        for (tokens, expansion, count) in [
            (&good[..1], TRAIT_METHOD_EXPANSION, 1),
            (&[good[0], good[0], good[1]][..], TRAIT_METHOD_EXPANSION, 1),
            (
                &good[..],
                "fn written_first(&self); fn written_second(&self) { let =; }",
                0,
            ),
            (
                &good[..],
                "fn written_first(&self) {} fn written_first(&self) {}",
                0,
            ),
        ] {
            assert_eq!(
                claimed(&mut base.clone(), tokens, expansion, limits).admitted,
                count
            );
        }
        let limited = limits
            .with_declarations(u32::try_from(base.declarations.len() + 1).expect("capacity"))
            .expect("one remaining");
        assert_eq!(
            claimed(&mut base.clone(), &good, TRAIT_METHOD_EXPANSION, limited),
            RustLspMacroAdmission {
                admitted: 1,
                dropped_at_limit: 1
            }
        );
    }

    fn assert_typed_trait_contributions(
        graph: &PackagePublication,
        baseline: &PackagePublication,
        labels: &[SourceRange],
    ) {
        for (name, label) in ["written_first", "written_second"].into_iter().zip(labels) {
            let suffix = format!("#Reader/{name}");
            let row = graph
                .declarations
                .iter()
                .find(|row| row.symbol.as_str().ends_with(&suffix))
                .expect("authored trait method");
            assert!(row.public);
            assert_eq!(row.source, name);
            assert_eq!(
                (row.range.start, row.range.end),
                (label.start(), label.end())
            );
        }
        assert!(
            baseline
                .declarations
                .iter()
                .all(|row| graph.declarations.contains(row))
        );
        assert_eq!(graph.edges, baseline.edges);
        graph.validate_facts().expect("valid trait publication");
    }

    const CONSTANT_SOURCE: &str = r"
    pub struct Board;
    pub const STABLE: u8 = 0;
    macro_rules! publish_values { ($($tokens:tt)*) => { $($tokens)* }; }
    publish_values!(TOP, SLOT, SECOND);
    pub fn read() -> u8 { STABLE }
    ";
    const CONSTANT_EXPANSION: &str =
        "pub const TOP: u8 = 1; impl Board { pub const SLOT: u8 = 2; pub const SECOND: u8 = 3; }";

    #[test]
    fn macro_constants_require_retained_nominal_and_exact_native_roles() {
        let path = ProjectPath::new("src/lib.rs").expect("fixture unit");
        let limits = ExactPackageLimits::new(16, 2 * 1024 * 1024);
        let digest = static_digest(CONSTANT_SOURCE);
        let token = |name: &str| {
            let offset = CONSTANT_SOURCE.find(name).expect("written claim");
            SourceRange::new(offset as u64, (offset + name.len()) as u64).expect("token range")
        };
        let observation = RustLspMacroItems {
            site: PackageAnalyzer::rust_lsp_macro_sites(&path, CONSTANT_SOURCE, limits.syntax())[0],
            definition: RustLspMacroDefinition {
                path: &path,
                digest,
                range: token("publish_values"),
            },
            expansion: CONSTANT_EXPANSION,
            names: &[],
        };
        let producer = FactProducer {
            name: ProducerName::parse("rust-analyzer").expect("producer"),
            revision: ProducerRevision::parse("1").expect("revision"),
        };
        let base = authored_macro_fixture(vec![(path.as_str(), CONSTANT_SOURCE)]);
        let labels = [
            (token("TOP"), false),
            (token("SLOT"), true),
            (token("SECOND"), true),
        ];
        let publish =
            |graph: &mut PackagePublication, observation, labels: &[_], digest, limits| {
                PackageAnalyzer::admit_rust_lsp_macro_constants(
                    graph,
                    &[RustLspMacroConstantFile {
                        macros: RustLspMacroFile {
                            path: &path,
                            digest,
                            expansions: &[observation],
                        },
                        declarations: labels,
                    }],
                    &producer,
                    limits,
                )
                .expect("canonical constant admission")
            };
        let mut graph = base.clone();
        let report = publish(&mut graph, observation, &labels, digest, limits);
        assert_eq!(report.admitted, 3);
        assert_exact_constant_contributions(&graph, &base, &labels);
        let limited = limits
            .with_declarations(u32::try_from(base.declarations.len() + 1).expect("capacity"))
            .expect("one remaining declaration");
        assert_eq!(
            publish(&mut base.clone(), observation, &labels, digest, limited),
            RustLspMacroAdmission {
                admitted: 1,
                dropped_at_limit: 2
            }
        );
        assert_eq!(
            publish(
                &mut base.clone(),
                observation,
                &labels,
                static_digest("stale"),
                limits
            )
            .admitted,
            0
        );
        let mismatched = [
            (token("TOP"), true),
            (token("SLOT"), false),
            (token("SECOND"), true),
        ];
        assert_eq!(
            publish(&mut base.clone(), observation, &mismatched, digest, limits).admitted,
            1
        );
        let duplicate = [labels[0], labels[1], labels[1], labels[2]];
        assert_eq!(
            publish(&mut base.clone(), observation, &duplicate, digest, limits).admitted,
            2
        );
    }

    fn assert_exact_constant_contributions(
        graph: &PackagePublication,
        base: &PackagePublication,
        labels: &[(SourceRange, bool)],
    ) {
        let mut admitted = 0;
        for (name, suffix, (range, _)) in [
            ("TOP", "#TOP", labels[0]),
            ("SLOT", "#Board/SLOT", labels[1]),
            ("SECOND", "#Board/SECOND", labels[2]),
        ] {
            let row = graph
                .declarations
                .iter()
                .find(|row| {
                    row.symbol.as_str().ends_with(suffix)
                        && row.range.start == range.start()
                        && row.range.end == range.end()
                })
                .expect("unique complete authored contribution");
            assert_eq!(row.source, name);
            assert!(row.public);
            assert!(row.signature_indices.is_empty());
            if let Some(object) = graph
                .objects
                .iter()
                .find(|object| object.fqdn.as_ref() == Some(&row.symbol))
            {
                assert_eq!(object.kind.0, "constant");
                assert!(object.kinds.contains(&SymbolKind::Value));
                admitted += 1;
            }
        }
        assert_eq!(admitted, 3);
        assert!(
            base.declarations
                .iter()
                .all(|row| graph.declarations.contains(row))
        );
        assert_eq!(graph.edges, base.edges);
        graph.validate_facts().expect("valid constant publication");
    }

    #[test]
    fn foreign_declarations_keep_verified_same_source_and_imported_callable_owners() {
        const DEFINITION: &str =
            "macro_rules! declare_abi { ($($tokens:tt)*) => { $($tokens)* }; }";
        const WRITTEN: &str =
            "declare_abi! { pub fn first(item: u32) -> i32, pub fn second(item: u8) -> i32, }";
        const EMITTED: &str =
            "unsafe extern \"C\" { pub fn first(item:u32)->i32; pub fn second(item:u8)->i32; }";
        let producer = FactProducer {
            name: ProducerName::parse("rust-analyzer").expect("producer"),
            revision: ProducerRevision::parse("1").expect("revision"),
        };
        let limits = ExactPackageLimits::new(16, 2 * 1024 * 1024);
        let local: &'static String = Box::leak(Box::new(format!("{DEFINITION}\n{WRITTEN}")));
        let direct = "unsafe extern \"C\" { pub fn stable(item: u8) -> i32; }";
        for (root, source, consumer, definition, authorized) in [
            ("", local.as_str(), "src/lib.rs", "src/lib.rs", true),
            (
                "#[macro_use] mod definitions; pub mod api;",
                WRITTEN,
                "src/api.rs",
                "src/definitions.rs",
                true,
            ),
            (
                "mod definitions; pub mod api;",
                WRITTEN,
                "src/api.rs",
                "src/definitions.rs",
                false,
            ),
            (
                "pub mod api; #[macro_use] mod definitions;",
                WRITTEN,
                "src/api.rs",
                "src/definitions.rs",
                false,
            ),
        ] {
            let owned_root: &'static String = Box::leak(Box::new(format!("{root}\n{direct}")));
            let fixture = if consumer == "src/lib.rs" {
                vec![("src/lib.rs", source)]
            } else {
                vec![
                    ("src/lib.rs", owned_root.as_str()),
                    ("src/definitions.rs", DEFINITION),
                    (consumer, source),
                ]
            };
            let base = authored_macro_fixture(fixture);
            let path = ProjectPath::new(consumer).expect("consumer");
            let defining = ProjectPath::new(definition).expect("definition");
            let defining_source = if definition == consumer {
                source
            } else {
                DEFINITION
            };
            let definition_offset = u64::try_from(
                defining_source
                    .find("declare_abi")
                    .expect("definition token"),
            )
            .expect("offset");
            let site = PackageAnalyzer::rust_lsp_macro_sites(&path, source, limits.syntax())[0];
            let expansion = RustLspMacroItems {
                site,
                definition: RustLspMacroDefinition {
                    path: &defining,
                    digest: static_digest(defining_source),
                    range: SourceRange::new(definition_offset, definition_offset + 11)
                        .expect("definition range"),
                },
                expansion: EMITTED,
                names: &[],
            };
            let tokens = foreign_declarations::candidates(
                &path,
                source,
                site.invocation,
                EMITTED,
                limits.syntax(),
            );
            assert_eq!(tokens.len(), 4);
            let exact = tokens
                .into_iter()
                .map(|(range, (role, _))| (range, role))
                .collect::<Vec<_>>();
            let file = RustLspForeignDeclarationFile {
                macros: RustLspMacroFile {
                    path: &path,
                    digest: static_digest(source),
                    expansions: &[expansion],
                },
                declarations: &exact,
            };
            assert_foreign_labels(&base, file, authorized, &producer, limits);
            if authorized {
                assert_foreign_capacity(&base, file, &producer, limits);
            }
        }
    }

    const STATIC_DEFINITION: &str = "macro_rules! imports {\n    ($($items:tt)*) => { unsafe extern \"C\" { $($items)* } };\n}\n";
    const STATIC_WRITTEN: &str = "imports! {\n    pub static mut written_foreign: u32;\n    pub static written_readonly: u32;\n    pub fn written_func(argument: u32) -> i32;\n}\n\nunsafe extern \"C\" {\n    pub static direct_word: u32;\n}\n";
    const STATIC_EMITTED: &str = "unsafe extern \"C\" { pub static mut written_foreign:u32; pub static written_readonly:u32; pub fn written_func(argument:u32)->i32; }";

    fn written_at(source: &str, name: &str) -> SourceRange {
        let start = u64::try_from(source.find(name).expect("written token")).expect("offset");
        SourceRange::new(start, start + u64::try_from(name.len()).expect("length"))
            .expect("token range")
    }

    #[test]
    fn foreign_declarations_keep_written_statics_beside_functions_and_direct_blocks() {
        use RustLspForeignDeclarationRole::{Function, Parameter, Static};
        let mut labels = [
            ("written_foreign", Static),
            ("written_readonly", Static),
            ("written_func", Function),
            ("argument", Parameter),
        ]
        .map(|(name, role)| (written_at(STATIC_WRITTEN, name), role));
        let (admitted, graph, base) = admit_written_statics(&labels);
        assert_eq!(admitted, 4);
        assert!(
            base.declarations
                .iter()
                .any(|row| row.symbol.as_str().ends_with("/api#direct_word"))
        );
        let (statik, function) = (RustSymbolKind::Static.as_str(), RustSymbolKind::FUNCTION);
        let expected = [
            ("written_foreign", "written_foreign", statik),
            ("written_func", "written_func", function),
            (
                "written_func/argument%23parameter0",
                "argument",
                RustSymbolKind::PARAMETER_BINDING,
            ),
            ("written_readonly", "written_readonly", statik),
        ]
        .map(|(symbol, name, kind)| {
            let public = kind != RustSymbolKind::PARAMETER_BINDING;
            let start = written_at(STATIC_WRITTEN, name).start();
            (
                format!("/api#{symbol}"),
                kind,
                public.then_some("pub"),
                name,
                start,
                public,
            )
        });
        let added = added_foreign_rows(&graph, &base, STATIC_WRITTEN)
            .into_iter()
            .map(|(symbol, kind, visibility, name, start, public)| {
                (symbol.to_owned(), kind, visibility, name, start, public)
            })
            .collect::<Vec<_>>();
        assert_eq!(added, expected);
        labels[0].1 = Function;
        labels[1].1 = Parameter;
        assert_eq!(admit_written_statics(&labels).0, 2);
    }

    /// Admits the issue fixture's foreign macro labels; returns the count, graph and base.
    fn admit_written_statics(
        labels: &[(SourceRange, RustLspForeignDeclarationRole)],
    ) -> (usize, PackagePublication, PackagePublication) {
        let producer = FactProducer {
            name: ProducerName::parse("rust-analyzer").expect("producer"),
            revision: ProducerRevision::parse("1").expect("revision"),
        };
        let limits = ExactPackageLimits::new(16, 2 * 1024 * 1024);
        let base = authored_macro_fixture(vec![
            (
                "src/lib.rs",
                "#[macro_use]\nmod definitions;\npub mod api;\n",
            ),
            ("src/definitions.rs", STATIC_DEFINITION),
            ("src/api.rs", STATIC_WRITTEN),
        ]);
        let path = ProjectPath::new("src/api.rs").expect("consumer");
        let defining = ProjectPath::new("src/definitions.rs").expect("definition");
        let expansion = RustLspMacroItems {
            site: PackageAnalyzer::rust_lsp_macro_sites(&path, STATIC_WRITTEN, limits.syntax())[0],
            definition: RustLspMacroDefinition {
                path: &defining,
                digest: static_digest(STATIC_DEFINITION),
                range: written_at(STATIC_DEFINITION, "imports"),
            },
            expansion: STATIC_EMITTED,
            names: &[],
        };
        let mut graph = base.clone();
        let admission = PackageAnalyzer::admit_rust_lsp_foreign_declarations(
            &mut graph,
            &[RustLspForeignDeclarationFile {
                macros: RustLspMacroFile {
                    path: &path,
                    digest: static_digest(STATIC_WRITTEN),
                    expansions: &[expansion],
                },
                declarations: labels,
            }],
            &producer,
            limits,
        )
        .expect("valid foreign proof");
        assert!(
            base.declarations
                .iter()
                .all(|row| graph.declarations.contains(row))
        );
        assert_eq!(graph.edges, base.edges);
        graph.validate_facts().expect("valid authored graph");
        (admission.admitted, graph, base)
    }

    type ForeignRow<'a> = (&'a str, &'a str, Option<&'a str>, &'a str, u64, bool);

    /// Symbol suffix, exact kind, visibility, written text, start and publicity of new rows.
    fn added_foreign_rows<'a>(
        graph: &'a PackagePublication,
        base: &PackagePublication,
        source: &'a str,
    ) -> Vec<ForeignRow<'a>> {
        let mut added = graph
            .declarations
            .iter()
            .filter(|row| !base.declarations.contains(row))
            .map(|row| {
                let symbol = row.symbol.as_str();
                let object = graph
                    .objects
                    .iter()
                    .find(|object| object.fqdn.as_ref() == Some(&row.symbol))
                    .expect("declared object");
                (
                    &symbol[symbol.find("/api#").expect("authored module")..],
                    object.kind.0.as_str(),
                    object.visibility.as_deref(),
                    &source[usize::try_from(row.range.start).expect("start")
                        ..usize::try_from(row.range.end).expect("end")],
                    row.range.start,
                    row.public,
                )
            })
            .collect::<Vec<_>>();
        added.sort_unstable();
        added
    }

    #[test]
    fn foreign_macro_publication_checks_same_file_scope_shadows() {
        same_file_foreign_shadows(0);
    }

    #[test]
    fn foreign_macro_publication_checks_same_file_inline_shadows() {
        same_file_foreign_shadows(1);
        same_file_foreign_shadows(2);
    }

    #[test]
    fn foreign_macro_publication_ignores_block_scoped_definitions() {
        for block in [
            format!("fn helper() {{ {FOREIGN_DEFINITION} }}"),
            format!("const _: () = {{ {FOREIGN_DEFINITION} }};"),
            format!("struct Holder; impl Holder {{ fn make() {{ {FOREIGN_DEFINITION} }} }}"),
        ] {
            for inline in [false, true] {
                let body = format!("{block} {FOREIGN_WRITTEN}");
                let (body, owner) = if inline {
                    (format!("pub mod inner {{ {body} }}"), "/inner")
                } else {
                    (body, "")
                };
                let source: &'static String =
                    Box::leak(Box::new(format!("{FOREIGN_DEFINITION} {body}")));
                let declared = foreign_module_publication(
                    vec![("src/lib.rs", source)],
                    "src/lib.rs",
                    "src/lib.rs",
                    true,
                );
                let expected = [
                    "first",
                    "first/item%23parameter0",
                    "second",
                    "second/item%23parameter0",
                ]
                .map(|name| format!("rift://symbol/cargo/beacon/~/rust/beacon{owner}#{name}"));
                assert_eq!(declared, expected, "{source}");
            }
        }
    }

    fn same_file_foreign_shadows(depth: usize) {
        let written = if depth == 2 {
            format!("pub mod deeper {{ {FOREIGN_WRITTEN} }}")
        } else {
            FOREIGN_WRITTEN.to_owned()
        };
        for imported in [false, true] {
            let shadow = if imported {
                format!("#[macro_use] mod definitions {{ {FOREIGN_DEFINITION} }}")
            } else {
                FOREIGN_DEFINITION.to_owned()
            };
            for before in [true, false] {
                let body = if before {
                    format!("{shadow} {written}")
                } else {
                    format!("{written} {shadow}")
                };
                let body = if depth > 0 {
                    format!("pub mod inner {{ {body} }}")
                } else {
                    body
                };
                let source: &'static String =
                    Box::leak(Box::new(format!("{FOREIGN_DEFINITION} {body}")));
                let declared = foreign_module_publication(
                    vec![("src/lib.rs", source)],
                    "src/lib.rs",
                    "src/lib.rs",
                    !before,
                );
                let owner = match depth {
                    0 => "",
                    1 => "/inner",
                    _ => "/inner/deeper",
                };
                let expected = if before {
                    vec![]
                } else {
                    [
                        "first",
                        "first/item%23parameter0",
                        "second",
                        "second/item%23parameter0",
                    ]
                    .map(|name| format!("rift://symbol/cargo/beacon/~/rust/beacon{owner}#{name}"))
                    .to_vec()
                };
                assert_eq!(declared, expected, "{source}");
            }
        }
    }

    #[test]
    fn macro_constant_publication_checks_same_file_shadows() {
        same_file_item_shadows(false);
    }

    #[test]
    fn macro_trait_publication_checks_same_file_shadows() {
        same_file_item_shadows(true);
    }

    fn same_file_item_shadows(trait_method: bool) {
        const DEFINITION: &str =
            "macro_rules! declare_items { ($($tokens:tt)*) => { $($tokens)* }; }";
        let written = if trait_method {
            "pub trait Reader { declare_items! { read } }"
        } else {
            "declare_items! { VALUE }"
        };
        for inline in [false, true] {
            for imported in [false, true] {
                let shadow = if imported {
                    format!("#[macro_use] mod definitions {{ {DEFINITION} }}")
                } else {
                    DEFINITION.to_owned()
                };
                for before in [true, false] {
                    let body = if before {
                        format!("{shadow} {written}")
                    } else {
                        format!("{written} {shadow}")
                    };
                    let body = if inline {
                        format!("pub mod inner {{ {body} }}")
                    } else {
                        body
                    };
                    let source: &'static String =
                        Box::leak(Box::new(format!("{DEFINITION} {body}")));
                    item_publication(
                        vec![("src/lib.rs", source)],
                        "src/lib.rs",
                        "src/lib.rs",
                        if inline { "/inner" } else { "" },
                        !before,
                        trait_method,
                    );
                }
            }
        }
    }

    #[test]
    fn macro_constant_and_trait_publications_check_ancestor_order_and_shadowing() {
        const DEFINITION: &str =
            "macro_rules! declare_items { ($($tokens:tt)*) => { $($tokens)* }; }";
        let before: &'static String = Box::leak(Box::new(format!("{DEFINITION} pub mod branch;")));
        let after: &'static String = Box::leak(Box::new(format!("pub mod branch; {DEFINITION}")));
        let shadow: &'static String = Box::leak(Box::new(format!("{DEFINITION} pub mod deeper;")));
        let late_shadow: &'static String =
            Box::leak(Box::new(format!("pub mod deeper; {DEFINITION}")));
        for trait_method in [false, true] {
            for (root, branch, selected, authorized) in [
                (after.as_str(), "pub mod deeper;", "src/lib.rs", false),
                (before.as_str(), "pub mod deeper;", "src/lib.rs", true),
                (before.as_str(), shadow.as_str(), "src/lib.rs", false),
                (before.as_str(), shadow.as_str(), "src/branch.rs", true),
                (before.as_str(), late_shadow.as_str(), "src/lib.rs", true),
                (
                    before.as_str(),
                    late_shadow.as_str(),
                    "src/branch.rs",
                    false,
                ),
            ] {
                ancestor_item_publication(root, branch, selected, authorized, trait_method);
            }
        }
    }

    fn ancestor_item_publication(
        root: &'static str,
        branch: &'static str,
        selected: &str,
        authorized: bool,
        trait_method: bool,
    ) {
        item_publication(
            vec![
                ("src/lib.rs", root),
                ("src/branch.rs", branch),
                (
                    "src/branch/deeper.rs",
                    if trait_method {
                        "pub trait Reader { declare_items! { read } }"
                    } else {
                        "declare_items! { VALUE }"
                    },
                ),
            ],
            "src/branch/deeper.rs",
            selected,
            "/branch/deeper",
            authorized,
            trait_method,
        );
    }

    fn item_publication(
        files: Vec<(&str, &'static str)>,
        consumer: &str,
        selected: &str,
        module: &str,
        authorized: bool,
        trait_method: bool,
    ) {
        let source = files
            .iter()
            .find(|(path, _)| *path == consumer)
            .expect("consumer")
            .1;
        let defining_source = files
            .iter()
            .find(|(path, _)| *path == selected)
            .expect("definition")
            .1;
        let (emitted, name) = if trait_method {
            ("fn read(&self) -> u8 { 1 }", "read")
        } else {
            ("pub const VALUE: u8 = 1;", "VALUE")
        };
        let mut graph = authored_macro_fixture(files);
        let path = ProjectPath::new(consumer).expect("consumer");
        let defining = ProjectPath::new(selected).expect("definition");
        let token = |text: &str, name: &str| {
            let start = text.find(name).expect("written token") as u64;
            SourceRange::new(start, start + name.len() as u64).expect("range")
        };
        let limits = ExactPackageLimits::new(16, 2 * 1024 * 1024);
        let site = if trait_method {
            PackageAnalyzer::rust_lsp_trait_macro_sites(&path, source, limits.syntax())[0]
        } else {
            PackageAnalyzer::rust_lsp_macro_sites(&path, source, limits.syntax())[0]
        };
        let expansions = [RustLspMacroItems {
            site,
            definition: RustLspMacroDefinition {
                path: &defining,
                digest: static_digest(defining_source),
                range: token(defining_source, "declare_items"),
            },
            expansion: emitted,
            names: &[],
        }];
        let macros = RustLspMacroFile {
            path: &path,
            digest: static_digest(source),
            expansions: &expansions,
        };
        let producer = FactProducer {
            name: ProducerName::parse("rust-analyzer").expect("producer"),
            revision: ProducerRevision::parse("1").expect("revision"),
        };
        let range = token(source, name);
        let report = if trait_method {
            PackageAnalyzer::admit_rust_lsp_trait_methods(
                &mut graph,
                &[RustLspTraitMethodFile {
                    macros,
                    declarations: &[range],
                }],
                &producer,
                limits,
            )
        } else {
            PackageAnalyzer::admit_rust_lsp_macro_constants(
                &mut graph,
                &[RustLspMacroConstantFile {
                    macros,
                    declarations: &[(range, false)],
                }],
                &producer,
                limits,
            )
        }
        .expect("publication proof");
        assert_eq!(
            report.admitted,
            usize::from(authorized),
            "{selected}: {source}"
        );
        let target = if trait_method {
            format!("rift://symbol/cargo/beacon/~/rust/beacon{module}#Reader/read")
        } else {
            format!("rift://symbol/cargo/beacon/~/rust/beacon{module}#VALUE")
        };
        let declared = graph
            .declarations
            .iter()
            .map(|row| row.symbol.as_str())
            .filter(|symbol| symbol.ends_with(name))
            .collect::<Vec<_>>();
        let expected = if authorized {
            vec![target.as_str()]
        } else {
            vec![]
        };
        assert_eq!(declared, expected, "{selected}: {source}");
        graph.validate_facts().expect("valid publication");
    }

    #[test]
    fn foreign_macro_publication_checks_ancestor_order_and_shadowing() {
        let before: &'static String =
            Box::leak(Box::new(format!("{FOREIGN_DEFINITION} pub mod api;")));
        let after: &'static String =
            Box::leak(Box::new(format!("pub mod api; {FOREIGN_DEFINITION}")));
        for (root, authorized) in [(&after, false), (&before, true)] {
            foreign_module_publication(
                vec![("src/lib.rs", root), ("src/api.rs", FOREIGN_WRITTEN)],
                "src/api.rs",
                "src/lib.rs",
                authorized,
            );
        }
        let root: &'static String =
            Box::leak(Box::new(format!("{FOREIGN_DEFINITION} pub mod branch;")));
        let shadow: &'static String =
            Box::leak(Box::new(format!("{FOREIGN_DEFINITION} pub mod deeper;")));
        let late_shadow: &'static String =
            Box::leak(Box::new(format!("pub mod deeper; {FOREIGN_DEFINITION}")));
        for (branch, definition, authorized) in [
            (shadow.as_str(), "src/lib.rs", false),
            (shadow.as_str(), "src/branch.rs", true),
            (late_shadow.as_str(), "src/lib.rs", true),
            (late_shadow.as_str(), "src/branch.rs", false),
            ("pub mod deeper;", "src/lib.rs", true),
            (
                "#[macro_use] mod definitions; pub mod deeper;",
                "src/lib.rs",
                false,
            ),
            (
                "pub mod deeper; #[macro_use] mod definitions;",
                "src/lib.rs",
                true,
            ),
        ] {
            foreign_module_publication(
                vec![
                    ("src/lib.rs", root.as_str()),
                    ("src/branch.rs", branch),
                    ("src/branch/definitions.rs", FOREIGN_DEFINITION),
                    ("src/branch/deeper.rs", FOREIGN_WRITTEN),
                ],
                "src/branch/deeper.rs",
                definition,
                authorized,
            );
        }
        let inline: &'static String =
            Box::leak(Box::new(format!("pub mod deeper {{ {FOREIGN_WRITTEN} }}")));
        let shadowed_inline: &'static String =
            Box::leak(Box::new(format!("{FOREIGN_DEFINITION} {inline}")));
        let duplicate_inline: &'static String =
            Box::leak(Box::new(format!("{inline} pub mod deeper {{}}")));
        for (branch, authorized) in [
            (inline.as_str(), true),
            (shadowed_inline.as_str(), false),
            (duplicate_inline.as_str(), false),
        ] {
            foreign_module_publication(
                vec![("src/lib.rs", root.as_str()), ("src/branch.rs", branch)],
                "src/branch.rs",
                "src/lib.rs",
                authorized,
            );
        }
    }

    #[test]
    fn foreign_macro_publication_checks_ancestor_consumer_shadows() {
        let root: &'static String =
            Box::leak(Box::new(format!("{FOREIGN_DEFINITION} pub mod api;")));
        let local: &'static String =
            Box::leak(Box::new(format!("{FOREIGN_DEFINITION} {FOREIGN_WRITTEN}")));
        let late_local: &'static String =
            Box::leak(Box::new(format!("{FOREIGN_WRITTEN} {FOREIGN_DEFINITION}")));
        let imported: &'static String = Box::leak(Box::new(format!(
            "#[macro_use] mod definitions; {FOREIGN_WRITTEN}"
        )));
        let late_import: &'static String = Box::leak(Box::new(format!(
            "{FOREIGN_WRITTEN} #[macro_use] mod definitions;"
        )));
        for (source, authorized) in [
            (local.as_str(), false),
            (late_local.as_str(), true),
            (imported.as_str(), false),
            (late_import.as_str(), true),
        ] {
            foreign_module_publication(
                vec![
                    ("src/lib.rs", root.as_str()),
                    ("src/api.rs", source),
                    ("src/api/definitions.rs", FOREIGN_DEFINITION),
                ],
                "src/api.rs",
                "src/lib.rs",
                authorized,
            );
        }
    }

    #[test]
    fn foreign_macro_publication_keeps_path_selected_modules() {
        for (root, definition, authorized) in [
            (
                "#[path = \"actual_owner.rs\"] #[macro_use] mod definitions; pub mod api;",
                "src/actual_owner.rs",
                true,
            ),
            (
                "#[macro_use] #[path = \"actual_owner.rs\"] mod definitions; pub mod api;",
                "src/actual_owner.rs",
                true,
            ),
            (
                "#[path = \"actual_owner.rs\"] #[macro_use] mod definitions; pub mod api;",
                "src/definitions.rs",
                false,
            ),
            (
                "#[path = \"missing.rs\"] #[macro_use] mod definitions; pub mod api;",
                "src/definitions.rs",
                false,
            ),
            (
                "#[path = \"actual_owner.rs\"] #[path = \"definitions.rs\"] #[macro_use] mod definitions; pub mod api;",
                "src/actual_owner.rs",
                false,
            ),
            (
                "#[unknown] #[path = \"actual_owner.rs\"] #[macro_use] mod definitions; pub mod api;",
                "src/actual_owner.rs",
                false,
            ),
        ] {
            foreign_module_publication(
                vec![
                    ("src/lib.rs", root),
                    ("src/actual_owner.rs", FOREIGN_DEFINITION),
                    ("src/definitions.rs", FOREIGN_DEFINITION),
                    ("src/api.rs", FOREIGN_WRITTEN),
                ],
                "src/api.rs",
                definition,
                authorized,
            );
        }
    }

    #[test]
    fn foreign_macro_publication_keeps_nested_outline_modules() {
        foreign_module_publication(
            vec![
                (
                    "src/lib.rs",
                    "#[macro_use] mod definitions; pub mod branch;",
                ),
                ("src/definitions.rs", FOREIGN_DEFINITION),
                ("src/branch/mod.rs", "pub mod deeper;"),
                ("src/branch/deeper/mod.rs", "pub mod api;"),
                ("src/branch/deeper/api.rs", FOREIGN_WRITTEN),
            ],
            "src/branch/deeper/api.rs",
            "src/definitions.rs",
            true,
        );
    }

    #[test]
    fn foreign_macro_publication_checks_module_chains_and_selected_sources() {
        let inline: &'static String = Box::leak(Box::new(format!(
            "pub mod branch {{ pub mod deeper {{ {FOREIGN_WRITTEN} }} }}"
        )));
        let inline_definition: &'static String = Box::leak(Box::new(format!(
            "#[macro_use] mod definitions {{ {FOREIGN_DEFINITION} }} pub mod api;"
        )));
        let shadowed: &'static String =
            Box::leak(Box::new(format!("{FOREIGN_DEFINITION} pub mod deeper;")));
        let root_shadowed: &'static String = Box::leak(Box::new(format!(
            "#[macro_use] mod definitions; {FOREIGN_DEFINITION} pub mod branch;"
        )));
        for (root, branch, consumer, definition, authorized) in [
            (
                "#[macro_use] mod definitions; #[macro_use] mod other; pub mod branch;",
                "pub mod deeper;",
                "src/branch/deeper.rs",
                "src/definitions.rs",
                false,
            ),
            (
                "#[macro_use] mod definitions;",
                "pub mod deeper;",
                "src/branch/deeper.rs",
                "src/definitions.rs",
                false,
            ),
            (
                "#[macro_use] mod definitions; pub mod branch; pub mod branch;",
                "pub mod deeper;",
                "src/branch/deeper.rs",
                "src/definitions.rs",
                false,
            ),
            (
                "#[macro_use] mod definitions; pub mod branch;",
                "pub mod deeper;",
                "src/branch/deeper.rs",
                "src/definitions.rs",
                true,
            ),
            (
                "#[macro_use] mod definitions; pub mod branch;",
                "pub mod deeper;",
                "src/branch/deeper.rs",
                "src/unselected.rs",
                false,
            ),
            (
                "#[macro_use] mod definitions; pub mod branch;",
                shadowed.as_str(),
                "src/branch/deeper.rs",
                "src/definitions.rs",
                false,
            ),
            (
                root_shadowed.as_str(),
                "pub mod deeper;",
                "src/branch/deeper.rs",
                "src/definitions.rs",
                false,
            ),
            (
                "pub mod branch; #[macro_use] mod definitions;",
                "pub mod deeper;",
                "src/branch/deeper.rs",
                "src/definitions.rs",
                false,
            ),
            (
                "#[macro_use] mod definitions; pub mod branch;",
                inline.as_str(),
                "src/branch.rs",
                "src/definitions.rs",
                true,
            ),
            (
                inline_definition.as_str(),
                "",
                "src/api.rs",
                "src/lib.rs",
                true,
            ),
        ] {
            let mut files = vec![
                ("src/lib.rs", root),
                ("src/definitions.rs", FOREIGN_DEFINITION),
                ("src/unselected.rs", FOREIGN_DEFINITION),
                ("src/other.rs", FOREIGN_DEFINITION),
            ];
            if consumer == "src/branch.rs" {
                files.push((consumer, branch));
            } else {
                files.push(("src/branch.rs", branch));
                files.push((consumer, FOREIGN_WRITTEN));
            }
            foreign_module_publication(files, consumer, definition, authorized);
        }
    }

    #[test]
    fn foreign_macro_publication_checks_nested_paths_and_inline_owners() {
        foreign_module_publication(
            vec![
                (
                    "src/lib.rs",
                    "#[macro_use] mod definitions; #[path = \"chosen/branch.rs\"] pub mod branch;",
                ),
                ("src/definitions.rs", FOREIGN_DEFINITION),
                ("src/chosen/branch.rs", "pub mod deeper;"),
                ("src/chosen/branch/deeper.rs", FOREIGN_WRITTEN),
                ("src/branch.rs", FOREIGN_WRITTEN),
            ],
            "src/chosen/branch/deeper.rs",
            "src/definitions.rs",
            true,
        );
        for (attribute, authorized) in [("#[macro_use]", true), ("", false)] {
            let root: &'static String = Box::leak(Box::new(format!(
                "{attribute} mod definitions {{ {FOREIGN_DEFINITION} }} {FOREIGN_WRITTEN}"
            )));
            foreign_module_publication(
                vec![("src/lib.rs", root.as_str())],
                "src/lib.rs",
                "src/lib.rs",
                authorized,
            );
            let root: &'static String = Box::leak(Box::new(format!(
                "{attribute} mod definitions {{ {FOREIGN_DEFINITION} }} pub mod api {{ {FOREIGN_WRITTEN} }}"
            )));
            foreign_module_publication(
                vec![("src/lib.rs", root.as_str())],
                "src/lib.rs",
                "src/lib.rs",
                authorized,
            );
        }
        // The importing scope is the nested a::b module.
        foreign_module_publication(
            vec![
                ("src/lib.rs", "pub mod a;"),
                ("src/a.rs", "pub mod b;"),
                (
                    "src/a/b.rs",
                    "#[path = \"owner.rs\"] #[macro_use] mod definitions; pub mod child;",
                ),
                ("src/a/owner.rs", FOREIGN_DEFINITION),
                ("src/a/b/child.rs", FOREIGN_WRITTEN),
            ],
            "src/a/b/child.rs",
            "src/a/owner.rs",
            true,
        );
    }

    const FOREIGN_DEFINITION: &str =
        "macro_rules! declare_abi { ($($tokens:tt)*) => { unsafe extern \"C\" { $($tokens)* } }; }";
    const FOREIGN_WRITTEN: &str =
        "declare_abi! { pub fn first(item: u32) -> i32; pub fn second(item: u8) -> i32; }";

    fn foreign_module_publication(
        files: Vec<(&str, &'static str)>,
        consumer: &str,
        definition: &str,
        authorized: bool,
    ) -> Vec<String> {
        let source = files
            .iter()
            .find(|(path, _)| *path == consumer)
            .expect("consumer")
            .1;
        let definition_source = files
            .iter()
            .find(|(path, _)| *path == definition)
            .expect("definition")
            .1;
        let base = authored_macro_fixture(files);
        let path = ProjectPath::new(consumer).expect("consumer path");
        let defining = ProjectPath::new(definition).expect("definition path");
        let limits = ExactPackageLimits::new(16, 2 * 1024 * 1024);
        let site = PackageAnalyzer::rust_lsp_macro_sites(&path, source, limits.syntax())[0];
        let offset = u64::try_from(definition_source.find("declare_abi").expect("macro name"))
            .expect("offset");
        let emitted =
            "unsafe extern \"C\" { pub fn first(item:u32)->i32; pub fn second(item:u8)->i32; }";
        let expansions = [RustLspMacroItems {
            site,
            definition: RustLspMacroDefinition {
                path: &defining,
                digest: static_digest(definition_source),
                range: SourceRange::new(offset, offset + 11).expect("definition range"),
            },
            expansion: emitted,
            names: &[],
        }];
        let exact = foreign_declarations::candidates(
            &path,
            source,
            site.invocation,
            emitted,
            limits.syntax(),
        )
        .into_iter()
        .map(|(range, (role, _))| (range, role))
        .collect::<Vec<_>>();
        assert_eq!(exact.len(), 4);
        let file = RustLspForeignDeclarationFile {
            macros: RustLspMacroFile {
                path: &path,
                digest: static_digest(source),
                expansions: &expansions,
            },
            declarations: &exact,
        };
        let producer = FactProducer {
            name: ProducerName::parse("rust-analyzer").expect("producer"),
            revision: ProducerRevision::parse("1").expect("revision"),
        };
        assert_foreign_labels(&base, file, authorized, &producer, limits)
    }

    fn assert_foreign_labels(
        base: &PackagePublication,
        file: RustLspForeignDeclarationFile<'_>,
        authorized: bool,
        producer: &FactProducer,
        limits: ExactPackageLimits,
    ) -> Vec<String> {
        let mut missing = file.declarations.to_vec();
        missing.pop();
        let mut duplicate = file.declarations.to_vec();
        duplicate.push(file.declarations[1]);
        let mut wrong_role = file.declarations.to_vec();
        wrong_role[0].1 = RustLspForeignDeclarationRole::Parameter;
        let mut declared = Vec::new();
        for (labels, accepted) in [
            (file.declarations, 4),
            (&missing, 2),
            (&duplicate, 2),
            (&wrong_role, 2),
        ] {
            let mut graph = base.clone();
            let admission = PackageAnalyzer::admit_rust_lsp_foreign_declarations(
                &mut graph,
                &[RustLspForeignDeclarationFile {
                    declarations: labels,
                    ..file
                }],
                producer,
                limits,
            )
            .expect("valid foreign proof");
            assert_eq!(admission.admitted, if authorized { accepted } else { 0 });
            assert_eq!(graph.edges, base.edges);
            graph.validate_facts().expect("valid authored graph");
            if accepted == 4 {
                declared = graph
                    .declarations
                    .iter()
                    .filter(|row| !base.declarations.contains(row))
                    .map(|row| row.symbol.to_string())
                    .collect();
            }
            if authorized && accepted == 4 {
                let names = graph
                    .declarations
                    .iter()
                    .filter(|row| row.source == "item")
                    .map(|row| row.symbol.as_str())
                    .collect::<Vec<_>>();
                assert!(
                    names
                        .iter()
                        .any(|name| name.ends_with("#first/item%23parameter0"))
                );
                assert!(
                    names
                        .iter()
                        .any(|name| name.ends_with("#second/item%23parameter0"))
                );
            }
        }
        declared.sort();
        declared
    }

    fn assert_foreign_capacity(
        base: &PackagePublication,
        file: RustLspForeignDeclarationFile<'_>,
        producer: &FactProducer,
        limits: ExactPackageLimits,
    ) {
        let limited = limits
            .with_declarations(
                u32::try_from(base.declarations.len() + 1).expect("fixture allowance"),
            )
            .expect("valid declaration allowance");
        let mut graph = base.clone();
        let refused = RustLspForeignDeclarationFile {
            macros: RustLspMacroFile {
                digest: static_digest("changed"),
                ..file.macros
            },
            ..file
        };
        assert_eq!(
            PackageAnalyzer::admit_rust_lsp_foreign_declarations(
                &mut graph,
                &[refused],
                producer,
                limits,
            )
            .expect("wrong digest fallback")
            .admitted,
            0
        );
        let capped = PackageAnalyzer::admit_rust_lsp_foreign_declarations(
            &mut graph,
            &[file],
            producer,
            limited,
        )
        .expect("bounded publication");
        assert_eq!(capped.admitted, 1);
        assert!(capped.dropped_at_limit > 0);
        assert!(
            base.declarations
                .iter()
                .all(|row| graph.declarations.contains(row))
        );
        assert_eq!(graph.edges, base.edges);
    }

    fn authored_macro_fixture(files: Vec<(&str, &'static str)>) -> PackagePublication {
        fixture::captured_analysis(ShippedLanguage::Rust, files, Some(("Cargo.toml", MANIFEST)))
            .expect("authored fixture")
            .publication()
            .clone()
    }

    fn assert_authored_contribution(
        accepted: &PackagePublication,
        base: &PackagePublication,
        name: SourceRange,
    ) {
        let created = accepted
            .declarations
            .iter()
            .find(|row| row.symbol.as_str().ends_with("/api#Produced"))
            .expect("authored name contribution");
        assert_eq!(created.source, "Produced");
        assert_eq!(created.range.start, name.start());
        assert_eq!(created.range.end, name.end());
        assert!(created.signature_indices.is_empty());
        assert_eq!(accepted.edges, base.edges);
        accepted.validate_facts().expect("validated package facts");
        assert!(
            accepted
                .declarations
                .iter()
                .all(|row| !row.symbol.as_str().ends_with("#Produced/generated"))
        );
        let owner = accepted
            .objects
            .iter()
            .find(|row| row.fqdn.as_ref() == Some(&created.symbol))
            .expect("type object");
        assert!(
            owner
                .container
                .as_ref()
                .expect("module container")
                .as_str()
                .ends_with("/api")
        );
    }
}
