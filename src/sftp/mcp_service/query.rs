use super::*;
use russh_sftp::protocol::{File, FileAttributes};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    time::Instant,
};
use tiny_shell_mcp::contracts::{ReadFile, file_path};

pub(super) fn kind(meta: &FileAttributes) -> &'static str {
    match meta.permissions.map(|p| p & 0o170000) {
        Some(0o100000) => "file",
        Some(0o040000) => "directory",
        Some(0o120000) => "symlink",
        _ => "other",
    }
}

pub(super) async fn entries(connection: &Connection, path: &str) -> Result<Vec<File>> {
    // High-level read_dir eagerly collects entries; a raw channel enforces our cap while reading.
    let channel = connection
        .ssh
        .channel_open_session()
        .await
        .map_err(|_| Failure::new("FILE_ERROR"))?;
    channel
        .request_subsystem(true, "sftp")
        .await
        .map_err(|_| Failure::new("SFTP_UNAVAILABLE"))?;
    let raw = russh_sftp::client::RawSftpSession::new(channel.into_stream());
    raw.init().await.map_err(|_| Failure::new("FILE_ERROR"))?;
    let directory = raw
        .opendir(path)
        .await
        .map_err(|_| Failure::new("FILE_ERROR"))?
        .handle;
    let mut entries = Vec::new();
    let mut size = 0;
    let result = async {
        loop {
            match raw.readdir(&directory).await {
                Ok(batch) => {
                    if batch.files.is_empty() {
                        return Err(Failure::new("DIRECTORY_LIMIT"));
                    }
                    for file in batch
                        .files
                        .into_iter()
                        .filter(|f| !matches!(f.filename.as_str(), "." | ".."))
                    {
                        if file.filename.is_empty()
                            || file.filename.contains(['/', '\\', '\0'])
                            || file.filename.chars().any(char::is_control)
                        {
                            return Err(Failure::new("INVALID_PATH"));
                        }
                        size += file.filename.len();
                        if entries.len() >= 10000 || size > MAX_OUTPUT {
                            return Err(Failure::new("DIRECTORY_LIMIT"));
                        }
                        entries.push(file);
                    }
                }
                Err(russh_sftp::client::error::Error::Status(status))
                    if status.status_code == russh_sftp::protocol::StatusCode::Eof =>
                {
                    break;
                }
                Err(_) => return Err(Failure::new("FILE_ERROR")),
            }
        }
        Ok(())
    }
    .await;
    let _ = raw.close(directory).await;
    let _ = raw.close_session();
    result?;
    entries.sort_by(|a, b| a.filename.cmp(&b.filename));

    Ok(entries)
}

pub(super) fn text_page(file: &RemoteTextFile, p: &ReadFile) -> Result<Value> {
    let mut result = json!({"encoding":file.format.encoding.label(),"line_ending":format!("{:?}",file.format.line_ending),"version":revision(file),"size":file.revision.size});
    if p.start_line.is_some() || p.end_line.is_some() {
        let first = p.start_line.unwrap_or(1);
        let last = p.end_line.unwrap_or(usize::MAX);
        let mut page = String::new();
        let mut end = None;
        let mut next = None;
        for (i, line) in file
            .content
            .split_inclusive('\n')
            .enumerate()
            .skip(first - 1)
        {
            if i >= last {
                next = Some(i + 1);
                break;
            }
            page.push_str(line);
            end = Some(i + 1);
        }
        result["start_line"] = first.into();
        result["end_line"] = json!(end);
        result["next_line"] = json!(next);
        result["partial"] = json!(first > 1 || next.is_some());
        result["content"] = page.into();
    } else {
        result["content"] = file.content.clone().into();
    }
    if result.to_string().len() > MAX_OUTPUT - 4096 {
        return Err(Failure::new("OUTPUT_LIMIT"));
    }
    Ok(result)
}

#[derive(Default)]
pub(super) struct Pages(HashMap<String, Page>);
struct Page {
    at: Instant,
    key: Value,
    hits: VecDeque<Value>,
    skipped: BTreeMap<&'static str, usize>,
    truncated: BTreeSet<&'static str>,
    bytes: usize,
}
impl Page {
    fn skip(&mut self, reason: &'static str) {
        *self.skipped.entry(reason).or_default() += 1;
    }
    fn push(&mut self, hit: Value) -> bool {
        self.bytes += hit.to_string().len() + 1;
        if self.bytes > MAX_OUTPUT || self.hits.len() >= 10000 {
            self.truncated.insert("output_limit");
            return false;
        }
        self.hits.push_back(hit);
        true
    }
}

impl Pages {
    pub(super) fn clear(&mut self) {
        self.0.clear();
    }
    fn resume(&mut self, cursor: &str, key: &Value) -> Result<Page> {
        if self
            .0
            .get(cursor)
            .is_none_or(|p| p.key != *key || p.at.elapsed() > Duration::from_secs(120))
        {
            return Err(Failure::new("INVALID_CURSOR"));
        }
        self.0
            .remove(cursor)
            .ok_or_else(|| Failure::new("INVALID_CURSOR"))
    }
    fn take(&mut self, mut page: Page, limit: usize) -> Value {
        let mut rows = Vec::new();
        let mut bytes = 0;
        while let Some(row) = page.hits.front() {
            bytes += row.to_string().len() + 1;
            if !rows.is_empty() && (bytes > 48 * 1024 || rows.len() >= limit) {
                break;
            }
            if let Some(row) = page.hits.pop_front() {
                rows.push(row);
            }
        }
        let mut result = json!({"entries":rows,"skipped":page.skipped.values().sum::<usize>(),
            "skip_reasons":page.skipped,"truncated":!page.truncated.is_empty(),
            "truncation_reasons":page.truncated,"next_cursor":null});
        if !page.hits.is_empty() {
            self.0
                .retain(|_, p| p.at.elapsed() < Duration::from_secs(120));
            if self.0.len() >= 4
                && let Some(oldest) = self
                    .0
                    .iter()
                    .min_by_key(|(_, p)| p.at)
                    .map(|(k, _)| k.clone())
            {
                self.0.remove(&oldest);
            }
            let cursor = uuid::Uuid::new_v4().to_string();
            self.0.insert(cursor.clone(), page);
            result["next_cursor"] = cursor.into();
        }
        result
    }
}

fn glob(pattern: &str) -> Result<regex::Regex> {
    let body = regex::escape(pattern)
        .replace(r"\*", ".*")
        .replace(r"\?", ".");
    regex::Regex::new(&format!("^{body}$")).map_err(|_| Failure::new("INVALID_ARGUMENT"))
}

pub(super) async fn scan(connection: &Connection, call: &Call) -> Result<Value> {
    let (root, depth, limit, cursor, pattern, query) = match call {
        Call::DirectoryTree(p) => (&p.path, p.max_depth, p.limit, &p.cursor, None, None),
        Call::SearchFiles(p) => (
            &p.path,
            p.max_depth,
            p.limit,
            &p.cursor,
            Some(glob(&p.pattern)?),
            None,
        ),
        Call::SearchContent(p) => (
            &p.path,
            p.max_depth,
            p.limit,
            &p.cursor,
            p.pattern.as_deref().map(glob).transpose()?,
            Some(p.query.as_str()),
        ),
        _ => return Err(Failure::new("INVALID_ARGUMENT")),
    };
    let mut key = json!(call);
    key["arguments"]["request_id"] = Value::Null;
    key["arguments"]["cursor"] = Value::Null;
    let pages = || {
        connection
            .pages
            .lock()
            .map_err(|_| Failure::new("INTERNAL_ERROR"))
    };
    if let Some(cursor) = cursor {
        let mut pages = pages()?;
        let page = pages.resume(cursor, &key)?;
        return Ok(pages.take(page, limit));
    }
    let mut page = Page {
        key,
        at: Instant::now(),
        hits: VecDeque::new(),
        skipped: BTreeMap::new(),
        truncated: BTreeSet::new(),
        bytes: 0,
    };
    let mut dirs = VecDeque::from([(root.clone(), 1)]);
    let mut visited = 0;
    let mut examined = 0;
    let mut paths_size = 0;
    'walk: while let Some((directory, level)) = dirs.pop_front() {
        let children = async {
            no_links(&connection.sftp, &directory, false).await?;
            entries(connection, &directory).await
        }
        .await;
        let children = match children {
            Ok(result) => result,
            Err(e) if level == 1 => return Err(e),
            Err(_) => {
                page.skip("unreadable_directory");
                continue;
            }
        };
        for child in children {
            let path = format!("{}/{}", directory.trim_end_matches('/'), child.filename);
            visited += 1;
            paths_size += path.len();
            if visited > 10000 || paths_size > 4 * MAX_OUTPUT {
                page.truncated.insert("traversal_limit");
                break 'walk;
            }
            if file_path(&path, false).is_err() {
                page.skip("unsafe_path");
                continue;
            }
            let meta = &child.attrs;
            let ty = kind(meta);
            if ty == "directory" {
                if level < depth {
                    dirs.push_back((path.clone(), level + 1));
                } else {
                    page.truncated.insert("depth");
                }
            }
            if pattern
                .as_ref()
                .is_some_and(|re| !re.is_match(&child.filename))
            {
                continue;
            }
            if let Some(query) = query {
                if ty == "directory" {
                    continue;
                }
                if ty != "file"
                    || meta.size.is_some_and(|n| n > MAX_TEXT as u64)
                    || no_links(&connection.sftp, &path, false).await.is_err()
                {
                    page.skip("not_text_candidate");
                    continue;
                }
                if examined >= 32 * MAX_OUTPUT {
                    page.truncated.insert("text_budget");
                    break 'walk;
                }
                let Ok(file) = read(&connection.sftp, &path).await else {
                    page.skip("unreadable_text");
                    continue;
                };
                examined += file.content.len();
                for (idx, line) in file.content.lines().enumerate() {
                    if let Some(pos) = line.find(query) {
                        let first = line.ceil_char_boundary(pos.saturating_sub(100));
                        let end =
                            line.floor_char_boundary((pos + query.len() + 240).min(line.len()));
                        if !page.push(json!({"path":path,"line":idx+1,"text":&line[first..end],"excerpt":first>0||end<line.len()})){break 'walk;}
                    }
                }
            } else if !page.push(
                json!({"path":path,"depth":level,"type":ty,"size":meta.size,"modified":meta.mtime}),
            ) {
                break 'walk;
            }
        }
    }
    Ok(pages()?.take(page, limit))
}
