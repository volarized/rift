//! Run a collector over a supplied source inventory.

mod gradle;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rift_collect::{
    Category, CollectionCache, CollectionInput, CollectionSource, CollectionStats, Collector,
    CompilationBindings, CompilerPublication, Error, Inventory, JvmSyntaxCollector, Producer,
    SOURCE_BYTES_MAX, StdioCollector, contract_schema,
};
use rift_core::{FileDigest, ProviderId, SourceUnitId};
use serde::Deserialize;
use serde_json::json;

use gradle::GradleSources;

const MANIFEST_BYTES_MAX: u64 = 8 << 20;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    producer: String,
    revision: String,
    context: String,
    category: Category,
    sources: Vec<Source>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Source {
    unit: String,
    revision: Option<rift_core::Revision>,
    origin: Option<rift_core::ReleaseOrigin>,
    path: PathBuf,
    filename: String,
    #[serde(default = "selected_by_default")]
    selected: bool,
    bindings: Option<CompilationBindings>,
}

fn requires_bindings(filename: &str) -> bool {
    let filename = filename.rsplit(['/', '\\']).next().unwrap_or(filename);
    let Some(provider) = Path::new(filename)
        .extension()
        .and_then(|value| value.to_str())
        .and_then(rift_syntax::registry::provider_for_extension)
    else {
        return false;
    };
    [
        rift_syntax::ShippedLanguage::Java,
        rift_syntax::ShippedLanguage::Kotlin,
        rift_syntax::ShippedLanguage::Vue,
        rift_syntax::ShippedLanguage::Svelte,
        rift_syntax::ShippedLanguage::Css,
    ]
    .iter()
    .any(|language| &language.language() == provider.language())
}

const fn selected_by_default() -> bool {
    true
}

fn read_bounded(path: &Path, limit: u64) -> Result<Vec<u8>, Error> {
    let mut bytes = Vec::new();
    File::open(path)?.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(Error::Input(format!(
            "{} exceeds its byte bound",
            path.display()
        )));
    }
    Ok(bytes)
}

fn parse_digest(value: &str) -> Result<FileDigest, Error> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(Error::Input("expected a lowercase SHA-256 digest".into()));
    }
    let mut bytes = [0; 32];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&value[index * 2..index * 2 + 2], 16)
            .map_err(|error| Error::Input(error.to_string()))?;
    }
    Ok(FileDigest::from_bytes(bytes))
}

enum Mode {
    Stdio {
        program: OsString,
        arguments: Vec<OsString>,
        gradle_root: Option<PathBuf>,
    },
    Static,
}

fn command(
    arguments: &mut impl Iterator<Item = OsString>,
) -> Result<(OsString, Vec<OsString>), Error> {
    match (arguments.next(), arguments.next()) {
        (Some(separator), Some(program)) if separator == "--" => Ok((program, arguments.collect())),
        _ => Err(usage()),
    }
}

struct CollectionRun {
    manifest: Manifest,
    id: ProviderId,
    revision: FileDigest,
    context: FileDigest,
    inventory: Inventory,
    selection: Vec<SourceUnitId>,
    cache: CollectionCache,
    bindings: BTreeMap<SourceUnitId, CompilerPublication>,
}

#[derive(Clone, Copy)]
enum PublicationMode {
    Syntax,
    Semantic,
}

impl CollectionRun {
    async fn load(
        manifest_path: &Path,
        cache_path: &Path,
        gradle: Option<&mut GradleSources>,
    ) -> Result<Self, Error> {
        let root = manifest_root(manifest_path);
        let mut gradle = gradle;
        let mut manifest: Manifest =
            serde_json::from_slice(&read_bounded(manifest_path, MANIFEST_BYTES_MAX)?)?;
        let id = ProviderId::new(manifest.producer.clone())
            .map_err(|error| Error::Input(error.to_string()))?;
        let revision = parse_digest(&manifest.revision)?;
        let context = parse_digest(&manifest.context)?;
        let mut inventory = Inventory::default();
        let mut selection = Vec::new();
        let mut bindings = BTreeMap::new();
        for source in std::mem::take(&mut manifest.sources) {
            let unit = SourceUnitId::parse(&source.unit)
                .map_err(|error| Error::Input(error.to_string()))?;
            let binding_revision = source
                .bindings
                .as_ref()
                .map_or(0, |compilation| compilation.provider_revision);
            if let Some(compilation) = source.bindings {
                bindings.insert(unit.clone(), CompilerPublication::new(compilation)?);
            }
            let path = root.join(source.path);
            if let Some(gradle) = &mut gradle {
                gradle.add(unit.clone(), path.canonicalize()?, source.selected);
            }
            let text = String::from_utf8(read_bounded(&path, SOURCE_BYTES_MAX as u64)?)
                .map_err(|error| Error::Input(error.to_string()))?;
            if source.selected {
                selection.push(unit.clone());
            }
            inventory.insert(CollectionSource::new(
                unit,
                source.revision,
                source.origin,
                source.filename,
                text.into(),
                binding_revision,
            )?)?;
        }
        Ok(Self {
            manifest,
            id,
            revision,
            context,
            inventory,
            selection,
            cache: CollectionCache::open(cache_path).await?,
            bindings,
        })
    }

    async fn write<C: Collector>(
        &self,
        context: Vec<u8>,
        collector: &mut C,
        output: &mut impl Write,
        mode: PublicationMode,
    ) -> Result<CollectionStats, Error>
    where
        Error: From<C::Error>,
    {
        let producer = Producer::new(self.id.clone(), self.revision, context.clone());
        let mut context_text = String::with_capacity(64);
        for byte in &context {
            let _ = write!(context_text, "{byte:02x}");
        }
        self.cache
            .collect(
                &producer,
                collector,
                &self.inventory,
                &self.selection,
                self.manifest.category,
                |source, batch| {
                    let batch = if matches!(mode, PublicationMode::Semantic)
                        && (self.bindings.contains_key(source.unit())
                            || batch.bindings.is_some()
                            || requires_bindings(source.filename()))
                    {
                        let emitted;
                        let publication = match (self.bindings.get(source.unit()), &batch.bindings)
                        {
                            (Some(publication), None) => publication,
                            (None, Some(compilation)) => {
                                emitted = CompilerPublication::new(compilation.clone())?;
                                &emitted
                            }
                            (Some(_), Some(_)) => {
                                return Err(Error::Input(
                                    "Conflicting compiler-selected candidate bindings".into(),
                                ));
                            }
                            (None, None) => return Err(Error::Input(
                                "Semantic collection requires compiler-selected candidate bindings"
                                    .into(),
                            )),
                        };
                        let mut input = CollectionInput::new(&self.inventory, source.unit())?;
                        serde_json::to_value(publication.publish(
                            &mut input,
                            self.manifest.category,
                            batch,
                        )?)?
                    } else {
                        serde_json::to_value(batch)?
                    };
                    serde_json::to_writer(
                        &mut *output,
                        &json!({
                            "unit": source.unit().to_string(),
                            "category": self.manifest.category,
                            "batch": batch,
                            "producer": self.manifest.producer,
                            "revision": self.manifest.revision,
                            "context": context_text,
                            "source_sha256": source.sha256()
                        }),
                    )?;
                    output.write_all(b"\n")?;
                    Ok(())
                },
            )
            .await
    }
}

fn manifest_root(path: &Path) -> &Path {
    path.parent()
        .filter(|root| !root.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn parse_arguments(
    mode: Option<&std::ffi::OsStr>,
    mut args: impl Iterator<Item = OsString>,
) -> Result<(Mode, PathBuf, PathBuf), Error> {
    let [Some(manifest), Some(cache)] = std::array::from_fn(|_| args.next()) else {
        return Err(usage());
    };
    let mode = match mode.and_then(std::ffi::OsStr::to_str) {
        Some("collect") => {
            let mut args = args.peekable();
            let gradle_root = if args.next_if(|option| option == "--gradle-root").is_some() {
                Some(args.next().ok_or_else(usage)?.into())
            } else {
                None
            };
            let (program, arguments) = command(&mut args)?;
            Mode::Stdio {
                program,
                arguments,
                gradle_root,
            }
        }
        Some("static") if args.next().is_none() => Mode::Static,
        _ => return Err(usage()),
    };
    Ok((mode, manifest.into(), cache.into()))
}

async fn run() -> Result<bool, Error> {
    let mut args = std::env::args_os().skip(1);
    let mode = args.next();
    if mode.as_deref() == Some("schema".as_ref()) && args.next().is_none() {
        serde_json::to_writer_pretty(io::stdout().lock(), &contract_schema())?;
        println!();
        return Ok(true);
    }
    let (mode, manifest, cache) = parse_arguments(mode.as_deref(), args)?;
    let mut gradle = matches!(
        mode,
        Mode::Stdio {
            gradle_root: Some(_),
            ..
        }
    )
    .then(GradleSources::default);
    let run = CollectionRun::load(&manifest, &cache, gradle.as_mut()).await?;
    let mut output = BufWriter::new(io::stdout().lock());
    let stats = match mode {
        Mode::Stdio {
            program,
            mut arguments,
            gradle_root,
        } => {
            let (context, _gradle_directory) = if let Some(root) = gradle_root {
                let (directory, context) = gradle
                    .ok_or_else(usage)?
                    .export(&root, &cache, run.context, &mut arguments)
                    .await?;
                (context, Some(directory))
            } else {
                (run.context.as_bytes().to_vec(), None)
            };
            let mut collector = StdioCollector::new(program, arguments, Duration::from_secs(30));
            let result = run
                .write(
                    context,
                    &mut collector,
                    &mut output,
                    PublicationMode::Semantic,
                )
                .await;
            let closed = collector.close().await;
            let stats = result?;
            closed?;
            stats
        }
        Mode::Static => {
            let context = [run.context.as_bytes().as_slice(), b"static"].concat();
            run.write(
                context,
                &mut JvmSyntaxCollector,
                &mut output,
                PublicationMode::Syntax,
            )
            .await?
        }
    };
    output.flush()?;
    eprintln!(
        "reused={} collected={} partial={}",
        stats.reused, stats.collected, stats.partial
    );
    Ok(stats.partial == 0)
}

fn usage() -> Error {
    Error::Input(
        "usage: rift-collect collect MANIFEST CACHE [--gradle-root ROOT] -- PROGRAM [ARGS...] | rift-collect static MANIFEST CACHE | rift-collect schema"
            .into(),
    )
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    match run().await {
        Ok(true) => std::process::ExitCode::SUCCESS,
        Ok(false) => std::process::ExitCode::from(2),
        Err(error) => {
            eprintln!("{error}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn compiler_bindings_follow_registered_language_and_dialect() {
        assert!(super::requires_bindings("src/Main.kt"));
        assert!(super::requires_bindings("src/Main.java"));
        assert!(!super::requires_bindings("build.gradle.kts"));
        assert!(!super::requires_bindings("src\\build.gradle.kts"));
        let language = rift_syntax::registry::provider_for_extension("kts")
            .expect("script provider")
            .language();
        assert_eq!(
            language,
            &rift_syntax::ShippedLanguage::KotlinScript.language()
        );
    }
}
