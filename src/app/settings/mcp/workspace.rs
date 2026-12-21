use super::{ConfirmationDialog, Feedback, McpPanel, heading, hint, mcp};
use crate::sftp::mcp_service::workspace::Root;
use gpui::{Context, ParentElement as _, PathPromptOptions, Styled as _, Window};
use gpui_component::{
    ActiveTheme as _, Disableable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex, v_flex,
};
use rust_i18n::t;
use std::path::PathBuf;

pub(super) enum State {
    Initial,
    Loading,
    Ready(Root),
    Error(String),
}
enum Job {
    Inspect,
    Open,
    Select(Option<PathBuf>),
}

impl McpPanel {
    fn workspace_job(&mut self, job: Job, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.workspace, State::Loading) {
            return;
        }
        let Ok(service) = mcp::service() else {
            self.workspace = State::Error(t!("agent_workspace_unavailable").to_string());
            return;
        };
        let saved = matches!(&job, Job::Select(_));
        let show_error = !matches!(&job, Job::Inspect);
        let previous = std::mem::replace(&mut self.workspace, State::Loading);
        let target = window.window_handle();
        let handle = service.runtime.clone();
        let work = handle.spawn(async move {
            let vault = &service.remote.backups;
            match job {
                Job::Inspect => vault.workspace().await,
                Job::Open => {
                    vault.open_workspace().await?;
                    vault.workspace().await
                }
                Job::Select(folder) => vault.select_workspace(folder).await,
            }
        });
        cx.spawn(async move |this, cx| {
            let result = work
                .await
                .map_err(|_| "WORKSPACE_UNAVAILABLE".to_owned())
                .and_then(|r| r.map_err(|e| e.code));
            let _ = target.update(cx, |_, window, cx| {
                let _ = this.update(cx, |this, cx| {
                    match result {
                        Ok(root) => {
                            this.workspace = State::Ready(root);
                            if saved {
                                Feedback::success(
                                    window,
                                    cx,
                                    t!("agent_workspace_saved").to_string(),
                                );
                            }
                        }
                        Err(code) => {
                            let message = t!(mcp::files::error_key(&code)).to_string();
                            // An invalid selection leaves the old grant active.
                            // Keep the active directory visible after a failed change.
                            this.workspace = match previous {
                                State::Ready(root) if saved => State::Ready(root),
                                _ => State::Error(message.clone()),
                            };
                            if show_error {
                                Feedback::error(window, cx, message);
                            }
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
        cx.notify();
    }
    fn confirm_workspace(
        &self,
        folder: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let panel = cx.entity();
        let path = folder
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| t!("agent_workspace_default").to_string());
        ConfirmationDialog::new(
            t!("agent_workspace_confirm").to_string(),
            t!("agent_workspace_consent", path = path).to_string(),
        )
        .danger(true)
        .on_ok(move |_, window, cx| {
            panel.update(cx, |this, cx| {
                this.workspace_job(Job::Select(folder.clone()), window, cx)
            });
            true
        })
        .open(window, cx);
    }
    fn choose_workspace(&self, window: &mut Window, cx: &mut Context<Self>) {
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(t!("agent_workspace_choose").to_string().into()),
        });
        let target = window.window_handle();
        cx.spawn(async move |this, cx| {
            let result = picker.await;
            let _ = target.update(cx, |_, window, cx| {
                let _ = this.update(cx, |this, cx| match result {
                    Ok(Ok(Some(mut paths))) => {
                        if let Some(path) = paths.pop() {
                            this.confirm_workspace(Some(path), window, cx);
                        }
                    }
                    Ok(Ok(None)) => {}
                    _ => Feedback::error(window, cx, t!("agent_workspace_unavailable").to_string()),
                });
            });
        })
        .detach();
    }
    pub(super) fn render_workspace(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        if matches!(self.workspace, State::Initial) {
            self.workspace_job(Job::Inspect, window, cx);
        }
        let busy = matches!(self.workspace, State::Loading);
        let (path, can_open, default) = match &self.workspace {
            State::Ready(root) => (root.display(), true, !root.custom),
            State::Error(message) => (message.clone(), false, false),
            _ => (t!("agent_workspace_loading").to_string(), false, true),
        };
        v_flex()
            .w_full()
            .min_w_0()
            .gap_2()
            .pb_3()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(heading(t!("agent_workspace").to_string()))
            .child(hint(t!("agent_workspace_hint").to_string(), cx))
            .child(gpui::div().text_sm().whitespace_normal().child(path))
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        Button::new("workspace-open")
                            .small()
                            .outline()
                            .disabled(!can_open)
                            .label(t!("agent_workspace_open").to_string())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.workspace_job(Job::Open, window, cx)
                            })),
                    )
                    .child(
                        Button::new("workspace-select")
                            .small()
                            .outline()
                            .disabled(busy)
                            .label(t!("agent_workspace_choose").to_string())
                            .on_click(
                                cx.listener(|this, _, window, cx| {
                                    this.choose_workspace(window, cx)
                                }),
                            ),
                    )
                    .child(
                        Button::new("workspace-reset")
                            .small()
                            .ghost()
                            .disabled(busy || default)
                            .label(t!("agent_workspace_reset").to_string())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.confirm_workspace(None, window, cx)
                            })),
                    ),
            )
    }
}
