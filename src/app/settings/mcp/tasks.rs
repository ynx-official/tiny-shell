use super::{
    ConfirmationDialog, Feedback, McpPanel, Snapshot, clients::code_block, heading, hint, mcp,
    report,
};
use gpui::{
    ClipboardItem, Context, InteractiveElement as _, IntoElement as _, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex, v_flex,
};
use rust_i18n::t;
use tiny_shell_mcp::{contracts::Call, engine::Review, tasks::State};

impl McpPanel {
    pub(super) fn render_tasks(
        &self,
        snapshot: &Snapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let mut content = v_flex().w_full().min_w_0().gap_3();
        content = content.child(
            Button::new("mcp-open-audit")
                .small()
                .outline()
                .label(t!("audit_open").to_string())
                .on_click(cx.listener(|this, _, _, cx| {
                    crate::app::audit::open(
                        tiny_shell_mcp::audit::Filter {
                            source: Some(tiny_shell_mcp::audit::Source::External),
                            ..Default::default()
                        },
                        this.owner.clone(),
                        cx,
                    )
                })),
        );
        if snapshot.reviews.is_empty() {
            content = content.child(hint(t!("mcp_no_tasks").to_string(), cx));
        }
        for (category, key) in [
            (0, "mcp_tasks_pending"),
            (1, "mcp_tasks_active"),
            (2, "mcp_tasks_finished"),
        ] {
            let tasks = snapshot
                .reviews
                .iter()
                .filter(|r| task_category(r.state) == category)
                .collect::<Vec<_>>();
            if tasks.is_empty() {
                continue;
            }
            let mut list = v_flex()
                .id(format!("mcp-task-group-{category}"))
                .max_h(px(if category == 0 { 420. } else { 240. }))
                .overflow_y_scroll()
                .gap_2();
            for review in tasks {
                list = list.child(self.task_row(review, snapshot, window, cx));
            }
            content = content.child(heading(t!(key).to_string())).child(list);
        }
        let history_empty = snapshot.history.is_empty();
        content = content.child(
            h_flex()
                .flex_wrap()
                .justify_between()
                .gap_2()
                .border_t_1()
                .border_color(cx.theme().border)
                .pt_3()
                .child(
                    Button::new("mcp-history-toggle")
                        .small()
                        .ghost()
                        .label(t!("mcp_history_count", count = snapshot.history.len()).to_string())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.show_history = !this.show_history;
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("mcp-clear-history")
                        .small()
                        .ghost()
                        .disabled(history_empty || snapshot.policy.is_none())
                        .label(t!("mcp_clear_history").to_string())
                        .on_click(|_, window, cx| {
                            ConfirmationDialog::new(
                                t!("mcp_clear_history").to_string(),
                                t!("mcp_clear_history_confirm").to_string(),
                            )
                            .danger(true)
                            .on_ok(|_, window, cx| {
                                let result = mcp::service().and_then(|service| {
                                    service
                                        .engine
                                        .store
                                        .clear_audit()
                                        .map_err(|_| "STORAGE_ERROR".to_string())
                                });
                                let success = report(result, "mcp_history_cleared", window, cx);
                                cx.refresh_windows();
                                success
                            })
                            .open(window, cx);
                        }),
                ),
        );
        if self.show_history {
            content = content.child(hint(t!("mcp_history").to_string(), cx));
            let mut history = v_flex()
                .id("mcp-history-list")
                .max_h(px(220.))
                .overflow_y_scroll()
                .gap_2();
            if history_empty {
                history = history.child(hint(t!("mcp_no_history").to_string(), cx));
            }
            for record in snapshot.history.iter().rev() {
                let client_id = record["client_id"].as_str().unwrap_or("");
                let client = snapshot
                    .clients
                    .iter()
                    .find(|c| c.id == client_id)
                    .map(|c| c.name().to_owned())
                    .unwrap_or_else(|| client_id.chars().take(8).collect());
                let connection_id = record["connection_id"].as_str().unwrap_or("");
                let target = snapshot
                    .targets
                    .iter()
                    .find(|t| t.id == connection_id)
                    .map(|t| t.name.clone())
                    .unwrap_or_else(|| t!("mcp_unknown_connection").to_string());
                let time = record["timestamp"]
                    .as_i64()
                    .and_then(|v| chrono::DateTime::from_timestamp(v, 0))
                    .map(|time| {
                        time.with_timezone(&chrono::Local)
                            .format("%m-%d %H:%M:%S")
                            .to_string()
                    })
                    .unwrap_or_default();
                let state = record["state"]
                    .as_str()
                    .and_then(|s| {
                        serde_json::from_value::<State>(serde_json::Value::String(s.into())).ok()
                    })
                    .map(|s| t!(state_key(s)).to_string())
                    .unwrap_or_default();
                history = history.child(
                    v_flex()
                        .gap_1()
                        .py_2()
                        .border_b_1()
                        .border_color(cx.theme().border)
                        .child(div().text_sm().child(format!("{client} · {target}")))
                        .child(hint(
                            format!(
                                "{time} · {} · {state}",
                                t!(operation_name(record["operation"].as_str().unwrap_or("")))
                            ),
                            cx,
                        )),
                );
            }
            content = content.child(history);
        }
        content.into_any_element()
    }

    fn task_row(
        &self,
        review: &Review,
        snapshot: &Snapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let awaiting = review.state == State::AwaitingUser;
        let expanded = awaiting || self.expanded_tasks.contains(&review.id);
        let client = snapshot
            .clients
            .iter()
            .find(|c| c.id == review.client)
            .map(|c| c.name().to_owned())
            .unwrap_or_else(|| {
                if let Some(id) = review.client.strip_prefix("ai:") {
                    let title = crate::app::ai::service()
                        .ok()
                        .and_then(|s| {
                            s.snapshot()
                                .conversations
                                .iter()
                                .find(|c| c.id == id)
                                .map(|c| c.title.clone())
                        })
                        .unwrap_or_default();
                    format!("{} · {}", t!("ai_assistant"), title)
                } else {
                    review.client.chars().take(8).collect()
                }
            });
        let id = review.id.clone();
        let title = format!(
            "{} · {} · {}",
            client,
            review.target.name,
            t!(operation_name(call_name(&review.call)))
        );
        let mut row = v_flex()
            .w_full()
            .min_w_0()
            .gap_2()
            .p_3()
            .border_1()
            .border_color(cx.theme().border)
            .rounded(px(6.))
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .justify_between()
                    .child(heading(title))
                    .child(hint(t!(state_key(review.state)).to_string(), cx)),
            )
            .when(!awaiting, |row| {
                row.child(
                    Button::new(format!("mcp-task-expand-{id}"))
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
                            if !this.expanded_tasks.remove(&id) {
                                this.expanded_tasks.insert(id.clone());
                            }
                            cx.notify();
                        })),
                )
            });
        if review.call.file_mutation()
            && review.state.terminal()
            && (matches!(review.state, State::Succeeded | State::OutcomeUnknown)
                || review.preview["completed"].as_u64().is_some_and(|n| n > 0))
        {
            let task = review.id.clone();
            row = row.child(
                Button::new(format!("task-backups-{task}"))
                    .small()
                    .outline()
                    .label(t!("agent_backups").to_string())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.backups.focus(task.clone());
                        this.tab = 4;
                        cx.notify();
                    })),
            );
        }
        if let Some(error) = &review.error {
            row = row.child(
                div()
                    .text_xs()
                    .text_color(cx.theme().warning)
                    .child(format!("{} ({})", t!(error_key(&error.code)), error.code)),
            );
        }
        if let Some(path) = review.preview["stopped_at"].as_str() {
            row = row.child(hint(t!("agent_stopped", path = path).to_string(), cx));
        }
        if let Some(index) = review.preview["change_index"].as_u64() {
            row = row.child(hint(
                t!("agent_plan_failed_at", index = index + 1).to_string(),
                cx,
            ));
        }
        if let (Some(required), Some(available)) = (
            review.preview["required_bytes"].as_u64(),
            review.preview["available_bytes"].as_u64(),
        ) {
            row = row.child(hint(
                t!(
                    "agent_storage_needed",
                    required = required,
                    available = available
                )
                .to_string(),
                cx,
            ));
        }
        if let Some(status) = mcp::files::progress(review) {
            row = row.child(hint(status, cx));
        }
        let mut ready = !review.call.file_mutation();
        if expanded {
            row = row.child(hint(
                format!(
                    "{}@{}:{}",
                    review.target.user, review.target.host, review.target.port
                ),
                cx,
            ));
            match &review.call {
                Call::RunCommand(command) => {
                    let command_text = command.command.clone();
                    row = row.child(
                        Button::new(format!("mcp-copy-command-{}", review.id))
                            .small()
                            .ghost()
                            .label(t!("mcp_copy_command").to_string())
                            .on_click(move |_, window, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    command_text.clone(),
                                ));
                                Feedback::success(window, cx, t!("mcp_command_copied").to_string());
                            }),
                    );
                    if let Some(cwd) = &command.cwd {
                        row = row.child(hint(
                            t!("mcp_working_directory", path = cwd).to_string(),
                            cx,
                        ));
                    }
                    row = row.child(code_block(
                        format!("mcp-command-{}", review.id),
                        &command.command,
                        220.,
                        cx,
                    ));
                }
                Call::ApplyFileChanges(_) => {
                    if let Some(panel) = mcp::file_plan::render(review, window, cx) {
                        ready = true;
                        row = row.child(panel);
                        if awaiting {
                            row = row.child(hint(t!("agent_plan_notice").to_string(), cx));
                        }
                    } else if awaiting {
                        row = row.child(hint(t!("agent_preview_missing").to_string(), cx));
                    }
                }
                call if call.file_mutation() => {
                    if let Some(blocks) = mcp::files::blocks(review) {
                        ready = true;
                        for (id, key, value) in blocks {
                            let copy = value.clone();
                            row = row
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .gap_2()
                                        .child(heading(t!(key).to_string()))
                                        .child(
                                            Button::new(format!("mcp-copy-{id}-{}", review.id))
                                                .ghost()
                                                .xsmall()
                                                .icon(IconName::Copy)
                                                .tooltip(t!("ai_copy").to_string())
                                                .on_click(move |_, window, cx| {
                                                    Feedback::copy(window, cx, copy.clone());
                                                }),
                                        ),
                                )
                                .child(code_block(
                                    format!("mcp-{id}-{}", review.id),
                                    &value,
                                    180.,
                                    cx,
                                ));
                        }
                    } else if awaiting {
                        row = row.child(hint(t!("agent_preview_missing").to_string(), cx));
                    }
                }
                _ => {}
            }
        }
        if awaiting {
            let id = review.id.clone();
            if review
                .error
                .as_ref()
                .is_some_and(|e| e.code == "AUTH_REQUIRED")
            {
                let owner = self.owner.clone();
                let connection = review.target.id.clone();
                row = row.child(Button::new(format!("mcp-auth-{id}")).small().label(t!("mcp_authenticate").to_string()).on_click(move |_, _, cx| {
                    if let Some(session) = owner.read(cx).config.get(&connection).cloned() {
                        crate::app::connection_manager::ssh_editor_window::open(owner.clone(), crate::app::connection_manager::ssh_editor_window::SshEditorRequest::McpCredentials { session, task_id: id.clone() }, cx);
                    } else { Feedback::error_for_owner(&owner, cx, t!("mcp_connection_missing").to_string()); }
                }));
            } else {
                let approve_id = id.clone();
                let file_change = review.call.file_mutation();
                let group = matches!(review.call, Call::ApplyFileChanges(_));
                row = row.child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new(format!("mcp-approve-{id}"))
                                .small()
                                .disabled(!ready)
                                .label(
                                    t!(if group {
                                        "agent_approve_plan"
                                    } else {
                                        "mcp_approve"
                                    })
                                    .to_string(),
                                )
                                .on_click(move |_, window, cx| {
                                    let id = approve_id.clone();
                                    if file_change {
                                        let result = mcp::service().and_then(|service| {
                                            let _enter = service.runtime.enter();
                                            service.engine.approve(&id, true).map_err(|e| e.code)
                                        });
                                        report(result, "mcp_approval_sent", window, cx);
                                        cx.refresh_windows();
                                        return;
                                    }
                                    ConfirmationDialog::new(
                                        t!("mcp_approve").to_string(),
                                        t!("mcp_approve_confirm").to_string(),
                                    )
                                    .danger(true)
                                    .on_ok(move |_, window, cx| {
                                        let result = mcp::service().and_then(|service| {
                                            let _enter = service.runtime.enter();
                                            service.engine.approve(&id, true).map_err(|e| e.code)
                                        });
                                        let success =
                                            report(result, "mcp_approval_sent", window, cx);
                                        cx.refresh_windows();
                                        success
                                    })
                                    .open(window, cx);
                                }),
                        )
                        .child(
                            Button::new(format!("mcp-deny-{id}"))
                                .small()
                                .outline()
                                .label(t!("mcp_deny").to_string())
                                .on_click(move |_, window, cx| {
                                    let result = mcp::service().and_then(|service| {
                                        let _enter = service.runtime.enter();
                                        service.engine.approve(&id, false).map_err(|e| e.code)
                                    });
                                    report(result, "mcp_rejected", window, cx);
                                    cx.refresh_windows();
                                }),
                        ),
                );
            }
        }
        row
    }
}

fn task_category(state: State) -> usize {
    if state == State::AwaitingUser {
        0
    } else if state.terminal() {
        2
    } else {
        1
    }
}
fn state_key(state: State) -> &'static str {
    match state {
        State::Queued => "mcp_state_queued",
        State::AwaitingUser => "mcp_state_awaiting_user",
        State::Running => "mcp_state_running",
        State::Succeeded => "mcp_state_succeeded",
        State::Failed => "mcp_state_failed",
        State::CancelRequested => "mcp_state_cancel_requested",
        State::Cancelled => "mcp_state_cancelled",
        State::TimedOut => "mcp_state_timed_out",
        State::Interrupted => "mcp_state_interrupted",
        State::OutcomeUnknown => "mcp_state_outcome_unknown",
    }
}
fn call_name(call: &Call) -> &'static str {
    call.name()
}
fn operation_name(name: &str) -> &'static str {
    match name {
        "open_session" => "mcp_operation_open",
        "close_session" => "mcp_operation_close",
        "run_command" => "mcp_operation_command",
        "write_file" => "mcp_operation_write",
        "read_file" => "mcp_operation_read",
        "list_directory" => "mcp_operation_directory",
        "cancel_task" => "mcp_operation_cancel",
        _ => mcp::files::label(name),
    }
}
fn error_key(code: &str) -> &'static str {
    match code {
        "AUTH_REQUIRED" => "mcp_error_auth",
        "POLICY_CHANGED" | "TARGET_CHANGED" => "mcp_error_policy",
        "FILE_CONFLICT" => "mcp_error_conflict",
        "PERMISSION_DENIED" | "NOT_AUTHORIZED" => "mcp_error_permission",
        "CLIENT_REVOKED" => "mcp_error_revoked",
        "OUTCOME_UNKNOWN" => "mcp_error_unknown",
        "AUDIT_UNAVAILABLE" => "audit_mutation_blocked",
        _ => mcp::files::error_key(code),
    }
}
