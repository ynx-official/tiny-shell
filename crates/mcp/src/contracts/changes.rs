//! A single approval binds a closed list of operations. Child requests cannot
//! select a different connection, transport identity, or approval policy.
use super::*;

pub const MAX_CHANGES: usize = 32;

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ApplyFileChanges {
    pub session_id: String,
    pub request_id: String,
    #[schemars(length(min = 1, max = 32))]
    pub changes: Vec<FileChange>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum FileChange {
    WriteFile {
        path: String,
        mode: WriteMode,
        content: String,
        expected_version: Option<String>,
    },
    EditFile {
        path: String,
        old_text: String,
        new_text: String,
        expected_version: String,
    },
    AppendFile {
        path: String,
        content: String,
        expected_version: String,
    },
    CreateDirectory {
        path: String,
        #[serde(default)]
        parents: bool,
    },
    DeleteFile {
        path: String,
        expected_version: Option<String>,
    },
    DeleteDirectory {
        path: String,
        recursive: bool,
    },
    MovePath {
        source: String,
        destination: String,
    },
    CopyPath {
        source: String,
        destination: String,
    },
    WriteLocalFile {
        path: String,
        mode: WriteMode,
        content: String,
        expected_version: Option<String>,
    },
    TransferFile {
        direction: Direction,
        local_path: String,
        remote_path: String,
        mode: WriteMode,
        expected_version: Option<String>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Access {
    Read,
    Write,
    Text,
    Parent,
}

impl ApplyFileChanges {
    /// Validate every leaf with the single-operation parser, including callers
    /// constructing typed requests without passing through the transport parser.
    pub fn operations(&self) -> Result<Vec<Call>> {
        let invalid = || Failure::new("INVALID_ARGUMENT");
        if !(1..=MAX_CHANGES).contains(&self.changes.len())
            || serde_json::to_vec(self).map_err(|_| invalid())?.len() > MAX_FRAME - 8192
        {
            return Err(invalid());
        }
        let mut operations = Vec::with_capacity(self.changes.len());
        let mut seen = Vec::<(String, String, Access)>::new();
        for change in &self.changes {
            let mut args = serde_json::to_value(change).map_err(|_| invalid())?;
            let op = args
                .as_object_mut()
                .and_then(|a| a.remove("op"))
                .ok_or_else(invalid)?;
            args["session_id"] = self.session_id.clone().into();
            args["request_id"] = self.request_id.clone().into();
            let call = Call::parse(op.as_str().ok_or_else(invalid)?, args)?;
            for (original, access) in scope(&call)? {
                let path = original.trim_end_matches('/').to_lowercase();
                for (other, exact, prior) in &seen {
                    if *prior == Access::Read && access == Access::Read {
                        continue;
                    }
                    // A transfer can reference the exact bytes of a known
                    // earlier text result, never a case-folded alias.
                    if *prior == Access::Text
                        && access == Access::Read
                        && original == exact.as_str()
                        && matches!(call, Call::TransferFile(_))
                    {
                        continue;
                    }
                    if path == *other
                        || other.starts_with(&format!("{path}/"))
                        || (path.starts_with(&format!("{other}/")) && *prior != Access::Parent)
                    {
                        return Err(Failure::new("OVERLAPPING_CHANGES"));
                    }
                }
                seen.push((path, original.to_owned(), access));
            }
            operations.push(call);
        }
        Ok(operations)
    }
}

fn scope(call: &Call) -> Result<Vec<(&str, Access)>> {
    use Access::*;
    Ok(match call {
        Call::WriteFile(p) => vec![(&p.path, Text)],
        Call::EditFile(p) => vec![(&p.path, Text)],
        Call::AppendFile(p) => vec![(&p.path, Text)],
        Call::DeleteFile(p) => vec![(&p.path, Write)],
        Call::CreateDirectory(p) => vec![(&p.path, Parent)],
        Call::DeleteDirectory(p) => vec![(&p.path, Write)],
        Call::MovePath(p) => vec![(&p.source, Write), (&p.destination, Write)],
        Call::CopyPath(p) => vec![(&p.source, Read), (&p.destination, Write)],
        Call::WriteLocalFile(p) => vec![(&p.path, Text)],
        Call::TransferFile(p) if p.direction == Direction::Upload => {
            vec![(&p.local_path, Read), (&p.remote_path, Write)]
        }
        Call::TransferFile(p) => vec![(&p.remote_path, Read), (&p.local_path, Write)],
        _ => return Err(Failure::new("INVALID_ARGUMENT")),
    })
}
