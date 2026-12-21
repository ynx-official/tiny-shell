use super::{ConfirmationDialog, Feedback, McpPanel, Snapshot, heading, hint, mcp};
use crate::sftp::mcp_service::backups::{Inventory, Manage, Manifest, Settings};
use gpui::{
    App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement as _,
    ParentElement as _, StatefulInteractiveElement as _, Styled as _, Window, div,
    prelude::FluentBuilder as _, px,
};
use gpui_component::{
    ActiveTheme as _, Disableable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputState},
    switch::Switch,
    v_flex,
};
use rust_i18n::t;

struct Form {
    enabled: bool,
    days: Entity<InputState>,
    total: Entity<InputState>,
    file: Entity<InputState>,
}
impl Form {
    fn new(settings: Settings, window: &mut Window, cx: &mut Context<McpPanel>) -> Self {
        let mut input =
            |value: String| cx.new(|cx| InputState::new(window, cx).default_value(value));
        Self {
            enabled: settings.enabled,
            days: input(settings.days.to_string()),
            total: input(settings.total_mb.to_string()),
            file: input(settings.file_mb.to_string()),
        }
    }
    fn settings(&self, cx: &App) -> Settings {
        Settings {
            enabled: self.enabled,
            days: self
                .days
                .read(cx)
                .value()
                .trim()
                .parse()
                .unwrap_or_default(),
            total_mb: self
                .total
                .read(cx)
                .value()
                .trim()
                .parse()
                .unwrap_or_default(),
            file_mb: self
                .file
                .read(cx)
                .value()
                .trim()
                .parse()
                .unwrap_or_default(),
        }
    }
}
pub(super) struct Panel {
    selection: Option<String>,
    data: Option<Inventory>,
    form: Option<Form>,
    busy: bool,
    stale: bool,
    error: Option<String>,
    page: usize,
}
impl Panel {
    pub(super) fn new(selection: Option<String>) -> Self {
        Self {
            selection,
            data: None,
            form: None,
            busy: false,
            stale: true,
            error: None,
            page: 0,
        }
    }
    pub(super) fn focus(&mut self, task: String) {
        self.selection = Some(task);
        self.page = 0;
        self.reload();
    }
    pub(super) fn reload(&mut self) {
        self.stale = true;
    }
}
enum Job {
    Local(Manage),
    Open(Option<String>),
    Restore(Vec<String>, Option<usize>),
}
impl McpPanel {
    fn backup_job(&mut self, job: Job, window: &mut Window, cx: &mut Context<Self>) {
        if self.backups.busy {
            return;
        }
        self.backups.stale = false;
        if !matches!(job, Job::Open(_)) {
            self.backups.error = None;
        }
        let Ok(service) = mcp::service() else {
            self.backups.error = Some("BRIDGE_UNAVAILABLE".into());
            return;
        };
        let success = match &job {
            Job::Local(Manage::Save(_)) => Some("agent_saved"),
            Job::Local(Manage::Clear(_)) => Some("agent_cleared"),
            Job::Restore(..) => Some("agent_restored"),
            _ => None,
        };
        if matches!(&job, Job::Restore(..)) {
            self.tab = 3;
        }
        self.backups.busy = true;
        let target = window.window_handle();
        let handle = service.runtime.clone();
        let work = handle.spawn(async move {
            match job {
                Job::Local(action) => service.remote.backups.manage(action).await.map(Some),
                Job::Open(task) => service.remote.backups.open_folder(task).await.map(|_| None),
                Job::Restore(tasks, item) => service.restore(tasks, item).await.map(|_| None),
            }
        });
        cx.spawn(async move |this, cx| {
            let result = work
                .await
                .map_err(|_| "OUTCOME_UNKNOWN".to_owned())
                .and_then(|value| value.map_err(|e| e.code));
            let _ = target.update(cx, |_, window, cx| {
                let _ = this.update(cx, |this, cx| {
                    this.backups.busy = false;
                    match result {
                        Ok(inventory) => {
                            if let Some(inventory) = inventory {
                                if this.backups.form.is_none() || success == Some("agent_saved") {
                                    this.backups.form =
                                        Some(Form::new(inventory.settings, window, cx));
                                }
                                this.backups.data = Some(inventory);
                            } else if success == Some("agent_restored") {
                                this.backups.reload();
                            }
                            if let Some(key) = success {
                                Feedback::success(window, cx, t!(key).to_string());
                            }
                        }
                        Err(code) => {
                            if success.is_some() {
                                Feedback::error(window, cx, backup_error(&code));
                            }
                            this.backups.error = Some(code);
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
        cx.notify();
    }
    fn clear_backups(&self, tasks: Vec<String>, window: &mut Window, cx: &mut Context<Self>) {
        let panel = cx.entity();
        let title = if tasks.len() == 1 {
            t!("agent_clear_one").to_string()
        } else {
            t!("agent_clear_selected", count = tasks.len()).to_string()
        };
        ConfirmationDialog::new(
            title,
            t!("agent_clear_warning", count = tasks.len()).to_string(),
        )
        .danger(true)
        .on_ok(move |_, window, cx| {
            panel.update(cx, |this, cx| {
                this.backup_job(Job::Local(Manage::Clear(tasks.clone())), window, cx)
            });
            true
        })
        .open(window, cx);
    }
    pub(super) fn render_backups(
        &mut self,
        snapshot: &Snapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        if self.backups.stale && !self.backups.busy {
            self.backup_job(Job::Local(Manage::Inspect), window, cx);
        }
        let busy = self.backups.busy;
        let mut content = v_flex()
            .w_full()
            .min_w_0()
            .gap_3()
            .child(self.render_workspace(window, cx))
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_2()
                    .justify_between()
                    .child(heading(t!("agent_shared").to_string()))
                    .child(
                        Button::new("backup-open")
                            .small()
                            .outline()
                            .disabled(busy)
                            .label(t!("agent_folder").to_string())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.backup_job(Job::Open(None), window, cx)
                            })),
                    )
                    .child(
                        Button::new("backup-refresh")
                            .small()
                            .outline()
                            .disabled(busy)
                            .loading(busy)
                            .label(t!("refresh").to_string())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.backup_job(Job::Local(Manage::Inspect), window, cx)
                            })),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .whitespace_normal()
                    .text_color(cx.theme().warning)
                    .child(t!("agent_plaintext").to_string()),
            );
        if let Some(code) = &self.backups.error {
            content = content.child(
                div()
                    .text_xs()
                    .whitespace_normal()
                    .text_color(cx.theme().danger)
                    .child(backup_error(code)),
            );
        }
        let (Some(data), Some(form)) = (&self.backups.data, &self.backups.form) else {
            return content.into_any_element();
        };
        let mut fields = h_flex().flex_wrap().gap_3().items_end().child(
            v_flex()
                .gap_1()
                .child(hint(t!("agent_automatic").to_string(), cx))
                .child(
                    Switch::new("backup-toggle")
                        .checked(form.enabled)
                        .disabled(busy)
                        .on_click(cx.listener(|this, checked, _, cx| {
                            if let Some(form) = &mut this.backups.form {
                                form.enabled = *checked;
                                cx.notify();
                            }
                        })),
                ),
        );
        for (key, field) in [
            ("agent_days", &form.days),
            ("agent_total_mb", &form.total),
            ("agent_file_mb", &form.file),
        ] {
            fields = fields.child(
                v_flex()
                    .gap_1()
                    .w(px(128.))
                    .child(hint(t!(key).to_string(), cx))
                    .child(Input::new(field).small().disabled(busy).w_full()),
            );
        }
        fields = fields.child(
            Button::new("backup-save")
                .small()
                .primary()
                .disabled(busy)
                .label(t!("save").to_string())
                .on_click(cx.listener(|this, _, window, cx| {
                    if let Some(form) = &this.backups.form {
                        let settings = form.settings(cx);
                        if let Err(error) = settings.validate() {
                            this.backups.error = Some(error.code);
                            cx.notify();
                            return;
                        }
                        this.backup_job(Job::Local(Manage::Save(settings)), window, cx);
                    }
                })),
        );
        let all = data
            .records
            .iter()
            .map(|r| r.task.clone())
            .collect::<Vec<_>>();
        content = content
            .child(fields)
            .when(!form.enabled, |body| {
                body.child(hint(t!("agent_backup_disabled").to_string(), cx))
            })
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_2()
                    .child(hint(
                        t!(
                            "agent_usage",
                            size = format!("{:.2}", data.bytes as f64 / 1_000_000.),
                            total = data.settings.total_mb,
                            count = all.len()
                        )
                        .to_string(),
                        cx,
                    ))
                    .child(
                        Button::new("backup-clear")
                            .small()
                            .outline()
                            .danger()
                            .disabled(all.is_empty() || busy)
                            .label(t!("agent_clear").to_string())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.clear_backups(all.clone(), window, cx)
                            })),
                    ),
            );
        let mut rows = data.records.iter().collect::<Vec<_>>();
        if let Some(selected) = self.backups.selection.as_ref() {
            if !rows.iter().any(|r| r.task == *selected) {
                content = content.child(hint(t!("agent_unavailable").to_string(), cx));
            }
            rows.sort_by_key(|r| r.task != *selected);
        }
        let page = self.backups.page.min(rows.len().saturating_sub(1) / 20);
        if rows.is_empty() {
            content = content.child(hint(t!("agent_empty").to_string(), cx));
        }
        for row in rows.iter().skip(page * 20).take(20) {
            content = content.child(self.backup_row(row, snapshot, data, cx));
        }
        if rows.len() > 20 {
            content = content.child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("backup-prev")
                            .small()
                            .outline()
                            .disabled(page == 0)
                            .label("←")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.backups.page = page.saturating_sub(1);
                                cx.notify();
                            })),
                    )
                    .child(hint(
                        format!("{} / {}", page + 1, rows.len().div_ceil(20)),
                        cx,
                    ))
                    .child(
                        Button::new("backup-next")
                            .small()
                            .outline()
                            .disabled(page + 1 >= rows.len().div_ceil(20))
                            .label("→")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.backups.page = page + 1;
                                cx.notify();
                            })),
                    ),
            );
        }
        content.into_any_element()
    }
}

fn backup_error(code: &str) -> String {
    format!("{} ({code})", t!(mcp::files::error_key(code)))
}
impl McpPanel {
    fn backup_row(
        &self,
        record: &Manifest,
        snapshot: &Snapshot,
        data: &Inventory,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let busy = self.backups.busy;
        let expanded = self.backups.selection.as_ref() == Some(&record.task);
        let target = snapshot
            .targets
            .iter()
            .find(|target| target.id == record.target);
        let title = target
            .map(|target| {
                format!(
                    "{} · {}@{}:{}",
                    target.name, target.user, target.host, target.port
                )
            })
            .unwrap_or_else(|| t!("mcp_connection_missing").to_string());
        let source = if record.client.starts_with("ai:") {
            t!("ai_builtin").to_string()
        } else {
            snapshot
                .clients
                .iter()
                .find(|c| c.id == record.client)
                .map(|c| c.name().to_owned())
                .unwrap_or_else(|| t!("settings_mcp").to_string())
        };
        let time = chrono::DateTime::from_timestamp_millis(record.time)
            .map(|t| {
                t.with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M:%S")
                    .to_string()
            })
            .unwrap_or_default();
        let task = record.task.clone();
        let mut row = v_flex()
            .w_full()
            .min_w_0()
            .gap_2()
            .pt_3()
            .border_t_1()
            .border_color(cx.theme().border)
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .child(heading(format!(
                        "{} · {}",
                        t!(mcp::files::label(&record.tool)),
                        title
                    )))
                    .child(hint(
                        format!(
                            "{source} · {time} · {}/{}",
                            record.completed,
                            record.entries.len()
                        ),
                        cx,
                    ))
                    .child(
                        Button::new(format!("backup-expand-{task}"))
                            .small()
                            .ghost()
                            .label(
                                t!(if expanded {
                                    "mcp_collapse"
                                } else {
                                    "mcp_details"
                                })
                                .to_string(),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.backups.selection = (!expanded).then(|| task.clone());
                                this.backups.page = 0;
                                cx.notify();
                            })),
                    ),
            )
            .child(hint(
                record
                    .entries
                    .first()
                    .map(|e| e.path.clone())
                    .unwrap_or_default(),
                cx,
            ));
        if !record.finished || record.uncertain {
            row = row.child(hint(t!("mcp_error_unknown").to_string(), cx));
        } else if record.completed < record.entries.len() {
            row = row.child(hint(t!("agent_partial").to_string(), cx));
        }
        if !expanded {
            return row;
        }
        let task = record.task.clone();
        let clear_id = task.clone();
        let mut buttons = h_flex()
            .flex_wrap()
            .gap_2()
            .child(
                Button::new(format!("backup-open-{task}"))
                    .small()
                    .outline()
                    .disabled(busy)
                    .label(t!("agent_folder").to_string())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.backup_job(Job::Open(Some(task.clone())), window, cx)
                    })),
            )
            .child(
                Button::new(format!("backup-clear-{clear_id}"))
                    .small()
                    .outline()
                    .danger()
                    .disabled(busy)
                    .label(t!("agent_clear_one").to_string())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.clear_backups(vec![clear_id.clone()], window, cx)
                    })),
            );
        let can_restore = !busy && target.is_some() && record.completed > 0;
        let task = record.task.clone();
        buttons = buttons.child(
            Button::new(format!("backup-restore-{task}"))
                .small()
                .primary()
                .disabled(!can_restore)
                .label(t!("agent_restore_files").to_string())
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.backup_job(Job::Restore(vec![task.clone()], None), window, cx)
                })),
        );
        let group = data
            .records
            .iter()
            .filter(|r| {
                r.group == record.group
                    && r.target == record.target
                    && r.client == record.client
                    && r.completed > 0
            })
            .map(|r| r.task.clone())
            .collect::<Vec<_>>();
        if group.len() > 1 {
            let clear = group.clone();
            buttons = buttons.child(
                Button::new(format!("backup-clear-group-{}", record.group))
                    .small()
                    .outline()
                    .danger()
                    .disabled(busy)
                    .label(t!("agent_clear_group", count = clear.len()).to_string())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.clear_backups(clear.clone(), window, cx);
                    })),
            );
            buttons = buttons.child(
                Button::new(format!("backup-group-{}", record.group))
                    .small()
                    .outline()
                    .disabled(!can_restore)
                    .label(t!("agent_restore_group", count = group.len()).to_string())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.backup_job(Job::Restore(group.clone(), None), window, cx)
                    })),
            );
        }
        row = row
            .child(buttons)
            .child(hint(t!("agent_restore_hint").to_string(), cx));
        let mut items = v_flex()
            .id(format!("backup-entries-{}", record.task))
            .max_h(px(280.))
            .overflow_y_scroll()
            .gap_1();
        for (i, item) in record.entries.iter().enumerate() {
            let task = record.task.clone();
            let mut name = item.path.clone();
            if item.workspace.is_some() {
                name = t!("agent_local_path", path = name).to_string();
            }
            if let Some(dest) = &item.moved_to {
                name.push_str(&format!(" → {dest}"));
            }
            let done = i < record.completed;
            let status = if done {
                "✓"
            } else if i == record.completed && (!record.finished || record.uncertain) {
                "?"
            } else {
                "–"
            };
            let mut line = h_flex()
                .w_full()
                .gap_2()
                .child(hint(format!("{status} {name}"), cx).flex_1().min_w_0());
            if record.entries.len() > 1
                && done
                && !item
                    .before
                    .as_ref()
                    .or(item.after.as_ref())
                    .is_some_and(|s| s.dir)
            {
                line = line.child(
                    Button::new(format!("backup-entry-{task}-{i}"))
                        .xsmall()
                        .outline()
                        .disabled(!can_restore)
                        .label(t!("agent_restore_one").to_string())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.backup_job(Job::Restore(vec![task.clone()], Some(i)), window, cx)
                        })),
                );
            }
            items = items.child(line);
        }
        row.child(items)
    }
}
