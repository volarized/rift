//! The owners of the receivers one pass over a file has read.
//!
//! The type of a receiver can follow from the receiver before it, which source can chain as
//! long as it likes: `let a2 = a1.next(); let a3 = a2.next();`. Every owner found that way is
//! kept until the pass ends, so a link asks for the answer of the one before it, and a chain
//! takes work in proportion to its length.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rift_syntax::ByteRange;

use super::members::TypePlace;
use super::references::ReceiverOwner;
use super::{Namespaces, ReadCrate, record_declaration};
use crate::static_resolution::{File, Target, Work};

/// Suspend an owner lookup before its method and pointer probes consume the worker
/// stack. The outer loop resumes each suspended lookup once the next owner is known.
const OWNERS_PER_BATCH: usize = 4;

/// A receiver: its source and crate context, and its range.
///
/// The address stands for the source because one path has several when several crates compile
/// it. The sources stay in place while the index that reads them lives.
pub(super) type Receiver = (usize, Option<usize>, ByteRange);

/// Each receiver with its owner, or with none when it has no known one.
type Owners = HashMap<Receiver, Option<KeptOwner>>;

/// Keep completed probes with the owners for the same pass. In particular,
/// a method with no receiver type must not walk its entire prefix again.
#[derive(Debug, Default)]
struct Answers {
    owners: Owners,
    probes: HashMap<ProbeKey, Option<Answer>>,
}

type SharedAnswers = Arc<Mutex<Answers>>;

/// The calls of a file share answers even when each lookup has its own work.
/// Only the primary call pass joins here. A later pass must record its own reads.
#[derive(Default)]
pub(in crate::static_resolution) struct CallOwners(Mutex<Option<SharedAnswers>>);

impl CallOwners {
    pub(super) fn join(&self, owners: &mut ReceiverOwners) {
        if owners.joined {
            return;
        }
        let mut shared = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(answers) = &*shared {
            owners.answers = Arc::clone(answers);
        } else {
            *shared = Some(Arc::clone(&owners.answers));
        }
        owners.joined = true;
    }

    /// The workers have joined. Only the rest of this pass can still use the answers.
    pub(in crate::static_resolution) fn finish(&self) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take();
    }
}

/// Whether a trait method can be called, by the place, its scope and the declaration of the
/// method, or `None` where that is not known.
type TraitScopes = BTreeMap<(Receiver, ByteRange, usize, bool), Option<bool>>;

/// Whether a project trait supplies the iterator method in this import scope.
type IteratorMethods = BTreeMap<(Receiver, ByteRange, bool, &'static str), bool>;

/// Byte ranges within a spelling, independent of where the path is resolved.
type Segments = HashMap<Box<str>, Option<Box<[std::ops::Range<usize>]>>>;

type PreludeNames = BTreeMap<(Receiver, ByteRange, bool, String), PreludeName>;

/// What one pass has read. The pieces of a pass share the answers: what each reads is
/// recorded for the whole pass, so a piece can take the answer of another one.
#[derive(Debug, Default)]
pub(in crate::static_resolution) struct ReceiverOwners {
    answers: SharedAnswers,
    /// Type lookups and their charges stay with the piece recording their reads.
    pub(super) types: super::value_types::WrittenTypes,
    pub(super) joined: bool,
    pub(super) segments: Segments,
    callables: Arc<Mutex<Owners>>,
    trait_scopes: Arc<Mutex<TraitScopes>>,
    iterator_methods: Arc<Mutex<IteratorMethods>>,
    prelude_names: Arc<Mutex<PreludeNames>>,
    import_scopes: Arc<Mutex<BTreeMap<Receiver, Vec<ByteRange>>>>,
    /// How many reads run inside one another.
    nested: usize,
    /// The receiver that every read up to the outermost waits for.
    awaited: Option<ByteRange>,
    references: NestedReferences,
    /// How many owners were read and not taken from `answers`.
    pub(in crate::static_resolution) read: usize,
    #[cfg(test)]
    pub(in crate::static_resolution) probes: usize,
    /// Avoid taking the publication lock again for a known cause.
    reported: BTreeSet<&'static str>,
}

/// A method may need the references returned by another method. Keep the
/// pending questions on a work list so a long chain does not use the call stack.
#[derive(Clone, Debug)]
pub(super) enum Probe {
    Value(ByteRange),
    Pattern(rift_syntax::StaticBinding),
    Pointer(ByteRange, String),
}

#[derive(Clone, Debug)]
pub(super) enum Answer {
    Value(super::reference_owners::ValueReferences),
    Pattern(
        Option<rift_core::ProjectPath>,
        ByteRange,
        Vec<super::receivers::Reference>,
        bool,
    ),
    Pointer(TypePlace),
}

type ProbeKey = (Receiver, Option<String>, bool);

#[derive(Default, Debug)]
struct NestedReferences {
    file: Option<(usize, Option<usize>)>,
    pending: Option<Probe>,
    // Unsettled values belong to this walk alone. A suspended parent still
    // needs their answers when it resumes.
    values: BTreeMap<ProbeKey, super::reference_owners::ValueReferences>,
}

impl Probe {
    fn key(&self, file: &File<'_>) -> ProbeKey {
        match self {
            Self::Value(range) => (receiver(file, *range), None, false),
            Self::Pattern(binding) => (receiver(file, binding.name), None, true),
            Self::Pointer(range, member) => (receiver(file, *range), Some(member.clone()), false),
        }
    }
}

impl<'source> Namespaces<'source> {
    pub(super) fn probe(
        &self,
        file: &File<'source>,
        probe: Probe,
        work: &mut Work,
    ) -> Option<Answer> {
        if work.rust_owners.waits() {
            return None;
        }
        let source = (
            std::ptr::from_ref(file.document).addr(),
            file.rust_crate_context,
        );
        if let Some(answer) = work.rust_owners.answers().probes.get(&probe.key(file)) {
            return answer.clone();
        }
        let reads = &mut work.rust_owners.references;
        if reads.file == Some(source) {
            if let Some(value) = reads.values.get(&probe.key(file)) {
                return Some(Answer::Value(value.clone()));
            }
            reads.pending = Some(probe);
            return None;
        }
        let around = std::mem::take(reads);
        reads.file = Some(source);
        let result = self.finish_probe(file, probe, work);
        work.rust_owners.references = around;
        result
    }

    fn finish_probe(&self, file: &File<'source>, probe: Probe, work: &mut Work) -> Option<Answer> {
        let mut open = Vec::new();
        let mut active = BTreeSet::new();
        let mut next = probe;
        let attempt = crate::resolution_budget::Lookup::start();
        loop {
            #[cfg(test)]
            {
                work.rust_owners.probes += 1;
            }
            let answer = match &next {
                Probe::Value(range) => {
                    Some(Answer::Value(self.followed_references(file, *range, work)))
                }
                Probe::Pattern(binding) => self.agreed_pattern_type(file, binding, work).map(|p| {
                    let path = (!std::ptr::eq(p.written.0, file))
                        .then(|| p.written.0.document.path.clone());
                    Answer::Pattern(path, p.written.1, p.references, p.expression)
                }),
                Probe::Pointer(range, name) => self
                    .pointer_method(file, *range, name, work)
                    .and_then(|(target, declared)| {
                        TypePlace::capture((target, Some(declared)), self.sources())
                    })
                    .map(Answer::Pointer),
            };
            if work.rust_owners.awaited.is_some() || attempt.refused() {
                return None;
            }
            let reads = &mut work.rust_owners.references;
            if let Some(child) = reads.pending.take() {
                active.insert(next.key(file));
                if active.contains(&child.key(file)) {
                    return None;
                }
                open.push(next);
                next = child;
            } else {
                if let Some(Answer::Value(value)) = &answer
                    && (!work.rust_owners.joined || value.known().is_none())
                {
                    reads.values.insert(next.key(file), value.clone());
                } else {
                    work.rust_owners
                        .answers()
                        .probes
                        .insert(next.key(file), answer.clone());
                }
                let Some(parent) = open.pop() else {
                    return answer;
                };
                active.remove(&next.key(file));
                next = parent;
            }
        }
    }
}

/// A [`ReceiverOwner`] without a borrow of the sources, which `Work` does not hold.
#[derive(Clone, Debug)]
enum KeptOwner {
    Target(TypePlace),
    TypePath(ByteRange),
}

/// A function value retained for this pass, or one not read yet.
pub(super) enum Callable<'source> {
    Unread,
    Known(Option<(Target<'source>, ReadCrate<'source>)>),
}

/// A name's precedence over the standard prelude in one import scope.
#[derive(Clone, Debug)]
pub(super) enum PreludeName {
    Clear,
    Path(Vec<String>),
    Unknown,
}

impl ReceiverOwners {
    /// The owners for one piece of the same pass.
    pub(in crate::static_resolution) fn piece(&self) -> Self {
        Self {
            answers: Arc::clone(&self.answers),
            joined: self.joined,
            callables: Arc::clone(&self.callables),
            trait_scopes: Arc::clone(&self.trait_scopes),
            iterator_methods: Arc::clone(&self.iterator_methods),
            import_scopes: Arc::clone(&self.import_scopes),
            prelude_names: Arc::clone(&self.prelude_names),
            ..Self::default()
        }
    }

    /// Whether the read that runs has to end, since it waits for another owner.
    pub(super) const fn waits(&self) -> bool {
        self.awaited.is_some() || self.references.pending.is_some()
    }

    /// Tells the operator, once for the publication, that a walk over `followed` ended at its limit in
    /// `file`, so what it was for has no edge.
    pub(super) fn end_walk(&mut self, file: &File<'_>, followed: &'static str) {
        if self.reported.insert(followed)
            && crate::ResolutionBudget::current().first_rust_warning(followed)
        {
            rift_tracing::warn!(
                component = "analysis",
                operation = "analysis.static_rust_values",
                path = %file.document.path,
                followed,
                "Left a Rust value without an edge past the steps of one walk"
            );
        }
    }

    pub(super) fn import_scope(
        &self,
        file: &File<'_>,
        scope: ByteRange,
        position: u64,
    ) -> ByteRange {
        let mut scopes = self
            .import_scopes
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let cuts = scopes.entry(receiver(file, scope)).or_insert_with(|| {
            let mut cuts = vec![scope.start, scope.end];
            for import in file.facts.rust_uses() {
                if let Some(imported) = import.scope.resolve(file.document.source)
                    && scope.encloses(imported)
                {
                    cuts.push(imported.start);
                    cuts.push(imported.end);
                }
            }
            cuts.sort_unstable();
            cuts.dedup();
            cuts.windows(2)
                .map(|pair| ByteRange {
                    start: pair[0],
                    end: pair[1],
                })
                .collect()
        });
        let at = cuts.partition_point(|cut| cut.end <= position);
        cuts.get(at).copied().unwrap_or(scope)
    }

    /// What [`Self::keep_trait_scope`] kept, or `None` when it kept nothing.
    #[allow(clippy::option_option)]
    pub(super) fn trait_scope(
        &self,
        file: &File<'_>,
        scope: ByteRange,
        inner: ByteRange,
        target: Target<'_>,
        test: bool,
    ) -> Option<Option<bool>> {
        let key = (
            receiver(file, scope),
            inner,
            std::ptr::from_ref(target.symbol).addr(),
            test,
        );
        self.trait_scopes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
            .copied()
    }

    pub(super) fn keep_trait_scope(
        &self,
        file: &File<'_>,
        scope: ByteRange,
        inner: ByteRange,
        target: Target<'_>,
        test: bool,
        answer: Option<bool>,
    ) {
        let key = (
            receiver(file, scope),
            inner,
            std::ptr::from_ref(target.symbol).addr(),
            test,
        );
        self.trait_scopes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key, answer);
    }

    pub(super) fn prelude_name(
        &self,
        file: &File<'_>,
        scope: ByteRange,
        inner: ByteRange,
        test: bool,
        name: &str,
    ) -> Option<PreludeName> {
        self.prelude_names
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&(receiver(file, scope), inner, test, name.to_owned()))
            .cloned()
    }

    pub(super) fn keep_prelude_name(
        &self,
        file: &File<'_>,
        scope: ByteRange,
        inner: ByteRange,
        test: bool,
        name: &str,
        answer: PreludeName,
    ) {
        self.prelude_names
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                (receiver(file, scope), inner, test, name.to_owned()),
                answer,
            );
    }

    fn iterator_methods(&self) -> MutexGuard<'_, IteratorMethods> {
        self.iterator_methods
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn answers(&self) -> MutexGuard<'_, Answers> {
        self.answers.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl<'source> Namespaces<'source> {
    /// One visibility decision per import scope and build, shared by every
    /// chain using this method. The trait lookups belong to the same file pass.
    pub(super) fn project_iterator_method(
        &self,
        file: &File<'source>,
        position: u64,
        method: rift_syntax::RustIteratorMethod,
        work: &mut Work,
    ) -> bool {
        let key = self.module_scope(file, position, work).map(|scope| {
            let inner = work.rust_owners.import_scope(file, scope, position);
            let test = self.reader_test_crate(file, position).is_some();
            (receiver(file, scope), inner, test, method.as_str())
        });
        if let Some(key) = key
            && let Some(&known) = work.rust_owners.iterator_methods().get(&key)
        {
            return known;
        }
        let answer = self.additional_project_method(file, position, method.as_str(), work);
        if let Some(key) = key {
            work.rust_owners.iterator_methods().insert(key, answer);
        }
        answer
    }

    pub(super) fn cached_callable(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &Work,
    ) -> Callable<'source> {
        let known = work
            .rust_owners
            .callables
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&receiver(file, range))
            .cloned();
        let Some(known) = known else {
            return Callable::Unread;
        };
        let found = known.and_then(|known| self.bound_owner(&known));
        let found = match found {
            Some(ReceiverOwner::Target(target, declared)) => {
                record_declaration(target);
                Some((target, declared))
            }
            _ => None,
        };
        Callable::Known(found)
    }

    pub(super) fn keep_callable(
        &self,
        file: &File<'source>,
        ranges: &[ByteRange],
        found: Option<(Target<'source>, ReadCrate<'source>)>,
        work: &Work,
    ) {
        if work.rust_owners.waits() {
            return;
        }
        let kept = found.and_then(|(target, declared)| {
            TypePlace::capture((target, Some(declared)), self.sources()).map(KeptOwner::Target)
        });
        let mut callables = work
            .rust_owners
            .callables
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for &range in ranges {
            callables.insert(receiver(file, range), kept.clone());
        }
    }

    /// The owner of the value at `range`, read when the pass has no answer for it yet.
    ///
    /// Inside another read, none also stands for an owner that read has to wait for
    /// ([`ReceiverOwners::waits`]).
    pub(super) fn receiver_owner(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<ReceiverOwner<'source>> {
        if work.rust_owners.waits() {
            return None;
        }
        let is_outermost = work.rust_owners.nested == 0;
        if is_outermost {
            work.charge();
        }
        let known = work
            .rust_owners
            .answers()
            .owners
            .get(&receiver(file, range))
            .cloned();
        if let Some(known) = known {
            return self.bound_owner(&known?);
        }
        if is_outermost {
            return self.outermost_owner(file, range, work);
        }
        if work.rust_owners.nested >= OWNERS_PER_BATCH {
            work.rust_owners.awaited = Some(range);
            return None;
        }
        let owner = self.read_owner(file, range, work);
        if !work.rust_owners.waits() {
            self.keep_owner(file, range, owner, work);
        }
        owner
    }

    /// Reads the owner at `range`, and before it each owner that a read stopped for.
    ///
    /// The receivers an owner follows from lie before it, or in the call around its closure
    /// and outside of that closure, so none follows from itself. One that did would have no
    /// owner, and the loop would still end.
    fn outermost_owner(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<ReceiverOwner<'source>> {
        let (used, read) = (work.used, work.rust_owners.read);
        let mut open = vec![range];
        // Index only suspended reads. A short walk needs no set, and a long one
        // checks for a cycle without walking back over the stack at every link.
        let mut suspended = HashSet::new();
        let mut owner = None;
        while let Some(&next) = open.last() {
            owner = self.read_owner(file, next, work);
            match work.rust_owners.awaited.take() {
                Some(awaited) if awaited == range || !suspended.insert(awaited) => {
                    self.keep_owner(file, awaited, None, work);
                }
                Some(awaited) => open.push(awaited),
                None => {
                    open.pop();
                    if next != range {
                        suspended.remove(&next);
                    }
                    // An owner that follows from no other one is as fast to read again as to
                    // find among the answers.
                    if work.rust_owners.read > read + 1 {
                        self.keep_owner(file, next, owner, work);
                    }
                }
            }
        }
        // Which piece of a pass reads an owner first depends on the workers, so the work of
        // a site does not count these reads.
        work.used = used;
        owner
    }

    fn read_owner(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<ReceiverOwner<'source>> {
        work.rust_owners.read += 1;
        work.rust_owners.nested += 1;
        // An owner is kept for every later read, so it does not depend on the one around it.
        let around = std::mem::take(&mut work.rust_owners.references);
        let owner = self.read_receiver_owner(file, range, work);
        work.rust_owners.references = around;
        work.rust_owners.nested -= 1;
        owner
    }

    fn keep_owner(
        &self,
        file: &File<'source>,
        range: ByteRange,
        owner: Option<ReceiverOwner<'source>>,
        work: &Work,
    ) {
        let kept = owner.and_then(|owner| match owner {
            ReceiverOwner::Target(target, declared) => {
                TypePlace::capture((target, Some(declared)), self.sources()).map(KeptOwner::Target)
            }
            ReceiverOwner::TypePath(type_path) => Some(KeptOwner::TypePath(type_path)),
        });
        // An owner stored as none would end a chain without a word.
        debug_assert_eq!(
            kept.is_some(),
            owner.is_some(),
            "an owner of this publication"
        );
        let mut answers = work.rust_owners.answers();
        answers.owners.insert(receiver(file, range), kept);
    }

    fn bound_owner(&self, kept: &KeptOwner) -> Option<ReceiverOwner<'source>> {
        match kept {
            KeptOwner::Target(place) => {
                let bound = place.bind(self.sources())?;
                Some(ReceiverOwner::Target(bound.owner, bound.ended?))
            }
            KeptOwner::TypePath(type_path) => Some(ReceiverOwner::TypePath(*type_path)),
        }
    }
}

pub(super) fn receiver(file: &File<'_>, range: ByteRange) -> Receiver {
    let source = std::ptr::from_ref(file.document).addr();
    (source, file.rust_crate_context, range)
}
