use super::*;
fn depth() -> usize {
    8
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FileInfo {
    pub session_id: String,
    pub path: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DirectoryTree {
    pub session_id: String,
    pub request_id: String,
    pub path: String,
    #[serde(default = "depth")]
    pub max_depth: usize,
    #[serde(default = "page_size")]
    pub limit: usize,
    pub cursor: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchFiles {
    pub session_id: String,
    pub request_id: String,
    pub path: String,
    #[serde(default = "depth")]
    pub max_depth: usize,
    #[serde(default = "page_size")]
    pub limit: usize,
    pub cursor: Option<String>,
    pub pattern: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchContent {
    pub session_id: String,
    pub request_id: String,
    pub path: String,
    #[serde(default = "depth")]
    pub max_depth: usize,
    #[serde(default = "page_size")]
    pub limit: usize,
    pub cursor: Option<String>,
    pub query: String,
    pub pattern: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EditFile {
    pub session_id: String,
    pub request_id: String,
    pub path: String,
    pub old_text: String,
    pub new_text: String,
    pub expected_version: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AppendFile {
    pub session_id: String,
    pub request_id: String,
    pub path: String,
    pub content: String,
    pub expected_version: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateDirectory {
    pub session_id: String,
    pub request_id: String,
    pub path: String,
    #[serde(default)]
    pub parents: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeleteFile {
    pub session_id: String,
    pub request_id: String,
    pub path: String,
    pub expected_version: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeleteDirectory {
    pub session_id: String,
    pub request_id: String,
    pub path: String,
    pub recursive: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PathPair {
    pub session_id: String,
    pub request_id: String,
    pub source: String,
    pub destination: String,
}

/// Only created by the desktop recovery UI. No serde input or public tool registration.
#[derive(Clone, Debug, Serialize)]
pub struct RestoreFiles {
    pub session_id: String,
    pub request_id: String,
    pub tasks: Vec<String>,
    pub entry: Option<usize>,
}

pub fn file_path(path: &str, allow_root: bool) -> Result<()> {
    valid_path(path)?;
    let root = path.trim_end_matches('/');
    let first = root.split('/').nth(1).unwrap_or_default().as_bytes();
    let drive = first.len() == 2 && first[0].is_ascii_alphabetic() && first[1] == b':';
    let drive_root = drive && root.len() == 3;
    let unsafe_windows_path = drive
        && root
            .split('/')
            .skip(2)
            .any(|part| part.contains(':') || part.ends_with(['.', ' ']));
    if path.contains('\\')
        || path.contains("//")
        || unsafe_windows_path
        || path.chars().any(char::is_control)
        || path
            .split('/')
            .any(|part| matches!(part.trim_end_matches(' '), "." | ".."))
        || (!allow_root && (root.is_empty() || drive_root))
    {
        return Err(Failure::new("INVALID_ARGUMENT"));
    }
    Ok(())
}

fn valid_version(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}
fn valid_destination(mode: &WriteMode, version: Option<&str>) -> bool {
    match mode {
        WriteMode::Create => version.is_none(),
        WriteMode::Update => version.is_some_and(valid_version),
    }
}

fn scan(path: &str, depth: usize, limit: usize, cursor: Option<&str>) -> Result<()> {
    file_path(path, true)?;
    if !(1..=32).contains(&depth)
        || !(1..=100).contains(&limit)
        || cursor.is_some_and(|s| Uuid::parse_str(s).is_err())
    {
        return Err(Failure::new("INVALID_ARGUMENT"));
    }
    Ok(())
}
fn valid_pattern(s: &str) -> bool {
    !s.is_empty() && s.len() <= 256 && !s.contains(['\0', '/'])
}

impl Call {
    pub(super) fn validate_file(&self) -> Result<()> {
        let invalid = || Failure::new("INVALID_ARGUMENT");
        valid_id(self.session_id().ok_or_else(invalid)?)?;
        if let Some(id) = self.request_id() {
            valid_id(id)?;
        }
        match self {
            Self::ApplyFileChanges(p) => p.operations().map(|_| ()),
            Self::ReadFileChunk(p)
                if (4..=65536).contains(&p.max_bytes)
                    && p.tail_lines
                        .is_none_or(|n| (1..=4096).contains(&n) && p.offset.is_none())
                    && p.snapshot
                        .as_deref()
                        .is_none_or(|s| s.strip_prefix("chunk-").is_some_and(valid_version)) =>
            {
                file_path(&p.path, false)
            }
            Self::ListLocalDirectory(p) if (1..=100).contains(&p.limit) => {
                workspace_path(&p.path, true)
            }
            Self::ReadLocalFile(p) => workspace_path(&p.path, false),
            Self::CompareFiles(p) => {
                workspace_path(&p.local_path, false)?;
                file_path(&p.remote_path, false)
            }
            Self::WriteLocalFile(p)
                if valid_destination(&p.mode, p.expected_version.as_deref())
                    && p.content.len() <= MAX_TEXT
                    && !p.content.contains('\0') =>
            {
                workspace_path(&p.path, false)
            }
            Self::TransferFile(p) if valid_destination(&p.mode, p.expected_version.as_deref()) => {
                workspace_path(&p.local_path, false)?;
                file_path(&p.remote_path, false)
            }
            Self::FileInfo(p) => file_path(&p.path, true),
            Self::DirectoryTree(p) => scan(&p.path, p.max_depth, p.limit, p.cursor.as_deref()),
            Self::SearchFiles(p) if valid_pattern(&p.pattern) => {
                scan(&p.path, p.max_depth, p.limit, p.cursor.as_deref())
            }
            Self::SearchContent(p)
                if !p.query.is_empty()
                    && p.query.len() <= 4096
                    && !p.query.contains(['\0', '\n', '\r'])
                    && p.pattern.as_deref().is_none_or(valid_pattern) =>
            {
                scan(&p.path, p.max_depth, p.limit, p.cursor.as_deref())
            }
            Self::EditFile(p)
                if valid_version(&p.expected_version)
                    && !p.old_text.is_empty()
                    && [&p.old_text, &p.new_text]
                        .iter()
                        .all(|s| s.len() <= MAX_TEXT && !s.contains('\0')) =>
            {
                file_path(&p.path, false)
            }
            Self::AppendFile(p)
                if valid_version(&p.expected_version)
                    && !p.content.is_empty()
                    && p.content.len() <= MAX_TEXT
                    && !p.content.contains('\0') =>
            {
                file_path(&p.path, false)
            }
            Self::CreateDirectory(p) => file_path(&p.path, false),
            Self::DeleteFile(p) if p.expected_version.as_deref().is_none_or(valid_version) => {
                file_path(&p.path, false)
            }
            Self::DeleteDirectory(p) => file_path(&p.path, false),
            Self::CopyPath(p) | Self::MovePath(p) => {
                file_path(&p.source, false)?;
                file_path(&p.destination, false)?;
                let src = p.source.trim_end_matches('/').to_lowercase();
                let dst = p.destination.trim_end_matches('/').to_lowercase();
                if src == dst || dst.starts_with(&format!("{src}/")) {
                    return Err(invalid());
                }
                Ok(())
            }
            _ => Err(invalid()),
        }
    }
    pub fn name(&self) -> &'static str {
        match self {
            Self::GetStatus(_) => "get_status",
            Self::ListConnections(_) => "list_connections",
            Self::OpenSession(_) => "open_session",
            Self::CloseSession(_) => "close_session",
            Self::RunCommand(_) => "run_command",
            Self::GetTask(_) => "get_task",
            Self::CancelTask(_) => "cancel_task",
            Self::ListDirectory(_) => "list_directory",
            Self::ReadFile(_) => "read_file",
            Self::WriteFile(_) => "write_file",
            Self::FileInfo(_) => "file_info",
            Self::DirectoryTree(_) => "directory_tree",
            Self::SearchFiles(_) => "search_files",
            Self::SearchContent(_) => "search_content",
            Self::EditFile(_) => "edit_file",
            Self::AppendFile(_) => "append_file",
            Self::CreateDirectory(_) => "create_directory",
            Self::DeleteFile(_) => "delete_file",
            Self::DeleteDirectory(_) => "delete_directory",
            Self::CopyPath(_) => "copy_path",
            Self::MovePath(_) => "move_path",
            Self::RestoreFiles(_) => "restore_files",
            Self::ApplyFileChanges(_) => "apply_file_changes",
            Self::ReadFileChunk(_) => "read_file_chunk",
            Self::ListLocalDirectory(_) => "list_local_directory",
            Self::ReadLocalFile(_) => "read_local_file",
            Self::CompareFiles(_) => "compare_files",
            Self::WriteLocalFile(_) => "write_local_file",
            Self::TransferFile(_) => "transfer_file",
        }
    }

    pub fn file_mutation(&self) -> bool {
        is_file_mutation(self.name())
    }
}

pub fn is_file_mutation(tool: &str) -> bool {
    matches!(
        tool,
        "write_file"
            | "edit_file"
            | "append_file"
            | "create_directory"
            | "delete_file"
            | "delete_directory"
            | "copy_path"
            | "move_path"
            | "restore_files"
            | "apply_file_changes"
            | "write_local_file"
            | "transfer_file"
    )
}

pub fn is_file_query(tool: &str) -> bool {
    matches!(
        tool,
        "file_info"
            | "directory_tree"
            | "search_content"
            | "search_files"
            | "list_directory"
            | "read_file"
            | "read_file_chunk"
            | "list_local_directory"
            | "read_local_file"
            | "compare_files"
    )
}
