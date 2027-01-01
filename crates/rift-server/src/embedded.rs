//! The embedded ty engine runs in a child of this executable. A deadline
//! can end an answer even if it never reaches a cancellation point.
//!
//! The served surface is the subset the server itself asks engines for:
//! `initialize`, document open and close, references, definitions, inferred types,
//! implementations, type hierarchy, call
//! hierarchy (`textDocument/prepareCallHierarchy`, `callHierarchy/incomingCalls`,
//! and `callHierarchy/outgoingCalls`), and the `textDocument/diagnostic` pull.
//! Ranges cross the wire in UTF-8 positions, the encoding the answer
//! advertises.
//!
//! ty analyzes the tree on disk: project discovery runs only when the tree
//! carries a `pyproject.toml` or `ty.toml` marker, and a document open feeds the
//! database the file's current on-disk state. The session hands indexed source
//! that the server has already witnessed against disk, so the two views agree by
//! the time an exchange runs. [`Inputs::revision`] takes in the other files the
//! database has read, such as those of installed packages. The Python environment
//! comes from the tree alone: the one its ty configuration names, else its `.venv`,
//! else none.

mod edges;
mod hermetic;

use std::any::Any;
use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::SystemTime;

use rift_dependency::{PROJECT_ENVIRONMENT_DIRECTORY, PROJECT_ENVIRONMENT_MARKER, SitePackages};
use rift_error::RiftError;
use rift_lsp::{EngineLaunch, EngineSession, Framing, PositionEncoding};
use ruff_db::Db as _;
use ruff_db::files::{File, system_path_to_file, vendored_path_to_file};
use ruff_db::source::source_text;
use ruff_db::system::{SystemPath, SystemPathBuf};
use ruff_db::vendored::VendoredPathBuf;
use ruff_text_size::{TextRange, TextSize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use ty_project::metadata::options::{EnvironmentOptions, Options};
use ty_project::metadata::value::RelativePathBuf;
use ty_project::watch::{ChangeEvent, ChangedKind, CreatedKind, DeletedKind};
use ty_project::{Db as _, ProjectDatabase, ProjectMetadata, SemanticDb as _};

use crate::dependency::{FilesystemInputs, ResolutionPolicy};
use hermetic::{HermeticSystem, SeenFiles};

/// Bytes one framed payload from the session may hold; a change tool's
/// document open carries the whole file, so the bound tracks the largest
/// source the Python provider accepts.
const PAYLOAD_BYTES_MAX: usize = 8 * 1024 * 1024;

/// The scheme and empty authority ty's `VendoredPath` display puts before a vendored
/// stub's path.
const VENDORED_URI_PREFIX: &str = "vendored://";

/// JSON-RPC error code for a method this engine does not serve.
const METHOD_NOT_FOUND: i64 = -32601;
/// JSON-RPC error code for a request this engine could not complete.
const INTERNAL_ERROR: i64 = -32603;
/// JSON-RPC error code LSP names `ContentModified`: the document moved
/// between the peer's view and this engine's, so the same request is worth
/// sending again once the views converge. The session classifies it as a
/// re-request signal, never a terminal refusal.
const CONTENT_MODIFIED: i64 = -32801;

/// Only swapping the current generation takes the slot lock. A validator
/// blocked on the old child's filesystem cannot hold up its replacement.
#[derive(Debug, Default)]
pub(crate) struct SlotInputs(Mutex<Generation>);

#[derive(Debug, Default)]
struct Generation {
    inputs: Arc<Inputs>,
    started: bool,
}

impl SlotInputs {
    fn restart(&self) -> Arc<Inputs> {
        let mut current = lock_recovered(&self.0);
        // The first inventory already sampled this revision before starting the child.
        if !current.started {
            current.started = true;
            return Arc::clone(&current.inputs);
        }
        let next = Arc::default();
        let previous = std::mem::replace(&mut current.inputs, Arc::clone(&next));
        drop(current);
        drop(previous);
        next
    }

    pub(crate) fn for_tree(&self, root: &Path) -> u64 {
        let inputs = Arc::clone(&lock_recovered(&self.0).inputs);
        root.canonicalize()
            .ok()
            .and_then(|path| engine_path(&path).ok())
            .map_or(0, |root| inputs.revision(&root))
    }
}

/// File identities read by one child.
#[derive(Debug, Default)]
struct Inputs(Mutex<InputState>);

#[derive(Debug)]
struct InputState {
    files: HashMap<String, hermetic::Snapshot>,
    changed: std::collections::BTreeSet<String>,
    revision: u64,
}

impl Default for InputState {
    fn default() -> Self {
        Self {
            files: HashMap::new(),
            changed: std::collections::BTreeSet::default(),
            revision: hermetic::next_revision(),
        }
    }
}

impl InputState {
    fn refresh(
        &mut self,
        root: &SystemPath,
        check: &dyn Fn() -> Result<(), RiftError>,
    ) -> Result<(), RiftError> {
        for (path, before) in &mut self.files {
            if before.refresh(root, SystemPath::new(path.as_str()), check)? {
                self.changed.insert(path.clone());
                self.revision = hermetic::next_revision();
            }
        }
        Ok(())
    }
}

impl Inputs {
    /// Called by the workspace's read worker before consulting cached answers.
    fn revision(&self, root: &SystemPath) -> u64 {
        let mut held = lock_recovered(&self.0);
        held.refresh(root, &|| Ok(()))
            .expect("uncancelled revision");
        held.revision
    }

    #[cfg(test)]
    fn update(
        &self,
        root: &SystemPath,
        observed: Option<Vec<Value>>,
    ) -> Result<Vec<String>, RiftError> {
        self.validate(root, observed, &|| false)
    }

    /// Each reply validates just what the child observed. The logical exchange
    /// checks retained imports once, including those reused without a new read.
    fn validate(
        &self,
        root: &SystemPath,
        observed: Option<Vec<Value>>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Vec<String>, RiftError> {
        let check = || {
            if cancelled() {
                return rift_error::errors::server::read_cancelled().fail();
            }
            Ok(())
        };
        check()?;
        let mut held = lock_recovered(&self.0);
        if observed.is_none() {
            held.refresh(root, &check)?;
        }
        for chunk in observed.into_iter().flatten() {
            check()?;
            let rows: Vec<(String, hermetic::Snapshot)> = serde_json::from_value(chunk)
                .map_err(|_| rift_error::errors::lsp::engine_message_unreadable().error())?;
            for (path, mut seen) in rows {
                let raced = seen.refresh(root, SystemPath::new(path.as_str()), &check)?;
                let edited = held
                    .files
                    .get(&path)
                    .is_some_and(|before| !before.same_input(&seen));
                if raced || edited {
                    held.revision = hermetic::next_revision();
                    held.changed.insert(path.clone());
                }
                held.files.insert(path, seen);
            }
        }
        check()?;
        Ok(std::mem::take(&mut held.changed).into_iter().collect())
    }
}

pub(crate) async fn started_session(
    launch: EngineLaunch,
    workspace_root: &Path,
    slot: &SlotInputs,
    guard: crate::PythonMemoryGuard,
) -> Result<EngineSession, RiftError> {
    let path = workspace_root.to_path_buf();
    let root = tokio::task::spawn_blocking(move || engine_path(&path.canonicalize().ok()?).ok())
        .await
        .ok()
        .flatten()
        .ok_or_else(|| rift_error::errors::lsp::engine_message_unreadable().error())?;
    // A cancelled root lookup must never replace a later child's inputs.
    let inputs = slot.restart();
    Box::pin(EngineSession::start_internal(
        launch,
        workspace_root,
        move |observed, cancelled| inputs.validate(&root, observed, cancelled),
        guard,
    ))
    .await
}

/// Runs only the internal Python engine on the standard streams. The
/// callback runs on the engine worker immediately before dispatch.
pub async fn serve_python_engine(before: fn(&str)) {
    let Ok(root) = std::env::current_dir() else {
        return;
    };
    #[cfg(unix)]
    let reader = {
        let Some(reader) = ParentPipe::listen() else {
            return;
        };
        reader
    };
    #[cfg(not(unix))]
    let reader = tokio::io::stdin();
    serve(reader, tokio::io::stdout(), root, before).await;
}

/// EOF must stop a synchronous query even when the runtime cannot poll.
/// Only this thread reads stdin. It never waits for space behind a query.
#[cfg(unix)]
struct ParentPipe(tokio::sync::mpsc::Receiver<Vec<u8>>);

#[cfg(unix)]
impl ParentPipe {
    fn listen() -> Option<Self> {
        use std::io::Read as _;
        let (send, receive) = tokio::sync::mpsc::channel(1024);
        std::thread::Builder::new()
            .name("python-parent".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                let mut pipe = std::io::stdin().lock();
                let mut buffer = [0; 16 * 1024];
                loop {
                    match pipe.read(&mut buffer) {
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                        Ok(0) | Err(_) => std::process::exit(0),
                        Ok(n) => {
                            if send.try_send(buffer[..n].to_vec()).is_err() {
                                std::process::exit(1);
                            }
                        }
                    }
                }
            })
            .ok()?;
        Some(Self(receive))
    }
}

#[cfg(unix)]
impl tokio::io::AsyncRead for ParentPipe {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buffer: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if let Some(chunk) = std::task::ready!(self.0.poll_recv(cx)) {
            // Both the pipe and the framing loop read at most 16 KiB.
            buffer.put_slice(&chunk);
        }
        std::task::Poll::Ready(Ok(()))
    }
}

async fn serve(
    mut reader: impl tokio::io::AsyncRead + Unpin,
    mut writer: impl tokio::io::AsyncWrite + Unpin,
    mut root: PathBuf,
    before: fn(&str),
) {
    let documents: DocumentStore = Arc::new(Mutex::new(HashMap::new()));
    let mut framing = Framing::new();
    let mut buffer = vec![0_u8; 16 * 1024];
    loop {
        let read = match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => return,
            Ok(read) => read,
        };
        let Ok(messages) = framing.feed(&buffer[..read]) else {
            return;
        };
        for payload in messages {
            if payload.len() > PAYLOAD_BYTES_MAX {
                return;
            }
            let Ok(message) = serde_json::from_slice::<Value>(&payload) else {
                return;
            };
            // Keep the client's spelling of the tree when it passed a symlink.
            if message["method"] == "initialize"
                && let Some(DocumentAddress::System(spelled)) = message
                    .pointer("/params/rootUri")
                    .and_then(Value::as_str)
                    .and_then(DocumentAddress::parse)
                && spelled.canonicalize().is_ok_and(|path| path == root)
            {
                root = spelled;
            }
            before(message["method"].as_str().unwrap_or_default());
            let outcome = handle_message(&message, &root, &documents);
            match outcome {
                Handled::Reply(reply) => {
                    let paths = root
                        .canonicalize()
                        .ok()
                        .and_then(|canonical| lock_recovered(databases()).get(&canonical).cloned())
                        .and_then(|slot| {
                            lock_recovered(&slot)
                                .as_ref()
                                .map(|tree| tree.seen.take_observed())
                        });
                    if let Some(paths) = paths {
                        for chunk in paths.chunks(128) {
                            let event =
                                json!({"jsonrpc":"2.0","method":"$/rift/observed","params":chunk});
                            let Ok(body) = serde_json::to_vec(&event) else {
                                return;
                            };
                            if writer.write_all(&Framing::frame(&body)).await.is_err() {
                                return;
                            }
                        }
                    }
                    let Ok(body) = serde_json::to_vec(&reply) else {
                        return;
                    };
                    if writer.write_all(&Framing::frame(&body)).await.is_err()
                        || writer.flush().await.is_err()
                    {
                        return;
                    }
                }
                Handled::Silent => {}
                Handled::Exit => return,
            }
        }
    }
}

/// What one handled message asks the loop to do.
enum Handled {
    /// Write this JSON-RPC reply.
    Reply(Value),
    /// A notification: nothing to write.
    Silent,
    /// The peer said `exit`: end the loop.
    Exit,
}

/// Why one answer could not be produced.
#[derive(Debug)]
enum AnswerRefusal {
    /// The request does not decode, or the database refused: the peer has
    /// something to correct before asking again.
    Invalid(String),
    /// The document moved between the peer's view and this engine's: the
    /// same request is worth sending again once the views converge.
    Moved(String),
    /// The answer panicked and its tree's database is gone. The slot's retry schedule
    /// sends the request again, against the database that request builds; an answer that
    /// panics every time ends as this refusal, with the panic's text.
    Lost(String),
}

impl From<String> for AnswerRefusal {
    fn from(detail: String) -> Self {
        Self::Invalid(detail)
    }
}

/// One request's conversion context: the root spellings and the document
/// text the session sent for the addressed URI, when it opened one.
struct Exchange<'request> {
    spelled_root: &'request Path,
    canonical_root: &'request Path,
    sent_text: Option<&'request str>,
}

impl Exchange<'_> {
    /// The text every position and range converts against: the document the
    /// session sent, or the database's own view when nothing is open.
    fn conversion_text<'own>(&'own self, database_text: &'own str) -> &'own str {
        self.sent_text.unwrap_or(database_text)
    }

    /// `path` as the session spells it: below its own root when the canonical root holds
    /// the file, unchanged otherwise.
    ///
    /// On Windows the canonical root is `\\?\C:\work`, and ty spells a file of the project's
    /// environment `C:\work\.venv\...`, so the prefix counts on neither side.
    fn spelled(&self, path: &Path) -> PathBuf {
        let path = rift_core::without_verbatim_prefix(path);
        path.strip_prefix(rift_core::without_verbatim_prefix(self.canonical_root))
            .map_or_else(
                |_| path.to_path_buf(),
                |relative| self.spelled_root.join(relative),
            )
    }
}

/// The open documents by URI, holding the text the session sent: answers
/// convert every range against the peer's own document, so a span decodes
/// on the server side even while its published index still trails the
/// change the exchange follows.
type DocumentStore = Arc<Mutex<HashMap<String, String>>>;

/// Answers one JSON-RPC message from the session.
fn handle_message(message: &Value, root: &Path, documents: &DocumentStore) -> Handled {
    let method = message.get("method").and_then(Value::as_str).unwrap_or("");
    let id = message.get("id").cloned();
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    match (method, id) {
        ("exit", _) => Handled::Exit,
        (_, None) => notification(method, params, root, documents),
        ("initialize", Some(id)) => Handled::Reply(match with_tree(root, |_, _| Ok(())) {
            Ok(()) => reply(&id, &initialize_result()),
            Err(error) => error_reply(&id, INTERNAL_ERROR, &format!("{error:?}")),
        }),
        ("shutdown", Some(id)) => Handled::Reply(reply(&id, &Value::Null)),

        ("textDocument/definition", Some(id)) => answered(
            &id,
            root,
            documents,
            &params,
            DOCUMENT_URI,
            edges::definitions,
        ),
        ("textDocument/typeDefinition", Some(id)) => answered(
            &id,
            root,
            documents,
            &params,
            DOCUMENT_URI,
            edges::type_definitions,
        ),
        ("textDocument/implementation", Some(id)) => answered(
            &id,
            root,
            documents,
            &params,
            DOCUMENT_URI,
            edges::implementations,
        ),
        ("textDocument/prepareTypeHierarchy", Some(id)) => answered(
            &id,
            root,
            documents,
            &params,
            DOCUMENT_URI,
            edges::prepare_types,
        ),
        ("typeHierarchy/supertypes", Some(id)) => {
            answered(&id, root, documents, &params, ITEM_URI, edges::supertypes)
        }
        ("typeHierarchy/subtypes", Some(id)) => {
            answered(&id, root, documents, &params, ITEM_URI, edges::subtypes)
        }
        ("textDocument/references", Some(id)) => {
            answered(&id, root, documents, &params, DOCUMENT_URI, references)
        }
        ("textDocument/prepareCallHierarchy", Some(id)) => answered(
            &id,
            root,
            documents,
            &params,
            DOCUMENT_URI,
            prepared_call_hierarchy,
        ),
        ("callHierarchy/incomingCalls", Some(id)) => {
            answered(&id, root, documents, &params, ITEM_URI, incoming_calls)
        }
        ("callHierarchy/outgoingCalls", Some(id)) => {
            answered(&id, root, documents, &params, ITEM_URI, outgoing_calls)
        }
        ("textDocument/diagnostic", Some(id)) => answered(
            &id,
            root,
            documents,
            &params,
            DOCUMENT_URI,
            pulled_diagnostics,
        ),
        (_, Some(id)) => Handled::Reply(error_reply(
            &id,
            METHOD_NOT_FOUND,
            &format!("the embedded ty engine does not serve {method}"),
        )),
    }
}

fn notification(method: &str, params: Value, root: &Path, documents: &DocumentStore) -> Handled {
    if method == "$/rift/changed" {
        if let Ok(paths) = serde_json::from_value::<Vec<String>>(params) {
            changed_inputs(root, &paths);
        }
        return Handled::Silent;
    }
    if method == "textDocument/didOpen" {
        opened_document(root, &params);
        if let (Some(uri), Some(sent)) = (
            params.pointer("/textDocument/uri").and_then(Value::as_str),
            params.pointer("/textDocument/text").and_then(Value::as_str),
        ) {
            lock_recovered(documents).insert(uri.to_owned(), sent.to_owned());
        }
    }
    if method == "textDocument/didClose"
        && let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str)
    {
        lock_recovered(documents).remove(uri);
    }
    Handled::Silent
}

/// Where a document request names its document.
const DOCUMENT_URI: &str = "/textDocument/uri";
/// Where a call hierarchy request names the file of the item it re-sends.
const ITEM_URI: &str = "/item/uri";

/// Runs one answer against the tree's database and wraps it as a reply.
///
/// `uri_pointer` names the document whose sent text the answer converts
/// positions against.
fn answered(
    id: &Value,
    root: &Path,
    documents: &DocumentStore,
    params: &Value,
    uri_pointer: &str,
    answer: fn(&mut ProjectDatabase, &Exchange<'_>, &Value) -> Result<Value, AnswerRefusal>,
) -> Handled {
    let sent = params
        .pointer(uri_pointer)
        .and_then(Value::as_str)
        .and_then(|uri| lock_recovered(documents).get(uri).cloned());
    let outcome = with_database(root, |db, canonical| {
        let exchange = Exchange {
            spelled_root: root,
            canonical_root: canonical,
            sent_text: sent.as_deref(),
        };
        answer(db, &exchange, params)
    });
    Handled::Reply(match outcome {
        Ok(result) => reply(id, &result),
        Err(refusal) => {
            let (code, detail) = match refusal {
                AnswerRefusal::Invalid(detail) => (INTERNAL_ERROR, detail),
                AnswerRefusal::Moved(detail) => (CONTENT_MODIFIED, detail),
                AnswerRefusal::Lost(panic) => (
                    INTERNAL_ERROR,
                    format!("the embedded ty engine panicked while it answered: {panic}"),
                ),
            };
            error_reply(id, code, &detail)
        }
    })
}

fn reply(id: &Value, result: &Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error_reply(id: &Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// The capabilities this engine advertises: UTF-8 positions, references, definitions,
/// inferred types, implementations, type hierarchy, call hierarchy, and the diagnostic pull. No file-operation capability is
/// declared, so moves warn instead of asking.
fn initialize_result() -> Value {
    json!({
        "capabilities": {
            "positionEncoding": "utf-8",
            "referencesProvider": true,
            "typeDefinitionProvider": true,
            "definitionProvider": true,
            "implementationProvider": true,
            "typeHierarchyProvider": true,
            "callHierarchyProvider": true,
            "diagnosticProvider": {
                "interFileDependencies": true,
                "workspaceDiagnostics": false,
            },
        },
        "serverInfo": { "name": "ty (embedded)" },
    })
}

/// One tree's database and the project environment it was built under.
struct TreeDatabase {
    database: ProjectDatabase,
    seen: Arc<SeenFiles>,
    environment: TreeEnvironment,
    runtime: Option<(rift_protocol::read::RuntimeIdentity, SystemPathBuf)>,
}

fn captured_python_runtime(
    metadata: &ProjectMetadata,
    root: &SystemPath,
    system: &HermeticSystem,
) -> Option<(rift_protocol::read::RuntimeIdentity, SystemPathBuf)> {
    let merged = metadata.to_merged_options();
    let configured = merged.options().environment.as_ref()?.python.as_ref()?;
    let path = configured.absolute(root, system);
    let mut inputs = FilesystemInputs::new(ResolutionPolicy::default());
    let before = rift_dependency::python_environment_runtime(path.as_std_path(), &mut inputs)?;
    let environment = ty_site_packages::PythonEnvironment::new(
        &path,
        ty_site_packages::SysPrefixPathOrigin::PythonCliFlag,
        system,
    )
    .ok()?;
    environment.real_stdlib_path(system).ok()?;
    let after = rift_dependency::python_environment_runtime(path.as_std_path(), &mut inputs)?;
    (before == after).then_some((before, path))
}

/// Holds the selected embedded stub and the observed exact runtime together.
pub(crate) fn python_standard_library(
    root: &Path,
    path: &rift_core::ProjectPath,
) -> Option<(rift_protocol::read::RuntimeIdentity, Arc<str>, PathBuf)> {
    with_tree(root, |tree, _| {
        let Some((runtime, environment)) = tree.runtime.as_ref() else {
            return Ok(None);
        };
        let mut inputs = FilesystemInputs::new(ResolutionPolicy::default());
        if rift_dependency::python_environment_runtime(environment.as_std_path(), &mut inputs)
            .as_ref()
            != Some(runtime)
        {
            return Ok(None);
        }
        let version = semver::Version::parse(&runtime.version).ok();
        let program = tree.database.project().program(&tree.database);
        let selected = program.python_version(&tree.database);
        if version.is_none_or(|version| {
            version.major != u64::from(selected.major) || version.minor != u64::from(selected.minor)
        }) {
            return Ok(None);
        }
        if program.custom_stdlib_search_path(&tree.database).is_some() {
            return Ok(None);
        }
        let file = ruff_db::files::vendored_path_to_file(
            &tree.database,
            format!("stdlib/{}", path.as_str()),
        )
        .ok();
        let Some(file) = file else {
            return Ok(None);
        };
        let source = source_text(&tree.database, file);
        let bound = rift_protocol::dependencies::DependenciesCollectionConfiguration::default()
            .project_size
            .bytes();
        if u64::try_from(source.as_str().len()).map_or(true, |length| length > bound) {
            return Ok(None);
        }
        Ok(Some((
            runtime.clone(),
            Arc::from(source.as_str()),
            environment.as_std_path().to_path_buf(),
        )))
    })
    .ok()
    .flatten()
}

/// One tree's database, absent until a request builds it and after a panic dropped it.
type TreeSlot = Arc<Mutex<Option<TreeDatabase>>>;

/// The process-wide database cache, keyed by canonical tree root: one
/// workspace server serves one tree, and a replaced session reuses the
/// database its predecessor built.
///
/// The map's lock covers the lookup alone. Each tree's answers hold that tree's
/// own lock, so one tree's answer neither delays another's nor takes it down.
fn databases() -> &'static Mutex<HashMap<PathBuf, TreeSlot>> {
    static DATABASES: OnceLock<Mutex<HashMap<PathBuf, TreeSlot>>> = OnceLock::new();
    DATABASES.get_or_init(Mutex::default)
}

/// The slot of the tree at `canonical_root`, empty on first use.
fn tree_slot(canonical_root: &Path) -> TreeSlot {
    let mut databases = lock_recovered(databases());
    Arc::clone(databases.entry(canonical_root.to_path_buf()).or_default())
}

/// Locks a mutex whose every critical section leaves a complete value, so a holder's panic
/// says nothing about the value: the poison is cleared and the value stands.
fn lock_recovered<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| {
        mutex.clear_poison();
        PoisonError::into_inner(poisoned)
    })
}

/// Runs `work` on the tree in `slot`, holding its lock.
///
/// A panic inside `work` drops the tree's database, whose half-written state no later
/// answer may read, and is answered as [`AnswerRefusal::Lost`]. The next request builds
/// the database from the files on disk. A lock an earlier panic left poisoned drops the
/// database the same way.
fn with_slot<T>(
    slot: &Mutex<Option<TreeDatabase>>,
    work: impl FnOnce(&mut Option<TreeDatabase>) -> Result<T, AnswerRefusal>,
) -> Result<T, AnswerRefusal> {
    let mut tree = slot.lock().unwrap_or_else(|poisoned| {
        slot.clear_poison();
        let mut tree = PoisonError::into_inner(poisoned);
        tree.take();
        tree
    });
    // The database is the only state the closure can leave half-written, and a panic
    // discards it before anything reads it again.
    catch_unwind(AssertUnwindSafe(|| work(&mut tree))).unwrap_or_else(|panic| {
        tree.take();
        let text = panic_text(panic.as_ref());
        rift_tracing::warn!(
            component = "engine",
            panic = text,
            "the embedded ty engine panicked while it answered; its database is dropped"
        );
        Err(AnswerRefusal::Lost(text.to_owned()))
    })
}

/// The message a panic carries, when it carries one.
fn panic_text(panic: &(dyn Any + Send)) -> &str {
    panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("a panic without a message")
}

/// Runs `answer` against the tree's database, building it on first use.
/// The tree's lock is held for the whole call, which serializes semantic work per
/// tree; every answer extracts owned data before returning.
///
/// Each call observes the tree's project environment once and rebuilds the
/// database when the observation differs from the one it was built under, so
/// a `.venv` created, removed, or recreated after the first request, and a
/// distribution installed into it, takes effect on the next one. A failed
/// rebuild keeps the previous database and refuses the call; the next call
/// tries again.
fn with_database<T>(
    tree_root: &Path,
    answer: impl FnOnce(&mut ProjectDatabase, &Path) -> Result<T, AnswerRefusal>,
) -> Result<T, AnswerRefusal> {
    with_tree(tree_root, |tree, root| answer(&mut tree.database, root))
}

fn with_tree<T>(
    tree_root: &Path,
    answer: impl FnOnce(&mut TreeDatabase, &Path) -> Result<T, AnswerRefusal>,
) -> Result<T, AnswerRefusal> {
    let root = tree_root.canonicalize().map_err(|error| {
        AnswerRefusal::Invalid(format!("tree root {}: {error}", tree_root.display()))
    })?;
    with_slot(&tree_slot(&root), |slot| {
        #[cfg(test)]
        tests::panic_as_planned(&root);
        let environment = TreeEnvironment::observe(&root);
        let tree = match slot.take_if(|tree| tree.environment == environment) {
            Some(tree) => slot.insert(tree),
            None => slot.insert(TreeDatabase::built(&root, environment)?),
        };
        answer(tree, &root)
    })
}

/// A filesystem path in the spelling ty uses for search paths and file identities.
fn engine_path(path: &Path) -> Result<SystemPathBuf, PathBuf> {
    let path = rift_core::without_verbatim_prefix(path).to_path_buf();
    let path = SystemPathBuf::from_path_buf(path)?;
    Ok(path.simplified().to_path_buf())
}

impl TreeDatabase {
    /// Builds a project database for the tree at `root` under `environment`.
    ///
    /// The database runs on a [`HermeticSystem`], so the process's variables,
    /// programs, and user configuration never reach it, and ty's project
    /// discovery reads the tree's own `pyproject.toml` or `ty.toml` and nothing
    /// above the root: the project is the served tree. Imports resolve through
    /// the Python environment the tree's ty configuration names, else through
    /// the tree's `.venv` when it holds a virtual environment, as
    /// [`TreeEnvironment::options`] states, else through none: the project's own
    /// modules and the vendored typeshed standard library. ty's look for an
    /// environment around its own executable finds none, since the Rift binary
    /// is named neither `ty` nor a Python interpreter.
    fn built(root: &Path, environment: TreeEnvironment) -> Result<Self, AnswerRefusal> {
        let system_root = engine_path(root).map_err(|path| {
            AnswerRefusal::Invalid(format!("tree root is not UTF-8: {}", path.display()))
        })?;
        let system = HermeticSystem::new(&system_root);
        let seen = system.seen();
        let mut metadata = ProjectMetadata::discover(&system_root, &system)
            .map_err(|error| AnswerRefusal::Invalid(format!("ty project discovery: {error}")))?
            .with_use_uv(ty_project::UseUv::Off);
        if let Some(options) = environment.options(&system_root) {
            metadata.set_fallback_options(options);
        }
        let runtime = captured_python_runtime(&metadata, &system_root, &system);
        let database = ProjectDatabase::fallible(metadata, system)
            .map_err(|error| AnswerRefusal::Invalid(format!("ty database: {error}")))?;
        Ok(Self {
            database,
            seen,
            environment,
            runtime,
        })
    }
}

/// The tree's project environment as one request observed it.
///
/// The dependency resolver reads the tree's installed packages from its project
/// environment, `.venv`, and the interpreter version from that environment's
/// `pyvenv.cfg`, so an engine resolving imports through another environment names callees
/// in files no package the resolver found holds. A `.venv` without `pyvenv.cfg` holds no
/// virtual environment and names none. A marked environment is observed the way the
/// resolver observes it, through [`SitePackages::observe`], so a distribution `uv sync`
/// installs, removes, or upgrades changes the observation as it changes the resolver's.
#[derive(Clone, Debug, Eq, PartialEq)]
enum TreeEnvironment {
    /// No `pyvenv.cfg` stands in the tree's `.venv`.
    Absent,
    /// `.venv/pyvenv.cfg` stands.
    Marked {
        /// When the marker was last modified, as the filesystem reports it; `None` on a
        /// filesystem that reports none.
        marker_modified: Option<SystemTime>,
        /// The environment's `site-packages` and its listing; `None` when neither layout
        /// stands.
        site_packages: Option<SitePackages>,
    },
}

impl TreeEnvironment {
    /// Observes the tree's `.venv`: one metadata read of its marker and, when it is
    /// marked, the resolver's `site-packages` listing.
    fn observe(root: &Path) -> Self {
        let marker = root
            .join(PROJECT_ENVIRONMENT_DIRECTORY)
            .join(PROJECT_ENVIRONMENT_MARKER);
        match std::fs::metadata(marker) {
            Ok(metadata) if metadata.is_file() => Self::Marked {
                marker_modified: metadata.modified().ok(),
                site_packages: SitePackages::observe(
                    root,
                    &mut FilesystemInputs::new(ResolutionPolicy::default()),
                ),
            },
            Ok(_) | Err(_) => Self::Absent,
        }
    }

    /// Options naming the tree's `.venv` as ty's Python environment when it is marked;
    /// `None` otherwise. The options sit below the project's own ty configuration, which
    /// still names another environment when it sets one.
    fn options(&self, root: &SystemPath) -> Option<Options> {
        (*self != Self::Absent).then(|| Options {
            environment: Some(EnvironmentOptions {
                python: Some(RelativePathBuf::cli(
                    root.join(PROJECT_ENVIRONMENT_DIRECTORY),
                )),
                ..EnvironmentOptions::default()
            }),
            ..Options::default()
        })
    }
}

/// Apply just the changed files, including installed modules and
/// formerly missing imports.
fn changed_inputs(root: &Path, paths: &[String]) {
    let _updated = with_tree(root, |tree, _| {
        let events = paths
            .iter()
            .map(|name| {
                let path = SystemPathBuf::from(name.as_str());
                if !path.as_std_path().exists() {
                    ChangeEvent::Deleted {
                        path,
                        kind: DeletedKind::Any,
                    }
                } else if path.as_std_path().is_dir() {
                    ChangeEvent::Created {
                        path,
                        kind: CreatedKind::Directory,
                    }
                } else if tree
                    .database
                    .files()
                    .try_system(&tree.database, &path)
                    .is_some()
                {
                    ChangeEvent::Changed {
                        path,
                        kind: ChangedKind::FileContent,
                    }
                } else {
                    ChangeEvent::Created {
                        path,
                        kind: CreatedKind::File,
                    }
                }
            })
            .collect::<Vec<_>>();
        tree.database.apply_changes(&events);
        Ok(())
    });
}

/// Feeds the database one opened document's on-disk state, so an answer
/// reads the bytes the server just witnessed.
fn opened_document(root: &Path, params: &Value) {
    let Some(DocumentAddress::System(path)) = params
        .pointer("/textDocument/uri")
        .and_then(Value::as_str)
        .and_then(DocumentAddress::parse)
    else {
        return;
    };
    let Ok(root) = root.canonicalize() else {
        return;
    };
    let path = path.canonicalize().unwrap_or(path);
    let Ok(system_path) = engine_path(&path) else {
        return;
    };
    let slot = lock_recovered(databases()).get(&root).map(Arc::clone);
    let Some(slot) = slot else {
        return;
    };
    // A panic here drops the tree's database, and the next request reads the disk anew.
    let _fed = with_slot(&slot, |slot| {
        if let Some(TreeDatabase { database, .. }) = slot {
            feed_document(database, system_path, path.exists());
        }
        Ok(())
    });
}

/// Applies one document's on-disk state to the database.
fn feed_document(database: &mut ProjectDatabase, path: SystemPathBuf, exists: bool) {
    let event = if !exists {
        ChangeEvent::Deleted {
            path,
            kind: DeletedKind::Any,
        }
    } else if database.files().try_system(database, &path).is_some() {
        ChangeEvent::Changed {
            path,
            kind: ChangedKind::FileContent,
        }
    } else {
        ChangeEvent::Created {
            path,
            kind: CreatedKind::File,
        }
    };
    database.apply_changes(&[event]);
}

/// The ty file behind one `file://` or `vendored://` URI, refused as text when
/// it cannot resolve.
fn file_at(database: &ProjectDatabase, uri: &Value) -> Result<File, AnswerRefusal> {
    let address = uri
        .as_str()
        .and_then(DocumentAddress::parse)
        .ok_or_else(|| AnswerRefusal::Invalid(format!("unreadable document uri: {uri}")))?;
    let path = match address {
        DocumentAddress::System(path) => path,
        DocumentAddress::Vendored(stub) => {
            return vendored_path_to_file(database, &stub)
                .map_err(|error| AnswerRefusal::Invalid(format!("stub {stub}: {error}")));
        }
    };
    let path = path
        .canonicalize()
        .map_err(|error| AnswerRefusal::Moved(format!("document {}: {error}", path.display())))?;
    let system_path = engine_path(&path).map_err(|path| {
        AnswerRefusal::Invalid(format!("document path is not UTF-8: {}", path.display()))
    })?;
    system_path_to_file(database, &system_path)
        .map_err(|error| AnswerRefusal::Moved(format!("document {system_path}: {error:?}")))
}

/// The file one URI names: a document on the filesystem or a bundled stub.
#[derive(Debug, PartialEq, Eq)]
enum DocumentAddress {
    /// The filesystem path a `file://` URI spells.
    ///
    /// The session spells a Windows document `file:///C:/dir/file.py`, whose path
    /// is `C:\dir\file.py`: the drive is the URI path's first segment.
    System(PathBuf),
    /// The typeshed stub a `vendored://` URI names, read back from the spelling
    /// [`vendored_uri`] writes, its segments joined with the host's separator as ty
    /// joins them.
    Vendored(VendoredPathBuf),
}

impl DocumentAddress {
    /// The file `uri` names; `None` for another scheme or an unreadable URI.
    fn parse(uri: &str) -> Option<Self> {
        if let Some(stub) = uri.strip_prefix(VENDORED_URI_PREFIX) {
            let mut path = VendoredPathBuf::new();
            for segment in stub.split('/') {
                if !is_plain_name(segment) {
                    return None;
                }
                path.push(segment);
            }
            return Some(Self::Vendored(path));
        }
        let uri = url::Url::parse(uri).ok()?;
        if uri.scheme() != "file" {
            return None;
        }
        uri.to_file_path().ok().map(Self::System)
    }
}

/// Whether one vendored URI segment is a plain name: exactly one normal path
/// component on this host, holding neither a separator nor a drive marker of any
/// host. `.` and `..` would alias a stub ty interns under its own path, and a
/// Windows prefix or root is a component ty's vendored paths refuse.
fn is_plain_name(segment: &str) -> bool {
    let mut components = Path::new(segment).components();
    matches!(
        (components.next(), components.next()),
        (Some(std::path::Component::Normal(name)), None) if name == segment
    ) && !segment.contains(['\\', ':'])
}

/// The `file://` URI one absolute path spells, percent-escaping what RFC 3986
/// keeps out of a path segment; a Windows drive becomes the first segment.
fn path_to_uri(path: &Path) -> Result<String, AnswerRefusal> {
    url::Url::from_file_path(path)
        .map(String::from)
        .map_err(|()| {
            AnswerRefusal::Invalid(format!("path spells no file URI: {}", path.display()))
        })
}

/// The byte offset one LSP position addresses in `text`.
fn offset_at(text: &str, position: &Value) -> Result<TextSize, AnswerRefusal> {
    let position: lsp_types::Position = serde_json::from_value(position.clone())
        .map_err(|error| AnswerRefusal::Invalid(format!("unreadable position: {error}")))?;
    let index = rift_lsp::LineIndex::new(text);
    let offset = index
        .byte_offset(PositionEncoding::Utf8, position)
        .map_err(|error| AnswerRefusal::Moved(format!("position outside the document: {error}")))?;
    TextSize::try_from(offset)
        .map_err(|error| AnswerRefusal::Invalid(format!("offset width: {error}")))
}

/// The LSP range one byte range spells in `text`, in UTF-8 positions.
fn range_at(text: &str, range: TextRange) -> Result<Value, AnswerRefusal> {
    let index = rift_lsp::LineIndex::new(text);
    let start = index
        .position(PositionEncoding::Utf8, usize::from(range.start()))
        .map_err(|error| {
            AnswerRefusal::Moved(format!("range start outside the document: {error}"))
        })?;
    let end = index
        .position(PositionEncoding::Utf8, usize::from(range.end()))
        .map_err(|error| {
            AnswerRefusal::Moved(format!("range end outside the document: {error}"))
        })?;
    Ok(json!({ "start": start, "end": end }))
}

/// Answers `textDocument/references`.
fn references(
    database: &mut ProjectDatabase,
    exchange: &Exchange<'_>,
    params: &Value,
) -> Result<Value, AnswerRefusal> {
    let file = file_at(
        database,
        params.pointer("/textDocument/uri").unwrap_or(&Value::Null),
    )?;
    open_file(database, file);
    let program_file = database.program_file(file);
    let text = source_text(database, file);
    let text = exchange.conversion_text(text.as_str());
    let offset = offset_at(text, params.pointer("/position").unwrap_or(&Value::Null))?;
    let include_declaration = params
        .pointer("/context/includeDeclaration")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let Some(targets) =
        ty_ide::find_references(database, program_file, offset, include_declaration)
    else {
        return Ok(json!([]));
    };
    let mut locations = Vec::new();
    for target in &targets {
        if let Some((uri, range)) =
            target_location(database, exchange, target.file(), target.range())?
        {
            locations.push(json!({ "uri": uri, "range": range }));
        }
    }
    sort_locations(&mut locations);
    Ok(Value::Array(locations))
}

fn sort_locations(locations: &mut [Value]) {
    fn key(value: &Value) -> (&str, [Option<u64>; 4], Option<&str>) {
        let range = &value["range"];
        (
            value["uri"].as_str().unwrap_or_default(),
            [
                range["start"]["line"].as_u64(),
                range["start"]["character"].as_u64(),
                range["end"]["line"].as_u64(),
                range["end"]["character"].as_u64(),
            ],
            value["name"].as_str(),
        )
    }
    locations.sort_by(|left, right| key(left).cmp(&key(right)));
}

/// Keeps semantic reads from resetting ty's open-file inputs for an already open file.
fn open_file(database: &mut ProjectDatabase, file: File) {
    if !database.is_open_file(file) {
        database.project().open_file(database, file);
    }
}

/// One reference target as a filesystem or vendored URI and UTF-8 range.
/// The canonical workspace prefix swaps back to the root spelling the session
/// addressed, so an answer echoes the caller's own paths, symlinked temp roots
/// included. Other files establish no address.
fn target_location(
    database: &ProjectDatabase,
    exchange: &Exchange<'_>,
    file: File,
    range: TextRange,
) -> Result<Option<(String, Value)>, AnswerRefusal> {
    let path = file.path(database);
    let uri = if let Some(vendored) = path.as_vendored_path() {
        vendored_uri(vendored)
    } else if let Some(system_path) = path.as_system_path() {
        path_to_uri(&exchange.spelled(system_path.as_std_path()))?
    } else {
        return Ok(None);
    };
    let text = source_text(database, file);
    let range = range_at(text.as_str(), range)?;
    Ok(Some((uri, range)))
}

/// Answers `textDocument/prepareCallHierarchy`: one item per callable
/// definition at the position, and `null` off a function, method, or class.
fn prepared_call_hierarchy(
    database: &mut ProjectDatabase,
    exchange: &Exchange<'_>,
    params: &Value,
) -> Result<Value, AnswerRefusal> {
    let file = file_at(
        database,
        params.pointer(DOCUMENT_URI).unwrap_or(&Value::Null),
    )?;
    open_file(database, file);
    let program_file = database.program_file(file);
    let text = source_text(database, file);
    let text = exchange.conversion_text(text.as_str());
    let offset = offset_at(text, params.pointer("/position").unwrap_or(&Value::Null))?;
    let items = ty_ide::prepare_call_hierarchy(database, program_file, offset).unwrap_or_default();
    let mut prepared = Vec::with_capacity(items.len());
    for item in &items {
        if let Some(item) = hierarchy_item(database, exchange, item)? {
            prepared.push(item);
        }
    }
    Ok(if prepared.is_empty() {
        Value::Null
    } else {
        Value::Array(prepared)
    })
}

/// Locates a prepared item by the start of its selection range.
///
/// The call hierarchy uses this position as the key to resolve the item again.
fn call_hierarchy_anchor(
    database: &mut ProjectDatabase,
    exchange: &Exchange<'_>,
    params: &Value,
) -> Result<(File, TextSize), AnswerRefusal> {
    let file = file_at(database, params.pointer(ITEM_URI).unwrap_or(&Value::Null))?;
    open_file(database, file);
    let text = source_text(database, file);
    let offset = offset_at(
        exchange.conversion_text(text.as_str()),
        params
            .pointer("/item/selectionRange/start")
            .unwrap_or(&Value::Null),
    )?;
    Ok((file, offset))
}

/// Answers `callHierarchy/incomingCalls` with ranges in each caller's file.
fn incoming_calls(
    database: &mut ProjectDatabase,
    exchange: &Exchange<'_>,
    params: &Value,
) -> Result<Value, AnswerRefusal> {
    let (file, offset) = call_hierarchy_anchor(database, exchange, params)?;
    let program_file = database.program_file(file);
    let mut calls = Vec::new();
    for call in ty_ide::incoming_calls(database, program_file, offset) {
        let Some(from) = hierarchy_item(database, exchange, &call.from)? else {
            continue;
        };
        let text = source_text(database, call.from.file);
        let from_ranges = call
            .from_ranges
            .iter()
            .map(|range| range_at(text.as_str(), *range))
            .collect::<Result<Vec<_>, _>>()?;
        calls.push(json!({ "from": from, "fromRanges": from_ranges }));
    }
    Ok(Value::Array(calls))
}

/// Answers `callHierarchy/outgoingCalls` with ranges in the prepared item's file.
fn outgoing_calls(
    database: &mut ProjectDatabase,
    exchange: &Exchange<'_>,
    params: &Value,
) -> Result<Value, AnswerRefusal> {
    let (file, offset) = call_hierarchy_anchor(database, exchange, params)?;
    let program_file = database.program_file(file);
    let text = source_text(database, file);
    let mut calls = Vec::new();
    for call in ty_ide::outgoing_calls(database, program_file, offset) {
        let Some(to) = hierarchy_item(database, exchange, &call.to)? else {
            continue;
        };
        let from_ranges = call
            .from_ranges
            .iter()
            .map(|range| range_at(text.as_str(), *range))
            .collect::<Result<Vec<_>, _>>()?;
        calls.push(json!({ "to": to, "fromRanges": from_ranges }));
    }
    Ok(Value::Array(calls))
}

/// One `ty_ide` call hierarchy item in its LSP spelling; `None` for a file
/// that is neither on the filesystem nor a vendored stub.
///
/// A vendored typeshed stub keeps its `vendored://stdlib/<path>` spelling as
/// the URI, so the server can name the standard library module it belongs to.
fn hierarchy_item(
    database: &ProjectDatabase,
    exchange: &Exchange<'_>,
    item: &ty_ide::CallHierarchyItem,
) -> Result<Option<Value>, AnswerRefusal> {
    let Some((uri, range)) = target_location(database, exchange, item.file, item.full_range)?
    else {
        return Ok(None);
    };
    let text = source_text(database, item.file);
    Ok(Some(json!({
        "name": item.name.as_str(),
        "kind": symbol_kind(item.kind),
        "detail": item.detail,
        "uri": uri,
        "range": range,
        "selectionRange": range_at(text.as_str(), item.selection_range)?,
    })))
}

/// A vendored stub's URI, its path segments joined with `/`; [`DocumentAddress::parse`]
/// reads it back.
///
/// ty joins a vendored path with the host's separator, so on Windows the stub reads
/// `stdlib\builtins.pyi`, and a URI spelled from it the way `VendoredPath` displays it
/// is refused by every URI parser the answer meets.
fn vendored_uri(path: &ruff_db::vendored::VendoredPath) -> String {
    let segments: Vec<&str> = path
        .components()
        .map(|component| component.as_str())
        .collect();
    format!("{VENDORED_URI_PREFIX}{}", segments.join("/"))
}

/// The LSP symbol kind for a `ty_ide` one, as `ty_server` maps it.
fn symbol_kind(kind: ty_ide::SymbolKind) -> lsp_types::SymbolKind {
    match kind {
        ty_ide::SymbolKind::Module | ty_ide::SymbolKind::Import => lsp_types::SymbolKind::MODULE,
        ty_ide::SymbolKind::Class => lsp_types::SymbolKind::CLASS,
        ty_ide::SymbolKind::Method => lsp_types::SymbolKind::METHOD,
        ty_ide::SymbolKind::Function => lsp_types::SymbolKind::FUNCTION,
        ty_ide::SymbolKind::Variable | ty_ide::SymbolKind::Parameter => {
            lsp_types::SymbolKind::VARIABLE
        }
        ty_ide::SymbolKind::Constant => lsp_types::SymbolKind::CONSTANT,
        ty_ide::SymbolKind::Property => lsp_types::SymbolKind::PROPERTY,
        ty_ide::SymbolKind::Field => lsp_types::SymbolKind::FIELD,
        ty_ide::SymbolKind::Constructor => lsp_types::SymbolKind::CONSTRUCTOR,
        ty_ide::SymbolKind::TypeParameter => lsp_types::SymbolKind::TYPE_PARAMETER,
    }
}

/// Answers the `textDocument/diagnostic` pull with one full report.
fn pulled_diagnostics(
    database: &mut ProjectDatabase,
    exchange: &Exchange<'_>,
    params: &Value,
) -> Result<Value, AnswerRefusal> {
    let file = file_at(
        database,
        params.pointer("/textDocument/uri").unwrap_or(&Value::Null),
    )?;
    open_file(database, file);
    let text = source_text(database, file);
    let text = exchange.conversion_text(text.as_str());
    let mut items = Vec::new();
    for diagnostic in database.check_file(file) {
        let severity = match diagnostic.severity() {
            ruff_db::diagnostic::Severity::Hint => 4,
            ruff_db::diagnostic::Severity::Info => 3,
            ruff_db::diagnostic::Severity::Warning => 2,
            ruff_db::diagnostic::Severity::Error | ruff_db::diagnostic::Severity::Fatal => 1,
        };
        let range = diagnostic
            .primary_span()
            .and_then(|span| span.range())
            .map(|range| range_at(text, range))
            .transpose()?
            .unwrap_or_else(|| {
                json!({
                    "start": { "line": 0, "character": 0 },
                    "end": { "line": 0, "character": 0 },
                })
            });
        items.push(json!({
            "range": range,
            "severity": severity,
            "code": diagnostic.id().to_string(),
            "message": diagnostic.concise_message().to_string(),
        }));
    }
    Ok(json!({ "kind": "full", "items": items }))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ruff_db::system::System as _;

    use super::*;

    fn empty_documents() -> DocumentStore {
        Arc::new(Mutex::new(HashMap::new()))
    }

    /// The URI an absolute path spells in this module's tests.
    fn uri_of(path: &Path) -> String {
        path_to_uri(path).expect("an absolute path spells a file URI")
    }

    /// Every `ty_ide` symbol kind takes the LSP kind `ty_server` gives it.
    #[test]
    fn test_each_symbol_kind_takes_the_lsp_kind_ty_server_gives_it() {
        use ty_ide::SymbolKind as Ty;
        let rows = [
            (Ty::Module, lsp_types::SymbolKind::MODULE),
            (Ty::Import, lsp_types::SymbolKind::MODULE),
            (Ty::Class, lsp_types::SymbolKind::CLASS),
            (Ty::Method, lsp_types::SymbolKind::METHOD),
            (Ty::Function, lsp_types::SymbolKind::FUNCTION),
            (Ty::Variable, lsp_types::SymbolKind::VARIABLE),
            (Ty::Parameter, lsp_types::SymbolKind::VARIABLE),
            (Ty::Constant, lsp_types::SymbolKind::CONSTANT),
            (Ty::Property, lsp_types::SymbolKind::PROPERTY),
            (Ty::Field, lsp_types::SymbolKind::FIELD),
            (Ty::Constructor, lsp_types::SymbolKind::CONSTRUCTOR),
            (Ty::TypeParameter, lsp_types::SymbolKind::TYPE_PARAMETER),
        ];
        for (kind, expected) in rows {
            assert_eq!(symbol_kind(kind), expected, "{kind:?}");
        }
    }

    /// ty joins a vendored stub's path with the host's separator, as `join` does here, and
    /// the URI joins its segments with `/` on every host and reads back to the same stub.
    #[test]
    fn test_a_vendored_stub_uri_joins_its_segments_with_a_slash() {
        let stub = ruff_db::vendored::VendoredPath::new("stdlib").join("builtins.pyi");
        let uri = vendored_uri(stub.as_path());
        assert_eq!(uri, "vendored://stdlib/builtins.pyi");
        assert_eq!(
            DocumentAddress::parse(&uri),
            Some(DocumentAddress::Vendored(stub))
        );
    }

    /// A vendored URI whose segments are not plain names names no stub: `..` and `.`
    /// would alias a stub ty resolves under another path, and a drive or a backslash
    /// is a prefix or a separator on Windows. Each item request on one refuses as
    /// unreadable and keeps the tree's database.
    #[test]
    fn test_a_vendored_uri_refuses_segments_that_are_not_plain_names() {
        let directory = tempfile::tempdir().expect("fixture directory");
        for uri in [
            "vendored://stdlib/../stdlib/builtins.pyi",
            "vendored://stdlib/./builtins.pyi",
            "vendored://stdlib//builtins.pyi",
            "vendored://C:/builtins.pyi",
            "vendored://stdlib/C:builtins.pyi",
            "vendored://stdlib\\builtins.pyi",
        ] {
            assert_eq!(DocumentAddress::parse(uri), None, "{uri}");
            let item = serde_json::json!({
                "name": "len",
                "kind": lsp_types::SymbolKind::FUNCTION,
                "uri": uri,
                "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 0 } },
                "selectionRange": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 0 } },
            });
            let reply = item_request("callHierarchy/outgoingCalls", &item, directory.path());
            assert_eq!(reply["error"]["code"], INTERNAL_ERROR, "{uri}: {reply:#}");
            assert_eq!(
                reply["error"]["message"],
                format!("unreadable document uri: {}", serde_json::json!(uri)),
                "{uri}: {reply:#}"
            );
        }
    }

    #[test]
    fn test_a_tree_with_a_virtual_environment_names_it_as_the_python_environment() {
        let directory = tempfile::tempdir().expect("fixture directory");
        let root = SystemPathBuf::from_path_buf(directory.path().to_path_buf())
            .expect("a UTF-8 temporary root");
        let observed = || TreeEnvironment::observe(directory.path());
        assert_eq!(observed(), TreeEnvironment::Absent);
        assert!(
            observed().options(&root).is_none(),
            "a tree without `.venv` names no environment"
        );

        std::fs::create_dir(directory.path().join(".venv")).expect("environment directory");
        assert_eq!(
            observed(),
            TreeEnvironment::Absent,
            "a `.venv` without `pyvenv.cfg` is no virtual environment"
        );

        std::fs::write(
            directory.path().join(".venv/pyvenv.cfg"),
            "home = /usr/bin\n",
        )
        .expect("environment marker");
        let marked = observed();
        assert!(
            matches!(marked, TreeEnvironment::Marked { .. }),
            "{marked:?}"
        );
        let options = marked
            .options(&root)
            .expect("a marked `.venv` names the environment");
        let python = options
            .environment
            .and_then(|environment| environment.python)
            .expect("the options name a Python environment");
        assert_eq!(python.path(), root.join(".venv").as_path());
    }

    /// A module importing `inside`, which a tree's own `.venv` installs, and `outside`,
    /// which only the environment `VIRTUAL_ENV` names installs.
    const IMPORTS: &str = "import inside\nimport outside\n";

    /// The `site-packages` directory below a virtual environment, in ty's layout for
    /// this host.
    const SITE_PACKAGES: &str = if cfg!(windows) {
        "Lib/site-packages"
    } else {
        "lib/python3.12/site-packages"
    };

    /// Installs `package` 1.0.0 into the environment at `environment` as `uv sync` lays
    /// one out: its module folder and its `.dist-info` with a `RECORD`.
    fn installed_package(environment: &Path, package: &str) {
        let site_packages = environment.join(SITE_PACKAGES);
        let module = site_packages.join(package);
        std::fs::create_dir_all(&module).expect("site-packages directory");
        std::fs::write(
            module.join("__init__.py"),
            "def greet() -> str:\n    return \"\"\n",
        )
        .expect("package module");
        let dist_info = site_packages.join(format!("{package}-1.0.0.dist-info"));
        std::fs::create_dir_all(&dist_info).expect("metadata directory");
        std::fs::write(
            dist_info.join("RECORD"),
            format!("{package}/__init__.py,,\n{package}-1.0.0.dist-info/RECORD,,\n"),
        )
        .expect("package record");
    }

    /// Writes a virtual environment at `environment` holding the one package `package`.
    fn installed_environment(environment: &Path, package: &str) {
        installed_package(environment, package);
        std::fs::write(
            environment.join(PROJECT_ENVIRONMENT_MARKER),
            format!("home = {}\nversion_info = 3.12.4\n", environment.display()),
        )
        .expect("environment marker");
    }

    /// A tree holding `app.py` with [`IMPORTS`], at its canonical path.
    fn importing_tree() -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().expect("fixture directory");
        std::fs::write(directory.path().join("app.py"), IMPORTS).expect("fixture module");
        let root = directory.path().canonicalize().expect("canonical root");
        (directory, root)
    }

    /// The `unresolved-import` messages among `diagnostics`.
    fn unresolved_imports<'item>(
        diagnostics: impl IntoIterator<Item = (&'item str, &'item str)>,
    ) -> Vec<&'item str> {
        diagnostics
            .into_iter()
            .filter(|(code, _)| *code == "unresolved-import")
            .map(|(_, message)| message)
            .collect()
    }

    /// Whether one of `messages` names the module `module`.
    fn names_module(messages: &[impl AsRef<str>], module: &str) -> bool {
        let quoted = format!("`{module}`");
        messages
            .iter()
            .any(|message| message.as_ref().contains(&quoted))
    }

    /// The `unresolved-import` messages for `app.py` from a database ty builds by
    /// default for the tree at `root`: its own discovery on the OS system.
    fn default_unresolved_imports(root: &Path) -> Vec<String> {
        let system_root =
            SystemPathBuf::from_path_buf(root.to_path_buf()).expect("a UTF-8 temporary root");
        let system = ruff_db::system::OsSystem::new(&system_root);
        let metadata = ProjectMetadata::discover(&system_root, &system)
            .expect("ty's discovery")
            .with_use_uv(ty_project::UseUv::Off);
        let database = ProjectDatabase::fallible(metadata, system).expect("a default database");
        let app = system_path_to_file(&database, system_root.join("app.py")).expect("app.py");
        let findings: Vec<(String, String)> = database
            .check_file(app)
            .iter()
            .map(|diagnostic| {
                (
                    diagnostic.id().to_string(),
                    diagnostic.concise_message().to_string(),
                )
            })
            .collect();
        unresolved_imports(
            findings
                .iter()
                .map(|(code, message)| (code.as_str(), message.as_str())),
        )
        .into_iter()
        .map(str::to_owned)
        .collect()
    }

    /// The engine's `unresolved-import` messages for the tree's `app.py`, as the
    /// diagnostic pull answers them.
    fn engine_unresolved_imports(root: &Path) -> Vec<String> {
        let message = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "textDocument/diagnostic",
            "params": { "textDocument": { "uri": uri_of(&root.join("app.py")) } },
        });
        let Handled::Reply(reply) = handle_message(&message, root, &empty_documents()) else {
            panic!("the pull must reply");
        };
        let items = reply["result"]["items"].as_array().expect("items");
        let pairs: Vec<(&str, &str)> = items
            .iter()
            .map(|item| {
                (
                    item["code"].as_str().unwrap_or_default(),
                    item["message"].as_str().unwrap_or_default(),
                )
            })
            .collect();
        unresolved_imports(pairs)
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    /// Runs in a child process whose `VIRTUAL_ENV` names an environment installing
    /// `outside`. A database on the OS system, as ty builds one by default, resolves
    /// `outside` through it, so the variable names a live environment; the engine
    /// resolves no import through it, and a tree whose `.venv` installs `inside`
    /// resolves that one alone.
    #[test]
    #[ignore = "probe run by test_another_environment_named_by_virtual_env_stays_unread in a child process"]
    fn test_another_environment_named_by_virtual_env_stays_unread_probe() {
        let named = std::env::var("VIRTUAL_ENV").expect("the parent names an environment");
        let (_bare, bare_root) = importing_tree();
        let default_unresolved = default_unresolved_imports(&bare_root);
        assert!(
            !names_module(&default_unresolved, "outside"),
            "ty's own discovery reads `{named}`: {default_unresolved:?}"
        );
        let system_root =
            SystemPathBuf::from_path_buf(bare_root.clone()).expect("a UTF-8 temporary root");
        assert_eq!(
            HermeticSystem::new(&system_root).env_var("VIRTUAL_ENV"),
            Err(std::env::VarError::NotPresent)
        );

        let bare = engine_unresolved_imports(&bare_root);
        assert!(names_module(&bare, "inside"), "{bare:?}");
        assert!(
            names_module(&bare, "outside"),
            "no import resolves through `{named}`: {bare:?}"
        );

        let (_installed, installed_root) = importing_tree();
        installed_environment(
            &installed_root.join(PROJECT_ENVIRONMENT_DIRECTORY),
            "inside",
        );
        let installed = engine_unresolved_imports(&installed_root);
        assert!(
            !names_module(&installed, "inside"),
            "the tree's `.venv` resolves `inside`: {installed:?}"
        );
        assert!(names_module(&installed, "outside"), "{installed:?}");
    }

    /// A `.venv` created after the first request takes effect on the next one, and so
    /// does its removal.
    #[test]
    fn test_a_tree_environment_created_or_removed_after_a_request_takes_effect() {
        let (_tree, root) = importing_tree();
        let environment = root.join(PROJECT_ENVIRONMENT_DIRECTORY);
        let before = engine_unresolved_imports(&root);
        assert!(names_module(&before, "inside"), "{before:?}");

        installed_environment(&environment, "inside");
        let created = engine_unresolved_imports(&root);
        assert!(
            !names_module(&created, "inside"),
            "the new `.venv` resolves `inside`: {created:?}"
        );

        std::fs::remove_dir_all(&environment).expect("environment removal");
        let removed = engine_unresolved_imports(&root);
        assert!(
            names_module(&removed, "inside"),
            "the removed `.venv` resolves nothing: {removed:?}"
        );
    }

    #[test]
    fn test_a_script_uses_the_tree_environment() {
        let (_tree, root) = importing_tree();
        std::fs::write(
            root.join("app.py"),
            format!(
                "# /// script\n# requires-python = \">=3.12\"\n# dependencies = []\n# ///\n{IMPORTS}"
            ),
        )
        .expect("script metadata");
        let before = engine_unresolved_imports(&root);
        assert!(names_module(&before, "inside"), "{before:?}");
        assert!(names_module(&before, "outside"), "{before:?}");

        installed_environment(&root.join(PROJECT_ENVIRONMENT_DIRECTORY), "inside");
        let installed = engine_unresolved_imports(&root);
        assert!(
            !names_module(&installed, "inside"),
            "the tree's `.venv` resolves `inside`: {installed:?}"
        );
        assert!(names_module(&installed, "outside"), "{installed:?}");
    }

    /// A distribution installed into the tree's existing `.venv` after the first request
    /// resolves on the next one, though the environment's `pyvenv.cfg` stays untouched.
    #[test]
    fn test_a_package_installed_into_the_tree_environment_resolves_on_the_next_request() {
        let (_tree, root) = importing_tree();
        let environment = root.join(PROJECT_ENVIRONMENT_DIRECTORY);
        installed_environment(&environment, "inside");
        let marker_modified = || {
            std::fs::metadata(environment.join(PROJECT_ENVIRONMENT_MARKER))
                .and_then(|metadata| metadata.modified())
                .expect("marker time")
        };
        let marker = marker_modified();
        let before = engine_unresolved_imports(&root);
        assert!(!names_module(&before, "inside"), "{before:?}");
        assert!(names_module(&before, "outside"), "{before:?}");

        installed_package(&environment, "outside");
        assert_eq!(
            marker_modified(),
            marker,
            "installing leaves `pyvenv.cfg` alone"
        );
        let after = engine_unresolved_imports(&root);
        assert!(
            !names_module(&after, "outside"),
            "the installed `outside` resolves: {after:?}"
        );
    }

    /// ty reads an installed file again once it changed in place, in the environment or in a
    /// folder outside the tree that a `.pth` file of the environment names.
    #[test]
    fn test_an_installed_file_changed_in_place_is_read_again() {
        let (_tree, root) = importing_tree();
        let environment = root.join(PROJECT_ENVIRONMENT_DIRECTORY);
        installed_environment(&environment, "inside");
        let linked = tempfile::tempdir().expect("linked folder");
        let linked = linked.path().canonicalize().expect("canonical folder");
        std::fs::create_dir(linked.join("outside")).expect("linked package");
        std::fs::write(linked.join("outside/__init__.py"), "").expect("linked module");
        let site_packages = environment.join(SITE_PACKAGES);
        let link = rift_core::without_verbatim_prefix(&linked)
            .display()
            .to_string();
        std::fs::write(site_packages.join("linked.pth"), link).expect("path file");
        let imports = "from inside import added\nfrom outside import added\n";
        std::fs::write(root.join("app.py"), imports).expect("importing module");

        let inputs = Inputs::default();
        let files_revision = |path: &Path| {
            let root = engine_path(path).expect("path");
            let rows = with_tree(path, |tree, _| Ok(tree.seen.take_observed())).expect("inputs");
            let changed = inputs
                .update(&root, Some(vec![json!(rows)]))
                .expect("inputs");
            if !changed.is_empty() {
                changed_inputs(path, &changed);
            }
            let revision = inputs.revision(&root);
            let changed = inputs.update(&root, None).expect("changes");
            if !changed.is_empty() {
                changed_inputs(path, &changed);
            }
            revision
        };
        for (module, folder) in [("inside", &site_packages), ("outside", &linked)] {
            let before = engine_unresolved_imports(&root);
            assert!(names_module(&before, module), "{before:?}");
            let revision = files_revision(&root);
            assert_eq!(files_revision(&root), revision, "nothing changed");

            let file = folder.join(module).join("__init__.py");
            std::fs::write(&file, "added = 1\n").expect("changed module");
            let later = SystemTime::now() + std::time::Duration::from_secs(10);
            let changed = std::fs::File::options().append(true).open(&file);
            changed
                .and_then(|changed| changed.set_modified(later))
                .expect("a later time");
            assert_ne!(files_revision(&root), revision, "`{module}` changed");
            let after = engine_unresolved_imports(&root);
            assert!(!names_module(&after, module), "{after:?}");
        }
    }

    /// An ancestor's `ty.toml` never reaches the engine. ty's own discovery roots the
    /// project at the ancestor and resolves `outside` through its `extra-paths`; the
    /// engine's project stays the served tree, whose plain `pyproject.toml` names none.
    #[test]
    fn test_an_ancestor_ty_configuration_stays_unread() {
        let parent = tempfile::tempdir().expect("fixture directory");
        let parent_root = parent.path().canonicalize().expect("canonical parent");
        std::fs::write(
            parent_root.join("ty.toml"),
            "[environment]\nextra-paths = [\"extra\"]\n",
        )
        .expect("ancestor configuration");
        let outside = parent_root.join("extra/outside");
        std::fs::create_dir_all(&outside).expect("extra path");
        std::fs::write(outside.join("__init__.py"), "value = 1\n").expect("extra module");
        let root = parent_root.join("tree");
        std::fs::create_dir(&root).expect("tree directory");
        std::fs::write(
            root.join("pyproject.toml"),
            "[project]\nname = \"tree\"\nversion = \"0.0.1\"\n",
        )
        .expect("tree marker");
        std::fs::write(root.join("app.py"), IMPORTS).expect("fixture module");

        let default_unresolved = default_unresolved_imports(&root);
        assert!(
            !names_module(&default_unresolved, "outside"),
            "ty's own discovery reads the ancestor's `ty.toml`: {default_unresolved:?}"
        );
        let engine = engine_unresolved_imports(&root);
        assert!(
            names_module(&engine, "outside"),
            "the engine reads no configuration above the tree: {engine:?}"
        );
    }

    #[test]
    fn test_another_environment_named_by_virtual_env_stays_unread() {
        let environment = tempfile::tempdir().expect("environment directory");
        installed_environment(environment.path(), "outside");
        let output = std::process::Command::new(std::env::current_exe().expect("the test binary"))
            .args([
                "--exact",
                "embedded::tests::test_another_environment_named_by_virtual_env_stays_unread_probe",
                "--ignored",
            ])
            .env("VIRTUAL_ENV", environment.path())
            .output()
            .expect("the probe runs");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "probe must pass: {stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn test_uri_and_path_spell_each_other_with_escapes_kept() {
        let path = std::env::temp_dir()
            .join("py sources")
            .join("module one.py");
        let uri = uri_of(&path);
        assert!(uri.starts_with("file:///"), "{uri}");
        assert!(uri.ends_with("/py%20sources/module%20one.py"), "{uri}");
        assert_eq!(
            DocumentAddress::parse(&uri),
            Some(DocumentAddress::System(path))
        );
        assert_eq!(DocumentAddress::parse("http://example"), None);
        assert!(path_to_uri(Path::new("relative.py")).is_err());
    }

    /// The session addresses a document through `rift-lsp`'s [`rift_lsp::TreeRoot`],
    /// and the engine reads back the file that URI was spelled from. On Windows the
    /// root spells as `file:///C:/...`, which a strip of `file://` read as `/C:/...`.
    #[test]
    fn test_a_session_document_uri_names_the_file_it_was_spelled_from() {
        let directory = tempfile::tempdir().expect("fixture directory");
        let root = rift_lsp::TreeRoot::new(directory.path()).expect("an absolute root");
        let project_path =
            rift_core::ProjectPath::new("pkg/service.py").expect("a valid project path");
        let uri = root
            .document_uri(&project_path)
            .expect("the root spells a document URI");
        assert_eq!(
            DocumentAddress::parse(uri.as_str()),
            Some(DocumentAddress::System(
                directory.path().join("pkg").join("service.py")
            ))
        );
    }

    /// Drive paths pass through ty's path type on every host, including Unix test runs.
    #[test]
    fn engine_paths_use_one_drive_spelling_in_the_system_path_type() {
        for (path, expected) in [
            (r"\\?\C:\work\pkg\core.py", r"C:\work\pkg\core.py"),
            (r"C:\work\pkg\core.py", r"C:\work\pkg\core.py"),
            ("/work/pkg/core.py", "/work/pkg/core.py"),
        ] {
            let path = SystemPath::new(path);
            let selected = engine_path(path.as_std_path()).expect("UTF-8 path");
            assert_eq!(selected.as_path(), SystemPath::new(expected));
            let repeated = engine_path(selected.as_std_path()).expect("UTF-8 path");
            assert_eq!(repeated, selected);
        }
    }

    #[test]
    fn relative_imports_inside_installed_and_editable_packages_have_call_edges() {
        for editable in [false, true] {
            let directory = tempfile::tempdir().expect("fixture directory");
            let root = directory.path();
            let environment = root.join(PROJECT_ENVIRONMENT_DIRECTORY);
            installed_environment(&environment, "marker");
            let site_packages = environment.join(SITE_PACKAGES);
            let package = if editable {
                let source = root.join("member/src");
                std::fs::create_dir_all(&source).expect("editable source root");
                std::fs::write(
                    site_packages.join("member.pth"),
                    format!("{}\n", source.display()),
                )
                .expect("editable installation");
                source.join("greeting")
            } else {
                site_packages.join("greeting")
            };
            std::fs::create_dir_all(&package).expect("package folder");
            std::fs::write(package.join("core.py"), "def run():\n    return 1\n").expect("callee");
            std::fs::write(
                package.join("__init__.py"),
                "from .core import run\n\ndef greet():\n    return run()\n",
            )
            .expect("relative import");
            let prepare = json!({
                "jsonrpc": "2.0", "id": 5, "method": "textDocument/prepareCallHierarchy",
                "params": {
                    "textDocument": {"uri": uri_of(&package.join("__init__.py"))},
                    "position": {"line": 2, "character": 4}
                }
            });
            let Handled::Reply(prepared) = handle_message(&prepare, root, &empty_documents())
            else {
                panic!("the function prepares");
            };
            assert_eq!(prepared["result"][0]["name"], "greet", "{prepared}");
            let item = &prepared["result"][0];
            let outgoing = item_request("callHierarchy/outgoingCalls", item, root);
            let calls = outgoing["result"].as_array().expect("call edges");
            let reached = calls
                .iter()
                .find(|call| call["to"]["name"] == "run")
                .unwrap_or_else(|| panic!("the relative import resolves: {outgoing}"));
            assert_eq!(reached["to"]["uri"], uri_of(&package.join("core.py")));
        }
    }

    /// ty spells a file of the project's environment without the verbatim prefix the
    /// canonical root carries on Windows, and the answer still names it below the root the
    /// session uses. The separators below the root are the host's own, so the paths split
    /// the same way on every platform.
    #[test]
    fn test_a_file_below_the_canonical_root_takes_the_root_spelling_of_the_session() {
        let session = Path::new(r"C:\WORK~1");
        let exchange = Exchange {
            spelled_root: session,
            canonical_root: Path::new(r"\\?\C:\workspace"),
            sent_text: None,
        };
        let module = Path::new(".venv").join("greeting").join("core.py");
        for root in [r"\\?\C:\workspace", r"C:\workspace"] {
            assert_eq!(
                exchange.spelled(&Path::new(root).join(&module)),
                session.join(&module),
                "{root}"
            );
        }
        let outside = Path::new(r"C:\python").join("greeting.py");
        assert_eq!(exchange.spelled(&outside), outside);
    }

    #[test]
    fn test_initialize_advertises_utf8_references_and_the_pull() {
        let capabilities = initialize_result();
        assert_eq!(capabilities["capabilities"]["positionEncoding"], "utf-8");
        assert_eq!(capabilities["capabilities"]["referencesProvider"], true);
        assert_eq!(capabilities["capabilities"]["callHierarchyProvider"], true);
        assert!(capabilities["capabilities"]["diagnosticProvider"].is_object());
        assert!(
            capabilities["capabilities"].get("workspace").is_none(),
            "no file-operation capability is declared, so moves warn"
        );
    }

    #[test]
    fn test_an_unserved_method_answers_method_not_found() {
        let message = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "textDocument/hover",
            "params": {},
        });
        let Handled::Reply(reply) =
            handle_message(&message, Path::new("/tree"), &empty_documents())
        else {
            panic!("an unserved request must reply");
        };
        assert_eq!(reply["id"], 7);
        assert_eq!(reply["error"]["code"], METHOD_NOT_FOUND);
        assert!(
            reply["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("textDocument/hover")),
        );
    }

    #[test]
    fn test_notifications_stay_silent_and_exit_ends_the_loop() {
        let initialized = serde_json::json!({ "jsonrpc": "2.0", "method": "initialized" });
        assert!(matches!(
            handle_message(&initialized, Path::new("/tree"), &empty_documents()),
            Handled::Silent
        ));
        let exit = serde_json::json!({ "jsonrpc": "2.0", "method": "exit" });
        assert!(matches!(
            handle_message(&exit, Path::new("/tree"), &empty_documents()),
            Handled::Exit
        ));
    }

    #[test]
    fn test_shutdown_answers_null() {
        let shutdown = serde_json::json!({ "jsonrpc": "2.0", "id": 3, "method": "shutdown" });
        let Handled::Reply(reply) =
            handle_message(&shutdown, Path::new("/tree"), &empty_documents())
        else {
            panic!("shutdown must reply");
        };
        assert_eq!(reply["result"], Value::Null);
    }

    #[test]
    fn test_the_diagnostic_pull_reports_an_invalid_assignment() {
        let directory = tempfile::tempdir().expect("fixture directory");
        let path = directory.path().join("service.py");
        std::fs::write(&path, "count: int = \"eight\"\n").expect("fixture file");
        let message = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "textDocument/diagnostic",
            "params": { "textDocument": { "uri": uri_of(&path) } },
        });
        let Handled::Reply(reply) = handle_message(&message, directory.path(), &empty_documents())
        else {
            panic!("the pull must reply");
        };
        assert!(
            reply.get("error").is_none(),
            "the pull answers a report: {reply:#}"
        );
        let items = reply["result"]["items"]
            .as_array()
            .expect("a full report carries items");
        assert!(
            items
                .iter()
                .any(|item| item["code"] == serde_json::json!("invalid-assignment")),
            "ty reports the invalid assignment: {reply:#}"
        );
    }

    /// Two aliases that name each other through no container are invalid, and each is
    /// reported. The pinned `ty_python_semantic` reduces the nesting of an alias cycle
    /// that has not converged (a patch on the `volarized/ruff` fork); that reduction
    /// drops a bare cycle marker from a union, so it must leave these values alone.
    #[test]
    fn test_the_diagnostic_pull_reports_both_aliases_of_an_unguarded_cycle() {
        let directory = tempfile::tempdir().expect("fixture directory");
        let path = directory.path().join("aliases.py");
        std::fs::write(
            &path,
            "from typing import TypeAlias, Union\n\nFirst: TypeAlias = Union[int, \"Second\"]\nSecond: TypeAlias = Union[str, \"First\"]\n",
        )
        .expect("fixture file");
        let message = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "textDocument/diagnostic",
            "params": { "textDocument": { "uri": uri_of(&path) } },
        });
        let Handled::Reply(reply) = handle_message(&message, directory.path(), &empty_documents())
        else {
            panic!("the pull must reply");
        };
        let items = reply["result"]["items"]
            .as_array()
            .expect("a full report carries items");
        let cyclic: Vec<_> = items
            .iter()
            .filter(|item| item["code"] == serde_json::json!("cyclic-type-alias-definition"))
            .map(|item| item["range"]["start"]["line"].clone())
            .collect();
        assert_eq!(
            cyclic,
            [serde_json::json!(2), serde_json::json!(3)],
            "ty reports each alias of the cycle: {reply:#}"
        );
    }

    /// References answer across files with the caller's own spellings, and
    /// a position resolving no symbol answers the empty list.
    #[test]
    fn test_references_answer_across_files_and_empty_off_symbol() {
        let directory = tempfile::tempdir().expect("fixture directory");
        std::fs::write(
            directory.path().join("a.py"),
            "def helper():\n    return 1\n",
        )
        .expect("fixture a");
        std::fs::write(
            directory.path().join("b.py"),
            "from a import helper\n\nhelper()\n",
        )
        .expect("fixture b");
        let uri = uri_of(&directory.path().join("a.py"));
        let request = |position: Value| {
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "textDocument/references",
                "params": {
                    "textDocument": { "uri": uri },
                    "position": position,
                    "context": { "includeDeclaration": false },
                },
            })
        };
        let message = request(serde_json::json!({ "line": 0, "character": 4 }));
        let Handled::Reply(reply) = handle_message(&message, directory.path(), &empty_documents())
        else {
            panic!("references must reply");
        };
        let locations = reply["result"].as_array().expect("a location list");
        assert!(
            locations.iter().any(|location| location["uri"]
                .as_str()
                .is_some_and(|uri| uri.ends_with("b.py"))),
            "the import and call in b.py are among the references: {reply:#}"
        );
        assert!(
            locations.iter().all(|location| {
                location["uri"]
                    .as_str()
                    .is_some_and(|uri| uri.starts_with(&uri_of(directory.path())))
            }),
            "answers echo the caller's own root spelling: {reply:#}"
        );

        let off_symbol = request(serde_json::json!({ "line": 1, "character": 0 }));
        let Handled::Reply(reply) =
            handle_message(&off_symbol, directory.path(), &empty_documents())
        else {
            panic!("references must reply");
        };
        assert_eq!(
            reply["result"],
            serde_json::json!([]),
            "a position resolving no symbol answers the empty list"
        );
    }

    #[test]
    fn test_incoming_call_ranges_belong_to_the_callers_file() {
        let directory = tempfile::tempdir().expect("fixture directory");
        let root = directory.path();
        std::fs::write(
            root.join("pyproject.toml"),
            "[project]\nname = \"beacon\"\nversion = \"0.0.1\"\n",
        )
        .expect("project marker");
        let definition = root.join("callee.py");
        let caller = root.join("caller.py");
        std::fs::write(&definition, "def helper():\n    return 1\n").expect("callee");
        std::fs::write(
            &caller,
            "from callee import helper\n\ndef total():\n    count = helper()\n    return count + helper()\n",
        )
        .expect("caller");
        let documents = empty_documents();
        let prepare = serde_json::json!({
            "id": 1,
            "method": "textDocument/prepareCallHierarchy",
            "params": {
                "textDocument": { "uri": uri_of(&definition) },
                "position": { "line": 0, "character": 4 },
            },
        });
        let Handled::Reply(prepared) = handle_message(&prepare, root, &documents) else {
            panic!("prepare must reply");
        };
        let incoming = serde_json::json!({
            "id": 2,
            "method": "callHierarchy/incomingCalls",
            "params": { "item": prepared["result"][0] },
        });
        let Handled::Reply(answer) = handle_message(&incoming, root, &documents) else {
            panic!("incoming calls must reply");
        };
        let calls = answer["result"].as_array().expect("incoming calls");
        assert_eq!(calls.len(), 1, "{answer:#}");
        assert_eq!(calls[0]["from"]["uri"], serde_json::json!(uri_of(&caller)));
        assert_eq!(calls[0]["from"]["name"], "total");
        assert_eq!(
            calls[0]["fromRanges"],
            serde_json::json!([
                {
                    "start": { "line": 3, "character": 12 },
                    "end": { "line": 3, "character": 18 },
                },
                {
                    "start": { "line": 4, "character": 19 },
                    "end": { "line": 4, "character": 25 },
                },
            ]),
        );
    }

    /// Prepare anchors a function and answers `null` off one; outgoing calls
    /// name a callee in the tree by its file URI and a builtin by its
    /// vendored typeshed path, each with the call site in the seed's file.
    #[test]
    fn test_call_hierarchy_prepares_a_function_and_names_its_callees() {
        let directory = tempfile::tempdir().expect("fixture directory");
        std::fs::write(
            directory.path().join("a.py"),
            "def helper():\n    return 1\n",
        )
        .expect("fixture a");
        std::fs::write(
            directory.path().join("b.py"),
            "from a import helper\n\ndef total():\n    return helper() + len([])\n",
        )
        .expect("fixture b");
        let uri = uri_of(&directory.path().join("b.py"));
        let prepare = |position: Value| {
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "textDocument/prepareCallHierarchy",
                "params": { "textDocument": { "uri": uri }, "position": position },
            })
        };
        let Handled::Reply(prepared) = handle_message(
            &prepare(serde_json::json!({ "line": 2, "character": 4 })),
            directory.path(),
            &empty_documents(),
        ) else {
            panic!("prepare must reply");
        };
        let item = prepared["result"][0].clone();
        assert_eq!(item["name"], "total", "{prepared:#}");
        assert_eq!(
            item["kind"],
            serde_json::json!(lsp_types::SymbolKind::FUNCTION)
        );
        assert_eq!(item["uri"], serde_json::json!(uri));

        let outgoing = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "callHierarchy/outgoingCalls",
            "params": { "item": item },
        });
        let Handled::Reply(reply) = handle_message(&outgoing, directory.path(), &empty_documents())
        else {
            panic!("outgoing calls must reply");
        };
        let calls = reply["result"].as_array().expect("a call list");
        let helper = calls
            .iter()
            .find(|call| call["to"]["name"] == "helper")
            .unwrap_or_else(|| panic!("helper is a callee: {reply:#}"));
        assert_eq!(
            helper["to"]["uri"],
            serde_json::json!(uri_of(&directory.path().join("a.py")))
        );
        assert_eq!(
            helper["fromRanges"][0]["start"],
            serde_json::json!({ "line": 3, "character": 11 })
        );
        assert!(
            calls.iter().any(|call| call["to"]["name"] == "len"
                && call["to"]["uri"] == "vendored://stdlib/builtins.pyi"),
            "a builtin keeps its vendored stub path: {reply:#}"
        );

        let Handled::Reply(off_function) = handle_message(
            &prepare(serde_json::json!({ "line": 1, "character": 0 })),
            directory.path(),
            &empty_documents(),
        ) else {
            panic!("prepare must reply");
        };
        assert_eq!(off_function["result"], Value::Null);

        let absent = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "textDocument/prepareCallHierarchy",
            "params": {
                "textDocument": { "uri": uri_of(&directory.path().join("absent.py")) },
                "position": { "line": 0, "character": 0 },
            },
        });
        let got = handle_message(&absent, directory.path(), &empty_documents());
        assert!(matches!(&got, Handled::Reply(r) if r["error"]["code"] == CONTENT_MODIFIED));

        let mut moved = item.clone();
        moved["selectionRange"]["start"] = serde_json::json!({ "line": 99, "character": 0 });
        let past_the_file = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "callHierarchy/outgoingCalls",
            "params": { "item": moved },
        });
        let got = handle_message(&past_the_file, directory.path(), &empty_documents());
        assert!(matches!(&got, Handled::Reply(r) if r["error"]["code"] == CONTENT_MODIFIED));
    }

    /// One request on the item `prepared` answered, re-sent as the engine spelled it.
    fn item_request(method: &str, item: &Value, root: &Path) -> Value {
        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": method,
            "params": { "item": item },
        });
        let Handled::Reply(reply) = handle_message(&request, root, &empty_documents()) else {
            panic!("{method} must reply");
        };
        reply
    }

    /// A function a standard-library decorator wraps prepares as the stub's wrapper class,
    /// and the engine answers the hierarchy of that item in the bundled stub.
    #[test]
    fn test_a_type_hierarchy_item_in_a_bundled_stub_answers_its_neighbors() {
        let directory = tempfile::tempdir().expect("fixture directory");
        let file = directory.path().join("helpers.py");
        std::fs::write(
            &file,
            "from functools import cache\n\n\n@cache\ndef split(name: str) -> list[str]:\n    return []\n",
        )
        .expect("fixture");
        let prepare = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "textDocument/prepareTypeHierarchy",
            "params": {
                "textDocument": { "uri": uri_of(&file) },
                "position": { "line": 4, "character": 4 },
            },
        });
        let Handled::Reply(prepared) =
            handle_message(&prepare, directory.path(), &empty_documents())
        else {
            panic!("prepare must reply");
        };
        let item = &prepared["result"][0];
        assert_eq!(
            item["uri"], "vendored://stdlib/functools.pyi",
            "{prepared:#}"
        );
        for method in ["typeHierarchy/supertypes", "typeHierarchy/subtypes"] {
            let reply = item_request(method, item, directory.path());
            assert!(reply["result"].is_array(), "{method}: {reply:#}");
        }
    }

    /// A builtin callee answers in `builtins.pyi`, and the engine answers the calls of that
    /// item in the bundled stub.
    #[test]
    fn test_a_call_hierarchy_item_in_a_bundled_stub_answers_its_calls() {
        let directory = tempfile::tempdir().expect("fixture directory");
        let file = directory.path().join("total.py");
        std::fs::write(&file, "def total():\n    return len([])\n").expect("fixture");
        let prepare = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "textDocument/prepareCallHierarchy",
            "params": {
                "textDocument": { "uri": uri_of(&file) },
                "position": { "line": 0, "character": 4 },
            },
        });
        let Handled::Reply(prepared) =
            handle_message(&prepare, directory.path(), &empty_documents())
        else {
            panic!("prepare must reply");
        };
        let outgoing = item_request(
            "callHierarchy/outgoingCalls",
            &prepared["result"][0],
            directory.path(),
        );
        let len = outgoing["result"]
            .as_array()
            .and_then(|calls| calls.iter().find(|call| call["to"]["name"] == "len"))
            .map_or_else(
                || panic!("len is a callee: {outgoing:#}"),
                |call| &call["to"],
            );
        assert_eq!(len["uri"], "vendored://stdlib/builtins.pyi", "{outgoing:#}");
        for method in ["callHierarchy/outgoingCalls", "callHierarchy/incomingCalls"] {
            let reply = item_request(method, len, directory.path());
            assert!(reply["result"].is_array(), "{method}: {reply:#}");
        }
    }

    /// An answer that panics, as one does when a dependency it calls panics.
    fn panicking_answer(
        _database: &mut ProjectDatabase,
        _exchange: &Exchange<'_>,
        _params: &Value,
    ) -> Result<Value, AnswerRefusal> {
        panic!("a dependency of the answer panicked");
    }

    /// One answer for the tree's `app.py`, as the session's request receives it.
    fn answer_for(
        root: &Path,
        answer: fn(&mut ProjectDatabase, &Exchange<'_>, &Value) -> Result<Value, AnswerRefusal>,
    ) -> Value {
        let Handled::Reply(reply) = answered(
            &json!(1),
            root,
            &empty_documents(),
            &json!({ "textDocument": { "uri": uri_of(&root.join("app.py")) } }),
            DOCUMENT_URI,
            answer,
        ) else {
            panic!("a request replies");
        };
        reply
    }

    /// #563: a panic inside one tree's answer costs that answer, with a refusal naming the
    /// panic, and that tree's database, which the next request builds again. Another tree
    /// answers as before.
    #[test]
    fn test_a_panicking_answer_costs_that_answer_and_no_later_one() {
        let (_panicked, root) = importing_tree();
        let (_other, other_root) = importing_tree();
        let before = answer_for(&root, pulled_diagnostics);
        let other_before = answer_for(&other_root, pulled_diagnostics);

        let lost = answer_for(&root, panicking_answer);
        assert_eq!(lost["error"]["code"], INTERNAL_ERROR, "{lost}");

        assert_eq!(answer_for(&root, pulled_diagnostics), before);
        assert_eq!(answer_for(&other_root, pulled_diagnostics), other_before);
        let lost_again = answer_for(&root, panicking_answer);
        assert_eq!(lost_again["error"]["code"], INTERNAL_ERROR, "{lost_again}");
        assert_eq!(answer_for(&root, pulled_diagnostics), before);
    }

    /// A panic drops the database the panicking answer may have left half-written: the next
    /// request builds another one from the files on disk.
    #[test]
    fn test_a_panicking_answer_drops_the_tree_database() {
        let (_directory, root) = importing_tree();
        let open = |root: &Path| {
            with_tree(root, |tree, _| {
                let app = engine_path(&root.join("app.py")).expect("UTF-8 path");
                Ok(tree
                    .database
                    .files()
                    .try_system(&tree.database, &app)
                    .is_some())
            })
            .expect("the tree answers")
        };
        answer_for(&root, pulled_diagnostics);
        assert!(open(&root), "the answered request interned `app.py`");
        answer_for(&root, panicking_answer);
        assert!(!open(&root), "the rebuilt database interned no file");
    }

    /// A lock a panic left poisoned recovers: the tree's database is dropped, the poison is
    /// cleared, and the next request, notification and captured source answer.
    #[test]
    fn test_a_poisoned_tree_recovers_on_the_next_request() {
        let (_directory, root) = importing_tree();
        let before = answer_for(&root, pulled_diagnostics);
        let slot = tree_slot(&root);
        let poison = || {
            let held = Arc::clone(&slot);
            std::thread::spawn(move || {
                let _held = held.lock().expect("an unpoisoned slot");
                panic!("poison the tree slot");
            })
            .join()
            .expect_err("the holder panicked");
            assert!(slot.is_poisoned());
        };
        poison();
        assert_eq!(answer_for(&root, pulled_diagnostics), before);
        assert!(!slot.is_poisoned(), "the next request clears the poison");

        poison();
        opened_document(
            &root,
            &json!({ "textDocument": { "uri": uri_of(&root.join("app.py")) } }),
        );
        assert!(!slot.is_poisoned(), "a document open clears the poison");
        assert_eq!(answer_for(&root, pulled_diagnostics), before);
    }

    /// The document store recovers the same way and keeps the text it holds.
    #[test]
    fn test_a_poisoned_document_store_keeps_its_open_documents() {
        let (_directory, root) = importing_tree();
        let uri = uri_of(&root.join("app.py"));
        let documents = empty_documents();
        let open = json!({
            "method": "textDocument/didOpen",
            "params": { "textDocument": { "uri": uri, "text": "import inside\n" } },
        });
        assert!(matches!(
            handle_message(&open, &root, &documents),
            Handled::Silent
        ));
        let held = Arc::clone(&documents);
        std::thread::spawn(move || {
            let _held = held.lock().expect("an unpoisoned store");
            panic!("poison the document store");
        })
        .join()
        .expect_err("the holder panicked");
        assert_eq!(
            lock_recovered(&documents).get(&uri).map(String::as_str),
            Some("import inside\n")
        );
        assert!(!documents.is_poisoned());
        let close = json!({
            "method": "textDocument/didClose",
            "params": { "textDocument": { "uri": uri } },
        });
        assert!(matches!(
            handle_message(&close, &root, &documents),
            Handled::Silent
        ));
        assert!(lock_recovered(&documents).is_empty());
    }

    // The test and the answering engine now have separate address spaces.
    pub(super) fn panic_as_planned(root: &Path) {
        let Ok(plan) = std::fs::read_to_string(root.join(".planned-panics")) else {
            return;
        };
        let left = plan.parse::<u64>().expect("planned panic count");
        if left > 0 {
            plan_panics(root, left - 1);
            panic!("a planned panic in {}", root.display());
        }
    }

    pub(super) fn plan_panics(root: &Path, count: u64) {
        std::fs::write(root.join(".planned-panics"), count.to_string()).expect("panic plan");
    }

    /// One walk's prepare at `helper` in the tree's `app.py` through `slot`, and the
    /// attempts it took.
    async fn prepared(
        slot: &crate::engine::EngineSlot,
        root: &Path,
    ) -> (Result<crate::engine::OutgoingAnswer<usize>, RiftError>, u64) {
        use std::sync::atomic::{AtomicU64, Ordering};

        let source = std::fs::read_to_string(root.join("app.py")).expect("fixture module");
        let path = rift_core::ProjectPath::new("app.py").expect("a project path");
        let attempts = Arc::new(AtomicU64::new(0));
        let counted = Arc::clone(&attempts);
        let opened = path.clone();
        let answer = slot
            .request_outgoing(
                move |session: &mut EngineSession| {
                    let (path, source) = (opened.clone(), source.clone());
                    Box::pin(async move { session.open(&path, "python", source).await })
                },
                move |session: &mut EngineSession| {
                    counted.fetch_add(1, Ordering::SeqCst);
                    let path = path.clone();
                    Box::pin(async move {
                        let position = lsp_types::Position {
                            line: 0,
                            character: 4,
                        };
                        let items = session.prepare_call_hierarchy(&path, position).await?;
                        Ok(Some(items.len()))
                    })
                },
                |session: &mut EngineSession| {
                    Box::pin(async move {
                        let path = rift_core::ProjectPath::new("app.py").expect("a project path");
                        session.close(&path).await.expect("the document closes");
                    })
                },
                tokio::time::Instant::now() + std::time::Duration::from_secs(30),
            )
            .await;
        (answer, attempts.load(Ordering::SeqCst))
    }

    /// #563: through one session, a panic that does not repeat is answered by the next
    /// attempt, and one that repeats ends at the retry table's bound as a refusal naming
    /// the panic, never as an engine still analyzing. The request after it answers.
    #[tokio::test]
    async fn test_a_panicking_answer_ends_inside_the_retry_table() {
        const ATTEMPTS: u64 = 4;
        let directory = tempfile::tempdir().expect("fixture directory");
        std::fs::write(
            directory.path().join("app.py"),
            "def helper():\n    return 1\n",
        )
        .expect("fixture module");
        let root = directory.path().canonicalize().expect("canonical root");
        let configuration = serde_json::from_value(json!({
            "embedded": "ty",
            "retry": { "attempts": ATTEMPTS, "delay": "1ms", "delay_limit": "1ms" },
        }))
        .expect("configuration");
        let key = crate::engine::LspProcessKey::named("python");
        let pool = crate::engine::EnginePool::new(
            &root,
            BTreeMap::from([(key.clone(), configuration)]),
            BTreeMap::from([("python".to_owned(), key.clone())]),
        );
        let slot = pool.engine_by_key(&key).expect("the embedded slot");
        let ready = |answer: &Result<crate::engine::OutgoingAnswer<usize>, RiftError>| {
            matches!(answer, Ok(crate::engine::OutgoingAnswer::Ready(1)))
        };

        let (answer, attempts) = prepared(slot, &root).await;
        assert!(ready(&answer) && attempts == 1, "{attempts}: {answer:?}");

        plan_panics(&root, 1);
        let (answer, attempts) = prepared(slot, &root).await;
        assert!(ready(&answer) && attempts == 2, "{attempts}: {answer:?}");

        plan_panics(&root, u64::MAX);
        let (answer, attempts) = prepared(slot, &root).await;
        let refused = answer.expect_err("every attempt panicked");
        assert_eq!(attempts, ATTEMPTS, "{refused:?}");
        assert_eq!(
            refused.slug(),
            rift_error::errors::lsp::engine_refused_terminal::SLUG
        );
        assert!(
            refused.detail().contains("a planned panic"),
            "{}",
            refused.detail()
        );

        plan_panics(&root, 0);
        let (answer, attempts) = prepared(slot, &root).await;
        assert!(ready(&answer) && attempts == 1, "{attempts}: {answer:?}");
        pool.shutdown().await;
    }

    /// A document open feeds a tree that has a database and creates no entry for another.
    #[test]
    fn test_a_document_open_creates_no_tree_entry() {
        let (_directory, root) = importing_tree();
        opened_document(
            &root,
            &json!({ "textDocument": { "uri": uri_of(&root.join("app.py")) } }),
        );
        assert!(!lock_recovered(databases()).contains_key(&root));
    }

    /// A tree whose root is not UTF-8 builds no ty database: every answer refuses as an
    /// internal error naming the root. Linux alone lets a directory name hold such bytes.
    #[cfg(target_os = "linux")]
    #[test]
    fn test_a_tree_root_that_is_not_utf8_refuses_every_answer() {
        use std::os::unix::ffi::OsStrExt as _;

        let directory = tempfile::tempdir().expect("fixture directory");
        let root = directory
            .path()
            .join(std::ffi::OsStr::from_bytes(b"tree-\xff"));
        std::fs::create_dir(&root).expect("a Linux directory name holds any bytes");
        let message = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "textDocument/diagnostic",
            "params": { "textDocument": { "uri": "file:///app.py" } },
        });
        let refused = |reply: &Value| {
            let detail = reply["error"]["message"].as_str().unwrap_or_default();
            reply["error"]["code"] == INTERNAL_ERROR && detail.starts_with("tree root is not UTF-8")
        };
        let got = handle_message(&message, &root, &empty_documents());
        assert!(matches!(&got, Handled::Reply(reply) if refused(reply)));
    }

    /// The serve loop over a raw transport: initialize answers a framed
    /// reply, an unknown notification stays silent, unreadable bytes end
    /// the loop, and `exit` ends it cleanly.
    #[tokio::test]
    async fn test_serve_answers_frames_and_ends_on_exit() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (mut session, engine) = tokio::io::duplex(64 * 1024);
        let directory = tempfile::tempdir().expect("fixture directory");
        let (reader, writer) = tokio::io::split(engine);
        let served = tokio::spawn(serve(
            reader,
            writer,
            directory.path().to_path_buf(),
            |_| {},
        ));

        let initialize =
            br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#.as_slice();
        session
            .write_all(&Framing::frame(initialize))
            .await
            .expect("initialize writes");
        session
            .write_all(&Framing::frame(
                br#"{"jsonrpc":"2.0","method":"initialized"}"#.as_slice(),
            ))
            .await
            .expect("initialized writes");
        let mut framing = Framing::new();
        let mut buffer = [0_u8; 4096];
        let answer = loop {
            let read = session.read(&mut buffer).await.expect("the reply arrives");
            let messages = framing.feed(&buffer[..read]).expect("framed reply");
            if let Some(reply) = messages
                .iter()
                .map(|payload| serde_json::from_slice::<Value>(payload).expect("reply parses"))
                .find(|reply| reply.get("id").is_some())
            {
                break reply;
            }
        };
        assert_eq!(answer["id"], 1);
        assert_eq!(
            answer["result"]["capabilities"]["positionEncoding"],
            "utf-8"
        );

        session
            .write_all(&Framing::frame(
                br#"{"jsonrpc":"2.0","method":"exit"}"#.as_slice(),
            ))
            .await
            .expect("exit writes");
        served.await.expect("the loop ends on exit");
    }

    /// Unreadable payload bytes end the loop instead of answering garbage.
    #[tokio::test]
    async fn test_serve_ends_on_unreadable_bytes() {
        use tokio::io::AsyncWriteExt;

        let (mut session, engine) = tokio::io::duplex(4 * 1024);
        let directory = tempfile::tempdir().expect("fixture directory");
        let (reader, writer) = tokio::io::split(engine);
        let served = tokio::spawn(serve(
            reader,
            writer,
            directory.path().to_path_buf(),
            |_| {},
        ));
        session
            .write_all(&Framing::frame(b"not json".as_slice()))
            .await
            .expect("garbage writes");
        served.await.expect("the loop ends on unreadable bytes");
    }

    /// A project marker routes database construction through project
    /// discovery, and the pull still answers findings from that tree.
    #[test]
    fn test_a_pyproject_marker_routes_through_project_discovery() {
        let directory = tempfile::tempdir().expect("fixture directory");
        std::fs::write(
            directory.path().join("pyproject.toml"),
            "[project]\nname = \"beacon\"\nversion = \"0.0.1\"\n",
        )
        .expect("marker");
        let path = directory.path().join("service.py");
        std::fs::write(&path, "count: int = \"eight\"\n").expect("fixture");
        let message = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "textDocument/diagnostic",
            "params": { "textDocument": { "uri": uri_of(&path) } },
        });
        let Handled::Reply(reply) = handle_message(&message, directory.path(), &empty_documents())
        else {
            panic!("the pull must reply");
        };
        let items = reply["result"]["items"].as_array().expect("items");
        assert!(
            items
                .iter()
                .any(|item| item["code"] == serde_json::json!("invalid-assignment")),
            "discovery keeps the tree's own findings: {reply:#}"
        );
    }

    /// Once a database exists, a didOpen classifies the document against
    /// it: changed content invalidates, a new file registers, and a
    /// vanished file is removed - the next pull answers the new state.
    #[test]
    fn test_did_open_feeds_the_database_changed_created_and_deleted_states() {
        let directory = tempfile::tempdir().expect("fixture directory");
        let path = directory.path().join("service.py");
        std::fs::write(&path, "count: int = 1\n").expect("fixture");
        let uri = uri_of(&path);
        let pull = |id: i64, uri: &str| {
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "textDocument/diagnostic",
                "params": { "textDocument": { "uri": uri } },
            })
        };
        let items = |reply: &Handled| -> usize {
            let Handled::Reply(reply) = reply else {
                panic!("the pull must reply");
            };
            reply["result"]["items"]
                .as_array()
                .map_or(usize::MAX, Vec::len)
        };
        let documents = empty_documents();

        let clean = handle_message(&pull(1, &uri), directory.path(), &documents);
        assert_eq!(items(&clean), 0, "the clean file pulls no findings");

        std::fs::write(&path, "count: int = \"eight\"\n").expect("changed fixture");
        let open = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": { "textDocument": { "uri": uri, "text": "count: int = \"eight\"\n" } },
        });
        assert!(matches!(
            handle_message(&open, directory.path(), &documents),
            Handled::Silent
        ));
        let changed = handle_message(&pull(2, &uri), directory.path(), &documents);
        assert_eq!(items(&changed), 1, "the changed content pulls its finding");

        let created_path = directory.path().join("fresh.py");
        std::fs::write(&created_path, "flag: bool = 7\n").expect("created fixture");
        let created_uri = uri_of(&created_path);
        let open_created = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": { "textDocument": { "uri": created_uri, "text": "flag: bool = 7\n" } },
        });
        assert!(matches!(
            handle_message(&open_created, directory.path(), &documents),
            Handled::Silent
        ));
        let created = handle_message(&pull(3, &created_uri), directory.path(), &documents);
        assert_eq!(items(&created), 1, "the created file pulls its finding");

        std::fs::remove_file(&created_path).expect("fixture removal");
        let open_gone = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": { "textDocument": { "uri": created_uri, "text": "" } },
        });
        assert!(matches!(
            handle_message(&open_gone, directory.path(), &documents),
            Handled::Silent
        ));
    }

    /// A didOpen before any request feeds no database (none exists yet),
    /// and the first request builds one from disk regardless.
    #[test]
    fn test_did_open_before_any_database_stays_silent() {
        let directory = tempfile::tempdir().expect("fixture directory");
        let path = directory.path().join("early.py");
        std::fs::write(&path, "x = 1\n").expect("fixture");
        let open = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": { "textDocument": { "uri": uri_of(&path), "text": "x = 1\n" } },
        });
        assert!(matches!(
            handle_message(&open, directory.path(), &empty_documents()),
            Handled::Silent
        ));
    }

    #[test]
    fn repeated_references_keep_the_file_open_without_resetting_the_project() {
        let directory = tempfile::tempdir().expect("workspace");
        let path = directory.path().join("service.py");
        std::fs::write(&path, "def serve():\n    pass\n\nserve()\n").expect("source");
        let request = json!({
            "jsonrpc": "2.0", "id": 1, "method": "textDocument/references",
            "params": {"textDocument": {"uri": uri_of(&path)},
                "position": {"line": 0, "character": 4},
                "context": {"includeDeclaration": false}},
        });
        let documents = empty_documents();
        let first = handle_message(&request, directory.path(), &documents);
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("ty_project=debug")
            .install()
            .expect("recorder");
        let second = handle_message(&request, directory.path(), &documents);
        drop(recorder);
        let (Handled::Reply(first), Handled::Reply(second)) = (first, second) else {
            panic!("references must reply");
        };
        assert_eq!(first["result"].as_array().map(Vec::len), Some(1));
        assert_eq!(first["result"], second["result"]);
        let records = drain.queued_records();
        assert!(
            !records
                .iter()
                .any(|record| record.message().starts_with("Opening file")),
            "an already open file must not reset the project's open files: {records:?}"
        );
    }

    #[test]
    fn test_offset_and_range_conversions_speak_utf8_positions() {
        let text = "alpha\ndef beacon():\n    pass\n";
        let offset = offset_at(text, &serde_json::json!({ "line": 1, "character": 4 }))
            .expect("a position inside the document resolves");
        assert_eq!(usize::from(offset), 10);
        let range = range_at(text, TextRange::new(TextSize::from(10), TextSize::from(16)))
            .expect("a range inside the document renders");
        assert_eq!(range["start"]["line"], 1);
        assert_eq!(range["start"]["character"], 4);
        assert_eq!(range["end"]["character"], 10);
        assert!(
            offset_at(text, &serde_json::json!({ "line" : 9, "character": 0 })).is_err(),
            "a position past the document refuses"
        );
    }
}

#[cfg(test)]
mod runtime_tests {
    use super::*;

    fn environment(implementation: &str, version: &str) -> tempfile::TempDir {
        let directory = tempfile::tempdir().expect("runtime tree");
        let root = directory.path();
        let home = root.join("base/bin");
        std::fs::create_dir_all(&home).expect("runtime home");
        std::fs::write(home.join("python3.12"), "").expect("interpreter file");
        std::fs::create_dir_all(root.join("base/lib/python3.12")).expect("runtime library");
        std::fs::create_dir_all(root.join("base/Lib")).expect("runtime library");
        std::fs::create_dir_all(home.join("Lib")).expect("runtime library");
        std::fs::create_dir_all(root.join(".venv/lib/python3.12/site-packages"))
            .expect("selected environment packages");
        std::fs::create_dir_all(root.join(".venv/Lib/site-packages"))
            .expect("selected environment packages");
        std::fs::write(
            root.join(".venv/pyvenv.cfg"),
            format!(
                "home = {}\nimplementation = {implementation}\nversion_info = {version}\n",
                home.display(),
            ),
        )
        .expect("runtime metadata");
        std::fs::write(
            root.join("pyproject.toml"),
            "[project]\nname = \"runtime-test\"\nversion = \"0.0.1\"\n[tool.ty.environment]\npython = \".venv\"\n",
        )
        .expect("project marker");
        directory
    }

    #[test]
    fn captured_python_runtime_keeps_exact_version_and_original_stub() {
        let tree = environment("CPython", "3.12.3");
        let path = rift_core::ProjectPath::new("builtins.pyi").expect("stub path");
        let (runtime, source, environment) =
            python_standard_library(tree.path(), &path).expect("observed runtime");
        assert_eq!(runtime.runtime, "cpython");
        assert_eq!(runtime.version, "3.12.3");
        assert!(source.contains("def len("));
        assert_eq!(
            python_standard_library(tree.path(), &path),
            Some((runtime, source, environment))
        );
    }

    #[test]
    fn retained_stub_checks_the_recorded_environment_without_an_engine_answer() {
        use crate::callee::{CalleeFile, CalleeRoots, NamedCallee, callee_file};
        let tree = environment("CPython", "3.12.3");
        let root = tree.path().canonicalize().expect("root");
        let uri = "vendored://stdlib/builtins.pyi".parse().expect("stub URI");
        let call = NamedCallee {
            provider: rift_protocol::read::EdgeProvider::Engine,
            name: "len",
            uri: &uri,
            position: lsp_types::Position {
                line: 0,
                character: 0,
            },
            encoding: PositionEncoding::Utf8,
        };
        let caller = rift_protocol::read::SymbolAddress::parse("rift://symbol/python/app#hello")
            .expect("caller");
        let CalleeFile::Package(target) =
            callee_file(&CalleeRoots::default(), &[&root], &caller, call).expect("callee")
        else {
            panic!("expected stub")
        };
        let marker = root.join(".venv/pyvenv.cfg");
        let unchanged = std::fs::read_to_string(&marker).expect("runtime");
        std::fs::write(&marker, &unchanged).expect("touch runtime");
        tests::plan_panics(&root, 1);
        assert!(target.captured_source_is_current(&root));
        std::fs::write(&marker, unchanged.replace("3.12.3", "3.12.4")).expect("change runtime");
        assert!(!target.captured_source_is_current(&root));
        assert!(matches!(
            with_tree(&root, |_, _| Ok(())),
            Err(AnswerRefusal::Lost(_))
        ));
    }

    #[test]
    fn captured_python_runtime_refuses_other_or_partial_metadata() {
        let path = rift_core::ProjectPath::new("builtins.pyi").expect("stub path");
        for (implementation, version) in [("PyPy", "3.12.3"), ("CPython", "3.12")] {
            let tree = environment(implementation, version);
            assert!(python_standard_library(tree.path(), &path).is_none());
        }
    }

    #[test]
    fn captured_python_runtime_refuses_missing_conflicting_and_stale_markers() {
        use std::io::Write as _;

        let path = rift_core::ProjectPath::new("builtins.pyi").expect("stub path");
        let tree = environment("CPython", "3.12.3");
        std::fs::remove_file(tree.path().join(".venv/pyvenv.cfg")).expect("marker removal");
        assert!(python_standard_library(tree.path(), &path).is_none());
        for extra in ["version_info = 3.12.4\n", "version = 3.12.4\n"] {
            let tree = environment("CPython", "3.12.3");
            std::fs::OpenOptions::new()
                .append(true)
                .open(tree.path().join(".venv/pyvenv.cfg"))
                .expect("marker")
                .write_all(extra.as_bytes())
                .expect("conflicting marker");
            assert!(python_standard_library(tree.path(), &path).is_none());
        }
        let tree = environment("CPython", "3.12.3");
        assert!(python_standard_library(tree.path(), &path).is_some());
        with_tree(tree.path(), |held, _| {
            held.runtime.as_mut().expect("captured runtime").0.version = "3.12.4".to_owned();
            Ok(())
        })
        .expect("held metadata");
        assert!(python_standard_library(tree.path(), &path).is_none());
    }

    #[test]
    fn captured_python_runtime_refuses_different_analysis_version_and_custom_stubs() {
        let path = rift_core::ProjectPath::new("builtins.pyi").expect("stub path");
        let tree = environment("CPython", "3.12.3");
        std::fs::write(
            tree.path().join("ty.toml"),
            "[environment]\npython = \".venv\"\npython-version = \"3.11\"\n",
        )
        .expect("configured analysis version");
        assert!(python_standard_library(tree.path(), &path).is_none());
        let custom = environment("CPython", "3.12.3");
        std::fs::create_dir_all(custom.path().join("stubs/stdlib")).expect("custom stubs");
        std::fs::write(
            custom.path().join("ty.toml"),
            "[environment]\npython = \".venv\"\ntypeshed = \"stubs\"\n",
        )
        .expect("custom selection");
        assert!(python_standard_library(custom.path(), &path).is_none());
    }
}

#[test]
fn input_changed_after_an_engine_read_cannot_become_its_baseline() {
    let directory = tempfile::tempdir().expect("tree");
    let root = engine_path(directory.path()).expect("root");
    let path = root.join("imported.py");
    let name = path.as_str().to_owned();
    let inputs = Inputs::default();
    let observe = || json!([[name, hermetic::Snapshot::read(&root, &path)]]);
    let missing = observe();
    assert!(
        inputs
            .update(&root, Some(vec![missing.clone()]))
            .expect("missing")
            .is_empty()
    );
    std::fs::write(&path, "value=1\n").expect("module");
    assert_eq!(
        inputs.update(&root, Some(vec![missing])).expect("created"),
        std::slice::from_ref(&name)
    );
    let before = observe();
    let revision = inputs.revision(&root);
    assert!(
        inputs
            .update(&root, Some(vec![before.clone()]))
            .expect("unchanged")
            .is_empty()
    );
    std::fs::write(&path, "value=None\n").expect("changed");
    assert_eq!(
        inputs.update(&root, Some(vec![before])).expect("race"),
        std::slice::from_ref(&name)
    );
    assert_ne!(inputs.revision(&root), revision);
    assert!(inputs.update(&root, None).expect("delivered").is_empty());
    std::fs::write(&path, "value=False\n").expect("cached import changed");
    assert_eq!(
        inputs
            .update(&root, None)
            .expect("cached import at the end of the exchange"),
        std::slice::from_ref(&name)
    );
    std::fs::remove_file(&path).expect("removed");
    assert_eq!(inputs.update(&root, None).expect("deleted"), [name]);
}

#[test]
fn python_replies_check_new_observations_and_the_exchange_checks_cached_imports_once() {
    let tree = tempfile::tempdir().expect("tree");
    let root = engine_path(tree.path()).expect("root");
    let inputs = Inputs::default();
    let cached = root.join("cached.py");
    let new = root.join("new.py");
    let observe =
        |path: &SystemPath| json!([[path.as_str(), hermetic::Snapshot::read(&root, path)]]);
    inputs
        .update(&root, Some(vec![observe(&cached)]))
        .expect("install missing import");
    std::fs::write(&cached, "value=1\n").expect("new file");
    for rows in [vec![], vec![observe(&new)]] {
        assert!(inputs.update(&root, Some(rows)).expect("reply").is_empty());
    }
    assert_eq!(
        inputs.update(&root, None).expect("exchange"),
        [cached.as_str()]
    );
    assert!(inputs.update(&root, None).expect("delivered").is_empty());
}

#[test]
fn cancelled_python_validation_stops_before_the_next_child_uses_its_cache() {
    let tree = tempfile::tempdir().expect("tree");
    let root = engine_path(tree.path()).expect("root");
    let slot = SlotInputs::default();
    let first = slot.for_tree(tree.path());
    let old = slot.restart();
    assert_eq!(old.revision(&root), first);
    let rows = (0..128)
        .map(|i| {
            (
                root.join(format!("{i}.py")).as_str().to_owned(),
                hermetic::Snapshot::Missing,
            )
        })
        .collect::<Vec<_>>();
    old.update(&root, Some(vec![json!(rows)]))
        .expect("populate");
    let checks = std::cell::Cell::new(0);
    let cancel = || {
        checks.set(checks.get() + 1);
        checks.get() == 4
    };
    assert!(old.validate(&root, None, &cancel).is_err());
    assert_eq!(checks.get(), 4);
    let held = lock_recovered(&old.0);
    let new = slot.restart();
    assert_ne!(new.revision(&root), held.revision);
    assert!(lock_recovered(&new.0).files.is_empty());
}
