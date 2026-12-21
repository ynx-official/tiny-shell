//! Plan every file mutation against a concrete version, then verify the same
//! scope at execution. Never use shell commands as an SFTP fallback.
use super::backups::{Change, Disk, Manifest, Stamp};
use super::*;
use russh_sftp::protocol::{FileAttributes, StatusCode};
use std::path::PathBuf;
use tiny_shell_mcp::{
    audit::{Context, now_ms},
    contracts::{WriteFile, file_path},
    engine::Review,
};

mod batch;
mod diff;
use diff::diff;
mod recovery;
mod workspace_files;
pub(super) use workspace_files::query as workspace_query;
#[cfg(test)]
mod tests;
mod transfer;

const MAX_ITEMS: usize = 1024;
const MAX_PATHS: usize = 256 * 1024;
fn conflict() -> Failure {
    Failure::new("FILE_CONFLICT")
}
fn at_path(failure: Failure, path: &str) -> Failure {
    if failure.result.is_some() {
        failure
    } else {
        failure.with_result(json!({"stopped_at":path}))
    }
}
fn unknown() -> Failure {
    Failure::new("OUTCOME_UNKNOWN")
}
fn io_error(_: impl std::fmt::Display) -> Failure {
    Failure::new("FILE_ERROR")
}
fn cancelled(cancel: &watch::Receiver<bool>) -> Result<()> {
    if *cancel.borrow() {
        return Err(Failure::new("CANCELLED"));
    }
    Ok(())
}
/// Checks and staging may involve long reads. Only race cancellation while a
/// dropped future cannot leave the destination in an indeterminate state.
async fn interruptible<T>(
    signal: &watch::Receiver<bool>,
    work: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    let mut cancel = signal.clone();
    cancelled(&cancel)?;
    tokio::select! {
        biased;
        _=cancel.changed()=>Err(Failure::new("CANCELLED")),
        result=work=>result,
    }
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/')
        .map(|(p, _)| if p.is_empty() { "/" } else { p })
        .unwrap_or("/")
}
async fn stat(sftp: &SftpSession, path: &str) -> Result<Option<FileAttributes>> {
    match sftp.symlink_metadata(path).await {
        Ok(meta) if query::kind(&meta) == "symlink" => Err(Failure::new("SYMLINK_NOT_ALLOWED")),
        Ok(meta) if query::kind(&meta) == "other" => Err(Failure::new("UNSUPPORTED_FILE_TYPE")),
        Ok(meta) => Ok(Some(meta)),
        Err(russh_sftp::client::error::Error::Status(s))
            if s.status_code == StatusCode::NoSuchFile =>
        {
            Ok(None)
        }
        Err(e) => Err(io_error(e)),
    }
}
async fn empty_target(sftp: &SftpSession, path: &str) -> Result<()> {
    no_links(sftp, parent(path), false).await?;
    if stat(sftp, path).await?.is_some() {
        return Err(conflict());
    }
    Ok(())
}
fn replace_once(content: &str, old: &str, new: &str) -> Result<String> {
    if old.is_empty() {
        return Err(Failure::new("INVALID_ARGUMENT"));
    }
    let first = content
        .find(old)
        .ok_or_else(|| Failure::new("EDIT_NOT_FOUND"))?;
    if content.rfind(old) != Some(first) {
        return Err(Failure::new("EDIT_AMBIGUOUS"));
    }
    Ok(content.replacen(old, new, 1))
}
enum Input {
    None,
    Text(WriteFile),
    Remote(String),
    Local(PathBuf),
    Generated(Vec<u8>),
    Upload(workspace::Root, String),
}
struct Step {
    change: Change,
    input: Input,
}
impl Step {
    fn new(path: &str, before: Option<Stamp>, after: Option<Stamp>, input: Input) -> Self {
        Self {
            change: Change {
                path: path.to_string(),
                workspace: None,
                before,
                after,
                moved_to: None,
            },
            input,
        }
    }
}
struct Plan {
    steps: Vec<Step>,
    preview: Value,
    protected: Vec<String>,
    workspace: Option<workspace::Root>,
}
impl Plan {
    fn new() -> Self {
        Self {
            steps: Vec::new(),
            preview: json!({}),
            protected: Vec::new(),
            workspace: None,
        }
    }
    fn seal(&mut self) -> Result<()> {
        if self.steps.is_empty() {
            return Err(Failure::new("NO_CHANGES"));
        }
        let entries = self.steps.iter().map(|s| &s.change).collect::<Vec<_>>();
        let paths = entries.iter().map(|e| e.path.as_str()).collect::<Vec<_>>();
        if entries.len() > MAX_ITEMS || paths.iter().map(|p| p.len()).sum::<usize>() > MAX_PATHS {
            return Err(Failure::new("DIRECTORY_LIMIT"));
        }
        if let Some(root) = &self.workspace {
            self.preview["workspace_root"] = root.display().into();
            self.preview["workspace_generation"] = root.generation.clone().into();
        }
        let binding = self.workspace.as_ref().map(|r| (&r.id, &r.generation));
        self.preview["fingerprint"] = hex::encode(Sha256::digest(
            serde_json::to_vec(&(&entries, binding)).map_err(io_error)?,
        ))
        .into();
        self.preview["paths"] = json!(paths);
        self.preview["moves"] = json!(
            entries
                .iter()
                .filter_map(|c| c.moved_to.as_deref())
                .collect::<Vec<_>>()
        );
        if self.preview["restored_tasks"].is_array() {
            self.preview["actions"] = json!(
                entries
                    .iter()
                    .map(|entry| {
                        if entry.moved_to.is_some() {
                            "move"
                        } else if entry.after.is_none() {
                            "remove"
                        } else if entry.before.is_none() {
                            "create"
                        } else {
                            "replace"
                        }
                    })
                    .collect::<Vec<_>>()
            );
        }
        self.preview["backup_bytes"] = json!(
            entries
                .iter()
                .filter_map(|e| e.original())
                .map(|s| s.size)
                .sum::<u64>()
        );
        self.preview["backup_count"] =
            json!(entries.iter().filter(|e| e.original().is_some()).count());
        self.preview["count"] = entries.len().into();
        Ok(())
    }
}

fn directory(mode: Option<u32>) -> Stamp {
    Stamp {
        dir: true,
        size: 0,
        hash: String::new(),
        permissions: mode,
        modified: None,
    }
}

async fn text_plan(
    sftp: &SftpSession,
    call: &Call,
    plan: &mut Plan,
    parents: &batch::Prepared,
) -> Result<()> {
    let (path, create, version) = match call {
        Call::WriteFile(p) => (
            &p.path,
            p.mode == WriteMode::Create,
            p.expected_version.as_deref(),
        ),
        Call::EditFile(p) => (&p.path, false, Some(p.expected_version.as_str())),
        Call::AppendFile(p) => (&p.path, false, Some(p.expected_version.as_str())),
        _ => return Err(Failure::new("INVALID_ARGUMENT")),
    };
    let current = if create {
        batch::new_target(sftp, path, parents).await?;
        None
    } else {
        no_links(sftp, path, false).await?;
        let file = read(sftp, path).await?;
        if version != Some(revision(&file).as_str()) {
            return Err(conflict());
        }
        if text_file::encode_remote_text(&file.content, file.format).map_err(io_error)?
            != file.source_bytes
        {
            return Err(Failure::new("UNSUPPORTED_ENCODING"));
        }
        Some(file)
    };
    let old = current
        .as_ref()
        .map(|f| f.content.as_str())
        .unwrap_or_default();
    let content = match call {
        Call::WriteFile(p) => p.content.replace("\r\n", "\n"),
        Call::EditFile(p) => replace_once(
            old,
            &p.old_text.replace("\r\n", "\n"),
            &p.new_text.replace("\r\n", "\n"),
        )?,
        Call::AppendFile(p) => format!("{old}{}", p.content.replace("\r\n", "\n")),
        _ => return Err(Failure::new("INVALID_ARGUMENT")),
    };
    let bytes = match current.as_ref() {
        Some(file) => text_file::encode_remote_text(&content, file.format)
            .map_err(|_| Failure::new("UNSUPPORTED_ENCODING"))?,
        None => content.as_bytes().to_vec(),
    };
    if content.len() > MAX_TEXT || bytes.len() > MAX_TEXT {
        return Err(Failure::new("FILE_LIMIT"));
    }
    let before = current.as_ref().map(|file| Stamp {
        dir: false,
        hash: file.revision.sha256.clone(),
        size: file.revision.size,
        permissions: file.revision.permissions,
        modified: file.revision.modified,
    });
    let after = Stamp {
        dir: false,
        hash: hex::encode(Sha256::digest(&bytes)),
        size: bytes.len() as u64,
        permissions: before.as_ref().and_then(|s| s.permissions),
        modified: None,
    };
    plan.preview =
        json!({"old_content":old.to_string(),"new_content":content,"diff":diff(old,&content)});
    let write = WriteFile {
        session_id: call.session_id().unwrap_or_default().into(),
        request_id: call.request_id().unwrap_or_default().into(),
        path: path.clone(),
        content,
        mode: if create {
            WriteMode::Create
        } else {
            WriteMode::Update
        },
        expected_version: version.map(str::to_owned),
    };
    plan.steps
        .push(Step::new(path, before, Some(after), Input::Text(write)));
    Ok(())
}

async fn create_dirs(
    sftp: &SftpSession,
    path: &str,
    parents: bool,
    plan: &mut Plan,
    planned: &batch::Prepared,
) -> Result<()> {
    let mut missing = false;
    let mut prefix = String::new();
    for segment in path.split('/').filter(|s| !s.is_empty()) {
        prefix.push('/');
        prefix.push_str(segment);
        if planned.dirs.contains(&prefix) {
            if prefix == path {
                return Err(conflict());
            }
            continue;
        }
        if !missing {
            if let Some(meta) = stat(sftp, &prefix).await? {
                if query::kind(&meta) != "directory" || prefix == path {
                    return Err(conflict());
                }
                continue;
            }
            if !parents && prefix != path {
                return Err(Failure::new("PARENT_NOT_FOUND"));
            }
            missing = true;
        }
        plan.steps
            .push(Step::new(&prefix, None, Some(directory(None)), Input::None));
    }
    Ok(())
}

async fn tree(
    conn: &Connection,
    root: &str,
    limit: u64,
    file_limit: u64,
) -> Result<Vec<(String, Stamp)>> {
    let mut pending = vec![(root.to_owned(), 0usize)];
    let mut nodes = Vec::new();
    let mut path_bytes = root.len();
    let mut total = 0u64;
    while let Some((path, depth)) = pending.pop() {
        file_path(&path, false)?;
        let node = transfer::stamp(&conn.sftp, &path, file_limit)
            .await
            .map_err(|e| at_path(e, &path))?
            .ok_or_else(|| at_path(conflict(), &path))?;
        total = total
            .checked_add(node.size)
            .ok_or_else(|| Failure::new("DIRECTORY_LIMIT"))?;
        if total > limit {
            return Err(backups::capacity(total, limit));
        }
        if node.dir {
            let entries = query::entries(conn, &path)
                .await
                .map_err(|e| at_path(e, &path))?;
            if entries.windows(2).any(|w| w[0].filename == w[1].filename) {
                return Err(conflict());
            }
            for entry in entries.into_iter().rev() {
                let child = format!("{path}/{}", entry.filename);
                path_bytes += child.len();
                if nodes.len() + pending.len() + 1 >= MAX_ITEMS
                    || path_bytes > MAX_PATHS
                    || depth >= 32
                {
                    return Err(Failure::new("DIRECTORY_LIMIT"));
                }
                pending.push((child, depth + 1));
            }
        }
        nodes.push((path, node));
    }
    Ok(nodes)
}
fn tree_stamp(root: &str, nodes: &[(String, Stamp)]) -> Result<Stamp> {
    let mut top = nodes.first().ok_or_else(conflict)?.1.clone();
    if top.dir {
        let children = nodes
            .iter()
            .map(|(path, node)| (&path[root.len()..], node))
            .collect::<Vec<_>>();
        top.hash = hex::encode(Sha256::digest(
            serde_json::to_vec(&children).map_err(io_error)?,
        ));
        top.size = nodes.iter().map(|(_, node)| node.size).sum();
    }
    Ok(top)
}

async fn planning(conn: &Connection, call: &Call, target: &Target, disk: &Disk) -> Result<Plan> {
    if let Call::ApplyFileChanges(batch) = call {
        return batch::prepare(conn, target, disk, batch).await;
    }
    leaf(conn, call, target, disk, &batch::Prepared::default()).await
}

async fn leaf(
    conn: &Connection,
    call: &Call,
    target: &Target,
    disk: &Disk,
    parents: &batch::Prepared,
) -> Result<Plan> {
    let sftp = &conn.sftp;
    let mut plan = Plan::new();
    let cap = disk.settings.total_mb * 1_000_000;
    match call {
        Call::WriteFile(_) | Call::EditFile(_) | Call::AppendFile(_) => {
            text_plan(sftp, call, &mut plan, parents).await?
        }
        Call::CreateDirectory(p) => {
            create_dirs(
                sftp,
                p.path.trim_end_matches('/'),
                p.parents,
                &mut plan,
                parents,
            )
            .await?
        }
        Call::DeleteFile(p) => {
            let stamp = transfer::stamp(sftp, &p.path, disk.settings.file_limit())
                .await?
                .ok_or_else(conflict)?;
            if stamp.dir {
                return Err(Failure::new("NOT_A_FILE"));
            }
            if let Some(expected) = &p.expected_version
                && *expected != stamp.version()
            {
                return Err(conflict());
            }
            plan.steps
                .push(Step::new(&p.path, Some(stamp), None, Input::None));
        }
        Call::DeleteDirectory(p) => {
            let root = p.path.trim_end_matches('/');
            let nodes = if p.recursive {
                let nodes = tree(conn, root, cap, disk.settings.file_limit()).await?;
                if !nodes.first().is_some_and(|(_, s)| s.dir) {
                    return Err(Failure::new("NOT_A_DIRECTORY"));
                }
                nodes
            } else {
                no_links(sftp, parent(root), false).await?;
                let meta = stat(sftp, root).await?.ok_or_else(conflict)?;
                if query::kind(&meta) != "directory" {
                    return Err(Failure::new("NOT_A_DIRECTORY"));
                }
                if !query::entries(conn, root).await?.is_empty() {
                    return Err(Failure::new("DIRECTORY_NOT_EMPTY"));
                }
                vec![(root.to_owned(), directory(meta.permissions))]
            };
            plan.preview["directories"] = json!(nodes.iter().filter(|(_, n)| n.dir).count());
            for (path, stamp) in nodes.into_iter().rev() {
                plan.steps
                    .push(Step::new(&path, Some(stamp), None, Input::None));
            }
        }
        Call::CopyPath(p) | Call::MovePath(p) => {
            let source = p.source.trim_end_matches('/');
            let dest = p.destination.trim_end_matches('/');
            batch::new_target(sftp, dest, parents).await?;
            let nodes = tree(conn, source, u64::MAX, u64::MAX).await?;
            plan.preview["source"] = source.into();
            plan.preview["destination"] = dest.into();
            plan.preview["items"] = nodes.len().into();
            plan.preview["bytes"] = json!(nodes.iter().map(|(_, s)| s.size).sum::<u64>());
            plan.preview["directories"] = json!(nodes.iter().filter(|(_, s)| s.dir).count());
            if matches!(call, Call::MovePath(_)) {
                plan.preview["source_paths"] =
                    json!(nodes.iter().map(|(p, _)| p).collect::<Vec<_>>());
                let stamp = tree_stamp(source, &nodes)?;
                let mut step = Step::new(source, Some(stamp.clone()), Some(stamp), Input::None);
                step.change.moved_to = Some(dest.to_owned());
                plan.steps.push(step);
            } else {
                for (path, mut stamp) in nodes {
                    let output = format!("{dest}{}", &path[source.len()..]);
                    file_path(&output, false)?;
                    stamp.modified = None;
                    let input = if stamp.dir {
                        Input::None
                    } else {
                        Input::Remote(path)
                    };
                    plan.steps
                        .push(Step::new(&output, None, Some(stamp), input));
                }
            }
        }
        Call::WriteLocalFile(_) | Call::TransferFile(_) => {
            workspace_files::prepare(conn, disk, call, parents, &mut plan).await?
        }
        Call::RestoreFiles(p) => recovery::prepare(conn, disk, target, p, &mut plan).await?,
        _ => return Err(Failure::new("INVALID_ARGUMENT")),
    }
    plan.seal()?;
    Ok(plan)
}

pub(super) async fn preview(
    remote: &McpRemote,
    conn: &Connection,
    target: &Target,
    call: &Call,
) -> Result<Value> {
    let _lock = remote.backups.gate.lock().await;
    let disk = remote.backups.disk().await?;
    let plan = planning(conn, call, target, &disk).await?;
    Ok(plan.preview)
}

async fn local<T: Send + 'static>(
    disk: &Disk,
    action: impl FnOnce(&Disk) -> Result<T> + Send + 'static,
) -> Result<T> {
    let disk = disk.clone();
    tokio::task::spawn_blocking(move || action(&disk))
        .await
        .map_err(|_| Failure::new("BACKUP_IO"))?
}
async fn checkpoint(disk: &Disk, m: &Manifest) -> Result<()> {
    let record = m.clone();
    local(disk, move |d| d.save(&record)).await
}

async fn stage(
    disk: &Disk,
    conn: &Connection,
    m: &Manifest,
    workspace: Option<&workspace::Root>,
    cancel: &watch::Receiver<bool>,
    progress: &(dyn Fn(FileProgress) + Sync),
) -> Result<()> {
    let record = m.clone();
    let paths = local(disk, move |d| {
        record
            .entries
            .iter()
            .enumerate()
            .filter(|(_, c)| c.original().is_some())
            .map(|(i, _)| Ok((i, d.payload(&record, i)?)))
            .collect::<Result<Vec<_>>>()
    })
    .await?;
    let mut signal = cancel.clone();
    let total = paths.len();
    for (completed, (i, path)) in paths.into_iter().enumerate() {
        if completed.is_multiple_of(total.div_ceil(100)) {
            progress(FileProgress::BackingUp { completed, total });
        }
        cancelled(cancel)?;
        let change = &m.entries[i];
        if change.workspace.is_some() {
            workspace_files::backup(workspace.ok_or_else(conflict)?, change, path, &mut signal)
                .await
                .map_err(|e| at_path(e, &change.path))?;
            continue;
        }
        transfer::backup(
            &conn.sftp,
            &change.path,
            path,
            change.original().ok_or_else(conflict)?,
            &mut signal,
        )
        .await
        .map_err(|e| at_path(e, &change.path))?;
    }
    Ok(())
}

async fn validate_target(remote: &McpRemote, selected: &Target) -> Result<()> {
    let config = remote.config().await?;
    if !config.get(&selected.id).is_some_and(|s| {
        s.connection_type == ConnectionType::Ssh && target(s, &config).digest == selected.digest
    }) {
        return Err(Failure::new("CONNECTION_NOT_ALLOWED"));
    }
    Ok(())
}

pub(super) async fn commit(
    remote: &McpRemote,
    conn: &Connection,
    review: &Review,
    context: &Context,
    mut cancel: watch::Receiver<bool>,
    progress: &(dyn Fn(FileProgress) + Sync),
) -> Result<Value> {
    cancelled(&cancel)?;
    progress(FileProgress::Checking);
    let _lock = tokio::select! {
        lock=remote.backups.gate.lock()=>lock,
        _=cancel.changed()=>return Err(Failure::new("CANCELLED")),
    };
    let _saving = conn.write.lock().await;
    cancelled(&cancel)?;
    validate_target(remote, &review.target).await?;
    let disk = remote.backups.disk().await?;
    // An approval for a previous root must not even inspect files under the
    // newly selected root. The vault gate protects this binding until commit.
    if let Some(approved) = review.preview["workspace_generation"].as_str()
        && local(&disk, Disk::workspace).await?.generation != approved
    {
        return Err(Failure::new("WORKSPACE_CHANGED"));
    }
    let plan = interruptible(&cancel, planning(conn, &review.call, &review.target, &disk)).await?;
    if review.preview["fingerprint"] != plan.preview["fingerprint"] {
        return Err(conflict());
    }
    if matches!(review.call, Call::RestoreFiles(_))
        && plan.preview["original_client"].as_str() != Some(review.client.as_str())
    {
        return Err(Failure::new("CONNECTION_NOT_ALLOWED"));
    }
    let mut record = Manifest {
        task: review.id.clone(),
        group: context.turn_id.clone().unwrap_or_else(|| review.id.clone()),
        client: review.client.clone(),
        target: review.target.id.clone(),
        binding: disk.binding(&review.target)?,
        tool: review.call.name().to_owned(),
        time: now_ms(),
        completed: 0,
        finished: false,
        uncertain: false,
        entries: plan.steps.iter().map(|s| s.change.clone()).collect(),
    };
    cancelled(&cancel)?;
    let initial = record.clone();
    let protected = plan.protected.clone();
    local(&disk, move |d| d.begin(&initial, &protected)).await?;
    let staged = async {
        stage(
            &disk,
            conn,
            &record,
            plan.workspace.as_ref(),
            &cancel,
            progress,
        )
        .await?;
        cancelled(&cancel)?;
        progress(FileProgress::Verifying);
        // No item may be changed before the *entire* snapshot is durable.
        let check =
            interruptible(&cancel, planning(conn, &review.call, &review.target, &disk)).await?;
        if check.preview["fingerprint"] != review.preview["fingerprint"] {
            return Err(conflict());
        }
        let id = record.task.clone();
        let (verified, payloads) = local(&disk, move |d| {
            let m = d.load(&id)?;
            let payloads = m
                .entries
                .iter()
                .enumerate()
                .filter(|(_, c)| c.original().is_some())
                .map(|(i, _)| Ok((i, d.payload(&m, i)?)))
                .collect::<Result<Vec<_>>>()?;
            Ok((m, payloads))
        })
        .await?;
        if verified.entries != record.entries || verified.finished || verified.completed != 0 {
            return Err(Failure::new("BACKUP_INTEGRITY"));
        }
        // Earlier payloads may have been changed or removed during a long snapshot.
        for (i, path) in payloads {
            cancelled(&cancel)?;
            let entry = &record.entries[i];
            interruptible(
                &cancel,
                transfer::verify(&path, entry.original().ok_or_else(conflict)?),
            )
            .await
            .map_err(|e| at_path(e, &entry.path))?;
        }
        validate_target(remote, &review.target).await?;
        cancelled(&cancel)
    }
    .await;
    if let Err(failure) = staged {
        let task = record.task.clone();
        let _ = local(&disk, move |d| {
            let row = d.load(&task)?;
            if !row.finished && row.completed == 0 {
                d.remove(&row)?;
            }
            Ok(())
        })
        .await;
        return Err(failure);
    }
    if let Ok(mut pages) = conn.pages.lock() {
        pages.clear();
    }
    let mut failure = None;
    let mut journal_failed = false;
    for (i, step) in plan.steps.iter().enumerate() {
        if let Err(e) = cancelled(&cancel) {
            failure = Some(e);
            break;
        }
        let total = plan.steps.len();
        if i.is_multiple_of(total.div_ceil(100)) {
            progress(FileProgress::Applying {
                completed: i,
                total,
            });
        }
        let outcome = match (&step.change.workspace, &plan.workspace) {
            (Some(_), Some(root)) => workspace_files::apply(conn, root, step, &cancel).await,
            (Some(_), None) => Err(Failure::new("WORKSPACE_CHANGED")),
            (None, _) => transfer::apply(conn, step, &cancel).await,
        };
        match outcome {
            Ok(after) => {
                record.entries[i].after = after;
                record.completed += 1;
                if checkpoint(&disk, &record).await.is_err() {
                    // This write was verified. The next one never started.
                    journal_failed = true;
                    failure = Some(Failure::new("BACKUP_IO"));
                    break;
                }
            }
            Err(e) => {
                failure = Some(e);
                break;
            }
        }
    }
    record.uncertain = failure
        .as_ref()
        .is_some_and(|e| e.code == "OUTCOME_UNKNOWN");
    record.finished = true;
    record.time = now_ms();
    let remaining = record.entries.len().saturating_sub(record.completed);
    let unverified = usize::from(record.uncertain && remaining > 0);
    let failed = usize::from(
        remaining > 0
            && !journal_failed
            && !record.uncertain
            && failure.as_ref().is_some_and(|e| e.code != "CANCELLED"),
    );
    let mut result = json!({"completed":record.completed,"total":record.entries.len(),"uncertain":record.uncertain,
        "failed":failed,"unknown":unverified,"not_attempted":remaining-unverified-failed});
    if let Some(parts) = plan.preview["changes"].as_array() {
        result["changes"] = batch::outcomes(parts, &record, failed, unverified);
    }
    if checkpoint(&disk, &record).await.is_err() {
        result["uncertain"] = true.into();
        result["cause"] = "BACKUP_IO".into();
        return Err(unknown().with_result(result));
    }
    if matches!(review.call, Call::CreateDirectory(_)) {
        result["created"] = json!(
            record
                .entries
                .iter()
                .take(record.completed)
                .map(|entry| &entry.path)
                .collect::<Vec<_>>()
        );
    }
    if let Some(e) = failure {
        result["cause"] = e.code.clone().into();
        if let Some(item) = record
            .entries
            .get(record.completed.saturating_sub(usize::from(journal_failed)))
        {
            result["stopped_at"] = item.path.clone().into();
        }
        let error = if record.completed > 0 && !record.uncertain {
            Failure::new("PARTIAL_EXECUTION")
        } else {
            e
        };
        return Err(error.with_result(result));
    }
    if let [entry] = record.entries.as_slice()
        && let Some(after) = &entry.after
        && !after.dir
    {
        result["version"] = after.version().into();
        result["size"] = after.size.into();
    }
    Ok(result)
}
