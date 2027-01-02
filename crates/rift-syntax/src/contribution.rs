use rift_protocol::language::ShippedLanguage;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use rift_core::{
    Contribution, ContributionKey, ContributionOrigin, ContributionReference, ExactKind,
    PortableSymbolFacts, ProjectPath, ProviderId, ProviderRevision, ProviderSymbolId,
    SourceApplicability, SourceKind, SourceLocation, SourceRange, SourceRevision, SourceUnitId,
    TreeRevision, declaration_address,
};
use rift_error::RiftError;
use rift_protocol::identity::SymbolAddress;
use rift_provider::{ProviderPublication, SourceBlock};

use crate::{SyntaxDocument, SyntaxFacts};

/// Stable identity of built-in syntax Contribution provider.
pub const SYNTAX_PROVIDER_ID: &str = "syntax";

/// One established export alias and its defining provider identity.
#[derive(Debug, Clone, PartialEq)]
pub struct PlacedAlias {
    /// Exported name.
    pub name: String,
    /// Provider-local qualified exported name.
    pub qualified_name: String,
    /// Established logical alias identity.
    pub identity: SymbolAddress,
    /// Defining declaration identity supplied to normalization.
    pub target_identity: String,
    /// Exact declaration binding selected by the export resolver.
    pub target_source: Option<rift_core::DeclarationBinding>,
    /// Path of the selected source when the alias targets its module.
    pub module_target: Option<Box<str>>,
    /// Original export statement range.
    pub range: crate::ByteRange,
    /// Written restricted visibility; absent for an unrestricted public export.
    pub visibility: Option<String>,
}

impl PlacedAlias {
    /// Whether both export the same declaration under the same name, wherever it lies in
    /// its source.
    fn agrees_beside_place(&self, other: &Self) -> bool {
        let Self {
            name,
            qualified_name,
            identity,
            target_identity,
            target_source,
            module_target,
            range,
            visibility,
        } = self;
        let unit = rift_core::DeclarationBinding::unit;
        *name == other.name
            && *qualified_name == other.qualified_name
            && *identity == other.identity
            && *target_identity == other.target_identity
            && target_source.as_ref().map(unit) == other.target_source.as_ref().map(unit)
            && *module_target == other.module_target
            && *range == other.range
            && *visibility == other.visibility
    }
}

/// Logical identity and language supplied by an established declaration mapping.
#[derive(Debug, Clone, PartialEq)]
pub struct LogicalDeclaration {
    /// Established target identity.
    pub identity: SymbolAddress,
    /// Language of that logical target.
    pub language: rift_protocol::read::Language,
}

/// Logical identities of physical declarations keyed by qualified name and ordinal.
pub type ScopedIdentityAnchors = BTreeMap<String, BTreeMap<usize, SymbolAddress>>;

/// Where one document's declarations are filed: origin, source unit, and identity path.
///
/// `unit` is the [`SourceUnitId`] every declaration's binding names, and
/// `identity_path` is the path segment each [`SymbolAddress`] embeds after the
/// language. The project placement files a document under
/// `rift://source?namespace=local&path=<path>` with the path itself as the identity path;
/// a dependency placement names the package's own unit and embeds
/// `<manager>/<name>@<version>/<path>` instead.
#[derive(Debug, Clone, PartialEq)]
pub struct DocumentPlacement {
    origin: ContributionOrigin,
    unit: SourceUnitId,
    identity_path: String,
    identity_anchors: Option<Arc<BTreeMap<String, SymbolAddress>>>,
    scoped_identity_anchors: Option<Arc<ScopedIdentityAnchors>>,
    module: Option<SymbolAddress>,
    module_path: Vec<String>,
    rust_package: Option<String>,
    aliases: Vec<PlacedAlias>,
    logical_declarations: BTreeMap<String, LogicalDeclaration>,
    /// Rust scopes where the crate replaces a prelude attribute macro.
    rust_replaced_scopes: RustReplacedScopes,
}

/// Scopes of one Rust file where its crate replaces a prelude attribute macro, so the
/// attributed item expands there like any other attribute macro.
///
/// Scopes are syntax nodes, so they nest or are disjoint: each sorted union answers a
/// range with one search.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RustReplacedScopes {
    prelude: crate::RustPreludeMacros,
    all: Vec<crate::ByteRange>,
    blocks: Vec<crate::ByteRange>,
}

impl RustReplacedScopes {
    /// Collects scopes, each with whether it is a block rather than a module or the file.
    #[must_use]
    pub fn new(scopes: impl Iterator<Item = (crate::ByteRange, bool)>) -> Self {
        let (mut all, mut blocks) = (Vec::new(), Vec::new());
        for (scope, block) in scopes {
            all.push(scope);
            if block {
                blocks.push(scope);
            }
        }
        Self {
            prelude: crate::RustPreludeMacros::NONE,
            all: Self::union(all),
            blocks: Self::union(blocks),
        }
    }

    /// Remember the macros inherited from other files. The argument
    /// ranges themselves belong to the current text of this file.
    #[must_use]
    pub fn with_prelude(mut self, prelude: crate::RustPreludeMacros) -> Self {
        self.prelude = prelude;
        self
    }

    /// The macros inherited from other files, without ranges tied to this revision.
    #[must_use]
    pub fn inherited(&self) -> Self {
        Self::default().with_prelude(self.prelude)
    }

    fn union(mut scopes: Vec<crate::ByteRange>) -> Vec<crate::ByteRange> {
        scopes.sort_unstable();
        let mut merged = Vec::<crate::ByteRange>::with_capacity(scopes.len());
        for scope in scopes {
            match merged.last_mut() {
                Some(last) if scope.start <= last.end => last.end = last.end.max(scope.end),
                _ => merged.push(scope),
            }
        }
        merged
    }

    fn encloses(scopes: &[crate::ByteRange], range: crate::ByteRange) -> bool {
        scopes
            .partition_point(|scope| scope.start <= range.start)
            .checked_sub(1)
            .and_then(|index| scopes.get(index))
            .is_some_and(|scope| scope.encloses(range))
    }

    /// Whether the file has no such scope.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.all.is_empty() && !self.prelude.intersects(crate::RustPreludeMacros::ALL)
    }

    /// Every scope, sorted and disjoint.
    #[must_use]
    pub fn all(&self) -> &[crate::ByteRange] {
        &self.all
    }
}

impl DocumentPlacement {
    /// Files declarations under `unit` and keys provider declarations by `identity_path`.
    #[must_use]
    pub fn new(
        origin: ContributionOrigin,
        unit: SourceUnitId,
        identity_path: impl Into<String>,
    ) -> Self {
        Self {
            origin,
            unit,
            identity_path: identity_path.into(),
            identity_anchors: None,
            scoped_identity_anchors: None,
            module: None,
            module_path: Vec::new(),
            rust_package: None,
            aliases: Vec::new(),
            logical_declarations: BTreeMap::new(),
            rust_replaced_scopes: RustReplacedScopes::default(),
        }
    }

    /// The project placement: `rift://source?namespace=local&path=<path>` with the path itself.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the document's path breaks
    /// source-unit rules.
    pub fn project(document: &SyntaxDocument) -> Result<Self, RiftError> {
        Self::project_path(document.path())
    }

    /// The project placement for one project-relative path.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the path breaks source-unit rules.
    pub fn project_path(path: &ProjectPath) -> Result<Self, RiftError> {
        let location = SourceLocation::Project { package: None };
        let origin = ContributionOrigin::new(Some(location), SourceKind::Authored)?;
        Ok(Self::new(
            origin,
            source_unit_for_path(path)?,
            path.as_str(),
        ))
    }

    /// Copies the checked physical source identity before applying current namespace placement.
    #[must_use]
    pub fn physical_source(&self) -> Self {
        Self::new(
            self.origin.clone(),
            self.unit.clone(),
            self.identity_path.clone(),
        )
    }

    /// Heap material held by this placement, charging shared identity allocations through
    /// the supplied tracker.
    #[must_use]
    pub fn retained_heap<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        use get_size2::GetSize;
        let (origin, tracker) = self.origin.get_heap_size_with_tracker(tracker);
        let (unit, tracker) = self.unit.get_heap_size_with_tracker(tracker);
        let (module, tracker) = self.module.get_heap_size_with_tracker(tracker);
        let (anchors, tracker) = match &self.identity_anchors {
            Some(anchors) => {
                rift_protocol::retained_arc_material(anchors, tracker, |anchors, tracker| {
                    rift_protocol::retained_map_material(
                        anchors,
                        tracker,
                        GetSize::get_heap_size_with_tracker,
                    )
                })
            }
            None => (0, tracker),
        };
        let (scoped_anchors, tracker) = match &self.scoped_identity_anchors {
            Some(anchors) => {
                rift_protocol::retained_arc_material(anchors, tracker, |anchors, tracker| {
                    rift_protocol::retained_map_material(anchors, tracker, |ranges, tracker| {
                        rift_protocol::retained_map_material(
                            ranges,
                            tracker,
                            GetSize::get_heap_size_with_tracker,
                        )
                    })
                })
            }
            None => (0, tracker),
        };
        let (mappings, mut tracker) = rift_protocol::retained_map_material(
            &self.logical_declarations,
            tracker,
            |logical, tracker| {
                let (id, tracker) = logical.identity.get_heap_size_with_tracker(tracker);
                let (language, tracker) = logical.language.get_heap_size_with_tracker(tracker);
                (id.saturating_add(language), tracker)
            },
        );
        let mut bytes = [
            origin,
            unit,
            self.identity_path.capacity(),
            module,
            self.module_path
                .capacity()
                .saturating_mul(std::mem::size_of::<String>()),
            self.module_path.iter().map(String::capacity).sum(),
            self.rust_package.as_ref().map_or(0, String::capacity),
            anchors,
            scoped_anchors,
            mappings,
            self.aliases
                .capacity()
                .saturating_mul(std::mem::size_of::<PlacedAlias>()),
        ]
        .into_iter()
        .fold(0usize, usize::saturating_add);
        for alias in &self.aliases {
            let (identity, tracker_after_identity) =
                alias.identity.get_heap_size_with_tracker(tracker);
            let (target_source, next) = alias
                .target_source
                .get_heap_size_with_tracker(tracker_after_identity);
            tracker = next;
            bytes = [
                identity,
                target_source,
                alias.name.capacity(),
                alias.qualified_name.capacity(),
                alias.target_identity.capacity(),
                alias.module_target.as_deref().map_or(0, str::len),
                alias.visibility.as_ref().map_or(0, String::capacity),
            ]
            .into_iter()
            .fold(bytes, usize::saturating_add);
        }
        (bytes, tracker)
    }

    /// Structural key of the source placement and its ordered declaration mappings.
    #[must_use]
    pub fn placement_key(&self) -> Option<serde_json::Value> {
        let anchors = self
            .identity_anchors
            .as_deref()
            .into_iter()
            .flatten()
            .map(|(name, id)| (name, id.as_str()))
            .collect::<Vec<_>>();
        let scoped = self
            .scoped_identity_anchors
            .as_deref()
            .into_iter()
            .flatten()
            .map(|(name, anchors)| {
                let anchors = anchors
                    .iter()
                    .map(|(ordinal, id)| (ordinal, id.as_str()))
                    .collect::<Vec<_>>();
                (name, anchors)
            })
            .collect::<Vec<_>>();
        let aliases = self
            .aliases
            .iter()
            .map(|alias| {
                (
                    &alias.name,
                    &alias.qualified_name,
                    alias.identity.as_str(),
                    &alias.target_identity,
                    alias
                        .target_source
                        .as_ref()
                        .map(rift_protocol::read::SourceUnitSpan::from),
                    &alias.module_target,
                    alias.range,
                    &alias.visibility,
                )
            })
            .collect::<Vec<_>>();
        let declarations = self
            .logical_declarations
            .iter()
            .map(|(name, declaration)| (name, declaration.identity.as_str(), &declaration.language))
            .collect::<Vec<_>>();
        let material = (
            self.origin.location(),
            self.origin.source_kind(),
            self.unit.to_string(),
            &self.identity_path,
            anchors,
            scoped,
            self.module.as_ref().map(SymbolAddress::as_str),
            (&self.module_path, &self.rust_package),
            aliases,
            declarations,
            (
                &self.rust_replaced_scopes.all,
                &self.rust_replaced_scopes.blocks,
                self.rust_replaced_scopes.prelude,
            ),
        );
        serde_json::to_value(material).ok()
    }

    /// Where the declarations came from.
    #[must_use]
    pub const fn origin(&self) -> &ContributionOrigin {
        &self.origin
    }

    /// The source unit every declaration's binding names.
    #[must_use]
    pub const fn unit(&self) -> &SourceUnitId {
        &self.unit
    }

    /// The path carried in physical declaration keys.
    #[must_use]
    pub fn identity_path(&self) -> &str {
        &self.identity_path
    }

    /// Supplies established logical identities separately from physical provider keys.
    ///
    /// A declaration the map does not name stays an unresolved fact: a physical provider
    /// key never becomes a public identity.
    #[must_use]
    pub fn with_identity_anchors(mut self, anchors: BTreeMap<String, SymbolAddress>) -> Self {
        self.identity_anchors = (!anchors.is_empty()).then(|| Arc::new(anchors));
        self.scoped_identity_anchors = None;
        self
    }

    /// Supplies distinct identities for declarations of one name in separate scopes.
    #[must_use]
    pub fn with_scoped_identity_anchors(mut self, anchors: ScopedIdentityAnchors) -> Self {
        self.scoped_identity_anchors = (!anchors.is_empty()).then(|| Arc::new(anchors));
        self
    }

    /// Uses shared ordinary and scoped identities from the same namespace preparation.
    #[must_use]
    pub fn with_shared_identity_anchors(
        mut self,
        anchors: Option<Arc<BTreeMap<String, SymbolAddress>>>,
        scoped: Option<Arc<ScopedIdentityAnchors>>,
    ) -> Self {
        self.identity_anchors = anchors.filter(|anchors| !anchors.is_empty());
        self.scoped_identity_anchors = scoped.filter(|anchors| !anchors.is_empty());
        self
    }

    /// Shares the ordinary identity anchors held by this placement.
    #[must_use]
    pub const fn shared_identity_anchors(&self) -> Option<&Arc<BTreeMap<String, SymbolAddress>>> {
        self.identity_anchors.as_ref()
    }

    /// Shares the identities of physical declarations that have the same qualified name.
    #[must_use]
    pub const fn shared_scoped_identity_anchors(&self) -> Option<&Arc<ScopedIdentityAnchors>> {
        self.scoped_identity_anchors.as_ref()
    }

    /// Records the manifest directory of the crate root that placed this file.
    #[must_use]
    pub fn with_rust_package(mut self, directory: Option<String>) -> Self {
        self.rust_package = directory;
        self
    }

    /// The directory of the manifest owning this Rust placement.
    #[must_use]
    pub fn rust_package(&self) -> Option<&str> {
        self.rust_package.as_deref()
    }

    /// Supplies the established module of the document.
    #[must_use]
    pub fn with_module(mut self, module: Option<SymbolAddress>) -> Self {
        self.module_path = module
            .as_ref()
            .map_or_else(Vec::new, |module| module.path().module().to_vec());
        self.module = module.filter(|_| !self.module_path.is_empty());
        self
    }

    /// Supplies the Rust scopes where this placement's crate replaces a prelude
    /// attribute macro, so the attributed item expands there.
    #[must_use]
    pub fn with_rust_replaced_scopes(mut self, scopes: RustReplacedScopes) -> Self {
        self.rust_replaced_scopes = scopes;
        self
    }

    /// Whether a scope where a replaced prelude attribute expands encloses `range`. An
    /// item the expansion adds can take any name there, so reads of locals inside are
    /// unproved.
    #[must_use]
    pub fn rust_replaced_scope_encloses(&self, range: crate::ByteRange) -> bool {
        RustReplacedScopes::encloses(&self.rust_replaced_scopes.all, range)
    }

    /// Whether a block where a replaced prelude attribute expands encloses `range`. An
    /// item the expansion adds to a block can take a name that the block reads from an
    /// enclosing scope. A module cannot gain a second item of a name it declares.
    #[must_use]
    pub fn rust_replaced_block_encloses(&self, range: crate::ByteRange) -> bool {
        RustReplacedScopes::encloses(&self.rust_replaced_scopes.blocks, range)
    }

    /// Prelude macro names replaced by the enclosing crate or module.
    #[must_use]
    pub const fn rust_inherited_macros(&self) -> crate::RustPreludeMacros {
        self.rust_replaced_scopes.prelude
    }

    /// The established module of the document.
    #[must_use]
    pub const fn module(&self) -> Option<&SymbolAddress> {
        self.module.as_ref()
    }

    /// The path of the established module, from its crate name on; empty without one.
    #[must_use]
    pub fn module_path(&self) -> &[String] {
        &self.module_path
    }

    /// Returns the current established identity for one qualified name, which every
    /// declaration spelling it shares.
    #[must_use]
    pub fn logical_identity(&self, qualified_name: &str) -> Option<&SymbolAddress> {
        self.logical_declarations
            .get(qualified_name)
            .map(|declaration| &declaration.identity)
            .or_else(|| self.identity_anchors.as_ref()?.get(qualified_name))
    }

    /// Returns the identity of this physical declaration, including any scoped override.
    #[must_use]
    pub fn logical_identity_for_symbol(
        &self,
        symbol: &crate::SyntaxSymbol,
    ) -> Option<&SymbolAddress> {
        self.logical_declarations
            .get(&symbol.qualified_name)
            .map(|declaration| &declaration.identity)
            .or_else(|| self.syntax_identity_anchor(symbol))
    }

    // The scoped identity names an already placed bare local declaration.
    fn scoped_local_property_owner<'facts>(
        &self,
        symbol: &crate::SyntaxSymbol,
        earlier: &HashMap<&str, (&'facts crate::SyntaxSymbol, usize)>,
    ) -> Option<&'facts crate::SyntaxSymbol> {
        if symbol.kind != "property"
            || (symbol.container.is_some()
                && symbol.syntax_element_kind != Some("shorthand_property_identifier"))
        {
            return None;
        }
        let scoped = self
            .scoped_identity_anchors
            .as_ref()?
            .get(&symbol.qualified_name)?
            .get(&symbol.declaration_ordinal)?;
        let parent = scoped.path().parent()?;
        let (owner, _) = *earlier.get(parent.declarations().last()?.as_str())?;
        let parent = scoped.with_path(&parent).ok()?;
        (owner.syntax_element_kind == Some("variable_declarator")
            && owner.kind == "variable"
            && owner.container.is_none()
            && self.logical_identity_for_symbol(owner) == Some(&parent))
        .then_some(owner)
    }

    fn syntax_identity_anchor(&self, symbol: &crate::SyntaxSymbol) -> Option<&SymbolAddress> {
        self.scoped_identity_anchors
            .as_ref()
            .and_then(|groups| groups.get(&symbol.qualified_name))
            .and_then(|anchors| anchors.get(&symbol.declaration_ordinal))
            .or_else(|| self.identity_anchors.as_ref()?.get(&symbol.qualified_name))
    }

    /// Supplies source-backed export aliases beside existing declarations.
    #[must_use]
    pub fn with_aliases(mut self, aliases: Vec<PlacedAlias>) -> Self {
        self.aliases = aliases;
        self
    }

    /// Whether `other` places the declarations of this source unit as this placement does,
    /// whatever aliases either of them holds.
    #[must_use]
    pub fn places_alike(&self, other: &Self) -> bool {
        self.origin == other.origin
            && self.unit == other.unit
            && self.identity_path == other.identity_path
            && self.identity_anchors == other.identity_anchors
            && self.scoped_identity_anchors == other.scoped_identity_anchors
            && self.module == other.module
            && self.module_path == other.module_path
            && self.rust_package == other.rust_package
            && self.logical_declarations == other.logical_declarations
            && self.rust_replaced_scopes == other.rust_replaced_scopes
    }

    /// The explicit aliases declared by this source unit.
    #[must_use]
    pub fn aliases(&self) -> &[PlacedAlias] {
        &self.aliases
    }

    /// Whether `other` places the document alike, except that a declaration an alias names
    /// may lie elsewhere in its source: an edit above it moves it.
    #[must_use]
    pub fn agrees_beside_alias_places(&self, other: &Self) -> bool {
        let Self {
            origin,
            unit,
            identity_path,
            identity_anchors,
            scoped_identity_anchors,
            module,
            module_path,
            rust_package,
            aliases,
            logical_declarations,
            rust_replaced_scopes,
        } = self;
        *origin == other.origin
            && *unit == other.unit
            && *identity_path == other.identity_path
            && *identity_anchors == other.identity_anchors
            && *scoped_identity_anchors == other.scoped_identity_anchors
            && *module == other.module
            && *module_path == other.module_path
            && *rust_package == other.rust_package
            && *logical_declarations == other.logical_declarations
            && *rust_replaced_scopes == other.rust_replaced_scopes
            && aliases.len() == other.aliases.len()
            && aliases
                .iter()
                .zip(&other.aliases)
                .all(|(alias, other)| alias.agrees_beside_place(other))
    }

    /// Number of additional export alias declarations.
    #[must_use]
    pub fn aliases_count(&self) -> usize {
        self.aliases.len()
    }

    /// Supplies established logical mappings while preserving physical source bindings.
    #[must_use]
    pub fn with_logical_declarations(
        mut self,
        declarations: BTreeMap<String, LogicalDeclaration>,
    ) -> Self {
        self.logical_declarations = declarations;
        self
    }
}

/// Collects syntax documents into one atomic provider publication.
#[derive(Debug)]
pub struct SyntaxPublicationBuilder {
    provider: ProviderId,
    publication: ProviderRevision,
    source_revision: SourceRevision,
    tree_revision: TreeRevision,
    blocks: Vec<SourceBlock>,
    admitted: usize,
    carried: Vec<(std::ops::Range<usize>, usize)>,
}

impl SyntaxPublicationBuilder {
    /// Starts one syntax provider publication.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when built-in provider identity is
    /// invalid.
    pub fn new(
        publication: ProviderRevision,
        source_revision: SourceRevision,
        tree_revision: TreeRevision,
    ) -> Result<Self, RiftError> {
        Ok(Self {
            provider: ProviderId::new(SYNTAX_PROVIDER_ID)?,
            publication,
            source_revision,
            tree_revision,
            blocks: Vec::new(),
            admitted: 0,
            carried: Vec::new(),
        })
    }

    /// Number of rows already admitted in provider order.
    #[must_use]
    pub fn admitted_len(&self) -> usize {
        self.admitted
    }

    /// Copies a previously admitted source block under this publication's revision.
    ///
    /// The caller compares the captured syntax and complete placement before offering
    /// the block. The builder checks its provider, physical unit, and revisions.
    /// A refused block leaves this builder unchanged. `held` is the publication
    /// [`Self::build_reusing`] is given; a block of another one is added by
    /// [`Self::add_shared_source`].
    pub fn add_unchanged_source(
        &mut self,
        held: &ProviderPublication,
        range: std::ops::Range<usize>,
        unit: &SourceUnitId,
        revision: (SourceRevision, TreeRevision),
    ) -> bool {
        let start = self.admitted;
        if !self.add_shared_source(held, range.clone(), unit, revision) {
            return false;
        }
        if !range.is_empty() {
            if let Some((prior, target)) = self.carried.last_mut()
                && prior.end == range.start
                && *target + prior.len() == start
            {
                prior.end = range.end;
            } else {
                self.carried.push((range, start));
            }
        }
        true
    }

    /// Copies a source block of `other`, under the same comparison by the caller and the
    /// same checks as [`Self::add_unchanged_source`]. `other` can be any publication of this
    /// provider: its ordinals are not reused.
    pub fn add_shared_source(
        &mut self,
        other: &ProviderPublication,
        range: std::ops::Range<usize>,
        unit: &SourceUnitId,
        revision: (SourceRevision, TreeRevision),
    ) -> bool {
        if other.provider() != &self.provider || range.start > range.end {
            return false;
        }
        let Some(block) = other.carry_source(
            range,
            unit,
            revision,
            (self.publication, self.source_revision, self.tree_revision),
        ) else {
            return false;
        };
        self.admitted += block.len();
        if !block.is_empty() {
            self.blocks.push(block);
        }
        true
    }

    /// Adds every declaration from one project-tree syntax document.
    ///
    /// The project placement is [`DocumentPlacement::project`]; the document
    /// either contributes every declaration or changes nothing.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when source identity or one
    /// Contribution is invalid.
    pub fn add_document(&mut self, document: &SyntaxDocument) -> Result<(), RiftError> {
        let placement = DocumentPlacement::project(document)?;
        self.add_document_placed(document, &placement)
    }

    /// Adds every declaration from one syntax document under `placement`.
    ///
    /// Each declaration's binding names the placement's unit, its identity
    /// embeds the placement's identity path, and its origin is the placement's.
    /// Document either contributes every declaration or changes nothing.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when one symbol FQDN or one
    /// Contribution is invalid.
    pub fn add_document_placed(
        &mut self,
        document: &SyntaxDocument,
        placement: &DocumentPlacement,
    ) -> Result<(), RiftError> {
        self.add_facts_placed(document.facts(), placement)
    }

    /// Adds the primary declarations from path-independent syntax facts under `placement`.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when one symbol FQDN or Contribution is invalid.
    pub fn add_facts_placed(
        &mut self,
        syntax: &SyntaxFacts,
        placement: &DocumentPlacement,
    ) -> Result<(), RiftError> {
        self.add_facts_placed_with_bindings(syntax, placement, false)
    }

    /// Adds the primary declarations and, when `package_bindings` is set, every source-local
    /// package binding with a canonical package anchor.
    ///
    /// # Errors
    ///
    /// Returns `RiftError` when one symbol FQDN or Contribution is invalid.
    pub fn add_facts_placed_with_bindings(
        &mut self,
        syntax: &SyntaxFacts,
        placement: &DocumentPlacement,
        package_bindings: bool,
    ) -> Result<(), RiftError> {
        let language_segment = syntax.language().identity_segment();
        let mut additions: Vec<Contribution> = Vec::with_capacity(syntax.symbols().len());
        let mut latest: HashMap<&str, (&crate::SyntaxSymbol, usize)> = HashMap::new();
        let mut classes = HashMap::new();
        for symbol in syntax.symbols() {
            if symbol.is_package_binding()
                && ((!package_bindings && !symbol.is_rust_library_root())
                    || placement.logical_identity_for_symbol(symbol).is_none())
            {
                continue;
            }
            let logical = placement.logical_declarations.get(&symbol.qualified_name);
            let address = symbol.provider_address(&language_segment, placement.identity_path());
            let provider_symbol = ProviderSymbolId::for_symbol(&address)?;
            let anchor = logical
                .map_or_else(
                    || placement.syntax_identity_anchor(symbol),
                    |logical| Some(&logical.identity),
                )
                .cloned();
            let language = logical.map_or_else(|| syntax.language(), |logical| &logical.language);
            let mut facts = symbol.placed_facts(language, anchor.as_ref());
            let first = *classes.entry(symbol.kind).or_insert(additions.len());
            if let Some(prior) = additions.get(first).and_then(Contribution::facts) {
                facts.share_class_with(prior);
            }
            let container = placement
                .scoped_local_property_owner(symbol, &latest)
                .map(|owner| (owner.qualified_name.as_str(), owner.declaration_ordinal))
                .or_else(|| {
                    let container = symbol.container.as_deref()?;
                    Some((
                        container,
                        enclosing_ordinal(latest.get(container).map(|row| row.0), symbol),
                    ))
                });
            if let Some((container, ordinal)) = container {
                let reference = match latest.get(container) {
                    Some((owner, position)) if owner.declaration_ordinal == ordinal => {
                        additions[*position].key().reference().clone()
                    }
                    _ => {
                        let address = declaration_address(
                            &language_segment,
                            placement.identity_path(),
                            container,
                            ordinal,
                        );
                        ContributionReference::new(
                            self.provider.clone(),
                            ProviderSymbolId::for_symbol(&address)?,
                        )
                    }
                };
                facts = facts.container(reference);
            }
            latest.insert(symbol.qualified_name.as_str(), (symbol, additions.len()));
            let source = rift_core::DeclarationBinding::new(
                placement.unit().clone(),
                if symbol.kind == "module"
                    && symbol.item_range == (crate::ByteRange { start: 0, end: 0 })
                {
                    SourceRange::empty()
                } else {
                    SourceRange::new(symbol.item_range.start, symbol.item_range.end)?
                },
            );
            let mut contribution = Contribution::builder(
                ContributionKey::new(self.provider.clone(), self.publication, provider_symbol),
                SourceApplicability::Exact {
                    source_revision: self.source_revision,
                    tree_revision: self.tree_revision,
                },
                facts,
                placement.origin().clone(),
            )
            .source(source);
            if let Some(anchor) = anchor {
                contribution = contribution.identity_anchor(anchor);
            }
            additions.push(contribution.build()?);
        }
        self.add_alias_contributions(syntax, placement, &mut additions)?;
        if !additions.is_empty() {
            let block = SourceBlock::new(
                &self.provider,
                placement.unit(),
                (self.publication, self.source_revision, self.tree_revision),
                additions,
            )?;
            self.admitted += block.len();
            self.blocks.push(block);
        }
        Ok(())
    }

    fn add_alias_contributions(
        &self,
        syntax: &SyntaxFacts,
        placement: &DocumentPlacement,
        additions: &mut Vec<Contribution>,
    ) -> Result<(), RiftError> {
        let language_segment = syntax.language().identity_segment();
        let mut ordinals = placement
            .aliases
            .iter()
            .map(|alias| (alias.qualified_name.as_str(), 0))
            .collect::<BTreeMap<_, usize>>();
        // A declaration of the name can be another symbol, so each alias takes the next
        // ordinal after the file's declarations of it.
        for symbol in syntax.symbols() {
            if let Some(ordinal) = ordinals.get_mut(symbol.qualified_name.as_str()) {
                *ordinal = symbol.declaration_ordinal.saturating_add(1).max(*ordinal);
            }
        }
        for alias in &placement.aliases {
            let ordinal = ordinals.entry(&alias.qualified_name).or_default();
            let identity = declaration_address(
                &language_segment,
                placement.identity_path(),
                &alias.qualified_name,
                *ordinal,
            );
            *ordinal += 1;
            let provider_symbol = ProviderSymbolId::for_symbol(&identity)?;
            let target = ContributionReference::new(
                self.provider.clone(),
                ProviderSymbolId::for_symbol(&alias.target_identity)?,
            );
            let source = rift_core::DeclarationBinding::new(
                placement.unit().clone(),
                SourceRange::new(alias.range.start, alias.range.end)?,
            );
            let mut kinds = vec![rift_protocol::read::SymbolKind::Alias];
            if alias.module_target.is_some() && alias.identity.path().declarations().is_empty() {
                kinds.push(rift_protocol::read::SymbolKind::Module);
            }
            if alias.visibility.is_none() {
                kinds.push(rift_protocol::read::SymbolKind::Public);
            }
            let facts = PortableSymbolFacts::new(
                syntax.language().clone(),
                alias.name.clone(),
                alias.qualified_name.clone(),
                ExactKind("export".to_owned()),
            )
            .kinds(kinds)
            .visibility(alias.visibility.as_deref().unwrap_or("public"));
            let edge = rift_core::ContributionEdge::new(rift_core::EdgeKind::Alias, target)
                .with_derivation(rift_protocol::read::EdgeDerivation::Syntax)
                .with_occurrence(source.clone())
                .with_target_source(alias.target_source.clone());
            additions.push(
                Contribution::builder(
                    ContributionKey::new(self.provider.clone(), self.publication, provider_symbol),
                    SourceApplicability::Exact {
                        source_revision: self.source_revision,
                        tree_revision: self.tree_revision,
                    },
                    facts,
                    placement.origin().clone(),
                )
                .source(source)
                .identity_anchor(alias.identity.clone())
                .edges(vec![edge])
                .build()?,
            );
        }
        Ok(())
    }

    /// Reuses the prior publication's ordinals for carried source rows.
    ///
    /// # Errors
    /// Returns the same validation failures as [`Self::build`].
    pub fn build_reusing(
        self,
        held: &ProviderPublication,
    ) -> Result<ProviderPublication, RiftError> {
        ProviderPublication::from_source_blocks(
            self.provider,
            (self.publication, self.source_revision, self.tree_revision),
            self.blocks,
            Some((held, &self.carried)),
        )
    }

    /// Validates and returns complete syntax provider publication.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when publication bounds or keys are
    /// invalid.
    pub fn build(self) -> Result<ProviderPublication, RiftError> {
        ProviderPublication::from_source_blocks(
            self.provider,
            (self.publication, self.source_revision, self.tree_revision),
            self.blocks,
            None,
        )
    }
}

/// The ordinal of the container declaration `latest` names for `symbol`: the latest
/// earlier declaration spelling the container's name, when it encloses `symbol`.
///
/// A qualified name never nests inside a declaration of itself, so no earlier declaration
/// of the name can enclose `symbol` when the latest one does not. A container no earlier
/// declaration encloses keeps ordinal 0, the address its name alone spells.
fn enclosing_ordinal(latest: Option<&crate::SyntaxSymbol>, symbol: &crate::SyntaxSymbol) -> usize {
    latest
        .filter(|container| container.range.encloses(symbol.range))
        .map_or(0, |container| container.declaration_ordinal)
}

/// Mints one syntax document's project source-unit identity.
///
/// The spelling is `rift://source?namespace=local&path=<escaped path>`, the identity every
/// project-tree Contribution carries, so a consumer joining another provider's
/// facts to this document addresses the same unit.
///
/// # Errors
///
/// Returns [`RiftError`] when the document's path breaks source-unit rules.
pub fn source_unit(document: &SyntaxDocument) -> Result<SourceUnitId, RiftError> {
    source_unit_for_path(document.path())
}

/// Mints one project source-unit identity from its canonical project path.
///
/// # Errors
///
/// Returns [`RiftError`] when the path breaks source-unit rules.
pub fn source_unit_for_path(path: &ProjectPath) -> Result<SourceUnitId, RiftError> {
    SourceUnitId::for_project(path)
}

impl crate::SyntaxSymbol {
    /// The provider-local address of this declaration under `language_segment` and
    /// `path`: its qualified name and declaration ordinal, as [`declaration_address`]
    /// spells them.
    #[must_use]
    pub fn provider_address(&self, language_segment: &str, path: &str) -> String {
        declaration_address(
            language_segment,
            path,
            &self.qualified_name,
            self.declaration_ordinal,
        )
    }

    /// Copies retained declaration facts without admitting a portable identity.
    #[must_use]
    pub fn facts(&self, language: &rift_protocol::read::Language) -> PortableSymbolFacts {
        self.facts_named(language, self.name.clone(), self.qualified_name.clone())
    }

    /// A Python module takes its name from the accepted import path at placement.
    fn placed_facts(
        &self,
        language: &rift_protocol::read::Language,
        anchor: Option<&SymbolAddress>,
    ) -> PortableSymbolFacts {
        let module = anchor.filter(|_| {
            ShippedLanguage::of(language) == Some(ShippedLanguage::Python)
                && self.qualified_name == crate::python::MODULE_QUALIFIED_NAME
        });
        let Some(module) = module else {
            return self.facts(language);
        };
        let path = module.path();
        let path = path.module();
        let Some(name) = path.last() else {
            return self.facts(language);
        };
        self.facts_named(language, name.clone(), path.join("."))
    }

    fn facts_named(
        &self,
        language: &rift_protocol::read::Language,
        name: String,
        qualified_name: String,
    ) -> PortableSymbolFacts {
        let kind = if self.kind == crate::python::SCOPED_ALIAS_KIND {
            "variable"
        } else {
            self.kind
        };
        let mut facts = PortableSymbolFacts::new(
            language.clone(),
            name,
            qualified_name,
            ExactKind(kind.to_owned()),
        )
        .kinds(self.kinds.clone())
        .with_shared_signatures(Arc::clone(&self.signatures))
        .with_shared_documentation(Arc::clone(&self.documentation));
        if let Some(visibility) = &self.visibility {
            facts = facts.visibility(visibility.clone());
        }
        facts
    }
}

#[cfg(test)]
mod tests {
    use crate::provider::SyntaxLimits;
    use rift_core::{ProjectPath, ProviderRevision, SourceRevision, TreeRevision};
    use rift_protocol::identity::SymbolAddress;

    use super::{DocumentPlacement, PlacedAlias, SyntaxPublicationBuilder};
    use crate::{RustSyntaxProvider, SyntaxProvider, SyntaxSource};

    fn publication(value: u64) -> ProviderRevision {
        ProviderRevision::new(value).expect("publication")
    }

    fn source_revision(value: u64) -> SourceRevision {
        SourceRevision::new(value).expect("source revision")
    }

    fn tree_revision(value: u64) -> TreeRevision {
        TreeRevision::new(value).expect("tree revision")
    }

    #[test]
    fn placement_shares_nonempty_anchors_and_preserves_owned_identity() {
        use std::{collections::BTreeMap, sync::Arc};
        let baseline = DocumentPlacement::project_path(&ProjectPath::new("file.ts").expect("path"))
            .expect("placement");
        let id = SymbolAddress::parse("rift://symbol/typescript/fixture#original").expect("fqdn");
        let anchors = Arc::new(BTreeMap::from([("f".into(), id.clone())]));
        let scoped = Arc::new(BTreeMap::from([(
            "f".into(),
            BTreeMap::from([(
                1,
                SymbolAddress::parse("rift://symbol/typescript/fixture#physical").expect("fqdn"),
            )]),
        )]));
        let shared = baseline
            .clone()
            .with_shared_identity_anchors(Some(Arc::clone(&anchors)), Some(Arc::clone(&scoped)));
        let owned = baseline
            .clone()
            .with_identity_anchors(anchors.as_ref().clone())
            .with_scoped_identity_anchors(scoped.as_ref().clone());
        assert_eq!(shared, owned);
        assert_eq!(
            shared.placement_key().expect("key"),
            owned.placement_key().expect("key")
        );
        let key = shared.placement_key().expect("key");
        assert_ne!(
            shared
                .clone()
                .with_module(Some(id.clone()))
                .placement_key()
                .expect("key"),
            key
        );
        let replaced = shared
            .clone()
            .with_rust_replaced_scopes(super::RustReplacedScopes::new(
                [(crate::ByteRange { start: 2, end: 9 }, false)].into_iter(),
            ));
        let blocked = shared
            .clone()
            .with_rust_replaced_scopes(super::RustReplacedScopes::new(
                [(crate::ByteRange { start: 2, end: 9 }, true)].into_iter(),
            ));
        assert_ne!(replaced.placement_key().expect("key"), key);
        assert_ne!(blocked.placement_key(), replaced.placement_key());
        let next = shared.clone();
        let (first_bytes, tracker) = shared.retained_heap(get_size2::StandardTracker::default());
        let (next_bytes, _) = next.retained_heap(tracker);
        assert!(next_bytes < first_bytes);

        assert!(Arc::ptr_eq(
            next.identity_anchors.as_ref().expect("anchors"),
            &anchors
        ));
        assert!(Arc::ptr_eq(
            next.scoped_identity_anchors.as_ref().expect("scoped"),
            &scoped
        ));
        assert_eq!(next.with_identity_anchors(BTreeMap::new()), baseline);
        assert_eq!(shared.logical_identity("f"), Some(&id));
        assert_eq!(
            baseline
                .clone()
                .with_shared_identity_anchors(Some(Arc::default()), Some(Arc::default())),
            baseline
        );
    }

    #[test]
    fn syntax_documents_publish_portable_facts_and_container_reference() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::syntax_documents_publish_portable_facts_and_container_reference"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let provider = RustSyntaxProvider::default();
        let path = ProjectPath::new("src/lib.rs").expect("path");
        let document = provider
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: "pub struct Beacon; impl Beacon { pub fn run() {} }",
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::default(),
            )
            .expect("syntax document");
        let mut builder =
            SyntaxPublicationBuilder::new(publication(1), source_revision(1), tree_revision(1))
                .expect("builder");
        builder.add_document(&document).expect("document");
        let publication = builder.build().expect("publication");
        let beacon = publication
            .contributions()
            .iter()
            .find(|contribution| {
                contribution
                    .facts()
                    .is_some_and(|facts| facts.name() == "Beacon")
            })
            .expect("Beacon");
        let run = publication
            .contributions()
            .iter()
            .find(|contribution| {
                contribution
                    .facts()
                    .is_some_and(|facts| facts.name() == "run")
            })
            .expect("run");
        assert_eq!(beacon.identity_anchor(), None);
        assert_eq!(
            beacon.key().reference().symbol().as_str(),
            "rift://declaration/rust/src/lib.rs/Beacon"
        );
        assert_eq!(
            run.facts()
                .expect("portable facts")
                .container_reference()
                .map(|reference| reference.symbol().as_str()),
            Some("rift://declaration/rust/src/lib.rs/Beacon#1")
        );
        assert_eq!(
            run.facts().expect("portable facts").visibility_spelling(),
            Some("pub")
        );
    }

    /// Repeated declarations of one module publish under distinct provider keys, and each
    /// member's container reference names the declaration enclosing it.
    #[test]
    fn repeated_declarations_publish_distinct_keys_and_enclosing_containers() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::repeated_declarations_publish_distinct_keys_and_enclosing_containers"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let provider = RustSyntaxProvider::default();
        let path = ProjectPath::new("src/lib.rs").expect("path");
        let document = provider
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: "#[cfg(unix)]\nmod sys { pub fn open() {} }\n#[cfg(windows)]\nmod sys { pub fn open() {} }\n",
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::default(),
            )
            .expect("syntax document");
        let mut builder =
            SyntaxPublicationBuilder::new(publication(1), source_revision(1), tree_revision(1))
                .expect("builder");
        builder.add_document(&document).expect("document");
        let publication = builder.build().expect("distinct keys publish");
        let rows = publication.contributions();
        let first = rows[1].facts().expect("first open");
        let second = rows[3].facts().expect("second open");
        assert!(std::ptr::eq(
            rows[0].key().reference().symbol().as_str(),
            first.container_reference().expect("sys").symbol().as_str(),
        ));
        assert!(std::ptr::eq(first.language(), second.language()));
        assert!(std::ptr::eq(first.kind(), second.kind()));
        let keys = publication
            .contributions()
            .iter()
            .map(|contribution| {
                let facts = contribution.facts().expect("portable facts");
                (
                    contribution.key().reference().symbol().as_str().to_owned(),
                    facts
                        .container_reference()
                        .map(|reference| reference.symbol().as_str().to_owned()),
                )
            })
            .collect::<Vec<_>>();
        let address = |name: &str| format!("rift://declaration/rust/src/lib.rs/{name}");
        assert_eq!(
            keys,
            [
                (address("sys"), None),
                (address("sys::open"), Some(address("sys"))),
                (address("sys#1"), None),
                (address("sys::open#1"), Some(address("sys#1"))),
            ]
        );
    }

    /// An export alias that spells the name of a declaration keeps a key of its own, after
    /// every declaration of that name, whichever of the two the source writes first.
    #[test]
    fn export_aliases_publish_keys_after_the_declarations_they_share_a_name_with() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::export_aliases_publish_keys_after_the_declarations_they_share_a_name_with"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let provider = RustSyntaxProvider::default();
        let path = ProjectPath::new("src/facade.rs").expect("path");
        let text = "impl Task { pub fn start() {} }\npub use crate::task::{Job, Task};\nimpl Clone for Task { fn clone(&self) -> Self { Task } }\n";
        let document = provider
            .analyze(
                SyntaxSource {
                    path: &path,
                    text,
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::default(),
            )
            .expect("syntax document");
        let alias = |name: &str, module: &str| PlacedAlias {
            target_source: None,
            name: name.to_owned(),
            qualified_name: name.to_owned(),
            identity: SymbolAddress::parse(&format!("rift://symbol/rust/fixture/{module}/{name}"))
                .expect("alias identity"),
            target_identity: rift_core::declaration_address("rust", "src/task.rs", name, 0),
            module_target: None,
            range: crate::ByteRange { start: 32, end: 65 },
            visibility: None,
        };
        let placement = DocumentPlacement::project(&document)
            .expect("placement")
            .with_aliases(vec![
                alias("Job", "facade"),
                alias("Task", "facade"),
                alias("Task", "again"),
            ]);
        let mut builder =
            SyntaxPublicationBuilder::new(publication(1), source_revision(1), tree_revision(1))
                .expect("builder");
        builder
            .add_document_placed(&document, &placement)
            .expect("document");
        let publication = builder.build().expect("distinct keys publish");
        let keys = publication
            .contributions()
            .iter()
            .map(|contribution| {
                (
                    contribution.key().reference().symbol().as_str().to_owned(),
                    contribution
                        .edges()
                        .iter()
                        .map(|edge| edge.target().symbol().as_str().to_owned())
                        .collect::<Vec<_>>(),
                )
            })
            .collect::<Vec<_>>();
        let address = |name: &str| format!("rift://declaration/rust/src/facade.rs/{name}");
        let target = |name: &str| vec![format!("rift://declaration/rust/src/task.rs/{name}")];
        assert_eq!(
            keys,
            [
                (address("Task"), vec![]),
                (address("Task::start"), vec![]),
                (address("Task#1"), vec![]),
                (address("Task::clone"), vec![]),
                (address("Job"), target("Job")),
                (address("Task#2"), target("Task")),
                (address("Task#3"), target("Task")),
            ]
        );
    }

    #[test]
    fn publication_bound_accepts_exact_contribution_count() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::publication_bound_accepts_exact_contribution_count"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let provider = RustSyntaxProvider::default();
        let path = ProjectPath::new("src/lib.rs").expect("path");
        let document = provider
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: "pub struct Beacon;",
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::default(),
            )
            .expect("syntax document");
        let mut builder =
            SyntaxPublicationBuilder::new(publication(1), source_revision(1), tree_revision(1))
                .expect("builder");
        builder.add_document(&document).expect("document");
        let publication = builder.build().expect("publication");
        assert_eq!(publication.contributions().len(), 1);
    }

    #[test]
    fn contribution_shares_signature_and_documentation_storage_with_syntax_facts() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::contribution_shares_signature_and_documentation_storage_with_syntax_facts"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let provider = RustSyntaxProvider::default();
        let path = ProjectPath::new("src/lib.rs").expect("path");
        let document = provider
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: "/// Beacon docs.\npub fn beacon(value: u8) -> u8 { value }\n",
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::default(),
            )
            .expect("syntax document");
        let symbol = document
            .symbols()
            .first()
            .expect("syntax document has one symbol");
        assert!(!symbol.signatures.is_empty(), "fixture has signature");
        assert!(
            !symbol.documentation.is_empty(),
            "fixture has documentation"
        );

        let mut builder =
            SyntaxPublicationBuilder::new(publication(1), source_revision(1), tree_revision(1))
                .expect("builder");
        builder.add_document(&document).expect("document");
        let publication = builder.build().expect("publication");
        let facts = publication.contributions()[0]
            .facts()
            .expect("portable facts");

        assert_eq!(facts.signatures_slice(), symbol.signatures.as_ref());
        assert_eq!(
            facts.signatures_slice().as_ptr(),
            symbol.signatures.as_ptr()
        );
        assert_eq!(facts.documentation_blocks(), symbol.documentation.as_ref());
        assert_eq!(
            facts.documentation_blocks().as_ptr(),
            symbol.documentation.as_ptr()
        );
    }

    #[test]
    fn empty_python_module_publishes_its_empty_source_range() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::empty_python_module_publishes_its_empty_source_range"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let provider = crate::PythonSyntaxProvider::default();
        let path = ProjectPath::new("pkg/__init__.py").expect("path");
        let source = SyntaxSource {
            path: &path,
            text: "",
            identity: Some(&fixture_file_key_1),
        };
        let document = provider
            .analyze(source, SyntaxLimits::default())
            .expect("empty module");
        let mut builder =
            SyntaxPublicationBuilder::new(publication(1), source_revision(1), tree_revision(1))
                .expect("builder");
        builder
            .add_document(&document)
            .expect("empty module source");
        let publication = builder.build().expect("publication");
        let contributions = publication.contributions();
        assert_eq!(contributions.len(), 1);
        assert_eq!(
            contributions[0].source().expect("source").range(),
            rift_core::SourceRange::empty()
        );
    }

    /// A dependency placement files the unit and identity under the package,
    /// and the container reference embeds the same identity path.
    #[test]
    fn test_add_document_placed_files_declarations_under_the_supplied_unit_and_path() {
        use rift_core::{ContributionOrigin, SourceKind, SourceLocation, SourceUnitId};
        use rift_protocol::read::PackageIdentity;

        use super::DocumentPlacement;
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::test_add_document_placed_files_declarations_under_the_supplied_unit_and_path"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let provider = RustSyntaxProvider::default();
        let path = ProjectPath::new("src/lib.rs").expect("path");
        let document = provider
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: "pub fn spawn() {}\npub struct Runtime; impl Runtime { pub fn new() {} }",
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::default(),
            )
            .expect("syntax document");
        let package = PackageIdentity {
            manager: "cargo".to_owned(),
            registry: "registry.example".to_owned(),
            name: "tokio".to_owned(),
            version: "1.53.1".to_owned(),
        };
        let origin = ContributionOrigin::new(
            Some(SourceLocation::Dependency {
                package: package.clone(),
            }),
            SourceKind::Authored,
        )
        .expect("origin");
        let unit = SourceUnitId::for_package(&package, &path).expect("unit");
        let placement = DocumentPlacement::new(origin, unit, "cargo/tokio@1.53.1/src/lib.rs");
        let mut builder =
            SyntaxPublicationBuilder::new(publication(1), source_revision(1), tree_revision(1))
                .expect("builder");
        builder
            .add_document_placed(&document, &placement)
            .expect("document");
        let publication = builder.build().expect("publication");
        let named = |name: &str| {
            publication
                .contributions()
                .iter()
                .find(|contribution| {
                    contribution
                        .facts()
                        .is_some_and(|facts| facts.name() == name)
                })
                .unwrap_or_else(|| panic!("publication holds {name}"))
        };
        let spawn = named("spawn");
        assert_eq!(spawn.identity_anchor(), None);
        assert_eq!(
            spawn.key().reference().symbol().as_str(),
            "rift://declaration/rust/cargo/tokio@1.53.1/src/lib.rs/spawn"
        );
        assert_eq!(
            spawn.source().map(|binding| binding.unit().to_string()),
            Some("rift://source?namespace=cargo&package=tokio&path=src/lib.rs".to_owned())
        );
        assert_eq!(
            spawn.origin().location(),
            Some(&SourceLocation::Dependency { package })
        );
        assert_eq!(
            named("new")
                .facts()
                .expect("portable facts")
                .container_reference()
                .map(|reference| reference.symbol().as_str()),
            Some("rift://declaration/rust/cargo/tokio@1.53.1/src/lib.rs/Runtime#1")
        );
    }
}
