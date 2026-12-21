use super::*;
use std::path::Path;
use tokio::io::{AsyncRead, AsyncWrite};

impl Stamp {
    pub(super) fn version(&self) -> String {
        hex::encode(Sha256::digest(
            format!("{}:{:?}:{:?}", self.hash, self.modified, self.permissions).as_bytes(),
        ))
    }
}

pub(super) async fn copy_hash(
    reader: &mut (impl AsyncRead + Unpin),
    writer: &mut (impl AsyncWrite + Unpin),
    limit: u64,
) -> Result<(String, u64)> {
    let mut hasher = Sha256::new();
    let mut bytes = 0u64;
    let mut buf = vec![0; 64 * 1024];
    loop {
        let n = reader.read(&mut buf).await.map_err(io_error)?;
        if n == 0 {
            break;
        }
        bytes += n as u64;
        if bytes > limit {
            return Err(Failure::new("BACKUP_FILE_LIMIT"));
        }
        hasher.update(&buf[..n]);
        writer.write_all(&buf[..n]).await.map_err(io_error)?;
    }
    writer.flush().await.map_err(io_error)?;
    Ok((hex::encode(hasher.finalize()), bytes))
}

pub(super) async fn stamp(sftp: &SftpSession, path: &str, limit: u64) -> Result<Option<Stamp>> {
    no_links(sftp, parent(path), false).await?;
    let Some(meta) = stat(sftp, path).await? else {
        return Ok(None);
    };
    if query::kind(&meta) == "directory" {
        return Ok(Some(directory(meta.permissions)));
    }
    if meta.size.is_some_and(|s| s > limit) {
        return Err(Failure::new("BACKUP_FILE_LIMIT"));
    }
    let mut file = sftp.open(path).await.map_err(io_error)?;
    let (hash, size) = copy_hash(
        &mut file,
        &mut tokio::io::sink(),
        meta.size.unwrap_or(limit),
    )
    .await?;
    if meta.size.is_some_and(|n| n != size) {
        return Err(conflict());
    }
    Ok(Some(Stamp {
        dir: false,
        size,
        hash,
        modified: meta.mtime,
        permissions: meta.permissions,
    }))
}

pub(super) async fn local_file(path: &Path, write: bool) -> Result<tokio::fs::File> {
    let meta = tokio::fs::symlink_metadata(path)
        .await
        .map_err(|_| Failure::new("BACKUP_MISSING"))?;
    if !meta.is_file() {
        return Err(Failure::new("BACKUP_INTEGRITY"));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        if meta.file_attributes() & 0x400 != 0 {
            return Err(Failure::new("BACKUP_INTEGRITY"));
        }
    }
    tokio::fs::OpenOptions::new()
        .read(!write)
        .write(write)
        .open(path)
        .await
        .map_err(|_| Failure::new("BACKUP_IO"))
}
pub(super) async fn verify(path: &Path, expected: &Stamp) -> Result<()> {
    let mut file = local_file(path, false).await?;
    let (hash, size) = copy_hash(&mut file, &mut tokio::io::sink(), expected.size)
        .await
        .map_err(|_| Failure::new("BACKUP_INTEGRITY"))?;
    if hash != expected.hash || size != expected.size {
        return Err(Failure::new("BACKUP_INTEGRITY"));
    }
    Ok(())
}

pub(super) async fn backup(
    sftp: &SftpSession,
    src: &str,
    path: PathBuf,
    expected: &Stamp,
    cancel: &mut watch::Receiver<bool>,
) -> Result<()> {
    no_links(sftp, src, false).await?;
    let file = sftp.open(src).await.map_err(io_error)?;
    backup_reader(file, path, expected, cancel).await
}

pub(super) async fn backup_reader(
    mut file: impl AsyncRead + Unpin,
    path: PathBuf,
    expected: &Stamp,
    cancel: &mut watch::Receiver<bool>,
) -> Result<()> {
    let path = tokio::task::spawn_blocking(move || {
        tiny_shell_mcp::storage::atomic_bytes(&path, &[]).map_err(|_| Failure::new("BACKUP_IO"))?;
        Ok::<_, Failure>(path)
    })
    .await
    .map_err(io_error)??;
    let mut output = local_file(&path, true).await?;
    cancelled(cancel)?;
    let (hash, size) = tokio::select! {
        result=copy_hash(&mut file, &mut output, expected.size)=>result.map_err(|_|Failure::new("BACKUP_IO"))?,
        _=cancel.changed()=>return Err(Failure::new("CANCELLED")),
    };
    if hash != expected.hash || size != expected.size {
        return Err(conflict());
    }
    output
        .sync_all()
        .await
        .map_err(|_| Failure::new("BACKUP_IO"))?;
    drop(output);
    interruptible(cancel, verify(&path, expected)).await
}

async fn write_text(
    sftp: &SftpSession,
    p: &WriteFile,
    cancel: &watch::Receiver<bool>,
) -> Result<()> {
    no_links(sftp, &p.path, p.mode == WriteMode::Create).await?;
    cancelled(cancel)?;
    if p.mode == WriteMode::Create {
        let content = p.content.replace("\r\n", "\n");
        let mut file = sftp
            .open_with_flags(
                &p.path,
                OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE,
            )
            .await
            .map_err(|_| Failure::new("FILE_CONFLICT"))?;
        file.write_all(content.as_bytes())
            .await
            .map_err(|_| Failure::new("OUTCOME_UNKNOWN"))?;
        file.flush()
            .await
            .map_err(|_| Failure::new("OUTCOME_UNKNOWN"))?;
        drop(file);
    } else {
        let file = read(sftp, &p.path).await?;
        if p.expected_version.as_deref() != Some(&revision(&file)) {
            return Err(Failure::new("FILE_CONFLICT"));
        }
        let bytes = text_file::encode_remote_text(&p.content, file.format)
            .map_err(|_| Failure::new("UNSUPPORTED_ENCODING"))?;
        if bytes.len() > MAX_TEXT {
            return Err(Failure::new("FILE_LIMIT"));
        }
        let save = RemoteTextSave {
            remote_path: p.path.clone(),
            content: p.content.clone(),
            format: file.format,
            expected_revision: file.revision,
            force: false,
        };
        cancelled(cancel)?;
        // Do not abort during replacement: existing save performs rollback and read-back validation.
        match text_file::save_remote_text_file_limited(sftp, save, MAX_TEXT as u64, true)
            .await
            .map_err(|_| Failure::new("OUTCOME_UNKNOWN"))?
        {
            SaveRemoteTextOutcome::Conflict(_) => {
                return Err(Failure::new("FILE_CONFLICT"));
            }
            SaveRemoteTextOutcome::Saved(_) => {}
        }
    }
    let file = read(sftp, &p.path)
        .await
        .map_err(|_| Failure::new("OUTCOME_UNKNOWN"))?;
    if file.content != p.content.replace("\r\n", "\n") {
        return Err(Failure::new("OUTCOME_UNKNOWN"));
    }

    Ok(())
}

// Upload to a unique sibling first. The source may have changed since preview;
// verify the staged bytes and destination again before publishing them.
async fn upload(
    sftp: &SftpSession,
    step: &Step,
    expected: &Stamp,
    cancel: &watch::Receiver<bool>,
) -> Result<()> {
    let path = &step.change.path;
    let id = uuid::Uuid::new_v4();
    let temp = format!("{path}.tiny-shell-{id}.tmp");
    let backup = format!("{path}.tiny-shell-{id}.bak");
    // Only publish the final mode after streaming and verifying the content.
    let mut attrs = FileAttributes::empty();
    attrs.permissions = Some(0o600);
    let mut dst = sftp
        .open_with_flags_and_attributes(
            &temp,
            OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE,
            attrs,
        )
        .await
        .map_err(io_error)?;
    let staged = async {
        cancelled(cancel)?;
        let spool = async {
            match &step.input {
                Input::Upload(root, path) => {
                    let mut src = root.reader(path).await?;
                    copy_hash(&mut src, &mut dst, expected.size).await
                }
                Input::Local(path) => {
                    let mut src = local_file(path, false).await?;
                    copy_hash(&mut src, &mut dst, expected.size).await
                }
                Input::Remote(path) => {
                    no_links(sftp, path, false).await?;
                    let mut src = sftp.open(path.as_str()).await.map_err(io_error)?;
                    copy_hash(&mut src, &mut dst, expected.size).await
                }
                _ => Err(Failure::new("INVALID_ARGUMENT")),
            }
        };
        let (hash, size) = interruptible(cancel, spool).await?;
        if hash != expected.hash || size != expected.size {
            return Err(conflict());
        }
        dst.sync_all().await.map_err(io_error)?;
        drop(dst);
        let written = interruptible(cancel, stamp(sftp, &temp, expected.size))
            .await?
            .ok_or_else(conflict)?;
        if written.hash != expected.hash {
            return Err(conflict());
        }
        let current = interruptible(cancel, stamp(sftp, path, u64::MAX)).await?;
        if current != step.change.before {
            return Err(conflict());
        }
        cancelled(cancel)?;
        set_mode(sftp, &temp, expected.permissions).await?;
        cancelled(cancel)?;
        if current.is_some() {
            text_file::replace_remote_file(sftp, path, &temp, &backup)
                .await
                .map_err(|_| unknown())?;
        } else {
            sftp.rename(temp.as_str(), path.as_str())
                .await
                .map_err(|_| unknown())?;
        }
        Ok(())
    }
    .await;
    if staged.is_err() {
        let _ = sftp.remove_file(temp).await;
    }
    staged
}

async fn set_mode(sftp: &SftpSession, path: &str, permissions: Option<u32>) -> Result<()> {
    if let Some(permissions) = permissions {
        let mut meta = FileAttributes::empty();
        // Never propagate setuid or setgid via a copied file.
        meta.permissions = Some(permissions & !0o6000);
        sftp.set_metadata(path, meta).await.map_err(io_error)?;
    }
    Ok(())
}

pub(super) async fn actual(
    conn: &Connection,
    change: &Change,
    after: bool,
) -> Result<Option<Stamp>> {
    let path = if after {
        change.moved_to.as_deref().unwrap_or(&change.path)
    } else {
        &change.path
    };
    if change.moved_to.is_some() {
        let nodes = tree(conn, path, u64::MAX, u64::MAX).await?;
        Ok(Some(tree_stamp(path, &nodes)?))
    } else {
        stamp(&conn.sftp, path, u64::MAX).await
    }
}

pub(super) async fn apply(
    conn: &Connection,
    step: &Step,
    cancel: &watch::Receiver<bool>,
) -> Result<Option<Stamp>> {
    let sftp = &conn.sftp;
    let change = &step.change;
    let path = change.path.as_str();
    let current = interruptible(cancel, actual(conn, change, false)).await?;
    if current != change.before {
        return Err(conflict());
    }
    cancelled(cancel)?;
    if let Some(dest) = &change.moved_to {
        empty_target(sftp, dest).await?;
        cancelled(cancel)?;
        sftp.rename(path, dest.as_str())
            .await
            .map_err(|_| unknown())?;
        if stat(sftp, path).await.map_err(|_| unknown())?.is_some() {
            return Err(unknown());
        }
    } else if let Some(after) = &change.after {
        if after.dir {
            sftp.create_dir(path).await.map_err(|_| unknown())?;
            set_mode(sftp, path, after.permissions)
                .await
                .map_err(|_| unknown())?;
        } else if let Input::Text(write) = &step.input {
            write_text(sftp, write, cancel).await?;
        } else {
            upload(sftp, step, after, cancel).await?;
        }
    } else if change.before.as_ref().is_some_and(|s| s.dir) {
        sftp.remove_dir(path).await.map_err(|_| unknown())?;
    } else {
        sftp.remove_file(path).await.map_err(|_| unknown())?;
    }
    let saved = actual(conn, change, true).await.map_err(|_| unknown())?;
    match (&change.after, &saved) {
        (Some(want), Some(got))
            if want.dir == got.dir && want.size == got.size && want.hash == got.hash =>
        {
            Ok(saved)
        }
        (None, None) => Ok(None),
        _ => Err(unknown()),
    }
}
