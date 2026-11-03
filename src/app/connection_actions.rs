use gpui::{Context, Window};
use rust_i18n::t;
use uuid::Uuid;

use crate::{
    PaneLayout, TabGroup, TinyShell,
    backend::{local, remote_desktop, ssh},
    session::config::{AuthMethod, ConnectionType, Session},
    terminal::{BackendCommand, TerminalTab},
};

impl TinyShell {
    pub(crate) fn open_connection_session(&mut self, session: Session, cx: &mut Context<Self>) {
        match session.connection_type {
            ConnectionType::Ssh => self.open_ssh_session(session, cx),
            ConnectionType::Rdp => self.open_rdp_session(session, cx),
        }
    }

    pub(crate) fn edit_saved_session(
        &mut self,
        session_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.config.get(&session_id).cloned() else {
            self.status = t!("saved_session_not_found").into();
            cx.notify();
            return;
        };
        let owner = cx.entity();
        window.defer(cx, move |_, cx| {
            crate::app::connection_manager::ssh_editor_window::open(
                owner,
                crate::app::connection_manager::ssh_editor_window::SshEditorRequest::Edit {
                    session,
                },
                cx,
            );
        });
    }

    pub(crate) fn clone_saved_session(
        &mut self,
        session_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.config.get(&session_id).cloned() else {
            self.status = t!("saved_session_not_found").into();
            cx.notify();
            return;
        };
        let owner = cx.entity();
        window.defer(cx, move |_, cx| {
            crate::app::connection_manager::ssh_editor_window::open(
                owner,
                crate::app::connection_manager::ssh_editor_window::SshEditorRequest::Clone {
                    session,
                },
                cx,
            );
        });
    }

    pub(crate) fn remove_saved_session(&mut self, session_id: String, cx: &mut Context<Self>) {
        let owner = cx.entity();
        let mut staged = self.config.clone();
        staged.remove(&session_id);
        self.commit_staged_config_async(
            staged,
            {
                let owner = owner.clone();
                move |this, cx| {
                    let message = t!("session_removed").to_string();
                    this.status = message.clone().into();
                    crate::feedback::Feedback::success_for_owner(&owner, cx, message);
                    cx.notify();
                }
            },
            move |this, error, cx| {
                tracing::warn!("failed to remove saved session: {error:#}");
                let message = t!("config_save_failed", error = format!("{error:#}")).to_string();
                this.status = message.clone().into();
                crate::feedback::Feedback::error_for_owner(&owner, cx, message);
                cx.notify();
            },
            cx,
        );
    }

    pub(crate) fn set_ssh_auth_method(&mut self, method: AuthMethod, cx: &mut Context<Self>) {
        self.ssh_auth_method = method;
        if method == AuthMethod::Config {
            self.refresh_ssh_config();
            self.ssh_config_selected = None;
        }
        cx.notify();
    }

    pub(crate) fn refresh_ssh_config(&mut self) {
        self.ssh_config_entries =
            crate::session::ssh_config::parse_ssh_config().unwrap_or_default();
    }

    pub(crate) fn select_ssh_config_entry(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ssh_config_selected = Some(index);
        if let Some(entry) = self.ssh_config_entries.get(index) {
            Self::set_input_value(
                &self.connection_inputs.session_name_input,
                entry.host_alias.clone(),
                window,
                cx,
            );
            Self::set_input_value(
                &self.connection_inputs.host_input,
                entry.hostname.clone(),
                window,
                cx,
            );
            Self::set_input_value(
                &self.connection_inputs.port_input,
                entry.port.to_string(),
                window,
                cx,
            );
            // If no user specified in config, use current system user
            let user = if entry.user.is_empty() {
                std::env::var("USER")
                    .or_else(|_| std::env::var("USERNAME"))
                    .unwrap_or_else(|_| "root".to_string())
            } else {
                entry.user.clone()
            };
            Self::set_input_value(&self.connection_inputs.user_input, user, window, cx);
            Self::set_input_value(
                &self.connection_inputs.key_path_input,
                entry.identity_files.first().cloned().unwrap_or_default(),
                window,
                cx,
            );
            Self::set_input_value(
                &self.connection_inputs.password_input,
                String::new(),
                window,
                cx,
            );
            Self::set_input_value(
                &self.connection_inputs.key_inline_input,
                String::new(),
                window,
                cx,
            );
            Self::set_input_value(
                &self.connection_inputs.passphrase_input,
                String::new(),
                window,
                cx,
            );
            // Auto-connect on selection
            self.connect_ssh(window, cx);
        }
    }

    pub(crate) fn set_ssh_proxy_type(&mut self, proxy_type: String, cx: &mut Context<Self>) {
        self.ssh_proxy_type = proxy_type;
        cx.notify();
    }

    pub(crate) fn connect_saved_session(
        &mut self,
        session_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        tracing::info!(
            "[ui] user clicked to connect saved session '{}'",
            session_id
        );
        let Some(session) = self.config.get(&session_id).cloned() else {
            self.status = t!("saved_session_not_found").into();
            cx.notify();
            return;
        };
        if session.requires_credential_prompt() {
            let owner = cx.entity();
            window.defer(cx, move |_, cx| {
                crate::app::connection_manager::ssh_editor_window::open(
                    owner,
                    crate::app::connection_manager::ssh_editor_window::SshEditorRequest::Credentials {
                        session,
                    },
                    cx,
                );
            });
            return;
        }
        self.open_connection_session(session, cx);
    }

    pub(crate) fn open_ssh_session(&mut self, mut session: Session, cx: &mut Context<Self>) {
        self.set_active_system_info_tab(None);
        self.home_page_open = false;
        let ordinal = self.allocate_tab_group_ordinal();
        tracing::info!(
            "[session] opening ssh tab for session '{}' ({}@{})",
            session.name,
            session.user,
            session.host
        );

        // Persist recency on the saved session, so Overview can show an
        // accurate, stable "recently used" list across application restarts.
        let last_used = chrono::Local::now().to_rfc3339();
        session.last_used = Some(last_used.clone());
        if let Some(mut saved_session) = self.config.get(&session.id).cloned() {
            saved_session.last_used = Some(last_used);
            let mut staged = self.config.clone();
            staged.upsert(saved_session);
            self.commit_staged_config_async(
                staged,
                |_, _| {},
                |_, error, _| tracing::warn!("failed to save session recency: {error:#}"),
                cx,
            );
        }

        // Resolve managed key reference: fill inline content from the
        // ManagedKey so the backend can authenticate without the original file.
        if let Some(mk_id) = &session.managed_key_id {
            if let Some(mk) = self.config.get_managed_key(mk_id) {
                session.private_key_inline = mk.inline_content.clone();
                session.private_key_path.clear();
                if session.passphrase.is_empty() {
                    session.passphrase = mk.passphrase.clone();
                }
            } else {
                tracing::warn!(
                    "[session] managed key '{}' not found, falling back to explicit key",
                    mk_id
                );
            }
        }

        let id = Uuid::new_v4().to_string();
        let events = self.backend_events_sender(cx);
        let proxy_config = self.config.clone();
        self.register_backend_route(id.clone(), cx);
        let backend = ssh::spawn_ssh_terminal(
            self.runtime.handle(),
            ssh::SshTerminalRequest::new(
                id.clone(),
                session.clone(),
                proxy_config.clone(),
                crate::app::constants::DEFAULT_COLS,
                crate::app::constants::DEFAULT_ROWS,
                1,
            ),
            events.clone(),
        );
        let tab = TerminalTab::new_ssh(id.clone(), &session, backend, events.clone());
        let group_id = Uuid::new_v4().to_string();
        let group = TabGroup {
            id: group_id.clone(),
            drag_id: crate::app::next_tab_drag_id(),
            ordinal,
            title: session.name.clone(),
            pane_root: PaneLayout::Single(id.clone()),
            sftp: Some(crate::terminal::SftpUiState {
                current_path: "/".into(),
                status: rust_i18n::t!("sftp_connecting").to_string(),
                entries: Vec::new(),
                directory_entries: std::collections::HashMap::new(),
                expanded_directories: std::collections::HashSet::new(),
                selected_path: None,
                selected_entries: std::collections::HashSet::new(),
                home_dir: String::new(),
                home_confirmed: false,
                follow_terminal_cwd: self.config.sftp_follow_terminal_cwd(),
                initial_terminal_cwd_synced: false,
                latency_ms: None,
                timezone: Default::default(),
            }),
        };
        self.install_terminal_tab(tab, group);
        if let Some(tab) = self.terminal_tab_mut(&id) {
            tab.feed_status_line(&rust_i18n::t!("starting_connection"));
        }
        self.sftp_workspace.pending_path_sync = Some("/".into());
        self.tabs_scroll_handle
            .scroll_to_item(self.terminal_tab_count() - 1);
        if let Some(session_id) = self.active_session_id()
            && let Some(index) = self
                .config
                .sessions()
                .iter()
                .position(|s| s.id == session_id)
        {
            self.saved_scroll_handle.scroll_to_item(index);
        }
        cx.notify();
        self.register_backend_route(group_id.clone(), cx);
        let session_id = session.id.clone();
        let sftp_handle = crate::sftp::spawn_sftp(
            self.runtime.handle(),
            group_id.clone(),
            session,
            proxy_config,
            events,
        );
        self.sftp_handles
            .insert(group_id.clone(), sftp_handle.clone());
        self.transfer_manager.bind_session(session_id, sftp_handle);
        self.status = t!("ssh_tab_opened").into();
        cx.notify();
    }

    pub(crate) fn open_rdp_session(&mut self, mut session: Session, cx: &mut Context<Self>) {
        #[cfg(not(target_os = "windows"))]
        {
            self.set_active_system_info_tab(None);
            self.home_page_open = false;
        }
        tracing::info!(
            "[session] opening RDP session '{}' ({}@{})",
            session.name,
            session.user,
            session.host
        );

        let last_used = chrono::Local::now().to_rfc3339();
        session.last_used = Some(last_used.clone());
        if let Some(mut saved_session) = self.config.get(&session.id).cloned() {
            saved_session.last_used = Some(last_used);
            let mut staged = self.config.clone();
            staged.upsert(saved_session);
            self.commit_staged_config_async(
                staged,
                |_, _| {},
                |_, error, _| tracing::warn!("failed to save RDP session recency: {error:#}"),
                cx,
            );
        }

        #[cfg(target_os = "windows")]
        {
            match crate::backend::windows_rdp::launch(&session) {
                Ok(()) => self.status = t!("rdp_system_started").into(),
                Err(error) => {
                    tracing::error!("failed to launch Windows Remote Desktop: {error:#}");
                    self.status = t!("rdp_system_start_failed").into();
                }
            }
            cx.notify();
        }

        #[cfg(not(target_os = "windows"))]
        let ordinal = self.allocate_tab_group_ordinal();

        #[cfg(not(target_os = "windows"))]
        {
            tracing::info!(
                "[session] opening FreeRDP tab for session '{}' ({}@{})",
                session.name,
                session.user,
                session.host
            );

            let id = Uuid::new_v4().to_string();
            let events = self.backend_events_sender(cx);
            self.register_backend_route(id.clone(), cx);
            let (backend, mailbox) = remote_desktop::spawn_remote_desktop_terminal(
                self.runtime.handle(),
                remote_desktop::RemoteDesktopRequest::new(
                    id.clone(),
                    session.clone(),
                    remote_desktop::DEFAULT_REMOTE_DESKTOP_WIDTH,
                    remote_desktop::DEFAULT_REMOTE_DESKTOP_HEIGHT,
                    1,
                ),
                events.clone(),
            );
            let tab = TerminalTab::new_rdp(id.clone(), &session, backend, events.clone(), mailbox);
            let group = TabGroup {
                id: Uuid::new_v4().to_string(),
                drag_id: crate::app::next_tab_drag_id(),
                ordinal,
                title: session.name.clone(),
                pane_root: PaneLayout::Single(id.clone()),
                sftp: None,
            };
            self.install_terminal_tab(tab, group);
            if let Some(tab) = self.terminal_tab_mut(&id) {
                tab.feed_status_line(&rust_i18n::t!("starting_connection"));
            }
            self.tabs_scroll_handle
                .scroll_to_item(self.terminal_tab_count() - 1);
            self.status = t!("rdp_tab_opened").into();
            cx.notify();
        }
    }

    /// Retry a single disconnected tab by its ID.
    /// For SSH tabs: spawns a new SSH connection and restarts SFTP. RDP tabs
    /// use the remote-desktop worker boundary and do not create an SFTP tab.
    /// For local tabs: spawns a new local shell.
    ///
    /// The existing `TerminalTab` (including its `term` scrollback history)
    /// is preserved — only the backend is swapped via `set_backend()`.
    pub(crate) fn retry_disconnected_tab(&mut self, tab_id: &str, cx: &mut Context<Self>) {
        self.rdp_reconnect_attempts.remove(tab_id);
        self.retry_disconnected_tab_impl(tab_id, cx);
    }

    pub(crate) fn retry_disconnected_tab_automatically(
        &mut self,
        tab_id: &str,
        expected_generation: u64,
        cx: &mut Context<Self>,
    ) {
        let should_retry = self.terminal_tab(tab_id).is_some_and(|tab| {
            tab.kind == crate::terminal::TabKind::Rdp
                && tab.backend_generation == expected_generation
                && !tab.connected
                && tab.disconnected_reason.is_some()
        });
        if should_retry {
            self.retry_disconnected_tab_impl(tab_id, cx);
        }
    }

    fn retry_disconnected_tab_impl(&mut self, tab_id: &str, cx: &mut Context<Self>) {
        let Some(ix) = self
            .window_state_mut()
            .workspace_state_mut()
            .tabs_mut()
            .iter()
            .position(|t| t.id == tab_id)
        else {
            return;
        };
        if self.window_state_mut().workspace_state_mut().tabs_mut()[ix].connected
            || self.window_state_mut().workspace_state_mut().tabs_mut()[ix]
                .disconnected_reason
                .is_none()
        {
            return;
        }
        self.terminal_completions.remove(tab_id);
        self.remote_desktop_surfaces.remove(tab_id);

        let tab_kind = self.window_state_mut().workspace_state_mut().tabs_mut()[ix].kind;
        if let Some(report) =
            &mut self.window_state_mut().workspace_state_mut().tabs_mut()[ix].directory_report
        {
            **report = Default::default();
        }
        let is_ssh = tab_kind == crate::terminal::TabKind::Ssh;
        let session = self.window_state_mut().workspace_state_mut().tabs_mut()[ix]
            .session
            .clone();
        let new_generation = self.window_state_mut().workspace_state_mut().tabs_mut()[ix]
            .backend_generation
            .saturating_add(1);
        let cols = self.window_state_mut().workspace_state_mut().tabs_mut()[ix].cols;
        let rows = self.window_state_mut().workspace_state_mut().tabs_mut()[ix].rows;
        let events = self.backend_events_sender(cx);
        let proxy_config = self.config.clone();
        self.register_backend_route(tab_id.to_string(), cx);

        // Close old backend (sends Close through the shared Arc<Mutex>)
        self.window_state_mut().workspace_state_mut().tabs_mut()[ix]
            .send_backend(BackendCommand::Close);

        if let Some(session) = session {
            if tab_kind == crate::terminal::TabKind::Rdp
                || session.connection_type == ConnectionType::Rdp
            {
                let (backend, mailbox) = remote_desktop::spawn_remote_desktop_terminal(
                    self.runtime.handle(),
                    remote_desktop::RemoteDesktopRequest::new(
                        tab_id.to_string(),
                        session,
                        remote_desktop::DEFAULT_REMOTE_DESKTOP_WIDTH,
                        remote_desktop::DEFAULT_REMOTE_DESKTOP_HEIGHT,
                        new_generation,
                    ),
                    events,
                );
                let tab = &mut self.window_state_mut().workspace_state_mut().tabs_mut()[ix];
                tab.set_backend(backend);
                tab.remote_desktop_mailbox = Some(mailbox);
                tab.connected = false;
                tab.status = t!("starting_connection").to_string();
                tab.disconnected_reason = None;
                tab.backend_generation = new_generation;
                tab.feed_status_line(&rust_i18n::t!("starting_connection"));
                self.status = t!("rdp_tab_retrying").into();
                cx.notify();
                return;
            }

            // SSH tab: spawn new SSH connection
            let backend = ssh::spawn_ssh_terminal(
                self.runtime.handle(),
                ssh::SshTerminalRequest::new(
                    tab_id.to_string(),
                    session.clone(),
                    proxy_config.clone(),
                    cols,
                    rows,
                    new_generation,
                ),
                events.clone(),
            );

            // Swap the backend — the Term's internal listener shares the
            // same Arc<Mutex<BackendTx>>, so user input is automatically
            // routed to the new backend. Terminal history is preserved.
            self.window_state_mut().workspace_state_mut().tabs_mut()[ix].set_backend(backend);
            self.window_state_mut().workspace_state_mut().tabs_mut()[ix].connected = false;
            self.window_state_mut().workspace_state_mut().tabs_mut()[ix].status =
                "connecting".into();
            self.window_state_mut().workspace_state_mut().tabs_mut()[ix].disconnected_reason = None;
            self.window_state_mut().workspace_state_mut().tabs_mut()[ix].backend_generation =
                new_generation;
            self.window_state_mut().workspace_state_mut().tabs_mut()[ix]
                .feed_status_line(&rust_i18n::t!("starting_connection"));

            // Restart SFTP for the group containing this tab
            if let Some(group) = self
                .workspace()
                .tab_groups()
                .iter()
                .find(|g| g.pane_root.contains(tab_id))
            {
                let group_id = group.id.clone();
                let group_session = self
                    .workspace()
                    .tabs()
                    .iter()
                    .find(|t| group.pane_root.contains(&t.id) && t.session.is_some())
                    .and_then(|t| t.session.clone());

                if let Some(session) = group_session {
                    let session_id = session.id.clone();
                    if let Some(old_handle) = self.sftp_handles.remove(&group_id) {
                        old_handle.close();
                    }
                    self.transfer_manager.unbind_session(&session_id);
                    self.register_backend_route(group_id.clone(), cx);
                    let sftp_handle = crate::sftp::spawn_sftp(
                        self.runtime.handle(),
                        group_id.clone(),
                        session,
                        proxy_config.clone(),
                        events.clone(),
                    );
                    self.sftp_handles
                        .insert(group_id.clone(), sftp_handle.clone());
                    self.transfer_manager.bind_session(session_id, sftp_handle);

                    if let Some(group) = self
                        .window_state_mut()
                        .workspace_state_mut()
                        .tab_groups_mut()
                        .iter_mut()
                        .find(|g| g.id == group_id)
                        && let Some(sftp) = group.sftp.as_mut()
                    {
                        sftp.status = rust_i18n::t!("sftp_connecting").to_string();
                        sftp.home_dir.clear();
                        sftp.home_confirmed = false;
                        sftp.timezone = Default::default();
                    }
                }
            }
        } else {
            // Local tab: spawn new local shell
            match local::spawn_local_terminal(
                tab_id.to_string(),
                cols,
                rows,
                events,
                new_generation,
            ) {
                Ok(backend) => {
                    // Swap the backend — preserves terminal history.
                    self.window_state_mut().workspace_state_mut().tabs_mut()[ix]
                        .set_backend(backend);
                    self.window_state_mut().workspace_state_mut().tabs_mut()[ix].connected = true;
                    self.window_state_mut().workspace_state_mut().tabs_mut()[ix].status =
                        t!("local_shell").into();
                    self.window_state_mut().workspace_state_mut().tabs_mut()[ix]
                        .disconnected_reason = None;
                    self.window_state_mut().workspace_state_mut().tabs_mut()[ix]
                        .backend_generation = new_generation;
                    // Resize the new PTY to match the pane dimensions.
                    self.window_state_mut().workspace_state_mut().tabs_mut()[ix]
                        .send_backend(BackendCommand::Resize { cols, rows });
                }
                Err(err) => {
                    self.status =
                        t!("local_terminal_reopen_failed", err = format!("{err:#}")).into();
                    cx.notify();
                    return;
                }
            }
        }

        self.status = if is_ssh {
            t!("ssh_tab_retrying")
        } else {
            t!("local_tab_reopened")
        }
        .into();
        cx.notify();
    }
}
