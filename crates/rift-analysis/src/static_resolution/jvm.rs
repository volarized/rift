//! JVM lookups established by declarations and explicitly authored imports.

use std::collections::{BTreeMap, BTreeSet};

use rift_protocol::read::SymbolKind;
use rift_syntax::{ByteRange, ShippedLanguage, StaticBindingKind, StaticCall, StaticCallee};

use super::{Binding, File, Index, StaticSource, Target, Work};

/// Questions currently being resolved, shared by every nested lookup.
#[derive(Debug, Default)]
pub(super) struct Guard {
    open: BTreeSet<Question>,
    pub(super) closed: BTreeMap<Question, Option<Vec<RememberedTarget>>>,
    refused: bool,
    arguments: Option<u32>,
    call: Option<ByteRange>,
    source: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Question {
    Type(String, ByteRange),
    Names(String, String, u64, Lookup),
    Members(String, String, ByteRange, String, Lookup),
    Call(String, ByteRange),
}

/// A closed answer retains declaration identity only until its root finishes.
#[derive(Clone, Debug)]
pub(super) struct RememberedTarget {
    path: String,
    name: String,
    ordinal: usize,
}

pub(super) trait Answer<'source>: Sized {
    fn remember(&self) -> Vec<RememberedTarget>;
    fn restore(index: &Index<'source>, answer: &[RememberedTarget]) -> Option<Self>;
}

impl<'source> Answer<'source> for Target<'source> {
    fn remember(&self) -> Vec<RememberedTarget> {
        vec![RememberedTarget {
            path: self.file.path.as_str().to_owned(),
            name: self.symbol.qualified_name.clone(),
            ordinal: self.symbol.declaration_ordinal,
        }]
    }

    fn restore(index: &Index<'source>, answer: &[RememberedTarget]) -> Option<Self> {
        let [answer] = answer else {
            return None;
        };
        let file = index.files.0.get(answer.path.as_str())?;
        let symbol = file
            .named(&answer.name)
            .find(|symbol| symbol.declaration_ordinal == answer.ordinal)?;
        Some(Target {
            file: file.document,
            symbol,
        })
    }
}

impl<'source> Answer<'source> for Vec<Target<'source>> {
    fn remember(&self) -> Vec<RememberedTarget> {
        self.iter().flat_map(Answer::remember).collect()
    }

    fn restore(index: &Index<'source>, answer: &[RememberedTarget]) -> Option<Self> {
        answer
            .iter()
            .map(|target| Target::restore(index, std::slice::from_ref(target)))
            .collect()
    }
}

impl Guard {
    pub(super) fn enter(&mut self, question: &Question) -> bool {
        if self.open.insert(question.clone()) {
            return true;
        }
        if !self.refused {
            rift_tracing::warn!(source = ?self.source, question = ?question, call = ?self.call,
                "JVM lookup repeated an open question; no target selected");
            self.refused = true;
        }
        false
    }

    pub(super) fn leave(&mut self, question: &Question) -> bool {
        self.open.remove(question);
        let accepted = !self.refused;
        if self.open.is_empty() {
            *self = Self::default();
        }
        accepted
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Lookup {
    Type,
    Call,
}

/// The evidence needed to compare parameter types.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ParameterMatch {
    Written,
    Known,
}

impl Lookup {
    fn accepts(self, target: Target<'_>) -> bool {
        match self {
            Self::Type => target.symbol.kinds.contains(&SymbolKind::Type),
            Self::Call => {
                (target.symbol.kinds.contains(&SymbolKind::Callable)
                    || target.symbol.kinds.contains(&SymbolKind::Constructible))
                    && !target.symbol.kinds.contains(&SymbolKind::Extension)
            }
        }
    }
}

impl<'source> Index<'source> {
    fn is_companion_member(&self, target: Target<'source>) -> bool {
        target.symbol.container.as_deref().is_some_and(|name| {
            self.jvm.lookup(self, name).into_iter().any(|owner| {
                owner.file.path == target.file.path
                    && rift_syntax::JvmLanguage::Kotlin.is_companion(owner.symbol)
            })
        })
    }

    fn jvm_named(&self, file: &File<'source>, name: &str, work: &mut Work) -> Vec<Target<'source>> {
        work.charge();
        self.jvm
            .lookup(self, name)
            .into_iter()
            .filter(|target| {
                visible(file.document, target.file)
                    && (!rift_syntax::JvmLanguage::Kotlin.file_private(target.symbol)
                        || target.file.path == file.document.path)
            })
            .collect()
    }

    pub(super) fn jvm_type(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        work.jvm_lookup(
            self,
            &Question::Type(file.document.path.as_str().to_owned(), range),
            |work| {
                unique(
                    self.jvm_names(file, file.text(range)?, range.start, Lookup::Type, work)?
                        .into_iter(),
                )
            },
        )
    }

    fn jvm_names(
        &self,
        file: &File<'source>,
        name: &str,
        position: u64,
        lookup: Lookup,
        work: &mut Work,
    ) -> Option<Vec<Target<'source>>> {
        work.jvm_lookup(
            self,
            &Question::Names(
                file.document.path.as_str().to_owned(),
                name.to_owned(),
                position,
                lookup,
            ),
            |work| {
                let end = position.saturating_add(1);
                let classes = file
                    .classes
                    .containing(position, end)
                    .into_iter()
                    .flatten()
                    .copied();
                let functions = file
                    .callables_containing(position, end)
                    .into_iter()
                    .flatten();
                let mut scopes = classes
                    .chain(functions)
                    .filter(|symbol| {
                        (lookup != Lookup::Type
                            && !rift_syntax::JvmLanguage::Java.is_anonymous(symbol)
                            && !rift_syntax::JvmLanguage::Kotlin.is_anonymous(symbol))
                            || symbol
                                .body_range
                                .is_some_and(|body| body.start <= position && position < body.end)
                    })
                    .collect::<Vec<_>>();
                scopes.sort_by_key(|symbol| symbol.item_range.end - symbol.item_range.start);
                let mut outer_instances = true;
                for symbol in scopes {
                    let owner = Target {
                        file: file.document,
                        symbol,
                    };
                    let found = if symbol.kinds.contains(&SymbolKind::MemberContainer) {
                        self.jvm_members(file, owner, name, lookup, work)?
                    } else {
                        self.jvm_named(file, &format!("{}.{name}", symbol.qualified_name), work)
                            .into_iter()
                            .filter(|target| {
                                lookup.accepts(*target)
                                    && symbol.item_range.encloses(target.symbol.item_range)
                                    && target.file.path == owner.file.path
                            })
                            .collect()
                    };
                    let found = found
                        .into_iter()
                        .filter(|target| {
                            lookup == Lookup::Type
                                || outer_instances
                                || target.symbol.kinds.contains(&SymbolKind::Static)
                                || self.is_companion_member(*target)
                        })
                        .collect::<Vec<_>>();
                    if !found.is_empty() {
                        return Some(found);
                    }
                    if file.language != Some(ShippedLanguage::Java)
                        && symbol.kinds.contains(&SymbolKind::MemberContainer)
                        && symbol.kinds.contains(&SymbolKind::Static)
                    {
                        outer_instances = false;
                    }
                }
                Some(self.jvm_imports(file, name, lookup, work))
            },
        )
    }

    fn jvm_imports(
        &self,
        file: &File<'source>,
        name: &str,
        lookup: Lookup,
        work: &mut Work,
    ) -> Vec<Target<'source>> {
        let java = file.language == Some(ShippedLanguage::Java);
        let mut imported = Vec::new();
        let mut has_import = false;
        let (root, suffix) = name
            .split_once('.')
            .map_or((name, None), |(root, suffix)| (root, Some(suffix)));
        for binding in file.by_name.get(root).into_iter().flatten() {
            let StaticBindingKind::JvmImport {
                target,
                star: false,
                member,
            } = binding.kind
            else {
                continue;
            };
            if java && lookup == Lookup::Call && !member {
                continue;
            }
            has_import = true;
            if let Some(target) = file.text(target) {
                let target =
                    suffix.map_or_else(|| target.to_owned(), |suffix| format!("{target}.{suffix}"));
                imported.extend(
                    self.jvm_named(file, &target, work)
                        .into_iter()
                        .filter(|target| lookup.accepts(*target)),
                );
            }
        }
        if has_import {
            return imported;
        }
        let package = package(file.document);
        let same_package =
            package.map_or_else(|| name.to_owned(), |package| format!("{package}.{name}"));
        let found = self
            .jvm_named(file, &same_package, work)
            .into_iter()
            .filter(|target| lookup.accepts(*target))
            .collect::<Vec<_>>();
        if !found.is_empty() {
            return found;
        }
        let mut stars = Vec::new();
        for binding in &file.jvm_stars {
            if let StaticBindingKind::JvmImport {
                target,
                star: true,
                member,
            } = binding.kind
                && !(java && lookup == Lookup::Call && !member)
                && let Some(target) = file.text(target)
            {
                stars.extend(
                    self.jvm_named(file, &format!("{target}.{name}"), work)
                        .into_iter()
                        .filter(|target| lookup.accepts(*target)),
                );
            }
        }
        if !java && !stars.is_empty() {
            return stars;
        }
        let defaults: &[&str] = if java {
            &["java.lang"]
        } else {
            &[
                "kotlin",
                "kotlin.annotation",
                "kotlin.collections",
                "kotlin.comparisons",
                "kotlin.io",
                "kotlin.ranges",
                "kotlin.sequences",
                "kotlin.text",
                "kotlin.jvm",
                "java.lang",
            ]
        };
        for package in defaults {
            stars.extend(
                self.jvm_named(file, &format!("{package}.{name}"), work)
                    .into_iter()
                    .filter(|target| lookup.accepts(*target)),
            );
        }
        // A named package never falls back to declarations in the unnamed package.
        if stars.is_empty() && name.contains('.') {
            stars.extend(
                self.jvm_named(file, name, work)
                    .into_iter()
                    .filter(|target| lookup.accepts(*target)),
            );
        }
        stars
    }

    fn jvm_members(
        &self,
        file: &File<'source>,
        owner: Target<'source>,
        member: &str,
        lookup: Lookup,
        work: &mut Work,
    ) -> Option<Vec<Target<'source>>> {
        work.jvm_lookup(self, &Question::Members(file.document.path.as_str().to_owned(), owner.file.path.as_str().to_owned(), owner.symbol.item_range, member.to_owned(), lookup), |work| {
            let original = owner;
            let mut pending = std::collections::VecDeque::from([(owner, 0usize)]);
            let mut seen = BTreeSet::new();
            let mut members = Vec::new();
            let mut depths = Vec::new();
            let mut owners = Vec::new();
            let mut parents = BTreeMap::<_, Vec<_>>::new();
            let mut unknown_base = false;
            while let Some((owner, depth)) = pending.pop_front() {
                let before = members.len();
                if !seen.insert((
                    owner.file.path.as_str(),
                    owner.symbol.item_range,
                )) {
                    continue;
                }
                let own = owner.symbol.item_range == original.symbol.item_range
                    && owner.file.path == original.file.path;
                let interface = owner.symbol.kinds.contains(&SymbolKind::Implementable);
                // No type inherits the static methods of a Java interface.
                let instances = lookup == Lookup::Call && !own && interface
                    && owner.file.language() == Some(ShippedLanguage::Java);
                members.extend(
                    self.jvm_named(
                        file,
                        &format!("{}.{member}", owner.symbol.qualified_name),
                        work,
                    )
                    .into_iter()
                    .filter(|target| target.file.path == owner.file.path && lookup.accepts(*target)
                        && owner.symbol.item_range.encloses(target.symbol.item_range)
                        && (own || !rift_syntax::JvmLanguage::is_private(target.symbol))
                        && !(instances && target.symbol.kinds.contains(&SymbolKind::Callable)
                            && target.symbol.kinds.contains(&SymbolKind::Static))),
                );
                // The owner's bases and imports participate even when it is an enclosing class.
                let companions = self.jvm.companions(owner);
                let declaring = self.files.0.get(owner.file.path.as_str())?;
                for edge in declaring.facts.heritage_edges() {
                    if owner.symbol.name_range == Some(edge.from) {
                        let Some(base) = self.jvm_type(declaring, edge.target, work) else {
                            unknown_base = true;
                            continue;
                        };
                        if !base.symbol.kinds.contains(&SymbolKind::MemberContainer) {
                            unknown_base = true;
                            continue;
                        }
                        parents.entry((owner.file.path.as_str(), owner.symbol.item_range)).or_default()
                            .push((base.file.path.as_str(), base.symbol.item_range));
                        pending.push_back((base, depth + 1));
                    }
                }
                if file.language != Some(ShippedLanguage::Java) && lookup == Lookup::Call {
                    for companion in companions {
                        members.extend(
                            self.jvm_named(
                                file,
                                &format!("{companion}.{member}"),
                                work,
                            )
                            .into_iter()
                            .filter(|target| {
                                target.file.path == owner.file.path && lookup.accepts(*target)
                            }),
                        );
                    }
                }
                owners.extend(std::iter::repeat_n((owner.file.path.as_str(), owner.symbol.item_range), members.len() - before));
                depths.extend(std::iter::repeat_n((interface, depth), members.len() - before));
            }
            let mut members = self.jvm_ranked(&members, &depths, &owners, &parents, work);
            if unknown_base && lookup == Lookup::Call {
                members.retain(|target| target.file.path == original.file.path
                    && target.symbol.container.as_deref() == Some(original.symbol.qualified_name.as_str()));
                if members.len() != 1 { return None; }
                let declaring = self.files.0.get(members[0].file.path.as_str())?;
                let parameters = declaring.facts.jvm_parameter_types(members[0].symbol.item_range)?;
                if work.jvm.arguments.and_then(|count| usize::try_from(count).ok()) != Some(parameters.len())
                    || self.jvm_argument_conflict(file, members[0], work)?
                {
                    rift_tracing::debug!(file = file.document.path.as_str(), call = ?work.jvm.call,
                        "JVM own method refused: an unknown base may hold an overload");
                    return None;
                }
            }
            Some(members)
        })
    }

    /// The declarations of one name that count where several supertypes declare it.
    ///
    /// `depths` tells for each of `members` whether an interface declares it and how far away,
    /// and `owners` the type that declares it. A class goes before an interface, and an interface
    /// before those it extends. Distance decides only between the declarations that are left.
    fn jvm_ranked<'a>(
        &self,
        members: &[Target<'source>],
        depths: &[(bool, usize)],
        owners: &[Declared<'a>],
        parents: &BTreeMap<Declared<'a>, Vec<Declared<'a>>>,
        work: &mut Work,
    ) -> Vec<Target<'source>> {
        let mut kept = (0..members.len()).collect::<Vec<_>>();
        for by_distance in [false, true] {
            let ranked = kept.clone();
            kept.retain(|&index| {
                !ranked.iter().any(|&other| {
                    let preferred = if by_distance || !depths[other].0 || !depths[index].0 {
                        depths[other] < depths[index]
                    } else {
                        inherits(parents, owners[other], owners[index])
                            && !inherits(parents, owners[index], owners[other])
                    };
                    preferred
                        && self.jvm_same_parameters(
                            members[index],
                            members[other],
                            ParameterMatch::Written,
                            work,
                        )
                })
            });
        }
        kept.into_iter().map(|index| members[index]).collect()
    }

    fn jvm_argument_conflict(
        &self,
        file: &File<'source>,
        target: Target<'source>,
        work: &mut Work,
    ) -> Option<bool> {
        use rift_syntax::{JvmLanguage, JvmPrimitive};
        let call = work.jvm.call?;
        let arguments = file.facts.jvm_argument_ranges(call)?;
        let declaring = self.files.0.get(target.file.path.as_str())?;
        let parameters = declaring
            .facts
            .jvm_parameter_types(target.symbol.item_range)?;
        let language = if file.language == Some(ShippedLanguage::Java) {
            JvmLanguage::Java
        } else {
            JvmLanguage::Kotlin
        };
        if arguments.len() != parameters.len() {
            return Some(true);
        }
        for (argument, (parameter, rank)) in arguments.iter().zip(parameters) {
            let text = file.text(*argument)?;
            let expected = declaring.text(*parameter)?;
            if let Some(literal) = JvmPrimitive::literal(text) {
                if *rank != 0 {
                    return Some(true);
                }
                if self
                    .jvm_type(declaring, *parameter, work)
                    .is_some_and(|target| {
                        target.symbol.kinds.contains(&SymbolKind::MemberContainer)
                    })
                {
                    return Some(true);
                }
                if JvmPrimitive::parse(expected, language)
                    .is_some_and(|expected| !expected.accepts(literal, language, true))
                {
                    return Some(true);
                }
                continue;
            }
            let written = match file.binding_where(
                text,
                call.start,
                |binding| {
                    binding.available_from <= call.start
                        && matches!(binding.kind, StaticBindingKind::JvmReceiver { .. })
                },
                work,
            ) {
                Binding::Found(binding) => match binding.kind {
                    StaticBindingKind::JvmReceiver { target, rank } => Some((target, rank)),
                    _ => None,
                },
                _ => match file.facts.call_lookup().invocation(*argument) {
                    rift_syntax::StaticCallMatch::Unique(call)
                        if matches!(call.callee, StaticCallee::Constructor) =>
                    {
                        Some((call.callee_range, 0))
                    }
                    _ => None,
                },
            };
            let Some((written, actual_rank)) = written else {
                continue;
            };
            if actual_rank != *rank {
                return Some(true);
            }
            if let (Some(expected), Some(actual)) = (
                JvmPrimitive::parse(expected, language),
                JvmPrimitive::parse(file.text(written)?, language),
            ) {
                if !expected.accepts(actual, language, false) {
                    return Some(true);
                }
                continue;
            }
            let (Some(expected), Some(actual)) = (
                self.jvm_type(declaring, *parameter, work),
                self.jvm_type(file, written, work),
            ) else {
                continue;
            };
            if !expected.symbol.kinds.contains(&SymbolKind::MemberContainer)
                || !actual.symbol.kinds.contains(&SymbolKind::MemberContainer)
            {
                continue;
            }
            if self.jvm_unrelated(actual, expected, work)? {
                return Some(true);
            }
        }
        Some(false)
    }

    /// Whether `actual` is surely no subtype of `expected`: every supertype it has is known, and
    /// none of them is `expected`.
    fn jvm_unrelated(
        &self,
        actual: Target<'source>,
        expected: Target<'source>,
        work: &mut Work,
    ) -> Option<bool> {
        let mut pending = vec![actual];
        let mut seen = BTreeSet::new();
        let mut unknown = false;
        let mut fits = false;
        while let Some(actual) = pending.pop() {
            if !seen.insert((actual.file.path.as_str(), actual.symbol.item_range)) {
                continue;
            }
            if actual.file.path == expected.file.path
                && actual.symbol.item_range == expected.symbol.item_range
            {
                fits = true;
                break;
            }
            let owner = self.files.0.get(actual.file.path.as_str())?;
            for edge in owner
                .facts
                .heritage_edges()
                .iter()
                .filter(|edge| actual.symbol.name_range == Some(edge.from))
            {
                if let Some(base) = self
                    .jvm_type(owner, edge.target, work)
                    .filter(|base| base.symbol.kinds.contains(&SymbolKind::MemberContainer))
                {
                    pending.push(base);
                } else {
                    unknown = true;
                }
            }
        }
        Some(!fits && !unknown)
    }

    fn jvm_same_parameters(
        &self,
        left: Target<'source>,
        right: Target<'source>,
        matching: ParameterMatch,
        work: &mut Work,
    ) -> bool {
        let Some(left_file) = self.files.0.get(left.file.path.as_str()) else {
            return false;
        };
        let Some(right_file) = self.files.0.get(right.file.path.as_str()) else {
            return false;
        };
        let Some(left) = left_file.facts.jvm_parameter_types(left.symbol.item_range) else {
            return false;
        };
        let Some(right) = right_file
            .facts
            .jvm_parameter_types(right.symbol.item_range)
        else {
            return false;
        };
        match (left.len(), right.len()) {
            (left_len, right_len) if left_len == right_len => {
                left.iter()
                    .zip(right)
                    .all(|((left, left_rank), (right, right_rank))| {
                        if left_rank != right_rank {
                            return false;
                        }
                        match (
                            self.jvm_type(left_file, *left, work),
                            self.jvm_type(right_file, *right, work),
                        ) {
                            (Some(held), Some(other)) => {
                                held.file.path == other.file.path
                                    && held.symbol.item_range == other.symbol.item_range
                            }
                            (None, None) if matching == ParameterMatch::Known => {
                                jvm_primitive(left_file, *left)
                                    .zip(jvm_primitive(right_file, *right))
                                    .is_some_and(|(left, right)| left == right)
                            }
                            _ if matching == ParameterMatch::Written => left_file
                                .text(*left)
                                .zip(right_file.text(*right))
                                .is_some_and(|(left, right)| {
                                    left.chars()
                                        .filter(|c| !c.is_whitespace())
                                        .eq(right.chars().filter(|c| !c.is_whitespace()))
                                }),
                            _ => false,
                        }
                    })
            }
            _ => false,
        }
    }

    fn jvm_super(
        &self,
        file: &File<'source>,
        owner: Target<'source>,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let mut bases = Vec::new();
        for edge in file
            .facts
            .heritage_edges()
            .iter()
            .filter(|edge| owner.symbol.name_range == Some(edge.from))
        {
            let base = self.jvm_type(file, edge.target, work)?;
            if base.symbol.kinds.contains(&SymbolKind::Constructible) {
                bases.push(base);
            }
        }
        unique(bases.into_iter())
    }

    fn jvm_this_field(
        &self,
        file: &File<'source>,
        position: u64,
        name: &str,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let owner = file
            .classes
            .containing(position, position.saturating_add(1))?
            .min_by_key(|symbol| symbol.item_range.end - symbol.item_range.start)?;
        let binding = file.binding_where(
            name,
            position,
            |binding| binding.scope == owner.item_range,
            work,
        );
        let Binding::Found(binding) = binding else {
            return None;
        };
        let StaticBindingKind::JvmReceiver { target, rank: 0 } = binding.kind else {
            return None;
        };
        self.jvm_type(file, target, work)
    }

    fn jvm_arity(&self, file: &File<'source>, call: &StaticCall, target: Target<'source>) -> bool {
        let Some(arguments) = file.facts.jvm_argument_count(call.range) else {
            return true;
        };
        let Some(declaring) = self.files.0.get(target.file.path.as_str()) else {
            return false;
        };
        let Some(parameters) = declaring
            .facts
            .jvm_parameter_types(target.symbol.item_range)
        else {
            return true;
        };
        usize::try_from(arguments).ok() == Some(parameters.len())
    }

    fn jvm_binding_visible(file: &File<'source>, position: u64, scope: ByteRange) -> bool {
        if file.language == Some(ShippedLanguage::Java) {
            return true;
        }
        let classes = file
            .classes
            .containing(position, position.saturating_add(1))
            .into_iter()
            .flatten()
            .copied()
            .collect::<Vec<_>>();
        if !classes.iter().any(|owner| owner.item_range == scope) {
            return true;
        }
        !classes.iter().any(|owner| {
            owner.item_range != scope
                && scope.encloses(owner.item_range)
                && owner.kinds.contains(&SymbolKind::Static)
        })
    }

    /// Keeps tied abstract interface declarations only when their parameter types are known.
    fn jvm_call_declarations(
        &self,
        file: &File<'source>,
        targets: Vec<Target<'source>>,
        work: &mut Work,
    ) -> Option<Vec<Target<'source>>> {
        if targets.len() < 2 {
            return Some(targets);
        }
        let mut applicable = Vec::new();
        let mut owners = BTreeSet::new();
        for target in targets {
            let container = target.symbol.container.as_deref()?;
            let owner = self
                .jvm_named(file, container, work)
                .into_iter()
                .find(|owner| {
                    owner.file.path == target.file.path
                        && owner.symbol.item_range.encloses(target.symbol.item_range)
                })?;
            if !owner.symbol.kinds.contains(&SymbolKind::Implementable)
                || target.symbol.kinds.contains(&SymbolKind::Static)
                || target.symbol.body_range.is_some()
            {
                return None;
            }
            if self.jvm_argument_conflict(file, target, work)? {
                continue;
            }
            if !owners.insert((target.file.path.as_str(), owner.symbol.item_range)) {
                return None;
            }
            applicable.push(target);
        }
        let first = *applicable.first()?;
        if applicable.len() > 1
            && !applicable
                .iter()
                .all(|&target| self.jvm_same_parameters(first, target, ParameterMatch::Known, work))
        {
            return None;
        }
        Some(applicable)
    }

    pub(super) fn jvm_call(
        &self,
        file: &File<'source>,
        call: &StaticCall,
        work: &mut Work,
    ) -> Option<Vec<Target<'source>>> {
        work.jvm_lookup(
            self,
            &Question::Call(file.document.path.as_str().to_owned(), call.range),
            |work| {
                work.jvm.call = Some(call.range);
                work.jvm.source = Some(file.document.path.as_str().to_owned());
                work.jvm.arguments = file.facts.jvm_argument_count(call.range);
                match call.callee {
                    StaticCallee::Direct => self.jvm_direct_call(file, call, work),
                    StaticCallee::Member { receiver, member } => {
                        self.jvm_member_call(file, call, receiver, member, work)
                    }
                    StaticCallee::Constructor => self
                        .jvm_type(file, call.callee_range, work)
                        .map(|target| vec![target]),
                    StaticCallee::JvmObject { owner, member } => {
                        self.jvm_object_call(file, call, owner, member, work)
                    }
                    StaticCallee::Qualified | StaticCallee::Unsupported => None,
                }
            },
        )
    }

    /// The declarations a call by its bare name reaches.
    fn jvm_direct_call(
        &self,
        file: &File<'source>,
        call: &StaticCall,
        work: &mut Work,
    ) -> Option<Vec<Target<'source>>> {
        let name = file.text(call.callee_range)?;
        if file.language != Some(ShippedLanguage::Java)
            && !matches!(
                file.binding_where(
                    name,
                    call.range.start,
                    |binding| {
                        binding.available_from <= call.range.start
                            && matches!(
                                binding.kind,
                                StaticBindingKind::Local | StaticBindingKind::JvmReceiver { .. }
                            )
                    },
                    work
                ),
                Binding::Missing
            )
        {
            return None;
        }
        let targets = self
            .jvm_names(file, name, call.range.start, Lookup::Call, work)
            .or_else(|| {
                // In Kotlin a bare call may construct an imported or same-package
                // class even when a missing superclass prevents method lookup.
                if file.language == Some(ShippedLanguage::Java) {
                    return None;
                }
                let candidates = self.jvm_imports(file, name, Lookup::Call, work);
                let [candidate] = candidates.as_slice() else {
                    return None;
                };
                candidate
                    .symbol
                    .kinds
                    .contains(&SymbolKind::Constructible)
                    .then_some(candidates)
            })?;
        let targets = self.jvm_call_declarations(file, targets, work)?;
        let target = *targets.first()?;
        if file.language == Some(ShippedLanguage::Java)
            && target.file.language() != Some(ShippedLanguage::Java)
            && !target.symbol.kinds.contains(&SymbolKind::Member)
        {
            return None;
        }
        targets
            .iter()
            .all(|target| {
                target.symbol.kinds.contains(&SymbolKind::Constructible)
                    || (target.callable().is_some() && self.jvm_arity(file, call, *target))
            })
            .then_some(targets)
    }

    /// The declarations a call on a written receiver reaches.
    fn jvm_member_call(
        &self,
        file: &File<'source>,
        call: &StaticCall,
        receiver: ByteRange,
        member: ByteRange,
        work: &mut Work,
    ) -> Option<Vec<Target<'source>>> {
        let receiver_text = file.text(receiver)?;
        let name = file.text(member)?;
        let (owner, type_receiver) = self.jvm_receiver(file, call, receiver_text, work)?;
        if file.language != Some(ShippedLanguage::Java)
            && let Some((receiver, field)) = receiver_text.split_once('.')
            && rift_syntax::JvmReceiver::parse(receiver) == Some(rift_syntax::JvmReceiver::This)
            && !matches!(
                file.binding_where(
                    field,
                    call.range.start,
                    |binding| {
                        binding.available_from <= call.range.start
                            && matches!(binding.kind, StaticBindingKind::Local)
                    },
                    work
                ),
                Binding::Missing
            )
        {
            return None;
        }
        let targets = self.jvm_members(file, owner, name, Lookup::Call, work)?;
        let targets = self.jvm_call_declarations(file, targets, work)?;
        targets
            .iter()
            .all(|target| {
                target.callable().is_some()
                    && self.jvm_arity(file, call, *target)
                    && (!type_receiver
                        || target.symbol.kinds.contains(&SymbolKind::Static)
                        || self.is_companion_member(*target))
            })
            .then_some(targets)
    }

    /// The type whose members a call on `receiver_text` asks, and whether the text names that
    /// type itself and not a value.
    fn jvm_receiver(
        &self,
        file: &File<'source>,
        call: &StaticCall,
        receiver_text: &'source str,
        work: &mut Work,
    ) -> Option<(Target<'source>, bool)> {
        let receiver = if let Some(keyword) = rift_syntax::JvmReceiver::parse(receiver_text) {
            let caller = file.enclosing_callable(call.range)?;
            let owner = caller.symbol.container.as_deref()?;
            let owner = unique(
                self.jvm_named(file, owner, work)
                    .into_iter()
                    .filter(|target| {
                        target.file.path == file.document.path
                            && target.symbol.item_range.encloses(caller.symbol.item_range)
                    }),
            )?;
            let owner = match keyword {
                rift_syntax::JvmReceiver::This => owner,
                rift_syntax::JvmReceiver::Super => self.jvm_super(file, owner, work)?,
            };
            (owner, false)
        } else if let Some((receiver, field)) = receiver_text.split_once('.')
            && rift_syntax::JvmReceiver::parse(receiver) == Some(rift_syntax::JvmReceiver::This)
        {
            (
                self.jvm_this_field(file, call.range.start, field, work)?,
                false,
            )
        } else {
            let binding = file.binding_where(
                receiver_text,
                call.range.start,
                |binding| {
                    binding.available_from <= call.range.start
                        && matches!(
                            binding.kind,
                            StaticBindingKind::Local | StaticBindingKind::JvmReceiver { .. }
                        )
                },
                work,
            );
            match binding {
                Binding::Blocked => return None,
                Binding::Found(binding) => {
                    if !Self::jvm_binding_visible(file, call.range.start, binding.scope) {
                        return None;
                    }
                    let StaticBindingKind::JvmReceiver { target, rank: 0 } = binding.kind else {
                        return None;
                    };
                    (self.jvm_type(file, target, work)?, false)
                }
                Binding::Missing => (
                    unique(
                        self.jvm_names(file, receiver_text, call.range.start, Lookup::Type, work)?
                            .into_iter(),
                    )?,
                    true,
                ),
            }
        };
        Some(receiver)
    }

    /// The declarations an anonymous object reaches from its own body.
    fn jvm_object_call(
        &self,
        file: &File<'source>,
        call: &StaticCall,
        owner: ByteRange,
        member: ByteRange,
        work: &mut Work,
    ) -> Option<Vec<Target<'source>>> {
        let symbol = file
            .classes
            .containing(call.range.start, call.range.end)?
            .find(|symbol| symbol.item_range == owner)?;
        let name = file.text(member)?;
        if call.callee_range == member {
            if !matches!(
                file.binding_where(
                    name,
                    call.range.start,
                    |binding| {
                        binding.available_from <= call.range.start
                            && matches!(
                                binding.kind,
                                StaticBindingKind::Local | StaticBindingKind::JvmReceiver { .. }
                            )
                    },
                    work
                ),
                Binding::Missing
            ) {
                return None;
            }
            for scope in file
                .callables_containing(call.range.start, call.range.end)
                .into_iter()
                .flatten()
                .filter(|scope| owner.encloses(scope.item_range))
            {
                if self
                    .jvm_named(file, &format!("{}.{name}", scope.qualified_name), work)
                    .into_iter()
                    .any(|target| {
                        target.file.path == file.document.path
                            && scope.item_range.encloses(target.symbol.item_range)
                            && target.callable().is_some()
                    })
                {
                    return None;
                }
            }
        }
        let targets = self.jvm_members(
            file,
            Target {
                file: file.document,
                symbol,
            },
            name,
            Lookup::Call,
            work,
        )?;
        let targets = self.jvm_call_declarations(file, targets, work)?;
        targets
            .iter()
            .all(|target| target.callable().is_some() && self.jvm_arity(file, call, *target))
            .then_some(targets)
    }
}

/// A built-in parameter without an import that could name another type.
fn jvm_primitive(file: &File<'_>, range: ByteRange) -> Option<rift_syntax::JvmPrimitive> {
    let text = file.text(range)?.trim();
    if file
        .by_name
        .get(text)
        .into_iter()
        .flatten()
        .any(|binding| matches!(binding.kind, StaticBindingKind::JvmImport { .. }))
    {
        return None;
    }
    let language = if file.language == Some(ShippedLanguage::Java) {
        rift_syntax::JvmLanguage::Java
    } else {
        rift_syntax::JvmLanguage::Kotlin
    };
    rift_syntax::JvmPrimitive::parse(text, language)
}

/// A type by the path of its file and its range there.
type Declared<'a> = (&'a str, ByteRange);

fn inherits<'a>(
    parents: &BTreeMap<Declared<'a>, Vec<Declared<'a>>>,
    child: Declared<'a>,
    ancestor: Declared<'a>,
) -> bool {
    let mut pending = parents
        .get(&child)
        .into_iter()
        .flatten()
        .copied()
        .collect::<Vec<_>>();
    let mut seen = BTreeSet::from([child]);
    while let Some(parent) = pending.pop() {
        if !seen.insert(parent) {
            continue;
        }
        if parent == ancestor {
            return true;
        }
        pending.extend(parents.get(&parent).into_iter().flatten().copied());
    }
    false
}

fn unique<'source>(mut targets: impl Iterator<Item = Target<'source>>) -> Option<Target<'source>> {
    let target = targets.next()?;
    targets.next().is_none().then_some(target)
}

fn package<'a>(file: &StaticSource<'a>) -> Option<&'a str> {
    file.facts
        .symbols()
        .first()
        .and_then(|symbol| symbol.container.as_deref())
}

fn visible(caller: &StaticSource<'_>, target: &StaticSource<'_>) -> bool {
    rift_syntax::JvmSourceRoot::for_file(caller.path.as_str(), package(caller)).admits(
        rift_syntax::JvmSourceRoot::for_file(target.path.as_str(), package(target)),
    )
}

#[cfg(test)]
mod guard_tests {
    use super::{Guard, Question};
    use rift_syntax::ByteRange;

    #[test]
    fn open_questions_detect_cycles_and_reset_after_the_root() {
        let mut guard = Guard::default();
        let question = Question::Type("Use.java".to_owned(), ByteRange { start: 1, end: 2 });
        assert!(guard.enter(&question));
        assert!(!guard.enter(&question));
        assert!(!guard.leave(&question));
        assert!(guard.enter(&question));
        assert!(guard.leave(&question));
    }

    #[test]
    fn distinct_nested_questions_keep_their_answers() {
        let mut guard = Guard::default();
        let questions = (0..512)
            .map(|start| {
                Question::Type(
                    "Use.java".to_owned(),
                    ByteRange {
                        start,
                        end: start + 1,
                    },
                )
            })
            .collect::<Vec<_>>();
        for question in &questions {
            assert!(guard.enter(question));
        }
        for question in questions.iter().rev() {
            assert!(guard.leave(question));
        }
    }
}
