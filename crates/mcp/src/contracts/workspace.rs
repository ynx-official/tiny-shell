use super::*;

fn chunk_size() -> usize {
    16 * 1024
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadFileChunk {
    pub session_id: String,
    pub request_id: String,
    pub path: String,
    pub offset: Option<u64>,
    #[serde(default = "chunk_size")]
    #[schemars(range(min = 4, max = 65536))]
    pub max_bytes: usize,
    pub tail_lines: Option<usize>,
    pub snapshot: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListLocalDirectory {
    pub session_id: String,
    pub request_id: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub offset: usize,
    #[serde(default = "page_size")]
    pub limit: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadLocalFile {
    pub session_id: String,
    pub request_id: String,
    pub path: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CompareFiles {
    pub session_id: String,
    pub request_id: String,
    pub local_path: String,
    pub remote_path: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WriteLocalFile {
    pub session_id: String,
    pub request_id: String,
    pub path: String,
    pub mode: WriteMode,
    pub content: String,
    pub expected_version: Option<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Upload,
    Download,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TransferFile {
    pub session_id: String,
    pub request_id: String,
    pub direction: Direction,
    pub local_path: String,
    pub remote_path: String,
    pub mode: WriteMode,
    pub expected_version: Option<String>,
}

/// Keep names portable, even when the workspace is on a different platform
/// from the client. Never parse an untrusted string as an OS path prefix.
pub fn workspace_path(path: &str, root: bool) -> Result<()> {
    if path.is_empty() && root {
        return Ok(());
    }
    if path.len() > 4096
        || path
            .chars()
            .any(|c| c.is_control() || r#"\:*?"<>|"#.contains(c))
        || path.split('/').count() > 64
    {
        return Err(Failure::new("INVALID_WORKSPACE_PATH"));
    }
    for part in path.split('/') {
        let name = part
            .split('.')
            .next()
            .unwrap_or_default()
            .trim_end()
            .to_ascii_uppercase();
        let device = name
            .strip_prefix("COM")
            .or_else(|| name.strip_prefix("LPT"));
        if part.is_empty()
            || part.ends_with(['.', ' '])
            || part.len() > 255
            || matches!(
                name.as_str(),
                "CON" | "NUL" | "PRN" | "AUX" | "CONIN$" | "CONOUT$"
            )
            || device.is_some_and(|s| s.chars().count() == 1 && "0123456789¹²³".contains(s))
        {
            return Err(Failure::new("INVALID_WORKSPACE_PATH"));
        }
    }
    Ok(())
}
