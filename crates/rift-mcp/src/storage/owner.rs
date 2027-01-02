use std::io;
use std::path::{Path, PathBuf};

use rift_error::{RiftError, errors};
use rift_protocol::file_identity::FileStat;
use rift_protocol::identity::SymbolNamespace;
use rusqlite::OptionalExtension as _;
use std::sync::Mutex;

/// Selects storage for one existing project root and its fixed local owner.
///
/// Linked worktrees keep their state in the common Git directory. A named project
/// uses a separate directory keyed by its canonical root and accepted owner.
///
/// # Errors
/// Returns an election storage error when the owner, root, or owner registry cannot
/// be read or registered.
pub fn workspace_state_directory(
    root: &Path,
    owner: &SymbolNamespace,
) -> Result<PathBuf, RiftError> {
    Ok(workspace_location(&validated_root(root, owner)?, owner)?.state)
}

pub(crate) fn workspace_location(
    canonical: &Path,
    owner: &SymbolNamespace,
) -> Result<super::WorkspaceIdentity, RiftError> {
    let mut location = super::WorkspaceIdentity::open(canonical)?;
    if !matches!(owner, SymbolNamespace::Local) {
        let _lease = location.lease()?;
        location.state = owner_directory(canonical, owner, &location.state)?;
    }
    Ok(location)
}

/// The full root and owner identity used by independently stored history.
pub(crate) fn workspace_identity(
    root: &Path,
    owner: &SymbolNamespace,
) -> Result<String, RiftError> {
    let root = validated_root(root, owner)?;
    serde_json::to_string(&(root.as_os_str().as_encoded_bytes(), owner))
        .map_err(|error| invalid(&root, io::Error::other(error)))
}

pub(crate) fn validated_root(root: &Path, owner: &SymbolNamespace) -> Result<PathBuf, RiftError> {
    owner.validate().map_err(|error| {
        invalid(
            root,
            io::Error::new(io::ErrorKind::InvalidInput, format!("{error:?}")),
        )
    })?;
    if !owner.is_local() {
        return Err(invalid(
            root,
            io::Error::new(io::ErrorKind::InvalidInput, "owner is not local"),
        ));
    }
    let canonical = std::fs::canonicalize(root).map_err(|error| invalid(root, error))?;
    if !canonical.is_dir() {
        return Err(invalid(
            root,
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "workspace root is not a directory",
            ),
        ));
    }
    Ok(canonical)
}

/// Recently selected owner directories; registry stat changes invalidate a selection.
struct OwnerDirectory {
    root: PathBuf,
    owner: SymbolNamespace,
    stat: FileStat,
    path: PathBuf,
}

fn owner_directory(
    root: &Path,
    owner: &SymbolNamespace,
    state: &Path,
) -> Result<PathBuf, RiftError> {
    // Eviction releases only cached selections. Every owner remains in the registry.
    const CACHED_OWNERS: usize = 64;
    static DIRECTORIES: Mutex<Vec<OwnerDirectory>> = Mutex::new(Vec::new());
    let database = state.join("owners.db");
    let mut directories = DIRECTORIES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Ok(metadata) = std::fs::metadata(&database) {
        let stat = FileStat::of(&metadata);
        if let Some(position) = directories
            .iter()
            .position(|row| row.root == root && row.owner == *owner && row.stat == stat)
        {
            let row = directories.remove(position);
            let path = row.path.clone();
            directories.push(row);
            return Ok(path);
        }
    }
    drop(directories);
    std::fs::create_dir_all(state).map_err(|error| invalid(root, error))?;
    let selected =
        register_owner(&database, owner).map_err(|error| invalid(root, io::Error::other(error)))?;
    let path = state.join(selected);
    let stat = std::fs::metadata(&database)
        .map(|metadata| FileStat::of(&metadata))
        .map_err(|error| invalid(root, error))?;
    let mut directories = DIRECTORIES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    directories.retain(|row| row.root != root || row.owner != *owner);
    if directories.len() == CACHED_OWNERS {
        directories.remove(0);
    }
    directories.push(OwnerDirectory {
        root: root.to_owned(),
        owner: owner.clone(),
        stat,
        path: path.clone(),
    });
    Ok(path)
}

fn register_owner(
    database: &Path,
    owner: &SymbolNamespace,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let owner = serde_json::to_string(owner)?;
    let mut db = rusqlite::Connection::open(database)?;
    db.busy_timeout(std::time::Duration::from_secs(5))?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    tx.execute_batch("CREATE TABLE IF NOT EXISTS owners(id INTEGER PRIMARY KEY AUTOINCREMENT,owner TEXT UNIQUE NOT NULL); CREATE TABLE IF NOT EXISTS registry(singleton INTEGER PRIMARY KEY CHECK(singleton=1),origin TEXT NOT NULL);")?;
    let origin: Option<String> = tx
        .query_row("SELECT origin FROM registry WHERE singleton=1", [], |row| {
            row.get(0)
        })
        .optional()?;
    let origin = if let Some(origin) = origin {
        origin
    } else {
        let entropy = crate::http::token_entropy("owner registry origin")?;
        let origin = data_encoding::HEXLOWER.encode(&entropy[..8]);
        tx.execute(
            "INSERT INTO registry(singleton,origin) VALUES(1,?1)",
            [&origin],
        )?;
        origin
    };
    if origin.len() != 16
        || !origin
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(
            io::Error::new(io::ErrorKind::InvalidData, "invalid owner registry origin").into(),
        );
    }
    // An ignored insert still writes the table's sequence, and a changed file ends every
    // cached selection, so only a new owner is inserted.
    let known: Option<i64> = tx
        .query_row("SELECT id FROM owners WHERE owner=?1", [&owner], |row| {
            row.get(0)
        })
        .optional()?;
    let id = if let Some(id) = known {
        id
    } else {
        tx.execute("INSERT INTO owners(owner) VALUES(?1)", [&owner])?;
        tx.last_insert_rowid()
    };
    if id <= 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid owner registry ID").into());
    }
    tx.commit()?;
    Ok(format!("{origin}-{id}"))
}

fn invalid(root: &Path, source: io::Error) -> RiftError {
    errors::mcp::election_storage_failed()
        .operation("validate workspace owner")
        .path(root)
        .source(source)
        .error()
}

#[cfg(test)]
mod tests {
    use super::{workspace_identity, workspace_state_directory};
    use rift_protocol::identity::SymbolNamespace;

    #[test]
    fn primary_storage_keeps_its_existing_directory() {
        let root = tempfile::tempdir().expect("workspace");
        assert_eq!(
            workspace_state_directory(root.path(), &SymbolNamespace::Local).expect("local storage"),
            root.path()
                .canonicalize()
                .expect("canonical root")
                .join(".rift")
        );
        assert!(!root.path().join(".rift").exists());
    }

    #[test]
    fn named_storage_and_history_bind_both_root_and_owner() {
        let first = tempfile::tempdir().expect("first workspace");
        let second = tempfile::tempdir().expect("second workspace");
        let api = SymbolNamespace::NamedLocal {
            name: "api".to_owned(),
        };
        let other = SymbolNamespace::NamedLocal {
            name: "other".to_owned(),
        };
        let state = workspace_state_directory(first.path(), &api).expect("named storage");
        assert_ne!(
            state,
            workspace_state_directory(first.path(), &SymbolNamespace::Local).expect("primary")
        );
        assert_ne!(
            state,
            workspace_state_directory(first.path(), &other).expect("other owner")
        );
        let identity = workspace_identity(first.path(), &api).expect("identity");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&identity).expect("raw identity"),
            serde_json::json!([
                first
                    .path()
                    .canonicalize()
                    .expect("root")
                    .as_os_str()
                    .as_encoded_bytes(),
                api
            ])
        );
        assert_ne!(
            identity,
            workspace_identity(second.path(), &api).expect("other root")
        );
        assert_eq!(
            identity,
            workspace_identity(&first.path().join("."), &api).expect("same root")
        );
        assert!(!state.exists(), "selection creates only the owner registry");
    }

    #[test]
    fn profile_storage_is_distinct_and_released_owners_are_refused() {
        let root = tempfile::tempdir().expect("workspace");
        let profile = SymbolNamespace::ProfileLocal {
            name: "docs".to_owned(),
        };
        let named = SymbolNamespace::NamedLocal {
            name: "docs".to_owned(),
        };
        assert_ne!(
            workspace_state_directory(root.path(), &profile).expect("profile storage"),
            workspace_state_directory(root.path(), &named).expect("named storage"),
        );
        assert_ne!(
            workspace_identity(root.path(), &profile).expect("profile history"),
            workspace_identity(root.path(), &named).expect("named history"),
        );
        for owner in [
            SymbolNamespace::Runtime {
                runtime: "rust".to_owned(),
            },
            SymbolNamespace::Package {
                manager: "cargo".to_owned(),
                registry: "crates.io".to_owned(),
                name: "serde".to_owned(),
            },
        ] {
            owner.validate().expect("valid released owner");
            let error = workspace_state_directory(root.path(), &owner)
                .expect_err("storage requires a local owner");
            assert_eq!(
                error.slug(),
                rift_error::errors::mcp::election_storage_failed::SLUG
            );
            assert!(
                std::error::Error::source(&error)
                    .expect("storage cause")
                    .to_string()
                    .contains("owner is not local")
            );
        }
        assert!(root.path().join(".rift/owners.db").is_file());
    }

    #[test]
    fn invalid_owner_or_root_allocates_no_storage() {
        let root = tempfile::tempdir().expect("workspace");
        let missing = root.path().join("missing");
        let invalid = SymbolNamespace::NamedLocal {
            name: "../api".to_owned(),
        };
        assert!(workspace_state_directory(&missing, &invalid).is_err());
        assert!(workspace_state_directory(&missing, &SymbolNamespace::Local).is_err());
        std::fs::write(root.path().join("file"), "source").expect("file");
        assert!(
            workspace_state_directory(&root.path().join("file"), &SymbolNamespace::Local).is_err()
        );
        assert!(!missing.exists());
        assert!(!root.path().join(".rift").exists());
    }
    #[test]
    fn long_owner_names_keep_stable_bounded_directories_and_registry_replacement_is_distinct() {
        let root = tempfile::tempdir().expect("workspace");
        let owner = SymbolNamespace::NamedLocal {
            name: "owner".repeat(1024),
        };
        owner.validate().expect("long valid owner");
        let first = workspace_state_directory(root.path(), &owner).expect("registered owner");
        assert!(first.file_name().expect("directory name").len() < 64);
        assert_eq!(
            first,
            workspace_state_directory(root.path(), &owner).expect("cached owner")
        );
        let profile = SymbolNamespace::ProfileLocal {
            name: "owner".repeat(1024),
        };
        assert_ne!(
            first,
            workspace_state_directory(root.path(), &profile).expect("profile")
        );
        assert_eq!(
            first,
            workspace_state_directory(root.path(), &owner).expect("registered owner again")
        );
        std::fs::remove_file(root.path().join(".rift/owners.db")).expect("replace registry");
        assert_ne!(
            first,
            workspace_state_directory(root.path(), &owner).expect("new registry")
        );
    }
    #[test]
    fn owner_registry_keeps_selections_after_cache_eviction_and_refuses_invalid_rows() {
        let root = tempfile::tempdir().expect("workspace");
        let owner = SymbolNamespace::NamedLocal {
            name: "first".to_owned(),
        };
        let first = workspace_state_directory(root.path(), &owner).expect("first owner");
        let database = root.path().join(".rift/owners.db");
        let mut db = rusqlite::Connection::open(&database).expect("registry");
        // One transaction registers the owners that fill the cache: 65 commits would only
        // measure the disk.
        let others: Vec<_> = (0..65)
            .map(|number| SymbolNamespace::NamedLocal {
                name: format!("owner{number}"),
            })
            .collect();
        let registration = db.transaction().expect("registration");
        for other in &others {
            registration
                .execute(
                    "INSERT INTO owners(owner) VALUES(?1)",
                    [serde_json::to_string(other).expect("owner identity")],
                )
                .expect("registered owner");
        }
        registration.commit().expect("registered owners");
        let registered = std::fs::read(&database).expect("registry bytes");
        for other in &others {
            workspace_state_directory(root.path(), other).expect("another owner");
        }
        assert_eq!(
            first,
            workspace_state_directory(root.path(), &owner).expect("owner after eviction")
        );
        assert_eq!(
            registered,
            std::fs::read(&database).expect("registry bytes"),
            "selecting registered owners leaves the registry as it is"
        );
        db.execute("UPDATE registry SET origin='../outside'", [])
            .expect("invalid stored origin");
        let error =
            workspace_state_directory(root.path(), &owner).expect_err("invalid origin refused");
        assert_eq!(
            error.slug(),
            rift_error::errors::mcp::election_storage_failed::SLUG
        );
        db.execute("UPDATE registry SET origin='aaaaaaaaaaaaaaaa'", [])
            .expect("valid origin");
        db.execute(
            "UPDATE owners SET id=0 WHERE owner=?1",
            [serde_json::to_string(&owner).expect("owner identity")],
        )
        .expect("invalid stored ID");
        assert!(workspace_state_directory(root.path(), &owner).is_err());
        drop(db);
        std::fs::remove_file(&database).expect("remove registry");
        std::fs::create_dir(&database).expect("unreadable registry path");
        assert!(workspace_state_directory(root.path(), &owner).is_err());
    }
}
