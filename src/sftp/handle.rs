use std::sync::Arc;

use tokio::sync::mpsc::{self, Sender};

use super::{SftpCommand, SftpControl};
use crate::sftp::text_file::RemoteTextSave;

pub struct SftpHandle {
    pub(crate) connection_id: uuid::Uuid,
    commands: Sender<SftpCommand>,
    controls: Arc<super::SftpControlQueue>,
}

impl Clone for SftpHandle {
    fn clone(&self) -> Self {
        Self {
            connection_id: self.connection_id,
            commands: self.commands.clone(),
            controls: self.controls.clone(),
        }
    }
}

impl SftpHandle {
    pub(crate) fn new(
        connection_id: uuid::Uuid,
        commands: Sender<SftpCommand>,
        controls: Arc<super::SftpControlQueue>,
    ) -> Self {
        Self {
            connection_id,
            commands,
            controls,
        }
    }

    pub(crate) fn send_command(&self, command: SftpCommand) -> bool {
        match self.commands.try_send(command) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                tracing::warn!("sftp command queue is full; dropping command");
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                tracing::debug!("sftp command dropped because its receiver is closed");
                false
            }
        }
    }

    pub fn list_dir(&self, path: String) {
        self.send_command(SftpCommand::ListDir(path));
    }

    pub(crate) fn completion_directories(
        &self,
        path: String,
    ) -> Option<tokio::sync::oneshot::Receiver<Vec<String>>> {
        let (reply, response) = tokio::sync::oneshot::channel();
        self.send_command(SftpCommand::CompletionDirectories { path, reply })
            .then_some(response)
    }

    pub fn list_directory_tree(&self, path: String) {
        self.send_command(SftpCommand::ListDirectoryTree(path));
    }

    pub fn measure_latency(&self) {
        self.send_command(SftpCommand::MeasureLatency);
    }

    pub fn download(&self, remote: String, local_dir: String) {
        self.send_command(SftpCommand::Download { remote, local_dir });
    }

    pub fn resume_download(
        &self,
        id: String,
        remote: String,
        local_dir: String,
        source_size: Option<u64>,
        source_modified: Option<u64>,
    ) {
        self.send_command(SftpCommand::ResumeDownload {
            id,
            remote,
            local_dir,
            source_size,
            source_modified,
        });
    }

    pub fn upload_paths(&self, locals: Vec<String>, remote_dir: String) {
        self.send_command(SftpCommand::UploadPaths { locals, remote_dir });
    }

    pub fn resume_upload(
        &self,
        id: String,
        local: String,
        remote_dir: String,
        source_size: Option<u64>,
        source_modified: Option<u64>,
    ) {
        self.send_command(SftpCommand::ResumeUpload {
            id,
            local,
            remote_dir,
            source_size,
            source_modified,
        });
    }

    pub fn edit_file(&self, remote_path: String) {
        self.send_command(SftpCommand::EditFile {
            remote_path,
            editor: None,
        });
    }

    pub fn edit_file_with(&self, remote_path: String, editor: String) {
        self.send_command(SftpCommand::EditFile {
            remote_path,
            editor: Some(editor),
        });
    }

    /// 下载文件内容到内存,供内置编辑器使用。
    pub fn download_file_content(&self, remote_path: String) {
        self.send_command(SftpCommand::DownloadFileContent { remote_path });
    }

    pub fn save_file_content(&self, save: RemoteTextSave) {
        self.send_command(SftpCommand::SaveFileContent(save));
    }

    pub fn close(&self) {
        self.controls.send(SftpControl::Close);
    }

    pub fn pause_transfer(&self, id: String) {
        self.controls.send(SftpControl::PauseTransfer(id));
    }

    pub fn resume_transfer(&self, id: String) {
        self.controls.send(SftpControl::ResumeTransfer(id));
    }

    pub fn cancel_transfer(&self, id: String) {
        self.controls.send(SftpControl::CancelTransfer(id));
    }
}
