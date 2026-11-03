use std::{fs::OpenOptions, io::ErrorKind, path::Path};

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tiny_shell_mcp::storage::{atomic_bytes, private_bytes, private_directory};

use super::config::{ConfigStore, Session};

const MAX_ENTRIES: usize = 50;
pub(crate) const MAX_PATH_BYTES: usize = 4096;
const MAX_FILE_BYTES: u64 = 1024 * 1024;

pub(crate) struct Scope(String);

impl Scope {
    pub(crate) fn for_session(session: &Session) -> Self {
        Self::for_target(&session.id, &session.host, session.port, &session.user)
    }

    fn for_target(id: &str, host: &str, port: u16, user: &str) -> Self {
        let mut digest = Sha256::new();
        for part in [id, &host.to_ascii_lowercase(), user] {
            digest.update((part.len() as u64).to_be_bytes());
            digest.update(part.as_bytes());
        }
        digest.update(port.to_be_bytes());
        Self(hex::encode(digest.finalize()))
    }
}

#[derive(Deserialize, Serialize)]
struct Visit {
    path: String,
    time: DateTime<Utc>,
}

pub(crate) fn is_absolute_path(path: &str) -> bool {
    path.starts_with('/') && path.len() <= MAX_PATH_BYTES && !path.chars().any(char::is_control)
}

pub(crate) fn load(scope: &Scope) -> Result<Vec<String>> {
    let root = ConfigStore::config_directory()?.join("directory-history");
    load_at(&root, scope)
}

pub(crate) fn record(scope: &Scope, path: String, time: DateTime<Utc>) -> Result<()> {
    let root = ConfigStore::config_directory()?.join("directory-history");
    record_at(&root, scope, Visit { path, time })
}

fn load_at(root: &Path, scope: &Scope) -> Result<Vec<String>> {
    Ok(read_visits(root, scope)?
        .into_iter()
        .map(|visit| visit.path)
        .collect())
}

fn read_visits(root: &Path, scope: &Scope) -> Result<Vec<Visit>> {
    let path = root.join(format!("{}.json", scope.0));
    let bytes = match private_bytes(&path, MAX_FILE_BYTES) {
        Ok(bytes) => bytes,
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == ErrorKind::NotFound) =>
        {
            return Ok(Vec::new());
        }
        Err(error) => return Err(error),
    };
    let mut visits: Vec<Visit> = serde_json::from_slice(&bytes)?;
    visits.retain(|visit| is_absolute_path(&visit.path));
    visits.truncate(MAX_ENTRIES);
    Ok(visits)
}

fn record_at(root: &Path, scope: &Scope, visit: Visit) -> Result<()> {
    if !is_absolute_path(&visit.path) {
        return Ok(());
    }
    private_directory(root)?;
    // Serialize read/merge/write across windows and separate app processes.
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(root.join("history.lock"))?;
    lock.lock()?;
    let mut visits = read_visits(root, scope)?;
    if let Some(previous) = visits
        .iter_mut()
        .find(|previous| previous.path == visit.path)
    {
        previous.time = previous.time.max(visit.time);
    } else {
        visits.push(visit);
    }
    visits.sort_by_key(|visit| std::cmp::Reverse(visit.time));
    visits.truncate(MAX_ENTRIES);
    atomic_bytes(
        &root.join(format!("{}.json", scope.0)),
        &serde_json::to_vec(&visits)?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visits_reload_in_order_without_crossing_profiles_or_retargeted_connections() -> Result<()> {
        let root = std::env::temp_dir().join(format!("tiny-shell-cd-{}", uuid::Uuid::new_v4()));
        let scope = Scope::for_target("profile", "example.invalid", 22, "user");
        assert!(load_at(&root, &scope)?.is_empty());
        for (seconds, path) in [
            (1, "/srv/one"),
            (3, "/srv/two"),
            (4, "/srv/one"),
            (2, "/srv/one"),
        ] {
            let time = DateTime::from_timestamp(seconds, 0).unwrap();
            record_at(
                &root,
                &scope,
                Visit {
                    path: path.into(),
                    time,
                },
            )?;
        }
        assert_eq!(load_at(&root, &scope)?, ["/srv/one", "/srv/two"]);
        for other in [
            Scope::for_target("other", "example.invalid", 22, "user"),
            Scope::for_target("profile", "other.invalid", 22, "user"),
            Scope::for_target("profile", "example.invalid", 23, "user"),
            Scope::for_target("profile", "example.invalid", 22, "other"),
        ] {
            assert!(load_at(&root, &other)?.is_empty());
        }
        std::fs::remove_dir_all(root)?;
        Ok(())
    }
}
