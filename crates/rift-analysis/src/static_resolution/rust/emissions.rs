//! Local namespace insertions from one complete, checked Rust source preparation.

use std::collections::BTreeMap;
use std::mem::{size_of, size_of_val};
use std::sync::Arc;

use get_size2::GetSizeTracker;
use rift_core::ProjectPath;
use rift_protocol::read::SymbolKind;
use rift_syntax::{RustKeyword, RustSymbolKind};

use super::{
    File, FileModulePaths, Method, Namespaces, Target, Work, inherent_member, insert,
    structural_owner,
};
use crate::static_resolution::replay::StaticReplay;

const RETAINED_MAX: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug)]
enum Item {
    Member,
    Value,
    Constant,
    Type,
    Method(usize),
}

#[derive(Clone, Copy, Debug)]
enum Action {
    InactiveModule,
    Structural,
    Module(bool),
    Item(Item),
    Unavailable,
}

#[derive(Clone, Copy, Debug)]
struct Emission {
    action: Action,
    conditional: bool,
}

/// Separators between the components of a symbol address path.
const PATH_DELIMITERS: [char; 2] = ['/', '#'];

#[derive(Debug)]
struct Saved {
    symbol: usize,
    path_start: u16,
    emission: Emission,
}

#[derive(Debug)]
pub(in crate::static_resolution) struct FileEmissions {
    rows: Box<[Saved]>,
    used: usize,
}

impl Saved {
    // A literal suffix can borrow its components from the checked placement. Escaped
    // components retain the ordinary address decoder. Namespace components end in `/`
    // and the fragment starts at `#`.
    fn new(symbol: usize, identity: &str, path: &[String], emission: Emission) -> Self {
        let mut rest = identity;
        let literal = path.iter().rev().all(|part| {
            let Some((prefix, raw)) = rest.rsplit_once(PATH_DELIMITERS) else {
                return false;
            };
            rest = prefix;
            raw == part
        });
        let path_start = if literal {
            u16::try_from(rest.len() + 1).unwrap_or(u16::MAX)
        } else {
            u16::MAX
        };
        Self {
            symbol,
            path_start,
            emission,
        }
    }

    fn path(&self, target: Target<'_>) -> Vec<String> {
        let identity = target
            .file
            .placement
            .logical_identity_for_symbol(target.symbol)
            .expect("same syntax, placement, and previously admitted symbol");
        if self.path_start == u16::MAX {
            return rift_protocol::identity::SymbolAddress::parse(identity.as_str())
                .expect("previously checked identity")
                .qualified_path()
                .clone();
        }
        identity.as_str()[usize::from(self.path_start)..]
            .split(PATH_DELIMITERS)
            .map(str::to_owned)
            .collect()
    }
}

#[derive(Clone, Copy)]
pub(in crate::static_resolution) enum PriorEmissions<'prior> {
    Complete(&'prior Emissions),
    PerFile(&'prior StaticReplay),
}

impl<'prior> PriorEmissions<'prior> {
    fn file(self, file: &File<'_>) -> Option<&'prior Arc<FileEmissions>> {
        match self {
            Self::Complete(emissions) => emissions.file(file.document.path),
            Self::PerFile(replay) => replay.rust_emissions_for(file),
        }
    }
}

#[derive(Debug, Default)]
pub(in crate::static_resolution) struct Emissions {
    files: BTreeMap<ProjectPath, Arc<FileEmissions>>,
    rows_bytes: usize,
    pub(in crate::static_resolution) reused: usize,
}

impl Emissions {
    pub(in crate::static_resolution) fn file(
        &self,
        path: &ProjectPath,
    ) -> Option<&Arc<FileEmissions>> {
        self.files.get(path)
    }

    pub(in crate::static_resolution) fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub(in crate::static_resolution) fn len(&self) -> usize {
        self.files.len()
    }

    pub(in crate::static_resolution) fn bytes(&self) -> usize {
        (size_of::<Self>() + 2 * size_of::<usize>())
            .saturating_add(self.rows_bytes)
            .saturating_add(rift_protocol::btree_material_bytes::<
                ProjectPath,
                Arc<FileEmissions>,
            >(self.files.len()))
    }

    pub(in crate::static_resolution) fn retained<T: GetSizeTracker>(
        &self,
        tracker: T,
    ) -> (usize, T) {
        rift_protocol::retained_map_material(&self.files, tracker, |rows, tracker| {
            rift_protocol::retained_arc_material(rows, tracker, |rows, tracker| {
                (size_of_val(rows.rows.as_ref()), tracker)
            })
        })
    }

    fn room(&self, path: &ProjectPath) -> usize {
        let next = rift_protocol::btree_material_bytes::<ProjectPath, Arc<FileEmissions>>(
            self.files.len() + 1,
        );
        RETAINED_MAX.saturating_sub(self.rows_bytes.saturating_add(next).saturating_add(
            size_of::<Self>()
                + path.as_str().len()
                + size_of::<FileEmissions>()
                + 6 * size_of::<usize>(),
        )) / size_of::<Saved>()
    }

    fn retain(&mut self, path: &ProjectPath, file: Arc<FileEmissions>) {
        self.rows_bytes += size_of_val(file.rows.as_ref())
            + size_of::<FileEmissions>()
            + path.as_str().len()
            + 4 * size_of::<usize>();
        self.files.insert(path.clone(), file);
    }
}

/// The module paths of a file at `base` in each other crate that declares it: every
/// crate key after the file's own.
fn other_crates<'source>(
    base: &[String],
    keys: Option<&[String]>,
) -> Vec<FileModulePaths<'source>> {
    keys.into_iter()
        .flat_map(|keys| keys.iter().skip(1))
        .map(|key| {
            let mut base = base.to_vec();
            base[0].clone_from(key);
            FileModulePaths {
                base,
                inline: Vec::new(),
            }
        })
        .collect()
}

impl<'source> Namespaces<'source> {
    pub(super) fn index_file(
        &mut self,
        file: &File<'source>,
        admitted: &impl Fn(Target<'source>) -> bool,
        work: &mut Work,
        previous: Option<PriorEmissions<'_>>,
        capture: bool,
        saved: &mut Emissions,
    ) {
        let mut ns = FileModulePaths {
            base: file.document.placement.module_path().to_vec(),
            inline: vec![],
        };
        let keys = self.crate_keys.get(file.document.path.as_str()).cloned();
        if let (Some(keys), Some(first)) = (&keys, ns.base.first_mut()) {
            first.clone_from(&keys[0]);
        }
        let mut others = other_crates(&ns.base, keys.as_deref());
        let before = work.used;
        let room = if capture
            && file
                .document
                .replay_facts
                .is_some_and(|facts| std::ptr::eq(facts.as_ref(), file.document.facts))
        {
            saved.room(file.document.path)
        } else {
            0
        };
        if let Some(prior) = previous.and_then(|prior| prior.file(file)) {
            for row in &prior.rows {
                let target = Target {
                    file: file.document,
                    symbol: &file.document.facts.symbols()[row.symbol],
                };
                self.emit_keyed(
                    file,
                    target,
                    row.path(target),
                    row.emission,
                    &mut ns,
                    &mut others,
                );
            }
            work.used = work.used.saturating_add(prior.used);
            if room > 0 && prior.rows.len() <= room {
                saved.retain(file.document.path, Arc::clone(prior));
            }
            saved.reused += 1;
        } else {
            let mut rows = (room > 0).then(Vec::new);
            for (ordinal, symbol) in file.document.facts.symbols().iter().enumerate() {
                if symbol.is_rust_local_binding() || symbol.is_rust_library_root() {
                    continue;
                }
                work.charge();
                let target = Target {
                    file: file.document,
                    symbol,
                };
                if symbol.is_rust_macro_method() && !admitted(target) {
                    continue;
                }
                let Some(id) = file.document.placement.logical_identity_for_symbol(symbol) else {
                    continue;
                };
                let Ok(identity) = rift_protocol::identity::SymbolAddress::parse(id.as_str())
                else {
                    continue;
                };
                let path = identity.qualified_path().clone();
                let Some(emission) = Self::select(file, target) else {
                    continue;
                };
                if let Some(current) = &mut rows {
                    if current.len() == room {
                        rows = None;
                    } else {
                        current.push(Saved::new(ordinal, id.as_str(), &path, emission));
                    }
                }
                self.emit_keyed(file, target, path, emission, &mut ns, &mut others);
            }
            if let Some(rows) = rows {
                saved.retain(
                    file.document.path,
                    Arc::new(FileEmissions {
                        rows: rows.into_boxed_slice(),
                        used: work.used - before,
                    }),
                );
            }
        }
        if let [crate_name] = ns.base.as_slice() {
            self.root_files
                .entry(crate_name.clone())
                .or_default()
                .insert(file.document.path.as_str());
        }
        self.bases.insert(ns.base.clone());
        self.files.insert(file.document.path.as_str(), ns);
        if !others.is_empty() {
            self.bases
                .extend(others.iter().map(|other| other.base.clone()));
            self.crate_contexts
                .insert(file.document.path.as_str(), others);
        }
    }

    fn select(file: &File<'source>, target: Target<'source>) -> Option<Emission> {
        let symbol = target.symbol;
        if file.inactive(symbol.item_range) {
            return RustSymbolKind::Module
                .matches(symbol.kind)
                .then_some(Emission {
                    action: Action::InactiveModule,
                    conditional: false,
                });
        }
        let conditional = file.conditional(symbol.item_range);
        let action = match symbol.kind {
            text if RustSymbolKind::Impl.matches(text) && structural_owner(target) => {
                Action::Structural
            }
            text if RustSymbolKind::Impl.matches(text) && conditional => Action::Unavailable,
            text if RustSymbolKind::Impl.matches(text) => return None,
            text if RustSymbolKind::Module.matches(text) => {
                Action::Module(file.conditional(symbol.item_range))
            }
            _ => {
                let item = if (RustSymbolKind::Constant.matches(symbol.kind)
                    || RustSymbolKind::Static.matches(symbol.kind))
                    && file.is_module_item(symbol)
                {
                    Item::Constant
                } else if RustSymbolKind::Variant.matches(symbol.kind) {
                    Item::Value
                } else if symbol.kinds.contains(&SymbolKind::Type) && file.is_module_item(symbol) {
                    Item::Type
                } else if symbol.kinds.contains(&SymbolKind::Callable) {
                    if let Some(implementation) = inherent_member(file, symbol) {
                        Item::Method(
                            file.facts
                                .inherent_impls()
                                .element_offset(implementation)
                                .expect("member of source implementations"),
                        )
                    } else if file.is_module_item(symbol) {
                        Item::Value
                    } else {
                        Item::Member
                    }
                } else {
                    Item::Member
                };
                if matches!(item, Item::Member)
                    && !conditional
                    && symbol.container.is_none()
                    && !(RustSymbolKind::Macro.matches(symbol.kind)
                        && symbol.visibility.as_deref() == Some(RustKeyword::Pub.as_str()))
                {
                    return None;
                }
                Action::Item(item)
            }
        };
        Some(Emission {
            action,
            conditional,
        })
    }

    /// Emits a declaration under each crate key of its file, into the module paths of each
    /// other crate that declares the file, then under its own key.
    fn emit_keyed(
        &mut self,
        file: &File<'source>,
        target: Target<'source>,
        path: Vec<String>,
        emission: Emission,
        ns: &mut FileModulePaths<'source>,
        others: &mut [FileModulePaths<'source>],
    ) {
        for other in others.iter_mut() {
            let mut keyed = path.clone();
            if let Some(first) = keyed.first_mut() {
                first.clone_from(&other.base[0]);
            }
            self.emit(file, target, keyed, emission, other);
        }
        let mut path = path;
        if self.crate_keys.contains_key(file.document.path.as_str())
            && let (Some(first), Some(own)) = (path.first_mut(), ns.base.first())
        {
            first.clone_from(own);
        }
        self.emit(file, target, path, emission, ns);
    }

    fn emit(
        &mut self,
        file: &File<'source>,
        target: Target<'source>,
        path: Vec<String>,
        emission: Emission,
        ns: &mut FileModulePaths<'source>,
    ) {
        let symbol = target.symbol;
        if emission.conditional {
            self.unavailable
                .insert((file.document.path.as_str(), symbol.item_range));
        }
        match emission.action {
            Action::InactiveModule => {
                self.inactive_modules.insert(path);
            }
            Action::Structural if self.available(target) => {
                let key = (path[0].clone(), symbol.name.clone());
                let keys = &self.crate_keys;
                self.structural_types
                    .entry(key)
                    .and_modify(|previous| {
                        if previous.is_some_and(|old| {
                            super::keyed_path(keys, old).as_deref() != Some(path.as_slice())
                        }) {
                            *previous = None;
                        }
                    })
                    .or_insert(Some(target));
            }
            Action::Structural | Action::Unavailable => {}
            Action::Module(conditional) => {
                if conditional {
                    self.conditional_modules.insert(path.clone());
                }
                if symbol.body_range.is_some() {
                    ns.inline.push((symbol, path.clone()));
                }
                insert(&mut self.types, path.clone(), target);
                insert(&mut self.modules, path, target);
            }
            Action::Item(item) => {
                if symbol.container.is_some() {
                    let table = if RustSymbolKind::Field.matches(symbol.kind) {
                        &mut self.fields
                    } else {
                        &mut self.members
                    };
                    insert(table, path.clone(), target);
                }
                if RustSymbolKind::Macro.matches(symbol.kind)
                    && symbol.visibility.as_deref() == Some(RustKeyword::Pub.as_str())
                {
                    insert(
                        &mut self.exported_macros,
                        vec![path[0].clone(), symbol.name.clone()],
                        target,
                    );
                }
                match item {
                    Item::Member => {}
                    Item::Value => insert(&mut self.values, path, target),
                    Item::Constant => insert(&mut self.constants_and_statics, path, target),
                    Item::Type => insert(&mut self.types, path, target),
                    Item::Method(ordinal) => self.methods.entry(path).or_default().push(Method {
                        target,
                        implementation: &file.facts.inherent_impls()[ordinal],
                    }),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Action, Emission, Saved};

    #[test]
    fn stored_suffix_uses_only_exact_wire_components() {
        let start = |raw: &str, components: &[&str]| {
            let path = components
                .iter()
                .copied()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            Saved::new(
                0,
                raw,
                &path,
                Emission {
                    action: Action::Structural,
                    conditional: false,
                },
            )
            .path_start
        };
        let raw = "rift://symbol/rust/fixture/Thing/method";
        assert_eq!(
            &raw[usize::from(start(raw, &["fixture", "Thing", "method"]))..],
            "fixture/Thing/method"
        );
        let raw = "rift://symbol/rust/fixture#Thing/method";
        assert_eq!(
            &raw[usize::from(start(raw, &["fixture", "Thing", "method"]))..],
            "fixture#Thing/method"
        );
        assert_eq!(
            start("rift://symbol/rust/fixture/a%2Fb", &["fixture", "a/b"]),
            u16::MAX
        );
        assert_eq!(
            start("rift://symbol/rust/fixture/a/b", &["fixture", "a/b"]),
            u16::MAX
        );
        assert_eq!(
            start("rift://symbol/rust/fixture/%25", &["fixture", "%"]),
            u16::MAX
        );
    }
}
