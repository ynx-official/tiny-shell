use gpui::{
    Anchor, AnyElement, App, AppContext as _, Context, Entity, EntityInputHandler as _,
    Focusable as _, InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _, Render,
    ScrollHandle, StatefulInteractiveElement as _, Styled as _, Subscription, WeakEntity, Window,
    div, prelude::FluentBuilder as _, px,
};
use gpui_component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    popover::{Popover, PopoverState},
    tooltip::Tooltip,
    v_flex,
};
use rust_i18n::t;
use uuid::Uuid;

use super::{TinyShell, confirmation_dialog::ConfirmationDialog, localization::localized_input};
use crate::{
    feedback::Feedback,
    session::command_history::{self, Entry, Operation, Scope},
    terminal::{TabKind, TerminalTab},
};

struct Target {
    scope: Scope,
    name: String,
}

impl Target {
    fn active(owner: &TinyShell) -> Option<&TerminalTab> {
        if owner.home_page_open || owner.workspace().active_system_info_tab_id().is_some() {
            return None;
        }
        owner
            .workspace()
            .terminal_tab(owner.workspace().active_tab_id()?)
            .filter(|tab| tab.kind == TabKind::Ssh && tab.session.is_some())
    }

    fn from_tab(tab: &TerminalTab) -> Option<Self> {
        let session = tab.session.as_ref()?;
        Some(Self {
            scope: Scope::for_session(session),
            name: session.name.clone(),
        })
    }
}

struct HistoryPopover {
    owner: Entity<TinyShell>,
    target: Option<Target>,
    input: Entity<InputState>,
    scroll: ScrollHandle,
    popover: Option<WeakEntity<PopoverState>>,
    entries: Vec<Entry>,
    epoch: u64,
    busy: bool,
    error: bool,
    _search: Subscription,
}

impl HistoryPopover {
    fn new(owner: Entity<TinyShell>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input =
            cx.new(|cx| localized_input(window, cx, || t!("command_history_search").to_string()));
        let search = cx.subscribe(&input, |this, _, event, cx| {
            if matches!(event, InputEvent::Change) {
                this.scroll.scroll_to_item(0);
                cx.notify();
            }
        });
        Self {
            owner,
            target: None,
            input,
            scroll: ScrollHandle::new(),
            popover: None,
            entries: Vec::new(),
            epoch: 0,
            busy: false,
            error: false,
            _search: search,
        }
    }

    fn open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.epoch = self.epoch.wrapping_add(1);
        self.target = Target::active(self.owner.read(cx)).and_then(Target::from_tab);
        self.entries.clear();
        self.error = false;
        self.busy = false;
        self.input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.scroll.scroll_to_item(0);
        self.run(Operation::List, window, cx);
    }

    fn run(&mut self, operation: Operation, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target) = self.target.as_ref().filter(|_| !self.busy) else {
            return;
        };
        let success = match operation {
            Operation::List => None,
            Operation::Remove(_) => Some("command_history_removed"),
            Operation::Clear => Some("command_history_cleared"),
        };
        let result = command_history::request(target.scope.clone(), operation);
        let Ok(response) = result else {
            self.error = true;
            cx.notify();
            if success.is_some() {
                Feedback::error(window, cx, t!("command_history_store_error").to_string());
            }
            return;
        };
        self.busy = true;
        self.error = false;
        let epoch = self.epoch;
        let window_handle = window.window_handle();
        cx.spawn_in(window, async move |this, cx| {
            let result = response.await.ok().and_then(Result::ok);
            let failed = result.is_none();
            let _ = this.update(cx, |this, cx| {
                if this.epoch == epoch {
                    this.busy = false;
                    this.error = failed;
                    if let Some(entries) = result {
                        this.entries = entries;
                    }
                    cx.notify();
                }
            });
            if let Some(success) = success {
                let _ = window_handle.update(cx, |_, window, cx| {
                    if failed {
                        Feedback::error(window, cx, t!("command_history_store_error").to_string());
                    } else {
                        Feedback::success(window, cx, t!(success).to_string());
                    }
                });
            }
        })
        .detach();
        cx.notify();
    }

    fn confirm_clear(&self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target) = &self.target else { return };
        let epoch = self.epoch;
        let view = cx.entity();
        ConfirmationDialog::new(
            t!("command_history_clear").to_string(),
            t!("command_history_confirm_clear", name = target.name.as_str()).to_string(),
        )
        .danger(true)
        .confirm_label(t!("command_history_clear").to_string())
        .on_ok(move |_, window, cx| {
            view.update(cx, |this, cx| {
                if this.epoch == epoch {
                    this.run(Operation::Clear, window, cx);
                }
            });
            true
        })
        .open(window, cx);
    }

    fn dismiss(&self, window: &mut Window, cx: &mut App) {
        if let Some(popover) = self.popover.as_ref().and_then(WeakEntity::upgrade) {
            popover.update(cx, |state, cx| state.dismiss(window, cx));
        }
    }

    fn row(&self, entry: &Entry, cx: &mut Context<Self>) -> AnyElement {
        let command = entry.command.clone();
        let full = command.clone();
        let id = entry.id;
        h_flex()
            .id(id)
            .flex_none()
            .h(px(42.))
            .px_2()
            .gap_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                v_flex()
                    .flex_1()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .child(
                        div()
                            .id("command-history-text")
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_size(px(13.))
                            .truncate()
                            .tooltip(move |window, cx| {
                                Tooltip::new(full.clone())
                                    .max_w(
                                        (window.viewport_size().width - px(32.))
                                            .clamp(px(1.), px(400.)),
                                    )
                                    .build(window, cx)
                            })
                            .child(command.replace('\n', " ")),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(cx.theme().muted_foreground)
                            .child(
                                entry
                                    .recorded_at
                                    .with_timezone(&chrono::Local)
                                    .format("%Y-%m-%d %H:%M")
                                    .to_string(),
                            ),
                    ),
            )
            .child(
                Button::new("copy-command")
                    .ghost()
                    .small()
                    .icon(IconName::Copy)
                    .tooltip(t!("command_history_copy").to_string())
                    .on_click(move |_, window, cx| Feedback::copy(window, cx, command.clone())),
            )
            .child(self.remove_button(id, cx))
            .into_any_element()
    }

    fn remove_button(&self, id: Uuid, cx: &mut Context<Self>) -> Button {
        Button::new("remove-command")
            .ghost()
            .small()
            .icon(IconName::Close)
            .disabled(self.busy)
            .tooltip(t!("command_history_remove").to_string())
            .on_click(
                cx.listener(move |this, _, window, cx| this.run(Operation::Remove(id), window, cx)),
            )
    }
}

impl Render for HistoryPopover {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let width = (window.viewport_size().width - px(24.)).clamp(px(1.), px(384.));
        let list_height = (window.viewport_size().height - px(220.)).clamp(px(56.), px(360.));
        let query = self.input.read(cx).value().trim().to_lowercase();
        let rows = self
            .entries
            .iter()
            .filter(|entry| query.is_empty() || entry.command.to_lowercase().contains(&query))
            .map(|entry| self.row(entry, cx))
            .collect::<Vec<_>>();
        let list_message = if self.error {
            Some(t!("command_history_store_error").to_string())
        } else if rows.is_empty() {
            Some(if self.busy {
                t!("command_history_loading").to_string()
            } else if self.entries.is_empty() {
                t!("command_history_empty").to_string()
            } else {
                t!("command_history_no_results").to_string()
            })
        } else {
            None
        };
        v_flex()
            .w(width)
            .bg(cx.theme().popover)
            .text_color(cx.theme().popover_foreground)
            .border_1()
            .border_color(cx.theme().border)
            .rounded(px(8.))
            .shadow_md()
            .overflow_hidden()
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape"
                    && !this.input.update(cx, |input, cx| {
                        input.marked_text_range(window, cx).is_some()
                    })
                {
                    window.prevent_default();
                    cx.stop_propagation();
                    this.dismiss(window, cx);
                }
            }))
            .child(
                div()
                    .px_2()
                    .pt_2()
                    .text_size(px(12.))
                    .text_color(cx.theme().muted_foreground)
                    .truncate()
                    .child(
                        self.target
                            .as_ref()
                            .map(|target| target.name.clone())
                            .unwrap_or_default(),
                    ),
            )
            .child(
                h_flex()
                    .p_2()
                    .gap_2()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        div().flex_1().min_w(px(0.)).child(
                            Input::new(&self.input)
                                .small()
                                .cleanable(true)
                                .prefix(Icon::new(IconName::Search).size(px(14.))),
                        ),
                    )
                    .child(
                        Button::new("clear-command-history")
                            .danger()
                            .small()
                            .label(t!("command_history_clear").to_string())
                            .disabled(self.entries.is_empty() || self.busy)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.confirm_clear(window, cx)),
                            ),
                    ),
            )
            .child(
                v_flex()
                    .id("command-history-list")
                    .max_h(list_height)
                    .min_h(px(56.))
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .children(rows)
                    .when_some(list_message, |list, message| {
                        list.child(
                            div()
                                .px_3()
                                .py_3()
                                .text_size(px(12.))
                                .text_color(cx.theme().muted_foreground)
                                .child(message),
                        )
                    }),
            )
            .child(
                div()
                    .p_2()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .text_size(px(11.))
                    .text_color(cx.theme().muted_foreground)
                    .child(t!("command_history_auto_hint").to_string()),
            )
    }
}

pub(super) fn trigger(
    shell: &TinyShell,
    owner: Entity<TinyShell>,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let button = Button::new("tab-command-history")
        .secondary()
        .small()
        .rounded(px(999.))
        .icon(Icon::default().path("icons/command-history.svg"));
    let Some(tab) = Target::active(shell) else {
        return button
            .disabled(true)
            .tooltip(t!("command_history_ssh_only").to_string())
            .into_any_element();
    };
    let key = format!("{}-{}", tab.id, tab.backend_generation);
    let view = window.use_keyed_state(format!("command-history-view-{key}"), cx, |window, cx| {
        HistoryPopover::new(owner, window, cx)
    });
    let focus = view.read(cx).input.read(cx).focus_handle(cx);
    Popover::new(format!("tab-command-history-popover-{key}"))
        .appearance(false)
        .anchor(Anchor::TopRight)
        .mt(px(8.))
        .track_focus(&focus)
        .trigger(button.tooltip(t!("command_history_title").to_string()))
        .on_open_change({
            let view = view.clone();
            move |open, window, cx| {
                if *open {
                    view.update(cx, |this, cx| this.open(window, cx));
                }
            }
        })
        .content(move |_, _, cx| {
            let popover = cx.entity().downgrade();
            view.update(cx, |this, _| this.popover = Some(popover));
            view.clone()
        })
        .into_any_element()
}
