use serde_json::{Value, json};
use tiny_shell_mcp::contracts::{Call, Failure, Result};
use tiny_shell_mcp::policy::Mode;

const OWNED: [&str; 5] = [
    "connection_id",
    "session_id",
    "task_id",
    "request_id",
    "cwd",
];
fn visible(name: &str, mode: Mode) -> bool {
    use tiny_shell_mcp::contracts::{is_file_mutation, is_file_query};
    is_file_query(name)
        || mode != Mode::ReadOnly
            && (name == "run_command" || is_file_mutation(name) && name != "restore_files")
}

pub(super) fn tools(mode: Mode) -> Vec<Value> {
    tiny_shell_mcp::contracts::tools()
        .into_iter()
        .filter_map(|tool| {
            let name = tool.name.as_ref();
            if !visible(name, mode) {
                return None;
            }
            // Internal operations await the engine directly. Do not instruct
            // the model to poll the external transport or supply its own IDs.
            let description = match name {
                "run_command" => "Execute a non-interactive command on the bound SSH connection. Use file tools for file changes, including apply_file_changes for a group. Commands have no automatic file backup. Never bypass a denied or failed file operation.",
                "write_file" => "Create or update text on the bound SSH connection. Updates require the version from read_file. Prefer edit_file for individual changes.",
                "read_file" => "Read text up to 256 KiB and its version on the bound SSH connection. Optional start_line and end_line are one-based inclusive. A marked preview is not the complete file. Use read_file_chunk for larger files.",
                "list_directory" => "List entries over SFTP. Use next_offset for the next page.",
                _ => tool.description.as_deref()?.split(" Returns a task ticket.").next()?,
            };
            let description = if tiny_shell_mcp::contracts::is_file_query(name) {
                description.to_owned()
            } else {
                format!("{description} Controlled mode waits for approval. Never repeat an unknown or partial outcome.")
            };
            let mut schema = serde_json::to_value(tool.input_schema).ok()?;
            if let Some(properties) = schema["properties"].as_object_mut() {
                for key in OWNED {
                    properties.remove(key);
                }
            }
            if let Some(required) = schema["required"].as_array_mut() {
                required.retain(|field| !OWNED.contains(&field.as_str().unwrap_or_default()));
            }
            Some(json!({"type":"function","function":{"name":tool.name,"description":description,"parameters":schema}}))
        })
        .collect()
}

pub(super) fn parse(name: &str, args: Value, mode: Mode) -> Result<Call> {
    let mut args = args
        .as_object()
        .cloned()
        .ok_or_else(|| Failure::new("INVALID_ARGUMENT"))?;
    if !visible(name, mode) || OWNED.iter().any(|key| args.contains_key(*key)) {
        return Err(Failure::new("INVALID_ARGUMENT"));
    }
    args.insert("session_id".into(), uuid::Uuid::nil().to_string().into());
    if !matches!(name, "read_file" | "list_directory" | "file_info") {
        args.insert("request_id".into(), uuid::Uuid::nil().to_string().into());
    }
    Call::parse(name, args.into())
}

pub(super) fn bind(call: &mut Call, session: &str) {
    let (id, request) = match call {
        Call::ReadFile(p) => (&mut p.session_id, None),
        Call::ListDirectory(p) => (&mut p.session_id, None),
        Call::FileInfo(p) => (&mut p.session_id, None),
        Call::RunCommand(p) => (&mut p.session_id, Some(&mut p.request_id)),
        Call::WriteFile(p) => (&mut p.session_id, Some(&mut p.request_id)),
        Call::DirectoryTree(p) => (&mut p.session_id, Some(&mut p.request_id)),
        Call::SearchFiles(p) => (&mut p.session_id, Some(&mut p.request_id)),
        Call::SearchContent(p) => (&mut p.session_id, Some(&mut p.request_id)),
        Call::EditFile(p) => (&mut p.session_id, Some(&mut p.request_id)),
        Call::AppendFile(p) => (&mut p.session_id, Some(&mut p.request_id)),
        Call::CreateDirectory(p) => (&mut p.session_id, Some(&mut p.request_id)),
        Call::DeleteFile(p) => (&mut p.session_id, Some(&mut p.request_id)),
        Call::DeleteDirectory(p) => (&mut p.session_id, Some(&mut p.request_id)),
        Call::CopyPath(p) => (&mut p.session_id, Some(&mut p.request_id)),
        Call::MovePath(p) => (&mut p.session_id, Some(&mut p.request_id)),
        Call::ApplyFileChanges(p) => (&mut p.session_id, Some(&mut p.request_id)),
        Call::ReadFileChunk(p) => (&mut p.session_id, Some(&mut p.request_id)),
        Call::ListLocalDirectory(p) => (&mut p.session_id, Some(&mut p.request_id)),
        Call::ReadLocalFile(p) => (&mut p.session_id, Some(&mut p.request_id)),
        Call::CompareFiles(p) => (&mut p.session_id, Some(&mut p.request_id)),
        Call::WriteLocalFile(p) => (&mut p.session_id, Some(&mut p.request_id)),
        Call::TransferFile(p) => (&mut p.session_id, Some(&mut p.request_id)),
        _ => return,
    };
    *id = session.to_owned();
    if let Some(request) = request {
        *request = uuid::Uuid::new_v4().to_string();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn internal_tools_hide_transport_lifecycle_and_application_owned_identifiers() {
        let tools = tools(Mode::Full);
        assert_eq!(tools.len(), 22);
        for tool in tools {
            let function = &tool["function"];
            assert!(
                [
                    "run_command",
                    "list_directory",
                    "read_file",
                    "write_file",
                    "file_info",
                    "directory_tree",
                    "search_files",
                    "search_content",
                    "edit_file",
                    "append_file",
                    "create_directory",
                    "delete_file",
                    "delete_directory",
                    "move_path",
                    "copy_path",
                    "apply_file_changes",
                    "read_file_chunk",
                    "list_local_directory",
                    "read_local_file",
                    "compare_files",
                    "write_local_file",
                    "transfer_file",
                ]
                .contains(&function["name"].as_str().unwrap())
            );
            let description = function["description"].as_str().unwrap();
            assert!(!description.contains("poll"));
            assert!(!description.contains("get_task"));
            assert!(!description.contains("task ticket"));
            for field in [
                "connection_id",
                "session_id",
                "task_id",
                "request_id",
                "cwd",
            ] {
                assert!(
                    function["parameters"]["properties"].get(field).is_none(),
                    "application-owned {field} exposed"
                );
            }
        }
    }
    #[test]
    fn read_only_toolset_excludes_commands_and_writes() {
        let tools = tools(Mode::ReadOnly);
        assert_eq!(tools.len(), 10);
        assert!(tools.iter().all(|t| {
            [
                "read_file",
                "list_directory",
                "file_info",
                "directory_tree",
                "search_files",
                "search_content",
                "read_file_chunk",
                "list_local_directory",
                "read_local_file",
                "compare_files",
            ]
            .contains(&t["function"]["name"].as_str().unwrap())
        }));
    }
    #[test]
    fn operation_parser_enforces_mode_and_existing_argument_constraints() {
        assert!(parse("run_command", json!({"command":"true"}), Mode::ReadOnly).is_err());
        assert!(
            parse(
                "write_file",
                json!({"path":"/file","content":"x","mode":"create"}),
                Mode::ReadOnly
            )
            .is_err()
        );
        for name in [
            "delete_directory",
            "delete_file",
            "edit_file",
            "copy_path",
            "move_path",
            "create_directory",
            "append_file",
            "apply_file_changes",
            "transfer_file",
            "write_local_file",
        ] {
            assert!(
                parse(
                    name,
                    json!({"path":"/file","recursive":true}),
                    Mode::ReadOnly
                )
                .is_err()
            );
        }
        let mut tree = parse("directory_tree", json!({"path":"/tmp"}), Mode::ReadOnly).unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        bind(&mut tree, &id);
        assert_eq!(tree.session_id(), Some(id.as_str()));
        assert!(tree.request_id().is_some());
        assert!(
            parse(
                "search_content",
                json!({"path":"/tmp","query":"abc","request_id":"own"}),
                Mode::Full
            )
            .is_err()
        );
        assert!(parse("get_task", json!({}), Mode::Full).is_err());
        assert!(parse("run_command", json!({"command":""}), Mode::Full).is_err());
        assert!(parse("read_file", json!({"path":"relative"}), Mode::Full).is_err());
        assert!(
            parse(
                "read_file",
                json!({"path":"/file","session_id":"foreign"}),
                Mode::Full
            )
            .is_err()
        );
        let mut call = parse("run_command", json!({"command":"true"}), Mode::Full).unwrap();
        let session = uuid::Uuid::new_v4().to_string();
        bind(&mut call, &session);
        let Call::RunCommand(call) = call else {
            panic!("wrong call")
        };
        assert_eq!(call.session_id, session);
        assert_ne!(call.request_id, uuid::Uuid::nil().to_string());
    }
}
