//! The two approval surfaces must show the same immutable, engine-generated scope.
use rust_i18n::t;
use tiny_shell_mcp::{
    contracts::{Call, Direction, WriteMode},
    engine::Review,
};

pub(crate) fn label(name: &str) -> &'static str {
    match name {
        "file_info" => "agent_file_info",
        "directory_tree" => "agent_directory_tree",
        "search_files" => "agent_search_files",
        "search_content" => "agent_search_content",
        "edit_file" => "agent_edit_file",
        "append_file" => "agent_append_file",
        "create_directory" => "agent_create_directory",
        "delete_file" => "agent_delete_file",
        "delete_directory" => "agent_delete_directory",
        "copy_path" => "agent_copy_path",
        "move_path" => "agent_move_path",
        "write_file" => "mcp_operation_write",
        "apply_file_changes" => "agent_plan",
        "read_file_chunk" => "agent_read_chunk",
        "list_local_directory" => "agent_list_local",
        "read_local_file" => "agent_read_local",
        "write_local_file" => "agent_write_local",
        "compare_files" => "agent_compare",
        "transfer_file" => "agent_transfer",
        "restore_files" => "agent_restore_files",
        _ => "mcp_operation_other",
    }
}
pub(crate) fn ready(review: &Review) -> bool {
    match &review.call {
        Call::ApplyFileChanges(_) => super::file_plan::valid(review),
        _ => blocks(review).is_some(),
    }
}
type Blocks = Vec<(&'static str, &'static str, String)>;
pub(crate) fn blocks(review: &Review) -> Option<Vec<(&'static str, &'static str, String)>> {
    if matches!(review.call, Call::ApplyFileChanges(_)) {
        return None;
    }
    scope(&review.call, &review.preview, false)
}
pub(super) fn scope(call: &Call, p: &serde_json::Value, grouped: bool) -> Option<Blocks> {
    if p["fingerprint"].as_str()?.is_empty() {
        return None;
    }
    let paths = p["paths"]
        .as_array()?
        .iter()
        .map(|v| v.as_str())
        .collect::<Option<Vec<_>>>()?;
    if paths.is_empty() || paths.len() != p["count"].as_u64()? as usize {
        return None;
    }
    let exact = |path: &str| paths.as_slice() == [path];
    let within = |path: &str, root: &str| {
        path == root
            || path
                .strip_prefix(root)
                .is_some_and(|tail| tail.starts_with('/'))
    };
    let matches_scope = match call {
        Call::WriteFile(op) => exact(&op.path),
        Call::WriteLocalFile(op) => exact(&op.path),
        Call::EditFile(op) => exact(&op.path),
        Call::AppendFile(op) => exact(&op.path),
        Call::DeleteFile(op) => exact(&op.path),
        Call::TransferFile(op) => {
            exact(if op.direction == Direction::Upload {
                &op.remote_path
            } else {
                &op.local_path
            }) && p["overwrite"].as_bool()? == (op.mode == WriteMode::Update)
        }
        Call::CreateDirectory(op) => {
            let root = op.path.trim_end_matches('/');
            paths.last() == Some(&root) && paths.iter().all(|path| within(root, path))
        }
        Call::DeleteDirectory(op) => {
            let root = op.path.trim_end_matches('/');
            paths.last() == Some(&root) && paths.iter().all(|path| within(path, root))
        }
        Call::MovePath(op) | Call::CopyPath(op) => {
            let src = op.source.trim_end_matches('/');
            let dest = op.destination.trim_end_matches('/');
            p["source"] == src
                && p["destination"] == dest
                && if matches!(call, Call::MovePath(_)) {
                    exact(src) && p["moves"] == serde_json::json!([dest])
                } else {
                    paths.first() == Some(&dest) && paths.iter().all(|path| within(path, dest))
                }
        }
        Call::RestoreFiles(_) => true,
        _ => false,
    };
    if !matches_scope {
        return None;
    }
    let mut text = String::new();
    if matches!(call, Call::MovePath(_) | Call::CopyPath(_)) {
        text = format!(
            "{} → {}\n",
            p["source"].as_str()?,
            p["destination"].as_str()?
        );
    }
    if !grouped
        && (p.get("workspace_root").is_some()
            || matches!(call, Call::WriteLocalFile(_) | Call::TransferFile(_)))
    {
        text.push_str(&format!(
            "{}\n",
            t!("agent_workspace_path", path = p["workspace_root"].as_str()?)
        ));
    }
    if let Call::WriteLocalFile(op) = call {
        let mode = if op.mode == WriteMode::Create {
            "agent_create"
        } else {
            "agent_replace"
        };
        text.push_str(&format!(
            "{} · {}\n",
            t!(mode),
            t!("agent_local_path", path = &op.path)
        ));
    }
    if let Call::TransferFile(op) = call {
        let local = p["local_path"].as_str()?;
        let remote = p["remote_path"].as_str()?;
        let upload = op.direction == Direction::Upload;
        if local != op.local_path
            || remote != op.remote_path
            || p["direction"] != if upload { "upload" } else { "download" }
        {
            return None;
        }
        let direction = if upload {
            t!("agent_upload").to_string()
        } else {
            t!("agent_download").to_string()
        };
        let mode = if p["overwrite"].as_bool()? {
            t!("agent_replace").to_string()
        } else {
            t!("agent_create").to_string()
        };
        text.push_str(&format!(
            "{direction} · {mode}\n{}\n{}\nSHA-256  {}\n",
            t!("agent_local_path", path = local),
            t!("agent_remote_path", path = remote),
            p["sha256"].as_str()?
        ));
    }
    let bytes = p["backup_bytes"].as_u64()?;
    text.push_str(&t!(
        "agent_scope",
        count = p["items"].as_u64().unwrap_or(paths.len() as u64),
        bytes = bytes
    ));
    if let Some(size) = p["bytes"].as_u64() {
        text.push_str(&format!(" · {}", t!("agent_size", bytes = size)));
    }
    if let Some(n) = p["directories"].as_u64() {
        text.push_str(&format!(" · {}", t!("agent_dirs", count = n)));
    }
    text.push('\n');
    if let Some(completed) = p["completed"].as_u64() {
        text.push_str(&t!(
            "agent_completed",
            count = completed,
            total = paths.len()
        ));
        if let (Some(failed), Some(unknown), Some(remaining)) = (
            p["failed"].as_u64(),
            p["unknown"].as_u64(),
            p["not_attempted"].as_u64(),
        ) && (failed > 0 || unknown > 0 || remaining > 0)
        {
            text.push_str(&format!(
                " · {}",
                t!(
                    "agent_counts",
                    failed = failed,
                    unknown = unknown,
                    remaining = remaining
                )
            ));
        }
        if let Some(stopped) = p["stopped_at"].as_str() {
            text.push_str(&format!(" · {}", t!("agent_stopped", path = stopped)));
        }
        text.push('\n');
    }
    if matches!(call, Call::RestoreFiles(_)) {
        let actions = p["actions"].as_array()?;
        if actions.len() != paths.len() {
            return None;
        }
        let mut destinations = p["moves"].as_array()?.iter();
        for (action, path) in actions.iter().zip(paths) {
            match action.as_str()? {
                "create" => text.push_str(&t!("agent_inverse_create", path = path)),
                "replace" => text.push_str(&t!("agent_inverse_replace", path = path)),
                "remove" => text.push_str(&t!("agent_inverse_remove", path = path)),
                "move" => text.push_str(&format!("{path} → {}", destinations.next()?.as_str()?)),
                _ => return None,
            }
            text.push('\n');
        }
        if destinations.next().is_some() {
            return None;
        }
    } else if matches!(call, Call::MovePath(_)) {
        let sources = p["source_paths"].as_array()?;
        if sources.len() != p["items"].as_u64()? as usize || sources.is_empty() {
            return None;
        }
        text.push_str(
            &sources
                .iter()
                .map(|value| value.as_str())
                .collect::<Option<Vec<_>>>()?
                .join("\n"),
        );
    } else {
        text.push_str(&paths.join("\n"));
    }
    let mut blocks = vec![("path", label(call.name()), text)];
    if matches!(
        call,
        Call::WriteFile(_) | Call::EditFile(_) | Call::AppendFile(_) | Call::WriteLocalFile(_)
    ) {
        blocks.push(("diff", "agent_diff", p["diff"].as_str()?.into()));
        if !grouped {
            blocks.push(("old", "mcp_old_content", p["old_content"].as_str()?.into()));
            blocks.push(("new", "mcp_new_content", p["new_content"].as_str()?.into()));
        }
    } else if matches!(call, Call::TransferFile(_))
        && let Some(diff) = p["diff"].as_str()
    {
        blocks.push(("diff", "agent_diff", diff.to_owned()));
    }
    Some(blocks)
}
pub(crate) fn progress(review: &Review) -> Option<String> {
    let update = &review.preview["progress"];
    match update["phase"].as_str()? {
        "checking" => Some(t!("agent_checking").to_string()),
        "verifying" => Some(t!("agent_verifying").to_string()),
        phase @ ("backing_up" | "applying") => {
            let key = if phase == "backing_up" {
                "agent_backing_up"
            } else {
                "agent_applying"
            };
            let count = update["completed"].as_u64()?;
            let total = update["total"].as_u64()?;
            Some(t!(key, count = count, total = total).to_string())
        }
        _ => None,
    }
}
pub(crate) fn error_key(code: &str) -> &'static str {
    match code {
        "AI_USE_FILE_TOOLS" => "agent_use_file_tools",
        "AI_FILE_FALLBACK_DENIED" => "agent_no_shell_fallback",
        "FILE_LIMIT" => "agent_file_limit",
        "INVALID_BACKUP_SETTINGS" => "agent_settings_invalid",
        "INVALID_WORKSPACE_PATH" => "agent_workspace_invalid",
        "WORKSPACE_UNAVAILABLE" => "agent_workspace_unavailable",
        "WORKSPACE_CHANGED" => "agent_workspace_changed",
        "OVERLAPPING_CHANGES" => "agent_plan_overlap",
        "PREVIEW_LIMIT" => "agent_plan_limit",
        "CHUNK_ENCODING" => "agent_chunk_encoding",
        "BACKUP_INTEGRITY" | "BACKUP_MISSING" => "agent_integrity",
        "BACKUP_IO" => "agent_backup_io",
        "BACKUP_FILE_LIMIT" => "agent_backup_limit",
        "BACKUP_CAPACITY" => "agent_capacity",
        "BACKUP_DISABLED" => "agent_backup_disabled",
        "FILE_CONFLICT" | "EDIT_NOT_FOUND" | "EDIT_AMBIGUOUS" => "mcp_error_conflict",
        "PARTIAL_EXECUTION" => "agent_partial",
        "OUTCOME_UNKNOWN" => "mcp_error_unknown",
        "TARGET_CHANGED"
        | "CONNECTION_NOT_ALLOWED"
        | "PERMISSION_DENIED"
        | "CLIENT_REVOKED"
        | "AI_CONVERSATION_MISSING" => "mcp_error_permission",
        _ => "mcp_error_generic",
    }
}
