//! JVM declaration names updated from the files whose captured identity changed.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rift_core::FileKey;
use rift_protocol::read::SymbolKind;
use rift_syntax::{ShippedLanguage, StaticBindingKind};

use super::changed_rows::ChangedRows;
use super::lookups::{Cell, Row, TableName, declared_cell, record_row};
use super::shared_map::SharedMap;
use super::{File, Index, StaticReplay, Target};

#[derive(Clone, Debug, PartialEq, Eq)]
struct Declaration {
    path: String,
    name: String,
    ordinal: usize,
    cell: Cell,
    context: Vec<Cell>,
    companions: Vec<Box<str>>,
}

impl Row for Declaration {
    fn cells(&self, cells: &mut Vec<Cell>) {
        cells.push(self.cell.clone());
        cells.push(Cell::Count(self.context.len()));
        cells.extend(self.context.iter().cloned());
        cells.push(Cell::Count(self.companions.len()));
        cells.extend(self.companions.iter().cloned().map(Cell::Text));
    }
    fn files(&self, state: &mut dyn FnMut(&str)) {
        state(&self.path);
    }
}

#[derive(Debug)]
struct FileRows {
    identity: FileKey,
    declarations: Vec<Declaration>,
}

#[derive(Clone, Debug, Default)]
pub(in crate::static_resolution) struct Names {
    files: BTreeMap<String, Arc<FileRows>>,
    rows: SharedMap<String, Vec<Declaration>>,
    pub(in crate::static_resolution) changed: Arc<ChangedRows>,
    bytes: usize,
    /// Owner lookups answered by this publication's companion index.
    #[cfg(test)]
    pub(in crate::static_resolution) companion_reads: Arc<std::sync::atomic::AtomicUsize>,
}

impl Names {
    pub(in crate::static_resolution) fn prepare(
        index: &Index<'_>,
        previous: Option<&StaticReplay>,
    ) -> Self {
        let mut changed = ChangedRows::default();
        let mut names = previous
            .map(|previous| previous.jvm.clone())
            .unwrap_or_default();
        changed.cover(TableName::JvmDeclarations);
        let present = index
            .files
            .0
            .iter()
            .filter(|(_, file)| is_jvm(file.language))
            .map(|(path, _)| *path)
            .collect::<BTreeSet<_>>();
        let gone = names
            .files
            .keys()
            .filter(|path| !present.contains(path.as_str()))
            .cloned()
            .collect::<Vec<_>>();
        for path in gone {
            names.remove(&path, &mut changed);
        }
        for path in present {
            let file = &index.files.0[path];
            if names
                .files
                .get(path)
                .is_some_and(|held| held.identity == file.document.identity)
            {
                continue;
            }
            names.remove(path, &mut changed);
            let declarations = file_declarations(path, file);
            for declaration in &declarations {
                let before = names.rows.get(&declaration.name).cloned();
                let mut after = before.clone().unwrap_or_default();
                after.push(declaration.clone());
                after.sort_by(|a, b| (&a.path, a.ordinal).cmp(&(&b.path, b.ordinal)));
                changed.state(
                    TableName::JvmDeclarations,
                    &declaration.name,
                    before.as_ref().map(|row| row as &dyn Row),
                    Some(&after),
                );
                names.rows.insert(declaration.name.clone(), after);
            }
            let rows = FileRows {
                identity: file.document.identity.clone(),
                declarations,
            };
            names.bytes = names.bytes.saturating_add(rows.bytes());
            names.files.insert(path.to_owned(), Arc::new(rows));
        }
        names.changed = Arc::new(changed);
        names
    }

    fn remove(&mut self, path: &str, changed: &mut ChangedRows) {
        let Some(file) = self.files.remove(path) else {
            return;
        };
        self.bytes = self.bytes.saturating_sub(file.bytes());
        let keys = file
            .declarations
            .iter()
            .map(|declaration| declaration.name.as_str())
            .collect::<BTreeSet<_>>();
        for name in keys {
            let before = self.rows.get(name).cloned();
            let mut after = before.clone().unwrap_or_default();
            after.retain(|declaration| declaration.path != path);
            changed.state(
                TableName::JvmDeclarations,
                &name.to_owned(),
                before.as_ref().map(|row| row as &dyn Row),
                (!after.is_empty()).then_some(&after as &dyn Row),
            );
            if after.is_empty() {
                self.rows.remove(name);
            } else {
                self.rows.insert(name.to_owned(), after);
            }
        }
    }

    fn declarations(&self, name: &str) -> Option<&[Declaration]> {
        let row = self.rows.get_key_value(name);
        record_row(
            TableName::JvmDeclarations.into(),
            &name.to_owned(),
            row.map(|(_, row)| std::ptr::from_ref(row).addr()),
            |_| {},
        );
        row.map(|(_, row)| row.as_slice())
    }

    /// Reading the owner also records its bases, imports and companion names.
    pub(in crate::static_resolution) fn companions(&self, owner: Target<'_>) -> &[Box<str>] {
        #[cfg(test)]
        self.companion_reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.declarations(&owner.symbol.qualified_name)
            .into_iter()
            .flatten()
            .find(|row| {
                row.path == owner.file.path.as_str()
                    && row.ordinal == owner.symbol.declaration_ordinal
            })
            .map_or(&[], |row| row.companions.as_slice())
    }

    pub(in crate::static_resolution) fn lookup<'source>(
        &self,
        index: &Index<'source>,
        name: &str,
    ) -> Vec<Target<'source>> {
        self.declarations(name)
            .into_iter()
            .flatten()
            .filter_map(|declaration| {
                let file = index.files.0.get(declaration.path.as_str())?;
                let symbol = file
                    .named(&declaration.name)
                    .find(|symbol| symbol.declaration_ordinal == declaration.ordinal)?;
                Some(Target {
                    file: file.document,
                    symbol,
                })
            })
            .collect()
    }

    pub(in crate::static_resolution) fn bytes(&self) -> usize {
        self.bytes
    }
    pub(in crate::static_resolution) fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}

/// The declarations of one file, each with the written names that its answers depend on.
fn file_declarations(path: &str, file: &File<'_>) -> Vec<Declaration> {
    let mut bases = BTreeMap::<_, Vec<Cell>>::new();
    for edge in file.facts.heritage_edges() {
        if let Some(target) = file.text(edge.target) {
            bases.entry(edge.from).or_default().push(Cell::text(target));
        }
    }
    let imports = file
        .facts
        .bindings()
        .iter()
        .filter_map(|binding| {
            let StaticBindingKind::JvmImport {
                target,
                star,
                member,
            } = binding.kind
            else {
                return None;
            };
            Some([
                Cell::text(file.text(binding.name)?),
                Cell::text(file.text(target)?),
                Cell::Count(usize::from(star)),
                Cell::Count(usize::from(member)),
            ])
        })
        .flatten()
        .collect::<Vec<_>>();
    let mut companions = BTreeMap::<_, Vec<Box<str>>>::new();
    for symbol in file
        .document
        .facts
        .symbols()
        .iter()
        .filter(|symbol| rift_syntax::JvmLanguage::Kotlin.is_companion(symbol))
    {
        companions
            .entry(symbol.container.as_deref())
            .or_default()
            .push(symbol.qualified_name.as_str().into());
    }
    file.document
        .facts
        .symbols()
        .iter()
        .map(|symbol| Declaration {
            path: path.to_owned(),
            name: symbol.qualified_name.clone(),
            ordinal: symbol.declaration_ordinal,
            cell: declared_cell(path, file.document.placement, symbol),
            companions: companions
                .get(&Some(symbol.qualified_name.as_str()))
                .cloned()
                .unwrap_or_default(),
            context: if symbol.kinds.contains(&SymbolKind::MemberContainer) {
                let mut context = imports.clone();
                let inherited = symbol.name_range.and_then(|name| bases.get(&name));
                context.push(Cell::Count(inherited.map_or(0, Vec::len)));
                context.extend(inherited.into_iter().flatten().cloned());
                context
            } else if let Some(parameters) = file.facts.jvm_parameter_types(symbol.item_range) {
                let mut context = vec![Cell::Count(parameters.len())];
                context.extend(
                    parameters
                        .iter()
                        .filter_map(|range| file.text(*range))
                        .map(Cell::text),
                );
                context
            } else {
                Vec::new()
            },
        })
        .collect()
}

impl FileRows {
    fn bytes(&self) -> usize {
        self.declarations
            .iter()
            .map(|declaration| {
                2 * (declaration.path.len()
                    + declaration.name.len()
                    + declaration.cell.heap_bytes()
                    + declaration
                        .companions
                        .iter()
                        .map(|name| size_of_val(name) + name.len())
                        .sum::<usize>()
                    + declaration
                        .context
                        .iter()
                        .map(|cell| std::mem::size_of::<Cell>() + cell.heap_bytes())
                        .sum::<usize>()
                    + std::mem::size_of::<Declaration>())
            })
            .sum::<usize>()
            .saturating_add(std::mem::size_of::<Self>())
    }
}

pub(in crate::static_resolution) fn is_jvm(language: Option<ShippedLanguage>) -> bool {
    matches!(
        language,
        Some(ShippedLanguage::Java | ShippedLanguage::Kotlin | ShippedLanguage::KotlinScript)
    )
}
