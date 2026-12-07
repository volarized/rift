use std::path::{Path, PathBuf};

use schemars::Schema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{ProductIdentity, ServerLock};
use crate::configuration::ServerConfiguration;
use crate::identity::SymbolNamespace;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LockInput {
    port: u16,
    token: String,
    pid: u32,
    identity: ProductIdentity,
    #[serde(default)]
    server: Option<ServerConfiguration>,
    #[serde(default, deserialize_with = "crate::index::warning::present")]
    root: (bool, Option<PathBuf>),
    #[serde(default, deserialize_with = "crate::index::warning::present")]
    namespace: (bool, Option<SymbolNamespace>),
}

impl TryFrom<LockInput> for ServerLock {
    type Error = &'static str;

    fn try_from(input: LockInput) -> Result<Self, Self::Error> {
        if input.root.0 != input.namespace.0
            || (input.root.0 && (input.root.1.is_none() || input.namespace.1.is_none()))
        {
            return Err("server lock requires paired workspace root and local namespace");
        }
        let lock = Self {
            port: input.port,
            token: input.token,
            pid: input.pid,
            identity: input.identity,
            server: input.server,
            root: input.root.1,
            namespace: input.namespace.1,
        };
        if !lock.workspace_context_is_valid() {
            return Err("server lock requires paired workspace root and local namespace");
        }
        Ok(lock)
    }
}

#[derive(Serialize)]
struct LockOutput<'a> {
    port: u16,
    token: &'a str,
    pid: u32,
    identity: &'a ProductIdentity,
    #[serde(skip_serializing_if = "Option::is_none")]
    server: Option<&'a ServerConfiguration>,
    #[serde(skip_serializing_if = "Option::is_none")]
    root: Option<&'a Path>,
    #[serde(skip_serializing_if = "Option::is_none")]
    namespace: Option<&'a SymbolNamespace>,
}

impl Serialize for ServerLock {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        if !self.workspace_context_is_valid() {
            return Err(serde::ser::Error::custom(
                "server lock requires paired workspace root and local namespace",
            ));
        }
        LockOutput {
            port: self.port,
            token: &self.token,
            pid: self.pid,
            identity: &self.identity,
            server: self.server.as_ref(),
            root: self.root.as_deref(),
            namespace: self.namespace.as_ref(),
        }
        .serialize(serializer)
    }
}

pub(super) fn pair_workspace_context(schema: &mut Schema) {
    schema.ensure_object().insert(
        "allOf".to_owned(),
        json!([{
            "oneOf": [
                {"not": {"anyOf": [{"required": ["root"]}, {"required": ["namespace"]}]}},
                {
                    "required": ["root", "namespace"],
                    "properties": {
                        "root": {"type": "string", "minLength": 1},
                        "namespace": {
                            "type": "object",
                            "properties": {"kind": {"enum": ["local", "named_local"]}}
                        }
                    }
                }
            ]
        }]),
    );
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn base_lock() -> serde_json::Value {
        json!({
            "port": 12345,
            "token": "a".repeat(super::super::SERVER_TOKEN_LENGTH),
            "pid": 42,
            "identity": {"version": "0.0.11", "schema_digest": "b".repeat(64)}
        })
    }

    #[test]
    fn workspace_context_pair_matches_schema_and_serde() {
        let root = std::env::current_dir().expect("current directory");
        let root = std::fs::canonicalize(root).expect("canonical workspace root");
        let schema = serde_json::to_value(schemars::schema_for!(ServerLock)).expect("lock schema");
        let validator = jsonschema::validator_for(&schema).expect("lock validator");
        for (fields, accepted) in [
            (json!({}), true),
            (json!({"root": root, "namespace": {"kind": "local"}}), true),
            (
                json!({"root": root, "namespace": {"kind": "named_local", "name": "cloud"}}),
                true,
            ),
            (json!({"root": root}), false),
            (json!({"root": root, "owner": {"kind": "local"}}), false),
            (json!({"namespace": {"kind": "local"}}), false),
            (json!({"root": null}), false),
            (json!({"namespace": null}), false),
            (json!({"root": null, "namespace": null}), false),
            (json!({"root": root, "namespace": null}), false),
            (json!({"root": null, "namespace": {"kind": "local"}}), false),
            (
                json!({"root": root, "namespace": {"kind": "runtime", "runtime": "node", "version": "26.11.1"}}),
                false,
            ),
        ] {
            let mut wire = base_lock();
            wire.as_object_mut()
                .expect("lock object")
                .extend(fields.as_object().expect("context fields").clone());
            assert_eq!(validator.is_valid(&wire), accepted, "schema: {wire}");
            let parsed = serde_json::from_value::<ServerLock>(wire.clone());
            assert_eq!(parsed.is_ok(), accepted, "serde: {wire}");
            if let Ok(lock) = parsed {
                let encoded = serde_json::to_value(&lock).expect("accepted lock serializes");
                assert_eq!(
                    serde_json::from_value::<ServerLock>(encoded).expect("lock round trip"),
                    lock
                );
            }
        }
    }

    #[test]
    fn constructed_invalid_context_cannot_serialize() {
        let base_lock: ServerLock = serde_json::from_value(base_lock()).expect("base lock");
        for lock in [
            ServerLock {
                root: Some(PathBuf::from("/workspace")),
                ..base_lock.clone()
            },
            ServerLock {
                namespace: Some(SymbolNamespace::Local),
                ..base_lock.clone()
            },
            ServerLock {
                root: Some(PathBuf::from("relative")),
                namespace: Some(SymbolNamespace::Local),
                ..base_lock.clone()
            },
            ServerLock {
                root: Some(PathBuf::from("/workspace")),
                namespace: Some(SymbolNamespace::NamedLocal {
                    name: "bad/name".to_owned(),
                }),
                ..base_lock
            },
        ] {
            assert!(!lock.workspace_context_is_valid());
            assert!(serde_json::to_value(lock).is_err());
        }
    }
}
