//! MCP uses independent SSH channels and reuses the existing authentication and text codecs.
use super::{
    SftpClientHandler,
    text_file::{self, RemoteTextFile, RemoteTextSave, SaveRemoteTextOutcome},
};
use crate::session::config::{ConfigStore, ConnectionType, Session};
use async_trait::async_trait;
use russh::{ChannelMsg, Disconnect};
use russh_sftp::{client::SftpSession, protocol::OpenFlags};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tiny_shell_mcp::{
    contracts::{Call, Failure, MAX_OUTPUT, MAX_TEXT, Result, WriteMode},
    engine::{FileProgress, Remote, Target},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::watch,
};

type Ssh = Arc<russh::client::Handle<SftpClientHandler>>;
pub(crate) mod backups;
mod operations;
mod query;
mod stream;
#[cfg(test)]
#[path = "mcp_service_tests.rs"]
mod tests;
pub(crate) mod workspace;
struct Connection {
    ssh: Ssh,
    sftp: Arc<SftpSession>,
    write: tokio::sync::Mutex<()>,
    pages: Mutex<query::Pages>,
}
pub(crate) struct McpRemote {
    pub(crate) backups: backups::Vault,
    sessions: Mutex<HashMap<String, Arc<Connection>>>,
    credentials: Mutex<HashMap<String, Session>>,
    #[cfg(test)]
    test_config: Option<ConfigStore>,
    #[cfg(test)]
    test_known_hosts: Option<std::path::PathBuf>,
}
impl McpRemote {
    pub fn new(profile: &std::path::Path) -> Self {
        Self {
            backups: backups::Vault::new(profile),
            sessions: Mutex::new(HashMap::new()),
            credentials: Mutex::new(HashMap::new()),
            #[cfg(test)]
            test_config: None,
            #[cfg(test)]
            test_known_hosts: None,
        }
    }
    pub fn credentials(&self, id: String, session: Session) -> Result<()> {
        self.credentials
            .lock()
            .map_err(|_| Failure::new("INTERNAL_ERROR"))?
            .insert(id, session);
        Ok(())
    }
    pub fn discard_credentials(&self, id: &str) {
        if let Ok(mut credentials) = self.credentials.lock() {
            credentials.remove(id);
        }
    }
    async fn config(&self) -> Result<ConfigStore> {
        #[cfg(test)]
        if let Some(config) = &self.test_config {
            return Ok(config.clone());
        }
        tokio::task::spawn_blocking(ConfigStore::load)
            .await
            .map_err(|_| Failure::new("CONFIG_ERROR"))?
            .map_err(|_| Failure::new("CONFIG_ERROR"))
    }
    fn connection(&self, id: &str) -> Result<Arc<Connection>> {
        self.sessions
            .lock()
            .map_err(|_| Failure::new("INTERNAL_ERROR"))?
            .get(id)
            .cloned()
            .ok_or_else(|| Failure::new("SESSION_NOT_FOUND"))
    }
}
pub(crate) fn target(session: &Session, config: &ConfigStore) -> Target {
    let key = session
        .managed_key_id
        .as_deref()
        .and_then(|id| config.get_managed_key(id))
        .map(|k| (&k.inline_content, &k.passphrase));
    let fields = json!([
        session.host,
        session.port,
        session.user,
        session.auth,
        session.password,
        session.private_key_path,
        session.private_key_inline,
        session.passphrase,
        session.managed_key_id,
        key,
        session.proxy_type,
        session.proxy_host,
        session.proxy_port,
        session.proxy_user,
        session.proxy_password,
        config.global_proxy_type(),
        config.global_proxy_host(),
        config.global_proxy_port(),
        config.global_proxy_user(),
        config.global_proxy_password()
    ]);
    Target {
        id: session.id.clone(),
        name: session.name.clone(),
        group: session.group.clone(),
        host: session.host.clone(),
        port: session.port,
        user: session.user.clone(),
        digest: hex::encode(Sha256::digest(fields.to_string().as_bytes())),
    }
}
fn revision(file: &RemoteTextFile) -> String {
    hex::encode(Sha256::digest(
        format!(
            "{}:{:?}:{:?}",
            file.revision.sha256, file.revision.modified, file.revision.permissions
        )
        .as_bytes(),
    ))
}
async fn no_links(sftp: &SftpSession, path: &str, allow_missing: bool) -> Result<()> {
    let pieces = path
        .split('/')
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>();
    if pieces.iter().any(|p| matches!(*p, "." | "..")) {
        return Err(Failure::new("INVALID_ARGUMENT"));
    }
    let mut current = String::new();
    for (i, piece) in pieces.iter().enumerate() {
        current.push('/');
        current.push_str(piece);
        match sftp.symlink_metadata(&current).await {
            Ok(metadata) => match query::kind(&metadata) {
                "directory" => {}
                "file" if i + 1 == pieces.len() => {}
                "symlink" => return Err(Failure::new("SYMLINK_NOT_ALLOWED")),
                _ => return Err(Failure::new("UNSUPPORTED_FILE_TYPE")),
            },
            Err(_)
                if allow_missing
                    && i + 1 == pieces.len()
                    && matches!(sftp.try_exists(&current).await, Ok(false)) => {}
            Err(_) => return Err(Failure::new("FILE_ERROR")),
        }
    }
    Ok(())
}
async fn read(sftp: &SftpSession, path: &str) -> Result<RemoteTextFile> {
    let meta = sftp
        .metadata(path)
        .await
        .map_err(|_| Failure::new("FILE_ERROR"))?;
    if query::kind(&meta) != "file" || meta.size.is_some_and(|s| s > MAX_TEXT as u64) {
        return Err(Failure::new("FILE_LIMIT"));
    }
    let file = sftp
        .open(path)
        .await
        .map_err(|_| Failure::new("FILE_ERROR"))?;
    let mut bytes = Vec::new();
    file.take(MAX_TEXT as u64 + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| Failure::new("FILE_ERROR"))?;
    if bytes.len() > MAX_TEXT {
        return Err(Failure::new("FILE_LIMIT"));
    }
    let file = text_file::decode_remote_text(bytes, meta.mtime, meta.permissions)
        .map_err(|_| Failure::new("UNSUPPORTED_ENCODING"))?;
    if file.content.contains('\0') {
        return Err(Failure::new("UNSUPPORTED_ENCODING"));
    }
    Ok(file)
}
#[async_trait]
impl Remote for McpRemote {
    fn app_version(&self) -> &'static str {
        env!("CARGO_PKG_VERSION")
    }
    async fn targets(&self) -> Result<Vec<Target>> {
        let config = self.config().await?;
        Ok(config
            .sessions()
            .iter()
            .filter(|s| s.connection_type == ConnectionType::Ssh)
            .map(|s| target(s, &config))
            .collect())
    }
    async fn prepare(&self, target: &Target, session: &str, call: &Call) -> Result<Value> {
        let conn = self.connection(session)?;
        operations::preview(self, &conn, target, call).await
    }
    async fn execute_task(
        &self,
        review: &tiny_shell_mcp::engine::Review,
        session: &str,
        context: &tiny_shell_mcp::audit::Context,
        cancel: watch::Receiver<bool>,
        progress: &(dyn Fn(FileProgress) + Sync),
    ) -> Result<Value> {
        if !review.call.file_mutation() {
            return self
                .execute(&review.target, session, &review.call, cancel)
                .await;
        }
        let conn = self.connection(session)?;
        operations::commit(self, &conn, review, context, cancel, progress).await
    }
    async fn execute(
        &self,
        selected: &Target,
        id: &str,
        call: &Call,
        mut cancel: watch::Receiver<bool>,
    ) -> Result<Value> {
        // Revalidate the actual persisted target at the last service boundary.
        let config = self.config().await?;
        let original = config
            .get(&selected.id)
            .filter(|s| {
                s.connection_type == ConnectionType::Ssh
                    && target(s, &config).digest == selected.digest
            })
            .cloned()
            .ok_or_else(|| Failure::new("CONNECTION_NOT_ALLOWED"))?;
        if *cancel.borrow() {
            return Err(Failure::new("OUTCOME_UNKNOWN"));
        }
        if matches!(call, Call::OpenSession(_)) {
            let provided = self
                .credentials
                .lock()
                .map_err(|_| Failure::new("INTERNAL_ERROR"))?
                .remove(id);
            let mut session = original;
            if let Some(provided) = provided {
                // Credential UI may supply authentication fields, never a new host/user/proxy target.
                session.password = provided.password;
                session.passphrase = provided.passphrase;
                session.auth = provided.auth;
                session.managed_key_id = provided.managed_key_id;
                session.private_key_inline = provided.private_key_inline;
                session.private_key_path = provided.private_key_path;
            }
            if let Some(key) = session
                .managed_key_id
                .as_deref()
                .and_then(|k| config.get_managed_key(k))
            {
                session.private_key_inline = key.inline_content.clone();
                session.passphrase = key.passphrase.clone();
                session.private_key_path.clear();
            }
            if session.requires_credential_prompt() {
                return Err(Failure::new("AUTH_REQUIRED"));
            }
            let handler = SftpClientHandler::new(&session.host, session.port)
                .map_err(|_| Failure::new("SSH_CONNECT_FAILED"))?;
            #[cfg(test)]
            let handler = if let Some(path) = &self.test_known_hosts {
                SftpClientHandler::in_path(&session.host, session.port, path.clone())
                    .map_err(|_| Failure::new("SSH_CONNECT_FAILED"))?
            } else {
                handler
            };
            let ssh = super::connection::connect_with_handler(&session, &config, handler)
                .await
                .map_err(|_| Failure::new("SSH_CONNECT_FAILED"))?;
            let channel = ssh
                .channel_open_session()
                .await
                .map_err(|_| Failure::new("SSH_CONNECT_FAILED"))?;
            channel
                .request_subsystem(true, "sftp")
                .await
                .map_err(|_| Failure::new("SFTP_UNAVAILABLE"))?;
            let sftp = SftpSession::new(channel.into_stream())
                .await
                .map_err(|_| Failure::new("SFTP_UNAVAILABLE"))?;
            self.sessions
                .lock()
                .map_err(|_| Failure::new("INTERNAL_ERROR"))?
                .insert(
                    id.to_owned(),
                    Arc::new(Connection {
                        ssh,
                        sftp: Arc::new(sftp),
                        write: tokio::sync::Mutex::new(()),
                        pages: Mutex::default(),
                    }),
                );
            return Ok(json!({"session_id":id}));
        }
        if matches!(call, Call::CloseSession(_)) {
            self.close(id).await;
            return Ok(json!({"closed":true}));
        }
        let connection = self.connection(id)?;
        match call {
            Call::RunCommand(p) => {
                if p.cwd.is_some() {
                    return Err(Failure::new("UNSUPPORTED_SHELL"));
                }
                let mut channel = connection
                    .ssh
                    .channel_open_session()
                    .await
                    .map_err(|_| Failure::new("SSH_ERROR"))?;
                channel
                    .exec(true, p.command.as_bytes())
                    .await
                    .map_err(|_| Failure::new("OUTCOME_UNKNOWN"))?;
                let mut stdout = Vec::new();
                let mut stderr = Vec::new();
                let mut exit_code = None;
                let mut truncated = false;
                let deadline = tokio::time::sleep(Duration::from_millis(p.timeout_ms));
                tokio::pin!(deadline);
                loop {
                    let message = tokio::select! {
                        message=channel.wait()=>message,
                        _=cancel.changed()=>{let _=channel.close().await;return Err(Failure::new("OUTCOME_UNKNOWN").with_result(json!({"stdout":String::from_utf8_lossy(&stdout),"stderr":String::from_utf8_lossy(&stderr),"exit_code":exit_code,"truncated":truncated})));},
                        _=&mut deadline=>{let _=channel.close().await;return Err(Failure::new("TIMEOUT").with_result(json!({"stdout":String::from_utf8_lossy(&stdout),"stderr":String::from_utf8_lossy(&stderr),"exit_code":exit_code,"truncated":truncated})));},
                    };
                    match message {
                        Some(ChannelMsg::Data { data }) => {
                            let left = MAX_OUTPUT.saturating_sub(stdout.len() + stderr.len());
                            truncated |= data.len() > left;
                            stdout.extend_from_slice(&data[..data.len().min(left)]);
                        }
                        Some(ChannelMsg::ExtendedData { data, .. }) => {
                            let left = MAX_OUTPUT.saturating_sub(stdout.len() + stderr.len());
                            truncated |= data.len() > left;
                            stderr.extend_from_slice(&data[..data.len().min(left)]);
                        }
                        Some(ChannelMsg::ExitStatus { exit_status }) => {
                            exit_code = Some(exit_status)
                        }
                        Some(ChannelMsg::Close) | None => break,
                        _ => {}
                    }
                }
                if exit_code.is_none() {
                    return Err(Failure::new("OUTCOME_UNKNOWN"));
                }
                Ok(
                    json!({"stdout":String::from_utf8_lossy(&stdout),"stderr":String::from_utf8_lossy(&stderr),"exit_code":exit_code,"truncated":truncated}),
                )
            }
            Call::ListDirectory(p) => {
                let entries = query::entries(&connection, &p.path).await?;
                let page=entries.iter().skip(p.offset).take(p.limit).map(|e|{let meta=&e.attrs;json!({"name":e.filename,"type":query::kind(meta),"size":meta.size,"modified":meta.mtime})}).collect::<Vec<_>>();
                Ok(
                    json!({"entries":page,"next_offset":(p.offset.saturating_add(p.limit)<entries.len()).then_some(p.offset.saturating_add(p.limit))}),
                )
            }
            Call::ReadFile(p) => {
                no_links(&connection.sftp, &p.path, false).await?;
                let file = read(&connection.sftp, &p.path).await?;
                query::text_page(&file, p)
            }
            Call::ReadLocalFile(_) | Call::ListLocalDirectory(_) | Call::CompareFiles(_) => {
                tokio::select! {
                    result=tokio::time::timeout(Duration::from_secs(60),operations::workspace_query(self,&connection,call))=>result.map_err(|_|Failure::new("TIMEOUT"))?,
                    _=cancel.changed()=>Err(Failure::new("CANCELLED")),
                }
            }
            Call::ReadFileChunk(p) => {
                tokio::select! {
                    result=tokio::time::timeout(Duration::from_secs(60),stream::chunk(&connection.sftp,p))=>result.map_err(|_|Failure::new("TIMEOUT"))?,
                    _=cancel.changed()=>Err(Failure::new("CANCELLED")),
                }
            }
            Call::FileInfo(p) => {
                no_links(&connection.sftp, &p.path, false).await?;
                let meta = connection
                    .sftp
                    .symlink_metadata(&p.path)
                    .await
                    .map_err(|_| Failure::new("FILE_ERROR"))?;
                Ok(
                    json!({"path":p.path,"type":query::kind(&meta),"size":meta.size,"modified":meta.mtime,"permissions":meta.permissions}),
                )
            }
            Call::DirectoryTree(_) | Call::SearchFiles(_) | Call::SearchContent(_) => {
                tokio::select! {
                    result=tokio::time::timeout(Duration::from_secs(60),query::scan(&connection,call))=>result.map_err(|_|Failure::new("TIMEOUT"))?,
                    _=cancel.changed()=>Err(Failure::new("CANCELLED")),
                }
            }
            // A direct call has no trusted approval scope or audit identity.
            call if call.file_mutation() => Err(Failure::new("PREVIEW_UNAVAILABLE")),
            _ => Err(Failure::new("INVALID_ARGUMENT")),
        }
    }
    async fn close(&self, id: &str) {
        let connection = self
            .sessions
            .lock()
            .ok()
            .and_then(|mut sessions| sessions.remove(id));
        if let Some(connection) = connection {
            let _saving = connection.write.lock().await;
            let _ = connection
                .ssh
                .disconnect(Disconnect::ByApplication, "MCP session closed", "")
                .await;
        }
    }
}
