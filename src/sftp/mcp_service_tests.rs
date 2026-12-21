//! Real loopback SSH/SFTP transport with an isolated in-memory filesystem and temporary known_hosts.
use super::*;
use russh::{
    Channel, ChannelId,
    server::{self, Auth, Msg, Server as _},
};
use russh_sftp::protocol::{
    Attrs, Data, File, FileAttributes, Handle, Name, OpenFlags, Status, StatusCode,
};
use std::net::SocketAddr;

#[derive(Clone)]
struct Entry {
    bytes: Vec<u8>,
    permissions: u32,
    modified: u32,
}
type Files = Arc<Mutex<HashMap<String, Entry>>>;
#[derive(Clone)]
struct TestServer {
    files: Files,
    executions: Arc<std::sync::atomic::AtomicUsize>,
}
struct SshHandler {
    server: TestServer,
    channels: HashMap<ChannelId, Channel<Msg>>,
}
impl server::Server for TestServer {
    type Handler = SshHandler;
    fn new_client(&mut self, _address: Option<SocketAddr>) -> Self::Handler {
        SshHandler {
            server: self.clone(),
            channels: HashMap::new(),
        }
    }
}
#[async_trait]
impl server::Handler for SshHandler {
    type Error = anyhow::Error;
    async fn auth_password(&mut self, user: &str, password: &str) -> anyhow::Result<Auth> {
        Ok(if user == "mcp-test" && password == "isolated-test" {
            Auth::Accept
        } else {
            Auth::Reject {
                proceed_with_methods: None,
            }
        })
    }
    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        _session: &mut server::Session,
    ) -> anyhow::Result<bool> {
        self.channels.insert(channel.id(), channel);
        Ok(true)
    }
    async fn subsystem_request(
        &mut self,
        id: ChannelId,
        name: &str,
        session: &mut server::Session,
    ) -> anyhow::Result<()> {
        if name != "sftp" {
            session.channel_failure(id)?;
            return Ok(());
        }
        let channel = self
            .channels
            .remove(&id)
            .ok_or_else(|| anyhow::anyhow!("missing SFTP channel"))?;
        session.channel_success(id)?;
        let handler = Filesystem {
            files: self.server.files.clone(),
            listed: false,
        };
        tokio::spawn(async move {
            russh_sftp::server::run(channel.into_stream(), handler).await;
        });
        Ok(())
    }
    async fn exec_request(
        &mut self,
        id: ChannelId,
        data: &[u8],
        session: &mut server::Session,
    ) -> anyhow::Result<()> {
        self.server
            .executions
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        session.channel_success(id)?;
        if data == b"wait" {
            return Ok(());
        }
        session.data(id, b"loopback stdout\n".as_slice().into())?;
        session.extended_data(id, 1, b"loopback stderr\n".as_slice().into())?;
        session.exit_status_request(id, if data == b"fail" { 7 } else { 0 })?;
        session.eof(id)?;
        session.close(id)?;
        Ok(())
    }
}
struct Filesystem {
    files: Files,
    listed: bool,
}
fn ok(id: u32) -> Status {
    Status {
        id,
        status_code: StatusCode::Ok,
        error_message: String::new(),
        language_tag: String::new(),
    }
}
fn attrs(entry: &Entry) -> FileAttributes {
    let mut attributes = FileAttributes::empty();
    attributes.size = Some(entry.bytes.len() as u64);
    attributes.permissions = Some(entry.permissions);
    attributes.mtime = Some(entry.modified);
    attributes
}
impl russh_sftp::server::Handler for Filesystem {
    type Error = StatusCode;
    fn unimplemented(&self) -> Self::Error {
        StatusCode::OpUnsupported
    }
    async fn stat(&mut self, id: u32, path: String) -> std::result::Result<Attrs, StatusCode> {
        let files = self.files.lock().map_err(|_| StatusCode::Failure)?;
        let entry = files.get(&path).ok_or(StatusCode::NoSuchFile)?;
        Ok(Attrs {
            id,
            attrs: attrs(entry),
        })
    }
    async fn lstat(&mut self, id: u32, path: String) -> std::result::Result<Attrs, StatusCode> {
        self.stat(id, path).await
    }
    async fn fstat(&mut self, id: u32, handle: String) -> std::result::Result<Attrs, StatusCode> {
        self.stat(id, handle).await
    }
    async fn open(
        &mut self,
        id: u32,
        path: String,
        flags: OpenFlags,
        attrs: FileAttributes,
    ) -> std::result::Result<Handle, StatusCode> {
        if path.contains(".tiny-shell-")
            && path.ends_with(".tmp")
            && flags.contains(OpenFlags::WRITE)
            && (!flags.contains(OpenFlags::EXCLUDE) || attrs.permissions != Some(0o600))
        {
            return Err(StatusCode::PermissionDenied);
        }
        let mut files = self.files.lock().map_err(|_| StatusCode::Failure)?;
        if flags.contains(OpenFlags::EXCLUDE) && files.contains_key(&path) {
            return Err(StatusCode::Failure);
        }
        if flags.contains(OpenFlags::CREATE) {
            files.entry(path.clone()).or_insert(Entry {
                bytes: Vec::new(),
                permissions: 0o100644,
                modified: 1,
            });
        }
        let entry = files.get_mut(&path).ok_or(StatusCode::NoSuchFile)?;
        if flags.contains(OpenFlags::TRUNCATE) {
            entry.bytes.clear();
        }
        Ok(Handle { id, handle: path })
    }
    async fn close(&mut self, id: u32, _handle: String) -> std::result::Result<Status, StatusCode> {
        Ok(ok(id))
    }
    async fn read(
        &mut self,
        id: u32,
        handle: String,
        offset: u64,
        len: u32,
    ) -> std::result::Result<Data, StatusCode> {
        let files = self.files.lock().map_err(|_| StatusCode::Failure)?;
        let entry = files.get(&handle).ok_or(StatusCode::NoSuchFile)?;
        let start = (offset as usize).min(entry.bytes.len());
        if start == entry.bytes.len() {
            return Err(StatusCode::Eof);
        }
        Ok(Data {
            id,
            data: entry.bytes[start..start.saturating_add(len as usize).min(entry.bytes.len())]
                .to_vec(),
        })
    }
    async fn write(
        &mut self,
        id: u32,
        handle: String,
        offset: u64,
        data: Vec<u8>,
    ) -> std::result::Result<Status, StatusCode> {
        let mut files = self.files.lock().map_err(|_| StatusCode::Failure)?;
        let entry = files.get_mut(&handle).ok_or(StatusCode::NoSuchFile)?;
        let start = offset as usize;
        entry
            .bytes
            .resize(entry.bytes.len().max(start + data.len()), 0);
        entry.bytes[start..start + data.len()].copy_from_slice(&data);
        entry.modified += 1;
        Ok(ok(id))
    }
    async fn setstat(
        &mut self,
        id: u32,
        path: String,
        attributes: FileAttributes,
    ) -> std::result::Result<Status, StatusCode> {
        let mut files = self.files.lock().map_err(|_| StatusCode::Failure)?;
        let entry = files.get_mut(&path).ok_or(StatusCode::NoSuchFile)?;
        if let Some(permissions) = attributes.permissions {
            entry.permissions = permissions;
        }
        Ok(ok(id))
    }
    async fn rename(
        &mut self,
        id: u32,
        old: String,
        new: String,
    ) -> std::result::Result<Status, StatusCode> {
        let mut files = self.files.lock().map_err(|_| StatusCode::Failure)?;
        let entry = files.remove(&old).ok_or(StatusCode::NoSuchFile)?;
        files.insert(new, entry);
        Ok(ok(id))
    }
    async fn remove(&mut self, id: u32, path: String) -> std::result::Result<Status, StatusCode> {
        self.files
            .lock()
            .map_err(|_| StatusCode::Failure)?
            .remove(&path)
            .ok_or(StatusCode::NoSuchFile)?;
        // Simulate an SFTP service that fails after already removing the file.
        if path == "/unconfirmed" {
            return Err(StatusCode::Failure);
        }
        Ok(ok(id))
    }
    async fn mkdir(
        &mut self,
        id: u32,
        path: String,
        _attrs: FileAttributes,
    ) -> std::result::Result<Status, StatusCode> {
        let mut files = self.files.lock().map_err(|_| StatusCode::Failure)?;
        if files.contains_key(&path) {
            return Err(StatusCode::Failure);
        }
        files.insert(
            path,
            Entry {
                bytes: vec![],
                permissions: 0o40755,
                modified: 1,
            },
        );
        Ok(ok(id))
    }
    async fn rmdir(&mut self, id: u32, path: String) -> std::result::Result<Status, StatusCode> {
        let mut files = self.files.lock().map_err(|_| StatusCode::Failure)?;
        if files
            .keys()
            .any(|name| name.starts_with(&format!("{path}/")))
        {
            return Err(StatusCode::Failure);
        }
        files.remove(&path).ok_or(StatusCode::NoSuchFile)?;
        Ok(ok(id))
    }
    async fn opendir(&mut self, id: u32, path: String) -> std::result::Result<Handle, StatusCode> {
        let files = self.files.lock().map_err(|_| StatusCode::Failure)?;
        if !files
            .get(&path)
            .is_some_and(|e| e.permissions & 0o170000 == 0o40000)
        {
            return Err(StatusCode::NoSuchFile);
        }
        self.listed = false;
        Ok(Handle { id, handle: path })
    }
    async fn readdir(&mut self, id: u32, handle: String) -> std::result::Result<Name, StatusCode> {
        if self.listed {
            return Err(StatusCode::Eof);
        }
        self.listed = true;
        let files = self.files.lock().map_err(|_| StatusCode::Failure)?;
        let prefix = format!("{}/", handle.trim_end_matches('/'));
        let children = files
            .iter()
            .filter_map(|(path, e)| {
                let name = path.strip_prefix(&prefix)?;
                (!name.is_empty() && !name.contains('/')).then(|| File::new(name, attrs(e)))
            })
            .collect::<Vec<_>>();
        if children.is_empty() {
            return Err(StatusCode::Eof);
        }
        Ok(Name {
            id,
            files: children,
        })
    }
}
fn call(name: &str, args: Value) -> anyhow::Result<Call> {
    Call::parse(name, args).map_err(|e| anyhow::anyhow!(e.code))
}
fn failure(error: Failure) -> anyhow::Error {
    anyhow::anyhow!(error.code)
}
async fn checked_execute(
    remote: &McpRemote,
    target: &Target,
    session: &str,
    call: &Call,
    rx: watch::Receiver<bool>,
) -> Result<Value> {
    use tiny_shell_mcp::{audit::Context, engine::Review, tasks::State};
    if !call.file_mutation() {
        return remote.execute(target, session, call, rx).await;
    }
    let review = Review {
        id: uuid::Uuid::new_v4().to_string(),
        client: "fixture".into(),
        target: target.clone(),
        call: call.clone(),
        state: State::Running,
        error: None,
        preview: remote.prepare(target, session, call).await?,
    };
    let progress = Mutex::new(Vec::new());
    let result = remote
        .execute_task(&review, session, &Context::client("fixture"), rx, &|p| {
            progress.lock().unwrap().push(p);
        })
        .await;
    if result.is_ok() {
        assert!(
            progress
                .lock()
                .unwrap()
                .iter()
                .any(|p| matches!(p, tiny_shell_mcp::engine::FileProgress::Applying { .. }))
        );
    }
    result
}
#[tokio::test]
async fn real_ssh_commands_and_sftp_conflicts_preserve_remote_data() -> anyhow::Result<()> {
    let workspace = crate::session::config::TempWorkspace::initialize_in(
        std::env::temp_dir().join("tiny-shell-mcp-tests"),
    )?;
    let files = Arc::new(Mutex::new(HashMap::from([
        (
            "/".into(),
            Entry {
                bytes: Vec::new(),
                permissions: 0o40755,
                modified: 1,
            },
        ),
        (
            "/text".into(),
            Entry {
                bytes: b"first\r\n".to_vec(),
                permissions: 0o100640,
                modified: 1,
            },
        ),
        (
            "/link".into(),
            Entry {
                bytes: b"/text".to_vec(),
                permissions: 0o120777,
                modified: 1,
            },
        ),
    ])));
    let executions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = socket.local_addr()?.port();
    let server_config = Arc::new(server::Config {
        keys: vec![russh::keys::PrivateKey::random(
            &mut rand::thread_rng(),
            ssh_key::Algorithm::Ed25519,
        )?],
        auth_rejection_time: Duration::ZERO,
        ..Default::default()
    });
    let mut server = TestServer {
        files: files.clone(),
        executions: executions.clone(),
    };
    let listener = tokio::spawn(async move { server.run_on_socket(server_config, &socket).await });
    let mut config = ConfigStore::in_memory();
    let saved = Session::password(
        "127.0.0.1".into(),
        port,
        "mcp-test".into(),
        "isolated-test".into(),
    );
    config.upsert(saved.clone());
    let selected = target(&saved, &config);
    let mut remote = McpRemote::new(workspace.path());
    remote.test_config = Some(config);
    remote.test_known_hosts = Some(workspace.path().join("known_hosts"));
    let remote = Arc::new(remote);
    let session = uuid::Uuid::new_v4().to_string();
    let request = uuid::Uuid::new_v4().to_string();
    let (_cancel, rx) = watch::channel(false);
    checked_execute(
        &remote,
        &selected,
        &session,
        &call(
            "open_session",
            json!({"connection_id":selected.id,"request_id":request}),
        )?,
        rx.clone(),
    )
    .await
    .map_err(failure)?;
    assert_eq!(executions.load(std::sync::atomic::Ordering::SeqCst), 0);
    let command = call(
        "run_command",
        json!({"session_id":session,"command":"fail","request_id":request}),
    )?;
    let output = checked_execute(&remote, &selected, &session, &command, rx.clone())
        .await
        .map_err(failure)?;
    assert_eq!(output["exit_code"], 7);
    assert_eq!(output["stdout"], "loopback stdout\n");
    assert_eq!(output["stderr"], "loopback stderr\n");
    let read_call = call("read_file", json!({"session_id":session,"path":"/text"}))?;
    let file = checked_execute(&remote, &selected, &session, &read_call, rx.clone())
        .await
        .map_err(failure)?;
    assert_eq!(file["content"], "first\n");
    let section = checked_execute(
        &remote,
        &selected,
        &session,
        &call(
            "read_file",
            json!({"session_id":session,"path":"/text","start_line":1,"end_line":1}),
        )?,
        rx.clone(),
    )
    .await
    .map_err(failure)?;
    assert_eq!(section["version"], file["version"]);
    assert_eq!(section["start_line"], 1);
    assert_eq!(section["content"], "first\n");
    assert_eq!(section["partial"], false);
    let info = checked_execute(
        &remote,
        &selected,
        &session,
        &call("file_info", json!({"session_id":session,"path":"/text"}))?,
        rx.clone(),
    )
    .await
    .map_err(failure)?;
    assert_eq!(info["size"], 7);
    let tree = checked_execute(
        &remote,
        &selected,
        &session,
        &call(
            "directory_tree",
            json!({"session_id":session,"path":"/","limit":1,"request_id":request}),
        )?,
        rx.clone(),
    )
    .await
    .map_err(failure)?;
    let cursor = tree["next_cursor"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("expected continuation"))?;
    let wrong = call(
        "directory_tree",
        json!({"session_id":session,"path":"/other","limit":1,"request_id":request,"cursor":cursor}),
    )?;
    assert_eq!(
        checked_execute(&remote, &selected, &session, &wrong, rx.clone())
            .await
            .unwrap_err()
            .code,
        "INVALID_CURSOR"
    );
    let next = checked_execute(
        &remote,
        &selected,
        &session,
        &call(
            "directory_tree",
            json!({"session_id":session,"path":"/","limit":1,"request_id":request,"cursor":cursor}),
        )?,
        rx.clone(),
    )
    .await
    .map_err(failure)?;
    assert_ne!(tree["entries"][0]["path"], next["entries"][0]["path"]);
    for (name, extra) in [
        ("search_files", json!({"pattern":"te?t"})),
        ("search_content", json!({"query":"irs"})),
    ] {
        let mut params = json!({"path":"/","session_id":session,"request_id":request});
        params
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let page = checked_execute(
            &remote,
            &selected,
            &session,
            &call(name, params)?,
            rx.clone(),
        )
        .await
        .map_err(failure)?;
        assert_eq!(page["entries"][0]["path"], "/text");
        if name == "search_content" {
            assert_eq!(page["entries"][0]["line"], 1);
            assert_eq!(page["skipped"], 1);
            assert_eq!(page["skip_reasons"]["not_text_candidate"], 1);
            assert_eq!(page["truncated"], false);
        }
    }
    assert_eq!(executions.load(std::sync::atomic::Ordering::SeqCst), 1);
    let directory = checked_execute(
        &remote,
        &selected,
        &session,
        &call("list_directory", json!({"session_id":session,"path":"/"}))?,
        rx.clone(),
    )
    .await
    .map_err(failure)?;
    assert!(directory["entries"].as_array().is_some_and(|entries| {
        entries
            .iter()
            .any(|e| e["name"] == "link" && e["type"] == "symlink")
    }));
    let unsupported = call(
        "run_command",
        json!({"session_id":session,"command":"pwd","cwd":"/tmp","request_id":request}),
    )?;
    let before = executions.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        checked_execute(&remote, &selected, &session, &unsupported, rx.clone())
            .await
            .err()
            .map(|e| e.code),
        Some("UNSUPPORTED_SHELL".into())
    );
    assert_eq!(executions.load(std::sync::atomic::Ordering::SeqCst), before);
    let version = file["version"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing version"))?;
    let update = call(
        "write_file",
        json!({"session_id":session,"path":"/text","mode":"update","content":"second\n","expected_version":version,"request_id":request}),
    )?;
    remote
        .prepare(&selected, &session, &update)
        .await
        .map_err(failure)?;
    checked_execute(&remote, &selected, &session, &update, rx.clone())
        .await
        .map_err(failure)?;
    {
        let entries = files.lock().map_err(|_| anyhow::anyhow!("files lock"))?;
        assert_eq!(entries["/text"].bytes, b"second\r\n");
        assert_eq!(entries["/text"].permissions, 0o100640);
    }
    assert_eq!(
        checked_execute(&remote, &selected, &session, &update, rx.clone())
            .await
            .err()
            .map(|e| e.code),
        Some("FILE_CONFLICT".into())
    );
    let create = call(
        "write_file",
        json!({"session_id":session,"path":"/new","mode":"create","content":"created\n","request_id":request}),
    )?;
    checked_execute(&remote, &selected, &session, &create, rx.clone())
        .await
        .map_err(failure)?;
    assert_eq!(
        checked_execute(&remote, &selected, &session, &create, rx.clone())
            .await
            .err()
            .map(|e| e.code),
        Some("FILE_CONFLICT".into())
    );
    let link = call(
        "write_file",
        json!({"session_id":session,"path":"/link","mode":"create","content":"blocked","request_id":request}),
    )?;
    assert_eq!(
        checked_execute(&remote, &selected, &session, &link, rx.clone())
            .await
            .err()
            .map(|e| e.code),
        Some("SYMLINK_NOT_ALLOWED".into())
    );
    let updated = checked_execute(&remote, &selected, &session, &read_call, rx.clone())
        .await
        .map_err(failure)?;
    let edit = call(
        "edit_file",
        json!({"session_id":session,"request_id":request,"path":"/text","expected_version":updated["version"],"old_text":"second","new_text":"edited"}),
    )?;
    let preview = remote
        .prepare(&selected, &session, &edit)
        .await
        .map_err(failure)?;
    assert!(
        preview["diff"]
            .as_str()
            .is_some_and(|s| s.contains("-second") && s.contains("+edited"))
    );
    let changed = checked_execute(&remote, &selected, &session, &edit, rx.clone())
        .await
        .map_err(failure)?;
    let append = call(
        "append_file",
        json!({"session_id":session,"request_id":request,"path":"/text","expected_version":changed["version"],"content":"tail\n"}),
    )?;
    checked_execute(&remote, &selected, &session, &append, rx.clone())
        .await
        .map_err(failure)?;
    assert_eq!(files.lock().unwrap()["/text"].bytes, b"edited\r\ntail\r\n");
    let copy = call(
        "copy_path",
        json!({"session_id":session,"request_id":request,"source":"/text","destination":"/copy"}),
    )?;
    checked_execute(&remote, &selected, &session, &copy, rx.clone())
        .await
        .map_err(failure)?;
    let rename = call(
        "move_path",
        json!({"session_id":session,"request_id":request,"source":"/copy","destination":"/renamed"}),
    )?;
    checked_execute(&remote, &selected, &session, &rename, rx.clone())
        .await
        .map_err(failure)?;
    let delete = call(
        "delete_file",
        json!({"session_id":session,"request_id":request,"path":"/renamed"}),
    )?;
    checked_execute(&remote, &selected, &session, &delete, rx.clone())
        .await
        .map_err(failure)?;
    assert!(!files.lock().unwrap().contains_key("/renamed"));
    let records = remote
        .backups
        .manage(backups::Manage::Inspect)
        .await
        .map_err(failure)?
        .records;
    let deletion = records
        .iter()
        .find(|row| row.tool == "delete_file")
        .unwrap();
    let disk = remote.backups.disk().await.map_err(failure)?;
    assert_eq!(
        std::fs::read(disk.payload(deletion, 0).map_err(failure)?)?,
        b"edited\r\ntail\r\n"
    );
    let restore = Call::RestoreFiles(tiny_shell_mcp::contracts::RestoreFiles {
        session_id: session.clone(),
        request_id: request.clone(),
        tasks: vec![deletion.task.clone()],
        entry: None,
    });
    checked_execute(&remote, &selected, &session, &restore, rx.clone())
        .await
        .map_err(failure)?;
    assert_eq!(
        files.lock().unwrap()["/renamed"].bytes,
        b"edited\r\ntail\r\n"
    );
    assert!(
        checked_execute(&remote, &selected, &session, &restore, rx.clone())
            .await
            .is_err()
    );
    directory_operations(&remote, &files, &selected, &session, rx.clone()).await?;
    group_and_workspace(&remote, &files, &selected, &session, rx.clone()).await?;
    interrupted_changes(&remote, &files, &selected, &session, rx.clone()).await?;
    let timeout = call(
        "run_command",
        json!({"session_id":session,"command":"wait","request_id":request,"timeout_ms":1000}),
    )?;
    assert_eq!(
        checked_execute(&remote, &selected, &session, &timeout, rx)
            .await
            .err()
            .map(|e| e.code),
        Some("TIMEOUT".into())
    );
    remote.close(&session).await;
    listener.abort();
    let _ = listener.await;
    Ok(())
}

async fn group_and_workspace(
    remote: &McpRemote,
    files: &Files,
    target: &Target,
    session: &str,
    rx: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    use tiny_shell_mcp::{audit::Context, engine::Review, tasks::State};
    let workspace = crate::session::config::TempWorkspace::initialize_in(
        std::env::temp_dir().join("tiny-shell-workspace-fixtures"),
    )?;
    let folder = workspace.path().join("local");
    let other = workspace.path().join("other");
    std::fs::create_dir_all(&folder)?;
    std::fs::create_dir_all(&other)?;
    remote
        .backups
        .select_workspace(Some(folder.clone()))
        .await
        .map_err(failure)?;
    std::fs::write(folder.join("from.bin"), [0, 1, 2, 255])?;
    let id = uuid::Uuid::new_v4().to_string();
    let group = call(
        "apply_file_changes",
        json!({
            "session_id":session,"request_id":id,"changes":[
            {"op":"create_directory","path":"/site"},
            {"op":"write_file","mode":"create","path":"/site/page","content":"hello"},
            {"op":"transfer_file","mode":"create","direction":"upload","local_path":"from.bin","remote_path":"/site/data"},
            {"op":"transfer_file","mode":"create","direction":"download","local_path":"copy.txt","remote_path":"/text"},
            {"op":"write_local_file","mode":"create","path":"new.txt","content":"local"},
            {"op":"transfer_file","mode":"create","direction":"upload","local_path":"new.txt","remote_path":"/site/generated"},
            {"op":"transfer_file","mode":"create","direction":"download","local_path":"page.txt","remote_path":"/site/page"}
        ]}),
    )?;
    let preview = remote
        .prepare(target, session, &group)
        .await
        .map_err(failure)?;
    assert_eq!(preview["changes"].as_array().unwrap().len(), 7);
    assert_eq!(preview["count"], 7);
    assert!(
        preview["changes"][5]["diff"]
            .as_str()
            .unwrap()
            .contains("+local")
    );
    assert!(
        preview["changes"][1]["diff"]
            .as_str()
            .unwrap()
            .contains("+hello")
    );
    assert!(!files.lock().unwrap().contains_key("/site"));
    assert!(!folder.join("copy.txt").exists());
    let review = Review {
        id: id.clone(),
        client: "fixture".into(),
        target: target.clone(),
        call: group.clone(),
        state: State::Running,
        error: None,
        preview,
    };
    std::fs::write(folder.join("from.bin"), [1, 2, 3, 4])?;
    let context = Context::client("fixture");
    let execute = || remote.execute_task(&review, session, &context, rx.clone(), &|_| {});
    assert!(execute().await.is_err());
    assert!(!files.lock().unwrap().contains_key("/site"));
    std::fs::write(folder.join("from.bin"), [0, 1, 2, 255])?;
    remote
        .backups
        .select_workspace(Some(other.clone()))
        .await
        .map_err(failure)?;
    assert_eq!(execute().await.unwrap_err().code, "WORKSPACE_CHANGED");
    assert!(!files.lock().unwrap().contains_key("/site"));
    assert!(!other.join("copy.txt").exists());
    remote
        .backups
        .select_workspace(Some(folder.clone()))
        .await
        .map_err(failure)?;
    // Switching away and back still invalidates the previously approved plan.
    assert_eq!(execute().await.unwrap_err().code, "WORKSPACE_CHANGED");
    let outcome = checked_execute(remote, target, session, &group, rx.clone())
        .await
        .map_err(failure)?;
    assert_eq!(outcome["completed"], 7);
    assert_eq!(std::fs::read(folder.join("page.txt"))?, b"hello");
    assert_eq!(files.lock().unwrap()["/site/generated"].bytes, b"local");
    assert_eq!(outcome["changes"][4]["state"], "succeeded");
    assert_eq!(
        std::fs::read(folder.join("copy.txt"))?,
        files.lock().unwrap()["/text"].bytes
    );
    assert_eq!(
        files.lock().unwrap()["/site/data"].bytes,
        vec![0, 1, 2, 255]
    );
    let compare = call(
        "compare_files",
        json!({"session_id":session,"request_id":id,
        "local_path":"from.bin","remote_path":"/site/data"}),
    )?;
    assert_eq!(
        checked_execute(remote, target, session, &compare, rx.clone())
            .await
            .map_err(failure)?["equal"],
        true
    );
    let manifest = remote
        .backups
        .manage(backups::Manage::Inspect)
        .await
        .map_err(failure)?
        .records
        .into_iter()
        .find(|r| r.tool == "apply_file_changes")
        .unwrap();
    let undo = Call::RestoreFiles(tiny_shell_mcp::contracts::RestoreFiles {
        session_id: session.into(),
        request_id: id.clone(),
        tasks: vec![manifest.task],
        entry: None,
    });
    checked_execute(remote, target, session, &undo, rx.clone())
        .await
        .map_err(failure)?;
    assert!(!files.lock().unwrap().contains_key("/site"));
    assert!(!folder.join("new.txt").exists());
    assert!(!folder.join("page.txt").exists());
    assert!(!folder.join("copy.txt").exists());
    assert!(folder.join("from.bin").exists());
    local_overwrite_and_undo(remote, target, session, &folder, &other, rx.clone()).await?;
    files.lock().unwrap().insert(
        "/log".into(),
        Entry {
            bytes: format!("{}last line\n", "line\n".repeat(90000)).into_bytes(),
            modified: 1,
            permissions: 0o100600,
        },
    );
    let chunk = call(
        "read_file_chunk",
        json!({"path":"/log","session_id":session,"request_id":id,"tail_lines":1}),
    )?;
    let last = checked_execute(remote, target, session, &chunk, rx.clone())
        .await
        .map_err(failure)?;
    assert_eq!(last["content"], "last line\n");
    assert!(last.get("version").is_none());
    let later = call(
        "read_file_chunk",
        json!({"path":"/log","session_id":session,"request_id":id,"snapshot":last["snapshot"]}),
    )?;
    files.lock().unwrap().get_mut("/log").unwrap().modified += 1;
    assert_eq!(
        checked_execute(remote, target, session, &later, rx)
            .await
            .unwrap_err()
            .code,
        "FILE_CONFLICT"
    );
    Ok(())
}

async fn local_overwrite_and_undo(
    remote: &McpRemote,
    target: &Target,
    session: &str,
    folder: &std::path::Path,
    other: &std::path::Path,
    rx: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let path = folder.join("prefs.conf");
    let original = b"enabled=no\r\n";
    std::fs::write(&path, original)?;
    let id = uuid::Uuid::new_v4().to_string();
    let read = call(
        "read_local_file",
        json!({"session_id":session,"request_id":id,"path":"prefs.conf"}),
    )?;
    let before = checked_execute(remote, target, session, &read, rx.clone())
        .await
        .map_err(failure)?;
    let write = call(
        "write_local_file",
        json!({"session_id":session,"request_id":id,"path":"prefs.conf",
        "mode":"update","expected_version":before["version"],"content":"enabled=yes\n"}),
    )?;
    checked_execute(remote, target, session, &write, rx.clone())
        .await
        .map_err(failure)?;
    assert_eq!(std::fs::read(&path)?, b"enabled=yes\r\n");
    let stale = call(
        "apply_file_changes",
        json!({"session_id":session,"request_id":id,"changes":[
            {"op":"write_local_file","mode":"create","path":"never.txt","content":"new"},
            {"op":"write_local_file","mode":"update","path":"prefs.conf","content":"stale","expected_version":before["version"]}
        ]}),
    )?;
    let err = checked_execute(remote, target, session, &stale, rx.clone())
        .await
        .unwrap_err();
    assert_eq!(err.code, "FILE_CONFLICT");
    assert_eq!(err.result.unwrap()["change_index"], 1);
    assert!(!folder.join("never.txt").exists());
    let inventory = remote
        .backups
        .manage(backups::Manage::Inspect)
        .await
        .map_err(failure)?;
    let row = inventory
        .records
        .iter()
        .find(|r| r.tool == "write_local_file")
        .unwrap();
    let disk = remote.backups.disk().await.map_err(failure)?;
    assert_eq!(
        std::fs::read(disk.payload(row, 0).map_err(failure)?)?,
        original
    );
    let undo = Call::RestoreFiles(tiny_shell_mcp::contracts::RestoreFiles {
        session_id: session.into(),
        request_id: id,
        tasks: vec![row.task.clone()],
        entry: None,
    });
    remote
        .backups
        .select_workspace(Some(other.to_owned()))
        .await
        .map_err(failure)?;
    assert_eq!(
        checked_execute(remote, target, session, &undo, rx.clone())
            .await
            .unwrap_err()
            .code,
        "WORKSPACE_CHANGED"
    );
    assert!(!other.join("prefs.conf").exists());
    remote
        .backups
        .select_workspace(Some(folder.to_owned()))
        .await
        .map_err(failure)?;
    checked_execute(remote, target, session, &undo, rx)
        .await
        .map_err(failure)?;
    assert_eq!(std::fs::read(&path)?, original);
    Ok(())
}

async fn directory_operations(
    remote: &McpRemote,
    files: &Files,
    selected: &Target,
    session: &str,
    rx: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let task = |name: &str, mut args: Value| {
        args["request_id"] = uuid::Uuid::new_v4().to_string().into();
        args["session_id"] = session.into();
        call(name, args)
    };
    let mkdir = task(
        "create_directory",
        json!({"path":"/root/sub/empty","parents":true}),
    )?;
    checked_execute(remote, selected, session, &mkdir, rx.clone())
        .await
        .map_err(failure)?;
    let bytes = vec![0, 255, 1, 2];
    files.lock().unwrap().insert(
        "/root/sub/file".into(),
        Entry {
            bytes: bytes.clone(),
            permissions: 0o100640,
            modified: 4,
        },
    );
    let tree = task("directory_tree", json!({"path":"/root","max_depth":1}))?;
    let result = checked_execute(remote, selected, session, &tree, rx.clone())
        .await
        .map_err(failure)?;
    assert_eq!(result["truncated"], true);
    assert_eq!(result["truncation_reasons"], json!(["depth"]));
    let cp = task(
        "copy_path",
        json!({"source":"/root","destination":"/clone"}),
    )?;
    checked_execute(remote, selected, session, &cp, rx.clone())
        .await
        .map_err(failure)?;
    assert!(files.lock().unwrap().contains_key("/clone/sub/empty"));
    assert_eq!(files.lock().unwrap()["/clone/sub/file"].bytes, bytes);
    let deletion = task("delete_directory", json!({"path":"/root","recursive":true}))?;
    let flat = task(
        "delete_directory",
        json!({"path":"/root","recursive":false}),
    )?;
    assert_eq!(
        remote
            .prepare(selected, session, &flat)
            .await
            .unwrap_err()
            .code,
        "DIRECTORY_NOT_EMPTY"
    );
    let preview = remote
        .prepare(selected, session, &deletion)
        .await
        .map_err(failure)?;
    assert_eq!(preview["count"], 4);
    assert_eq!(preview["backup_bytes"], 4);
    let review = tiny_shell_mcp::engine::Review {
        id: uuid::Uuid::new_v4().to_string(),
        client: "fixture".into(),
        target: selected.clone(),
        call: deletion.clone(),
        state: tiny_shell_mcp::tasks::State::Running,
        error: None,
        preview,
    };
    files.lock().unwrap().insert(
        "/root/new".into(),
        Entry {
            bytes: vec![1],
            permissions: 0o100600,
            modified: 5,
        },
    );
    let error = remote
        .execute_task(
            &review,
            session,
            &tiny_shell_mcp::audit::Context::client("fixture"),
            rx.clone(),
            &|_| {},
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, "FILE_CONFLICT");
    assert_eq!(files.lock().unwrap()["/root/sub/file"].bytes, bytes);
    files.lock().unwrap().remove("/root/new");
    let disabled = backups::Settings {
        enabled: false,
        ..Default::default()
    };
    remote
        .backups
        .manage(backups::Manage::Save(disabled))
        .await
        .map_err(failure)?;
    let error = checked_execute(remote, selected, session, &deletion, rx.clone())
        .await
        .unwrap_err();
    assert_eq!(error.code, "BACKUP_DISABLED");
    assert!(files.lock().unwrap().contains_key("/root/sub/empty"));
    remote
        .backups
        .manage(backups::Manage::Save(Default::default()))
        .await
        .map_err(failure)?;
    let result = checked_execute(remote, selected, session, &deletion, rx.clone())
        .await
        .map_err(failure)?;
    assert_eq!(result["completed"], 4);
    assert!(!files.lock().unwrap().contains_key("/root"));
    let rows = remote
        .backups
        .manage(backups::Manage::Inspect)
        .await
        .map_err(failure)?
        .records;
    let row = rows.iter().find(|r| r.tool == "delete_directory").unwrap();
    let restore = Call::RestoreFiles(tiny_shell_mcp::contracts::RestoreFiles {
        session_id: session.into(),
        request_id: uuid::Uuid::new_v4().to_string(),
        tasks: vec![row.task.clone()],
        entry: None,
    });
    let disk = remote.backups.disk().await.map_err(failure)?;
    let idx = row
        .entries
        .iter()
        .position(|e| e.path == "/root/sub/file")
        .unwrap();
    let original = disk.payload(row, idx).map_err(failure)?;
    std::fs::write(&original, b"oops")?;
    assert!(
        checked_execute(remote, selected, session, &restore, rx.clone())
            .await
            .is_err()
    );
    assert!(!files.lock().unwrap().contains_key("/root"));
    std::fs::write(&original, &bytes)?;
    checked_execute(remote, selected, session, &restore, rx)
        .await
        .map_err(failure)?;
    assert!(files.lock().unwrap().contains_key("/root/sub/empty"));
    assert_eq!(files.lock().unwrap()["/root/sub/file"].bytes, bytes);
    Ok(())
}

async fn interrupted_changes(
    remote: &McpRemote,
    files: &Files,
    target: &Target,
    session: &str,
    rx: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    use tiny_shell_mcp::{audit::Context, engine::Review, tasks::State};
    let entry = |permissions| Entry {
        bytes: vec![3],
        permissions,
        modified: 1,
    };
    {
        let mut map = files.lock().unwrap();
        map.insert("/partial".into(), entry(0o40700));
        for path in ["/partial/a", "/partial/b", "/unconfirmed"] {
            map.insert(path.into(), entry(0o100600));
        }
    }
    let request = || uuid::Uuid::new_v4().to_string();
    let batch = call(
        "apply_file_changes",
        json!({"session_id":session,"request_id":request(),"changes":[
            {"op":"write_file","mode":"create","path":"/first","content":"first"},
            {"op":"delete_file","path":"/partial/a"},
            {"op":"write_file","mode":"create","path":"/last","content":"last"}
        ]}),
    )?;
    let group = Review {
        id: request(),
        client: "fixture".into(),
        target: target.clone(),
        state: State::Running,
        error: None,
        preview: remote
            .prepare(target, session, &batch)
            .await
            .map_err(failure)?,
        call: batch,
    };
    let err = remote
        .execute_task(
            &group,
            session,
            &Context::client("fixture"),
            rx.clone(),
            &|p| {
                if matches!(p, FileProgress::Applying { completed: 1, .. }) {
                    files.lock().unwrap().get_mut("/partial/a").unwrap().bytes = vec![7];
                }
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, "PARTIAL_EXECUTION");
    let result = err.result.unwrap();
    assert_eq!(result["changes"][0]["state"], "succeeded");
    assert_eq!(result["changes"][1]["state"], "failed");
    assert_eq!(result["changes"][2]["state"], "not_executed");
    assert!(!files.lock().unwrap().contains_key("/last"));
    assert_eq!(files.lock().unwrap()["/partial/a"].bytes, vec![7]);
    files.lock().unwrap().get_mut("/partial/a").unwrap().bytes = vec![3];
    let delete = call(
        "delete_directory",
        json!({"session_id":session,"path":"/partial","request_id":request(),"recursive":true}),
    )?;
    let review = Review {
        id: request(),
        client: "fixture".into(),
        target: target.clone(),
        call: delete.clone(),
        state: State::Running,
        error: None,
        preview: remote
            .prepare(target, session, &delete)
            .await
            .map_err(failure)?,
    };
    let on_progress = |p| {
        if matches!(p, FileProgress::Applying { completed: 1, .. }) {
            // Another actor edits the next item after the first deletion.
            files.lock().unwrap().get_mut("/partial/a").unwrap().bytes = vec![8];
        }
    };
    let failure_result = remote
        .execute_task(
            &review,
            session,
            &Context::client("fixture"),
            rx.clone(),
            &on_progress,
        )
        .await
        .unwrap_err();
    assert_eq!(failure_result.code, "PARTIAL_EXECUTION");
    let counts = failure_result.result.unwrap();
    assert_eq!(counts["completed"], 1);
    assert_eq!(counts["failed"], 1);
    assert_eq!(counts["not_attempted"], 1);
    assert_eq!(counts["stopped_at"], "/partial/a");
    assert!(!files.lock().unwrap().contains_key("/partial/b"));
    let undo = Call::RestoreFiles(tiny_shell_mcp::contracts::RestoreFiles {
        session_id: session.into(),
        request_id: request(),
        tasks: vec![review.id],
        entry: None,
    });
    checked_execute(remote, target, session, &undo, rx.clone())
        .await
        .map_err(failure)?;
    assert_eq!(files.lock().unwrap()["/partial/a"].bytes, vec![8]);
    assert_eq!(files.lock().unwrap()["/partial/b"].bytes, vec![3]);
    let unconfirmed = call(
        "delete_file",
        json!({"session_id":session,"request_id":request(),"path":"/unconfirmed"}),
    )?;
    let error = checked_execute(remote, target, session, &unconfirmed, rx)
        .await
        .unwrap_err();
    assert_eq!(error.code, "OUTCOME_UNKNOWN");
    let result = error.result.unwrap();
    assert_eq!(result["completed"], 0);
    assert_eq!(result["uncertain"], true);
    assert_eq!(result["unknown"], 1);
    let inventory = remote
        .backups
        .manage(backups::Manage::Inspect)
        .await
        .map_err(failure)?;
    assert!(
        inventory
            .records
            .iter()
            .any(|r| r.uncertain && r.completed == 0 && r.entries[0].path == "/unconfirmed")
    );
    Ok(())
}
