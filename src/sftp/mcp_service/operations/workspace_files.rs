//! Workspace sources and destinations participate in the same preflight,
//! durable backup, approval, and verified-step journal as remote files.
use super::*;
use tiny_shell_mcp::contracts::{Direction, TransferFile, WriteLocalFile};
use workspace::{Root, blocking};

pub(super) async fn root<'a>(plan: &'a mut Plan, disk: &Disk) -> Result<&'a Root> {
    if plan.workspace.is_none() {
        plan.workspace = Some(local(disk, Disk::workspace).await?);
    }
    plan.workspace.as_ref().ok_or_else(conflict)
}

fn metadata(meta: &std::fs::Metadata, hash: String) -> Stamp {
    #[cfg(unix)]
    let permissions = {
        use std::os::unix::fs::PermissionsExt as _;
        Some(meta.permissions().mode() & 0o777)
    };
    #[cfg(windows)]
    let permissions = None;
    Stamp {
        dir: false,
        size: meta.len(),
        hash,
        permissions,
        modified: meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|d| u32::try_from(d.as_secs()).ok()),
    }
}
pub(super) async fn stamp(root: &Root, path: &str, limit: u64) -> Result<Option<Stamp>> {
    let Some(mut file) = root.optional(path).await? else {
        return Ok(None);
    };
    let meta = file.metadata().await.map_err(io_error)?;
    if meta.len() > limit {
        return Err(Failure::new("BACKUP_FILE_LIMIT"));
    }
    let (hash, size) = transfer::copy_hash(&mut file, &mut tokio::io::sink(), meta.len()).await?;
    if size != meta.len() {
        return Err(conflict());
    }
    Ok(Some(metadata(&meta, hash)))
}
async fn local_text(root: &Root, path: &str) -> Result<(RemoteTextFile, Stamp)> {
    let file = root.reader(path).await?;
    let meta = file.metadata().await.map_err(io_error)?;
    if meta.len() > MAX_TEXT as u64 {
        return Err(Failure::new("FILE_LIMIT"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_TEXT as u64 + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(io_error)?;
    if bytes.len() as u64 != meta.len() {
        return Err(conflict());
    }
    let stamp = metadata(&meta, hex::encode(Sha256::digest(&bytes)));
    let file = text_file::decode_remote_text(bytes, stamp.modified, stamp.permissions)
        .map_err(|_| Failure::new("UNSUPPORTED_ENCODING"))?;
    if file.content.contains('\0') {
        return Err(Failure::new("UNSUPPORTED_ENCODING"));
    }
    Ok((file, stamp))
}
async fn remote_stamp(conn: &Connection, path: &str, limit: u64) -> Result<Option<Stamp>> {
    let current = transfer::stamp(&conn.sftp, path, limit).await?;
    if current.as_ref().is_some_and(|s| s.dir) {
        return Err(Failure::new("NOT_A_FILE"));
    }
    Ok(current)
}
async fn compare(
    conn: &Connection,
    root: &Root,
    local_path: &str,
    remote_path: &str,
) -> Result<Value> {
    let a = stamp(root, local_path, u64::MAX)
        .await?
        .ok_or_else(|| Failure::new("FILE_NOT_FOUND"))?;
    let b = remote_stamp(conn, remote_path, u64::MAX)
        .await?
        .ok_or_else(|| Failure::new("FILE_NOT_FOUND"))?;
    let mut result = json!({"equal":a.hash==b.hash,"local_version":a.version(),"remote_version":b.version(),
        "local_size":a.size,"remote_size":b.size,"local_sha256":a.hash,"remote_sha256":b.hash});
    if a.hash != b.hash
        && a.size.max(b.size) <= MAX_TEXT as u64
        && let Ok((left, current)) = local_text(root, local_path).await
    {
        no_links(&conn.sftp, remote_path, false).await?;
        if let Ok(right) = read(&conn.sftp, remote_path).await {
            if current != a || revision(&right) != b.version() {
                return Err(conflict());
            }
            let text = diff(&left.content, &right.content);
            let mut end = text.floor_char_boundary(text.len().min(32 * 1024));
            while json!(&text[..end]).to_string().len() > 48000 {
                end = text.floor_char_boundary(end / 2);
            }
            result["diff"] = (&text[..end]).into();
            result["diff_truncated"] = (end < text.len()).into();
        }
    }
    Ok(result)
}
pub(in crate::sftp::mcp_service) async fn query(
    remote: &McpRemote,
    conn: &Connection,
    call: &Call,
) -> Result<Value> {
    let root = remote.backups.workspace().await?;
    let result = match call {
        Call::ReadLocalFile(p) => {
            let (file, stamp) = local_text(&root, &p.path).await?;
            json!({"content":file.content,"version":stamp.version(),"size":stamp.size,
                "encoding":file.format.encoding.label(),"line_ending":format!("{:?}",file.format.line_ending)})
        }
        Call::ListLocalDirectory(p) => {
            let root = root.clone();
            let p = p.clone();
            blocking(move || root.list(&p)).await?
        }
        Call::CompareFiles(p) => compare(conn, &root, &p.local_path, &p.remote_path).await?,
        _ => return Err(Failure::new("INVALID_ARGUMENT")),
    };
    if result.to_string().len() > MAX_OUTPUT - 4096 {
        return Err(Failure::new("OUTPUT_LIMIT"));
    }
    if remote.backups.workspace().await?.generation != root.generation {
        return Err(Failure::new("WORKSPACE_CHANGED"));
    }
    Ok(result)
}

fn destination(mode: &WriteMode, version: Option<&str>, before: Option<&Stamp>) -> Result<()> {
    match (mode, version, before) {
        (WriteMode::Create, None, None) => Ok(()),
        (WriteMode::Update, Some(token), Some(before)) if token == before.version() => Ok(()),
        _ => Err(conflict()),
    }
}
async fn generate(root: &Root, p: &WriteLocalFile, limit: u64) -> Result<(Step, Value)> {
    let before = stamp(root, &p.path, limit).await?;
    destination(&p.mode, p.expected_version.as_deref(), before.as_ref())?;
    let content = p.content.replace("\r\n", "\n");
    let (old, bytes) = if let Some(current) = &before {
        let (file, stamp) = local_text(root, &p.path).await?;
        if &stamp != current {
            return Err(conflict());
        }
        let encode = |text: &str| {
            text_file::encode_remote_text(text, file.format)
                .map_err(|_| Failure::new("UNSUPPORTED_ENCODING"))
        };
        if encode(&file.content)? != file.source_bytes {
            return Err(Failure::new("UNSUPPORTED_ENCODING"));
        }
        (file.content, encode(&content)?)
    } else {
        (String::new(), content.as_bytes().to_vec())
    };
    if bytes.len() > MAX_TEXT {
        return Err(Failure::new("FILE_LIMIT"));
    }
    let after = Stamp {
        dir: false,
        size: bytes.len() as u64,
        hash: hex::encode(Sha256::digest(&bytes)),
        permissions: before.as_ref().and_then(|s| s.permissions),
        modified: None,
    };
    let mut step = Step::new(&p.path, before, Some(after), Input::Generated(bytes));
    step.change.workspace = Some(root.id.clone());
    Ok((
        step,
        json!({"old_content":old,"new_content":content,"diff":diff(&old,&content)}),
    ))
}

async fn transfer_text(
    conn: &Connection,
    root: &Root,
    p: &TransferFile,
    is_local: bool,
    expected: &Stamp,
) -> Result<Option<String>> {
    let result = if is_local {
        local_text(root, &p.local_path)
            .await
            .map(|(file, stamp)| (file.content, stamp.hash))
    } else {
        no_links(&conn.sftp, &p.remote_path, false).await?;
        read(&conn.sftp, &p.remote_path)
            .await
            .map(|file| (file.content, file.revision.sha256))
    };
    match result {
        Ok((content, hash)) if hash == expected.hash => Ok(Some(content)),
        Ok(_) => Err(conflict()),
        Err(e) if e.code == "UNSUPPORTED_ENCODING" => Ok(None),
        Err(e) => Err(e),
    }
}
async fn transfer_plan(
    conn: &Connection,
    root: &Root,
    p: &TransferFile,
    parents: &batch::Prepared,
    limit: u64,
) -> Result<(Step, Value)> {
    let upload = p.direction == Direction::Upload;
    let source_path = if upload {
        &p.local_path
    } else {
        &p.remote_path
    };
    let generated = parents.text.get(source_path);
    let source = match generated {
        Some((stamp, _)) => stamp.clone(),
        None if upload => stamp(root, &p.local_path, u64::MAX)
            .await?
            .ok_or_else(|| Failure::new("FILE_NOT_FOUND"))?,
        None => remote_stamp(conn, &p.remote_path, u64::MAX)
            .await?
            .ok_or_else(|| Failure::new("FILE_NOT_FOUND"))?,
    };
    let (path, before, input) = if upload {
        let before = if p.mode == WriteMode::Create {
            batch::new_target(&conn.sftp, &p.remote_path, parents).await?;
            None
        } else {
            remote_stamp(conn, &p.remote_path, limit).await?
        };
        (
            &p.remote_path,
            before,
            Input::Upload(root.clone(), p.local_path.clone()),
        )
    } else {
        (
            &p.local_path,
            stamp(root, &p.local_path, limit).await?,
            Input::Remote(p.remote_path.clone()),
        )
    };
    destination(&p.mode, p.expected_version.as_deref(), before.as_ref())?;
    let after = Stamp {
        dir: false,
        size: source.size,
        hash: source.hash.clone(),
        permissions: before.as_ref().and_then(|s| s.permissions).or(if upload {
            Some(0o100600)
        } else {
            None
        }),
        modified: None,
    };
    let mut preview = json!({"direction":p.direction,"local_path":p.local_path,"remote_path":p.remote_path,
        "bytes":source.size,"sha256":source.hash,"overwrite":before.is_some()});
    // A transfer can be binary. Always bind its digest and byte count; include
    // an exact text diff when decoding both sides is safe.
    if source.size <= MAX_TEXT as u64 && before.as_ref().is_none_or(|s| s.size <= MAX_TEXT as u64) {
        let after_text = match generated {
            Some((_, text)) => Some(text.clone()),
            None => transfer_text(conn, root, p, upload, &source).await?,
        };
        let before_text = match &before {
            Some(original) => transfer_text(conn, root, p, !upload, original).await?,
            None => Some(String::new()),
        };
        if let (Some(old), Some(new)) = (before_text, after_text) {
            preview["diff"] = diff(&old, &new).into();
        }
    }
    let mut step = Step::new(path, before, Some(after), input);
    if !upload {
        step.change.workspace = Some(root.id.clone());
    }
    Ok((step, preview))
}
pub(super) async fn prepare(
    conn: &Connection,
    disk: &Disk,
    call: &Call,
    parents: &batch::Prepared,
    plan: &mut Plan,
) -> Result<()> {
    let root = root(plan, disk).await?;
    let limit = disk.settings.file_limit();
    let (step, preview) = match call {
        Call::WriteLocalFile(p) => generate(root, p, limit).await?,
        Call::TransferFile(p) => transfer_plan(conn, root, p, parents, limit).await?,
        _ => return Err(Failure::new("INVALID_ARGUMENT")),
    };
    plan.steps.push(step);
    plan.preview = preview;
    Ok(())
}

pub(super) async fn backup(
    root: &Root,
    entry: &Change,
    path: PathBuf,
    cancel: &mut watch::Receiver<bool>,
) -> Result<()> {
    if entry.workspace.as_ref() != Some(&root.id) {
        return Err(Failure::new("WORKSPACE_CHANGED"));
    }
    let input = root.reader(&entry.path).await?;
    transfer::backup_reader(input, path, entry.original().ok_or_else(conflict)?, cancel).await
}

async fn write_staged(
    conn: &Connection,
    step: &Step,
    want: &Stamp,
    output: &mut tokio::fs::File,
) -> Result<()> {
    let (hash, size) = match &step.input {
        Input::Generated(bytes) => {
            let mut input = &bytes[..];
            transfer::copy_hash(&mut input, output, want.size).await?
        }
        Input::Remote(path) => {
            no_links(&conn.sftp, path, false).await?;
            let mut input = conn.sftp.open(path).await.map_err(io_error)?;
            transfer::copy_hash(&mut input, output, want.size).await?
        }
        Input::Local(path) => {
            let mut input = transfer::local_file(path, false).await?;
            transfer::copy_hash(&mut input, output, want.size).await?
        }
        _ => return Err(Failure::new("INVALID_ARGUMENT")),
    };
    if hash != want.hash || size != want.size {
        return Err(conflict());
    }
    #[cfg(unix)]
    if let Some(mode) = want.permissions {
        use std::os::unix::fs::PermissionsExt as _;
        output
            .set_permissions(std::fs::Permissions::from_mode(mode & 0o777))
            .await
            .map_err(io_error)?;
    }
    output.sync_all().await.map_err(io_error)
}

pub(super) async fn apply(
    conn: &Connection,
    root: &Root,
    step: &Step,
    cancel: &watch::Receiver<bool>,
) -> Result<Option<Stamp>> {
    let change = &step.change;
    if change.workspace.as_ref() != Some(&root.id) {
        return Err(Failure::new("WORKSPACE_CHANGED"));
    }
    let path = change.path.clone();
    cancelled(cancel)?;
    let staged = if let Some(want) = &change.after {
        let dest = root.clone();
        let (writer, file) = blocking(move || dest.stage(&path)).await?;
        let mut output = tokio::fs::File::from_std(file);
        interruptible(cancel, write_staged(conn, step, want, &mut output)).await?;
        drop(output);
        let (writer, file) = blocking(move || {
            let file = writer.reader()?;
            Ok((writer, file))
        })
        .await?;
        let mut file = tokio::fs::File::from_std(file);
        let verified = interruptible(
            cancel,
            transfer::copy_hash(&mut file, &mut tokio::io::sink(), want.size),
        )
        .await;
        // Tokio can still own an in-flight read after cancellation. Release
        // the non-delete-sharing Windows handle before Staged tries cleanup.
        drop(file.into_std().await);
        let (hash, size) = verified?;
        if hash != want.hash || size != want.size {
            return Err(conflict());
        }
        Some(writer)
    } else {
        None
    };
    if interruptible(cancel, stamp(root, &change.path, u64::MAX)).await? != change.before {
        return Err(conflict());
    }
    cancelled(cancel)?;
    // Publication is a short, non-cancellable rename. Always check the actual
    // result after this point even if the user stopped the rest of the plan.
    if let Some(writer) = staged {
        let replace = change.before.is_some();
        blocking(move || writer.publish(replace)).await?;
    } else {
        let path = change.path.clone();
        let root = root.clone();
        blocking(move || root.remove(&path)).await?;
    }
    let saved = stamp(root, &change.path, u64::MAX)
        .await
        .map_err(|_| unknown())?;
    match (&change.after, &saved) {
        (Some(want), Some(got)) if want.size == got.size && want.hash == got.hash => Ok(saved),
        (None, None) => Ok(None),
        _ => Err(unknown()),
    }
}
