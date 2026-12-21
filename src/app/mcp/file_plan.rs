//! Both approval surfaces consume the engine's immutable per-operation scopes.
//! Selecting a row only changes what is displayed, never what is authorized.
use crate::app::mcp::files;
use crate::feedback::Feedback;
use gpui::{
    App, InteractiveElement as _, ParentElement as _, StatefulInteractiveElement as _, Styled as _,
    Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::{
    ActiveTheme as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex, v_flex,
};
use rust_i18n::t;
use std::rc::Rc;
use tiny_shell_mcp::{
    contracts::{Call, Direction, WriteMode},
    engine::Review,
};

const PAGE: usize = 96;

struct Row {
    label: &'static str,
    path: String,
    text: Rc<str>,
    pages: Vec<usize>,
    counts: Option<(usize, usize)>,
    destructive: bool,
    status: Option<&'static str>,
}

struct Panel {
    summary: String,
    root: Option<String>,
    rows: Vec<Row>,
}

pub(super) fn valid(review: &Review) -> bool {
    panel(review).is_some()
}

fn panel(review: &Review) -> Option<Panel> {
    let Call::ApplyFileChanges(batch) = &review.call else {
        return None;
    };
    let p = &review.preview;
    let parts = p["changes"].as_array()?;
    let paths = p["paths"].as_array()?;
    let root = p["workspace_root"].as_str().map(str::to_owned);
    if p["fingerprint"].as_str()?.is_empty()
        || parts.len() != batch.changes.len()
        || paths.len() != p["count"].as_u64()? as usize
    {
        return None;
    }
    let mut first = 0usize;
    let mut count = 0u64;
    let mut bytes = 0u64;
    let mut affected = 0u64;
    let mut rows = Vec::with_capacity(parts.len());
    for (index, (action, part)) in batch.operations().ok()?.iter().zip(parts).enumerate() {
        let local = matches!(action, Call::TransferFile(_) | Call::WriteLocalFile(_));
        if local && root.as_deref().is_none_or(str::is_empty) {
            return None;
        }
        let names = part["paths"].as_array()?;
        let end = first.checked_add(names.len())?;
        if part["op"] != action.name()
            || part["first_step"].as_u64()? as usize != first
            || paths.get(first..end)? != names.as_slice()
        {
            return None;
        }
        first = end;
        bytes = bytes.checked_add(part["backup_bytes"].as_u64()?)?;
        count = count.checked_add(part["backup_count"].as_u64()?)?;
        affected = affected.checked_add(part["items"].as_u64().unwrap_or(names.len() as u64))?;
        let (label, path) = match action {
            Call::WriteFile(w) => (
                if w.mode == WriteMode::Create {
                    "agent_create"
                } else {
                    "agent_replace"
                },
                w.path.clone(),
            ),
            Call::TransferFile(t) => {
                if t.direction == Direction::Upload {
                    (
                        "agent_upload",
                        format!("{} → {}", t.local_path, t.remote_path),
                    )
                } else {
                    (
                        "agent_download",
                        format!("{} → {}", t.remote_path, t.local_path),
                    )
                }
            }
            Call::MovePath(m) | Call::CopyPath(m) => (
                files::label(action.name()),
                format!("{} → {}", m.source, m.destination),
            ),
            Call::CreateDirectory(c) => (files::label(action.name()), c.path.clone()),
            Call::DeleteDirectory(d) => (files::label(action.name()), d.path.clone()),
            _ => (
                files::label(action.name()),
                names.first()?.as_str()?.to_owned(),
            ),
        };
        let details = files::scope(action, part, true)?;
        let text: Rc<str> = details
            .into_iter()
            .map(|(_, _, text)| text)
            .collect::<Vec<_>>()
            .join("\n")
            .into();
        let mut pages = Vec::new();
        let mut offset = 0;
        for (i, line) in text.split_inclusive('\n').enumerate() {
            if i.is_multiple_of(PAGE) {
                pages.push(offset);
            }
            offset += line.len();
        }
        let counts = part["diff"].as_str().map(|s| {
            s.lines().fold((0usize, 0usize), |(added, removed), line| {
                (
                    added + usize::from(line.starts_with('+')),
                    removed + usize::from(line.starts_with('-')),
                )
            })
        });
        let status = match p["outcomes"].get(index).and_then(|o| o["state"].as_str()) {
            Some("succeeded") => Some("mcp_state_succeeded"),
            Some("failed") => Some("mcp_state_failed"),
            Some("outcome_unknown") => Some("mcp_state_outcome_unknown"),
            Some("not_executed") => Some("ai_step_skipped"),
            _ => None,
        };
        rows.push(Row {
            label,
            path,
            text,
            pages,
            counts,
            destructive: matches!(action, Call::DeleteFile(_) | Call::DeleteDirectory(_)),
            status,
        });
    }
    if first != paths.len()
        || p["backup_count"].as_u64()? != count
        || p["backup_bytes"].as_u64()? != bytes
        || p["items"].as_u64()? != affected
    {
        return None;
    }
    let summary = t!(
        "agent_plan_summary",
        operations = rows.len(),
        items = affected,
        count = count,
        bytes = bytes
    )
    .to_string();
    Some(Panel {
        summary,
        root,
        rows,
    })
}

struct Selection {
    plan: Option<Panel>,
    row: usize,
    page: usize,
}

pub(crate) fn render(review: &Review, window: &mut Window, cx: &mut App) -> Option<gpui::Div> {
    if !matches!(review.call, Call::ApplyFileChanges(_)) {
        return None;
    }
    let id = &review.id;
    // The engine seals a task's scope before it can be displayed. Keep the
    // parsed, translated rows between renders; progress cannot alter them.
    let fingerprint = review.preview["fingerprint"].as_str()?;
    let key = format!(
        "file-plan-{id}-{fingerprint}-{}-{}",
        review.preview["outcomes"].is_array(),
        &*rust_i18n::locale()
    );
    let selection = window.use_keyed_state(key, cx, |_, _| Selection {
        plan: panel(review),
        row: 0,
        page: 0,
    });
    let plan = selection.read(cx).plan.as_ref()?;
    let selected = selection
        .read(cx)
        .row
        .min(plan.rows.len().saturating_sub(1));
    let current = plan.rows.get(selected)?;
    let mut body = v_flex()
        .w_full()
        .min_w_0()
        .gap_2()
        .debug_selector(|| "agent-plan".into())
        .child(
            div()
                .text_sm()
                .whitespace_normal()
                .child(plan.summary.clone()),
        );
    if let Some(path) = &plan.root {
        body = body.child(
            div()
                .text_xs()
                .whitespace_normal()
                .child(t!("agent_workspace_path", path = path).to_string()),
        );
    }
    let mut rows = v_flex()
        .id(format!("plan-items-{id}"))
        .w_full()
        .min_w_0()
        .max_h(px(164.))
        .overflow_y_scroll();
    for (i, row) in plan.rows.iter().enumerate() {
        let state = selection.clone();
        let label = t!(row.label).to_string();
        let choose = move |_: &gpui::ClickEvent, _: &mut Window, cx: &mut App| {
            cx.stop_propagation();
            state.update(cx, |s, cx| {
                s.row = i;
                s.page = 0;
                cx.notify();
            });
        };
        let mut line = h_flex()
            .id(format!("plan-row-{id}-{i}"))
            .debug_selector(move || format!("agent-plan-row-{i}"))
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .gap_2()
            .py_1()
            .cursor_pointer()
            .border_b_1()
            .border_color(cx.theme().border)
            .hover(|row| row.bg(cx.theme().muted))
            .on_click(choose.clone())
            .when(i == selected, |line| line.bg(cx.theme().muted))
            .child(
                Button::new(format!("plan-select-{id}-{i}"))
                    .xsmall()
                    .ghost()
                    .label(format!("{}  {label}", i + 1))
                    .tooltip(row.path.clone())
                    .on_click(choose),
            )
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .text_xs()
                    .truncate()
                    .when(row.destructive, |d| d.text_color(cx.theme().danger))
                    .child(row.path.clone()),
            );
        if let Some((added, removed)) = row.counts {
            line = line
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().success)
                        .child(format!("+{added}")),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().danger)
                        .child(format!("−{removed}")),
                );
        }
        if let Some(key) = row.status {
            line = line.child(div().text_xs().child(t!(key).to_string()));
        }
        rows = rows.child(line);
    }
    let copy = current.text.clone();
    let mut tools = h_flex()
        .gap_2()
        .flex_wrap()
        .justify_between()
        .child(div().text_xs().min_w_0().whitespace_normal().child(format!(
            "{}/{}  {}",
            selected + 1,
            plan.rows.len(),
            current.path
        )))
        .child(
            Button::new(format!("plan-copy-{id}"))
                .xsmall()
                .outline()
                .label(t!("ai_copy").to_string())
                .on_click(move |_, window, cx| {
                    Feedback::copy(window, cx, copy.to_string());
                }),
        );
    // Page long diffs instead of creating one native view per line of a long
    // file. The copy action and the approval always cover the complete scope.
    let pages = current.pages.len().max(1);
    let at = selection.read(cx).page.min(pages - 1);
    let start = current.pages.get(at).copied().unwrap_or_default();
    if pages > 1 {
        tools = tools.child(div().text_xs().child(format!("{}/{}", at + 1, pages)));
        for (next, key) in [
            (at.saturating_sub(1), "agent_plan_prev"),
            ((at + 1).min(pages - 1), "agent_plan_next"),
        ] {
            if next != at {
                let state = selection.clone();
                tools = tools.child(
                    Button::new(format!("plan-{id}-{key}"))
                        .xsmall()
                        .ghost()
                        .label(t!(key).to_string())
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            state.update(cx, |s, cx| {
                                s.page = next;
                                cx.notify();
                            });
                        }),
                );
            }
        }
    }
    let detail = v_flex()
        .id(format!("plan-code-{id}-{selected}-{at}"))
        .debug_selector(move || format!("agent-plan-detail-{selected}"))
        .w_full()
        .min_w_0()
        .max_h(px(208.))
        .overflow_scroll()
        .bg(cx.theme().muted.opacity(0.45))
        .p_2()
        .text_xs()
        .font_family("monospace")
        .children(current.text[start..].lines().take(PAGE).map(|line| {
            div()
                .flex_shrink_0()
                .whitespace_nowrap()
                .when(line.starts_with('+'), |d| d.text_color(cx.theme().success))
                .when(line.starts_with('-'), |d| d.text_color(cx.theme().danger))
                .child(line.to_owned())
        }));
    Some(body.child(rows).child(tools).child(detail))
}
