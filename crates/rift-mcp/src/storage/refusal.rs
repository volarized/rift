//! A retained database-open failure, carried through authenticated workspace routes.

use std::path::PathBuf;

use axum::response::{IntoResponse as _, Response};
use rift_error::{RiftError, errors};
use serde::{Deserialize, Serialize};

pub(crate) const STORAGE_REFUSAL_HEADER: &str = "x-rift-storage-refusal";

/// The fields of `index.database_failed`, including its complete source chain.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct StorageRefusal {
    database: String,
    path: PathBuf,
    cause: String,
}

impl StorageRefusal {
    pub(crate) fn of(error: &RiftError) -> Option<Self> {
        if error.slug() != errors::index::database_failed::SLUG {
            return None;
        }
        let field = |name| {
            error
                .context()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value)
        };
        Some(Self {
            database: field("database")?,
            path: PathBuf::from(field("path")?),
            cause: rift_error::causes(error).join(": "),
        })
    }

    pub(crate) fn error(&self) -> RiftError {
        errors::index::database_failed()
            .database(&self.database)
            .path(&self.path)
            .source(std::io::Error::other(self.cause.clone()))
            .error()
    }

    pub(crate) fn response(&self) -> Response {
        (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            [
                (STORAGE_REFUSAL_HEADER, "database"),
                (
                    axum::http::header::CONTENT_TYPE.as_str(),
                    "application/json",
                ),
            ],
            serde_json::json!(self).to_string(),
        )
            .into_response()
    }
}

/// Reads a retained storage refusal without opening or admitting a workspace.
///
/// # Errors
/// Returns the database failure, with its path and cause, when the server retains one.
pub async fn request_storage_refusal(
    lock: &rift_protocol::lock::ServerLock,
    root: &std::path::Path,
) -> Result<(), RiftError> {
    let Ok(client) = reqwest::Client::builder()
        .no_proxy()
        .timeout(crate::http::STOP_REQUEST_TIMEOUT)
        .build()
    else {
        return Ok(());
    };
    let request = client.get(format!(
        "http://127.0.0.1:{}{}",
        lock.port,
        crate::http::STATUS_PATH
    ));
    let Ok(mut response) = crate::served_jobs::for_workspace(request, root)
        .bearer_auth(&lock.token)
        .send()
        .await
    else {
        return Ok(());
    };
    if !response.headers().contains_key(STORAGE_REFUSAL_HEADER) {
        return Ok(());
    }
    let mut body = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        if body.len() + chunk.len() > crate::transport::INBOUND_FRAME_BYTES_MAX {
            return Ok(());
        }
        body.extend_from_slice(&chunk);
    }
    if let Ok(refusal) = serde_json::from_slice::<StorageRefusal>(&body) {
        return Err(refusal.error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_refusal_preserves_path_and_complete_cause() -> Result<(), Box<dyn std::error::Error>>
    {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("metrics");
        let error = errors::index::database_failed()
            .database("metrics")
            .path(&path)
            .source(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "access denied",
            ))
            .error();
        let refusal = StorageRefusal::of(&error).ok_or("storage refusal")?;
        let decoded: StorageRefusal = serde_json::from_slice(&serde_json::to_vec(&refusal)?)?;
        let restored = decoded.error();
        assert_eq!(restored.slug(), error.slug());
        assert_eq!(restored.to_string(), error.to_string());
        assert_eq!(rift_error::causes(&restored), rift_error::causes(&error));
        Ok(())
    }
}
