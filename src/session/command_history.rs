use std::{
    fs::{self, OpenOptions},
    io::ErrorKind,
    path::Path,
    sync::{OnceLock, mpsc},
};

use anyhow::{Result, anyhow, ensure};
use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit, Payload},
};
use chrono::{DateTime, Utc};
use rand::{RngCore, rngs::OsRng};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tiny_shell_mcp::storage::{atomic_bytes, private_bytes, private_directory};
use tokio::sync::oneshot;
use uuid::Uuid;

use super::config::{ConfigStore, Session};

const MAX_ENTRIES: usize = 500;
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
const HEADER: &[u8] = b"TSH1";

#[derive(Clone)]
pub(crate) struct Scope(String);

impl Scope {
    pub(crate) fn for_session(session: &Session) -> Self {
        // Keep renamed profiles stable and prevent a retargeted profile from
        // showing commands from its previous host or login account.
        let mut digest = Sha256::new();
        for part in [
            &session.id,
            &session.host.to_ascii_lowercase(),
            &session.user,
        ] {
            digest.update((part.len() as u64).to_be_bytes());
            digest.update(part.as_bytes());
        }
        digest.update(session.port.to_be_bytes());
        Self(hex::encode(digest.finalize()))
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Entry {
    pub(crate) id: Uuid,
    pub(crate) command: String,
    pub(crate) recorded_at: DateTime<Utc>,
}

pub(crate) enum Operation {
    List,
    Remove(Uuid),
    Clear,
}

enum Work {
    Record(Entry),
    Request(Operation, oneshot::Sender<Result<Vec<Entry>>>),
}

type Job = (Scope, Work);

fn send(scope: Scope, work: Work) -> Result<()> {
    static QUEUE: OnceLock<std::io::Result<mpsc::SyncSender<Job>>> = OnceLock::new();
    let queue = QUEUE.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel(256);
        std::thread::Builder::new()
            .name("command-history".into())
            .spawn(move || {
                // Preserve the order of captures and user mutations across windows.
                for (scope, work) in rx {
                    let run = |operation, entry| {
                        let directory = ConfigStore::config_directory()?.join("command-history");
                        update(&directory, &scope, operation, entry, |existing| {
                            master_key(&directory, existing)
                        })
                    };
                    match work {
                        Work::Record(entry) => {
                            if run(Operation::List, Some(entry)).is_err() {
                                tracing::warn!("could not save SSH command history");
                            }
                        }
                        Work::Request(operation, reply) => {
                            let _ = reply.send(run(operation, None));
                        }
                    }
                }
            })?;
        Ok(tx)
    });
    queue
        .as_ref()
        .map_err(|_| anyhow!("command history worker unavailable"))?
        .try_send((scope, work))
        .map_err(|_| anyhow!("command history worker busy or unavailable"))
}

pub(crate) fn record(session: &Session, command: String) {
    let entry = Entry {
        id: Uuid::new_v4(),
        command,
        recorded_at: Utc::now(),
    };
    if send(Scope::for_session(session), Work::Record(entry)).is_err() {
        tracing::warn!("could not queue SSH command history");
    }
}

pub(crate) fn request(
    scope: Scope,
    operation: Operation,
) -> Result<oneshot::Receiver<Result<Vec<Entry>>>> {
    let (reply, response) = oneshot::channel();
    send(scope, Work::Request(operation, reply))?;
    Ok(response)
}

fn update(
    root: &Path,
    scope: &Scope,
    operation: Operation,
    entry: Option<Entry>,
    key: impl FnOnce(bool) -> Result<[u8; 32]>,
) -> Result<Vec<Entry>> {
    private_directory(root)?;
    // Hold a process-independent lock across key creation and the atomic update.
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(root.join("history.lock"))?;
    lock.lock()?;
    let path = root.join(format!("{}.enc", scope.0));
    let saved = match private_bytes(&path, MAX_FILE_BYTES) {
        Ok(bytes) => Some(bytes),
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == ErrorKind::NotFound) =>
        {
            None
        }
        Err(error) => return Err(error),
    };
    if matches!(operation, Operation::Clear) {
        if saved.is_some() {
            fs::remove_file(path)?;
        }
        return Ok(Vec::new());
    }
    if saved.is_none() && entry.is_none() {
        return Ok(Vec::new());
    }
    let key = key(saved.is_some())?;
    let mut entries = match saved {
        Some(bytes) => decode(&key, scope, &bytes)?,
        None => Vec::new(),
    };
    match (entry, operation) {
        (Some(entry), _) => {
            entries.insert(0, entry);
            entries.truncate(MAX_ENTRIES);
            atomic_bytes(&path, &encode(&key, scope, &entries)?)?;
            return Ok(Vec::new());
        }
        (None, Operation::Remove(id)) => {
            entries.retain(|entry| entry.id != id);
            atomic_bytes(&path, &encode(&key, scope, &entries)?)?;
        }
        _ => {}
    }
    Ok(entries)
}

fn master_key(root: &Path, existing_file: bool) -> Result<[u8; 32]> {
    let canonical = root.canonicalize()?;
    let hash = Sha256::digest(canonical.to_string_lossy().as_bytes());
    let entry = keyring::Entry::new(
        &format!("tiny-shell.command-history.{}", hex::encode(hash)),
        "history-key",
    )?;
    match entry.get_secret() {
        Ok(bytes) => bytes
            .try_into()
            .map_err(|_| anyhow!("command history key invalid")),
        Err(keyring::Error::NoEntry) if !existing_file => {
            // A missing credential must never silently replace the key for other histories.
            for item in fs::read_dir(root)? {
                ensure!(
                    item?.path().extension().is_none_or(|ext| ext != "enc"),
                    "command history key missing"
                );
            }
            let mut key = [0; 32];
            OsRng.fill_bytes(&mut key);
            entry.set_secret(&key)?;
            Ok(key)
        }
        Err(error) => Err(error.into()),
    }
}

fn encode(key: &[u8; 32], scope: &Scope, entries: &[Entry]) -> Result<Vec<u8>> {
    let mut nonce = [0; 24];
    OsRng.fill_bytes(&mut nonce);
    let bytes = serde_json::to_vec(entries)?;
    let encrypted = XChaCha20Poly1305::new(key.into())
        .encrypt(
            XNonce::from_slice(&nonce),
            Payload {
                msg: &bytes,
                aad: scope.0.as_bytes(),
            },
        )
        .map_err(|_| anyhow!("could not encrypt command history"))?;
    let mut file = HEADER.to_vec();
    file.extend(nonce);
    file.extend(encrypted);
    Ok(file)
}

fn decode(key: &[u8; 32], scope: &Scope, file: &[u8]) -> Result<Vec<Entry>> {
    ensure!(
        file.starts_with(HEADER) && file.len() >= 44,
        "invalid command history file"
    );
    let bytes = XChaCha20Poly1305::new(key.into())
        .decrypt(
            XNonce::from_slice(&file[4..28]),
            Payload {
                msg: &file[28..],
                aad: scope.0.as_bytes(),
            },
        )
        .map_err(|_| anyhow!("could not decrypt command history"))?;
    Ok(serde_json::from_slice(&bytes)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_commands_are_encrypted_and_bound_to_the_connection() -> Result<()> {
        let key = [5; 32];
        let scope = Scope("first".into());
        let entries = [entry("printf 'private string'")];
        let bytes = encode(&key, &scope, &entries)?;
        assert!(!String::from_utf8_lossy(&bytes).contains("private string"));
        assert_eq!(decode(&key, &scope, &bytes)?[0].id, entries[0].id);
        assert!(decode(&key, &Scope("second".into()), &bytes).is_err());
        Ok(())
    }

    fn entry(command: &str) -> Entry {
        Entry {
            id: Uuid::new_v4(),
            command: command.into(),
            recorded_at: Utc::now(),
        }
    }

    #[test]
    fn reopening_and_removing_records_preserve_connection_scope() -> Result<()> {
        let root = std::env::temp_dir().join(format!("tiny-shell-history-{}", Uuid::new_v4()));
        let a = Scope("a".into());
        let b = Scope("b".into());
        let first = entry("pwd");
        let first_id = first.id;
        let run = |scope, op, entry| update(&root, scope, op, entry, |_| Ok([9; 32]));

        let result = (|| {
            run(&a, Operation::List, Some(first))?;
            run(&b, Operation::List, Some(entry("ls")))?;
            run(&a, Operation::List, Some(entry("whoami")))?;
            let reopened = run(&a, Operation::List, None)?;
            assert_eq!(reopened[0].command, "whoami");
            assert_eq!(reopened[1].id, first_id);
            assert_eq!(run(&a, Operation::Remove(first_id), None)?.len(), 1);
            run(&a, Operation::Clear, None)?;
            assert!(run(&a, Operation::List, None)?.is_empty());
            assert_eq!(run(&b, Operation::List, None)?[0].command, "ls");
            Ok(())
        })();
        fs::remove_dir_all(root)?;
        result
    }
}
