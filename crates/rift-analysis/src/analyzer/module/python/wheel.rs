//! Logical stub package roots backed by captured wheel ownership.

use rift_syntax::ShippedLanguage;
use std::collections::BTreeSet;

use rift_dependency::{
    normalized_python_distribution_name, wheel_dist_info_name, wheel_record_paths,
};
use rift_protocol::{identity::SymbolNamespace, index::python_identifier_is_valid};

use crate::{ModulePlacementInput, PackageImportRoot, PackageImportRootOrigin};

const STUB_SUFFIX: &str = "-stubs";

/// Reads stub roots from the selected wheel's captured release metadata.
pub(in crate::analyzer::module) fn stub_wheel_root(
    input: &ModulePlacementInput<'_>,
) -> Option<PackageImportRoot> {
    let SymbolNamespace::Package { manager, name, .. } = input.namespace() else {
        return None;
    };
    if manager != "pypi" || ShippedLanguage::of(input.language()) != Some(ShippedLanguage::Python) {
        return None;
    }
    let version = input.release_version()?;
    let distribution = normalized_python_distribution_name(name);
    let directory = wheel_dist_info_name(&distribution, version);
    let metadata = captured_metadata(input, &directory, "METADATA").ok()??;
    let metadata_name = field(metadata, "Name")?;
    if normalized_python_distribution_name(metadata_name) != distribution
        || field(metadata, "Version")? != version
    {
        return None;
    }
    let record = captured_metadata(input, &directory, "RECORD").ok()??;
    let top_level = captured_metadata(input, &directory, "top_level.txt").ok()?;
    let recorded = wheel_record_paths(record).collect::<BTreeSet<_>>();
    let mut roots = BTreeSet::new();
    if let Some(top_level) = top_level {
        for physical in top_level
            .lines()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            let logical = physical.strip_suffix(STUB_SUFFIX)?;
            if !python_identifier_is_valid(logical)
                || !roots.insert(logical)
                || roots.len() > crate::PACKAGE_IMPORT_ENTRIES_MAX
            {
                return None;
            }
        }
    } else {
        let wheel = captured_metadata(input, &directory, "WHEEL").ok()??;
        let (major, minor) = field(wheel, "Wheel-Version")?.split_once('.')?;
        if !matches!(major, "0" | "1")
            || minor.is_empty()
            || !minor.bytes().all(|byte| byte.is_ascii_digit())
        {
            return None;
        }
        roots.insert(recorded_stub_module(&recorded)?);
    }
    let mut witnessed = BTreeSet::new();
    for captured in input.files() {
        if super::super::python_script_origin(input, *captured).is_some() {
            continue;
        }
        let path = captured.path().as_str();
        let Some((module_path, extension)) = rift_syntax::PythonExtension::split(path) else {
            continue;
        };
        let folder = module_path.split('/').next()?;
        // A selected runtime module of the same name does not establish a stub-only layout.
        if roots.contains(folder) {
            return None;
        }
        let Some(logical) = folder.strip_suffix(STUB_SUFFIX) else {
            continue;
        };
        if !roots.contains(logical) {
            continue;
        }
        if !extension.is_stub() || !path.contains('/') || !recorded.contains(path) {
            return None;
        }
        witnessed.insert(logical);
    }
    if witnessed.len() != roots.len() {
        return None;
    }
    PackageImportRoot::new(
        None,
        roots.into_iter().map(str::to_owned).collect(),
        PackageImportRootOrigin::Wheel,
    )
    .ok()
}

/// One unambiguous stub directory written in the wheel RECORD.
fn recorded_stub_module<'record>(recorded: &BTreeSet<&'record str>) -> Option<&'record str> {
    let mut modules = recorded.iter().filter_map(|path| {
        let (stem, extension) = rift_syntax::PythonExtension::split(path)?;
        if !extension.is_stub() {
            return None;
        }
        let (folder, module_path) = stem.split_once('/')?;
        let module = folder.strip_suffix(STUB_SUFFIX)?;
        (python_identifier_is_valid(module)
            && module_path.split('/').all(python_identifier_is_valid))
        .then_some(module)
    });
    let first = modules.next()?;
    modules.all(|module| module == first).then_some(first)
}

/// An absent file allows fallback. Duplicate or oversized metadata refuses it.
fn captured_metadata<'input>(
    input: &ModulePlacementInput<'input>,
    directory: &str,
    name: &str,
) -> Result<Option<&'input str>, ()> {
    let mut matches = input
        .files()
        .iter()
        .chain(input.context_sources())
        .filter(|source| {
            source
                .path()
                .as_str()
                .split_once('/')
                .is_some_and(|(parent, child)| {
                    parent.eq_ignore_ascii_case(directory) && child == name
                })
        });
    let Some(source) = matches.next() else {
        return Ok(None);
    };
    (matches.next().is_none() && source.text().len() <= input.syntax().source_bytes_max())
        .then_some(Some(source.text()))
        .ok_or(())
}

fn field<'text>(metadata: &'text str, name: &str) -> Option<&'text str> {
    let mut fields = metadata
        .lines()
        .take_while(|line| !line.is_empty())
        .filter_map(|line| line.split_once(':'))
        .filter_map(|(key, value)| key.eq_ignore_ascii_case(name).then_some(value.trim()));
    let value = fields.next()?;
    (!value.is_empty() && fields.next().is_none()).then_some(value)
}
