use super::*;

impl TinyShell {
    pub(in crate::app::ui) fn render_ssh_proxy_page(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let page = &self.proxy_tool;
        let selected = self
            .proxy_selection()
            .and_then(|id| self.config.get(id))
            .filter(|session| session.connection_type == ConnectionType::Ssh);
        let exit = self.proxy_exit_control(selected, window, cx);
        let actions = self.proxy_actions(selected.is_some(), cx);
        let owner = cx.entity();
        let protocol = protocol_controls(page, move |value, cx| {
            owner.update(cx, |this, cx| {
                if !this.proxy_tool.busy() {
                    this.proxy_tool.protocol = value;
                    cx.notify();
                }
            });
        });
        let owner = cx.entity();
        let running = matches!(page.state, State::Running { .. });
        let modes = access_controls(&page.state, page.access, move |mode, cx| {
            owner.update(cx, |this, cx| {
                let page = &mut this.proxy_tool;
                if running {
                    let State::Running { port, .. } = page.state else {
                        return;
                    };
                    if !page.worker.as_ref().is_some_and(|w| w.switch_access(mode)) {
                        return;
                    }
                    page.state = State::Switching { port, target: mode };
                } else if !page.busy() {
                    page.access = mode;
                }
                cx.notify();
            });
        });
        workspace(page, exit, actions, protocol, modes, cx)
    }

    fn proxy_exit_control(
        &self,
        selected: Option<&Session>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let page = &self.proxy_tool;
        if page.busy()
            && let Some(label) = &page.tested_label
        {
            return exit_summary(label.clone(), cx);
        }
        if selected.is_none()
            && !self
                .config
                .sessions()
                .iter()
                .any(|s| s.connection_type == ConnectionType::Ssh)
        {
            return Button::new("proxy-open-connections")
                .icon(IconName::FolderOpen)
                .label(t!("quick_connection_manage").to_string())
                .on_click(cx.listener(|this, _, window, cx| {
                    this.show_quick_connection_manager_dialog(window, cx);
                }))
                .into_any_element();
        }
        let label = selected
            .map(exit_label)
            .unwrap_or_else(|| t!("proxy_choose").to_string());
        let button = picker_button(label, cx);
        quick_connect::proxy_trigger(cx.entity(), button, window, cx).into_any_element()
    }

    fn proxy_actions(&self, selected: bool, cx: &mut Context<Self>) -> AnyElement {
        let page = &self.proxy_tool;
        if page.busy() || page.state == State::Testing {
            return stop_button(&page.state)
                .on_click(cx.listener(|this, _, _, cx| {
                    if let Some(worker) = &this.proxy_tool.worker {
                        worker.stop();
                        this.proxy_tool.state = State::Stopping;
                        cx.notify();
                    }
                }))
                .into_any_element();
        }
        action_row()
            .child(
                test_button(&page.state, selected)
                    .on_click(cx.listener(|this, _, window, cx| this.test_proxy(None, window, cx))),
            )
            .child(
                start_button(&page.state, selected).on_click(
                    cx.listener(|this, _, window, cx| this.confirm_proxy_start(window, cx)),
                ),
            )
            .into_any_element()
    }
}

fn action_row() -> gpui::Div {
    h_flex().gap_2().flex_wrap().max_w_full()
}

fn test_button(state: &State, selected: bool) -> Button {
    Button::new("proxy-test")
        .debug_selector(|| "proxy-test".into())
        .label(
            if state.can_start() {
                t!("proxy_retest")
            } else {
                t!("proxy_test")
            }
            .to_string(),
        )
        .disabled(!selected)
}

fn stop_button(state: &State) -> Button {
    Button::new("proxy-stop")
        .debug_selector(|| "proxy-stop".into())
        .when(matches!(state, State::Running { .. }), |b| {
            b.danger().outline()
        })
        .label(
            if *state == State::Testing {
                t!("proxy_cancel_test")
            } else {
                t!("session_proxy_stop")
            }
            .to_string(),
        )
        .disabled(*state == State::Stopping)
}

fn picker_button(label: String, cx: &App) -> Button {
    Button::new("proxy-connection")
        .debug_selector(|| "proxy-connection".into())
        .w_full()
        .min_w(px(0.))
        .h(px(34.))
        .tooltip(label.clone())
        .child(
            h_flex()
                .w_full()
                .min_w(px(0.))
                .gap_2()
                .child(
                    Icon::new(IconName::SquareTerminal)
                        .size(px(15.))
                        .text_color(cx.theme().muted_foreground),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(label),
                )
                .child(
                    Icon::new(IconName::ChevronDown)
                        .size(px(14.))
                        .text_color(cx.theme().muted_foreground),
                ),
        )
}

fn exit_summary(label: String, cx: &App) -> AnyElement {
    let tooltip = label.clone();
    h_flex()
        .id("proxy-exit-summary")
        .min_w(px(0.))
        .w_full()
        .h(px(32.))
        .gap_2()
        .debug_selector(|| "proxy-exit-summary".into())
        .child(
            Icon::new(IconName::SquareTerminal)
                .size(px(16.))
                .text_color(cx.theme().muted_foreground),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .overflow_hidden()
                .text_ellipsis()
                .font_weight(FontWeight::MEDIUM)
                .child(label),
        )
        .tooltip(move |window, cx| {
            gpui_component::tooltip::Tooltip::new(tooltip.clone()).build(window, cx)
        })
        .into_any_element()
}

fn protocol_controls(
    page: &ProxyToolPage,
    select: impl Fn(Protocol, &mut App) + Clone + 'static,
) -> AnyElement {
    if page.busy() {
        return h_flex()
            .h(px(32.))
            .font_weight(FontWeight::MEDIUM)
            .child(protocol_name(page.protocol))
            .into_any_element();
    }
    let mut protocols = choice_row();
    for (protocol, id) in [
        (Protocol::Http, "proxy-protocol-http"),
        (Protocol::Socks5, "proxy-protocol-socks"),
    ] {
        let select = select.clone();
        protocols = protocols.child(
            choice(id, protocol_name(protocol), page.protocol == protocol)
                .on_click(move |_, _, cx| select(protocol, cx)),
        );
    }
    protocols.into_any_element()
}

fn endpoint(page: &ProxyToolPage, cx: &App) -> AnyElement {
    let mono = cx.theme().mono_font_family.clone();
    if let State::Running { port, .. } | State::Switching { port, .. } = page.state {
        let address = format!("{}://127.0.0.1:{port}", page.protocol.scheme());
        return h_flex()
            .gap_1()
            .h(px(32.))
            .max_w_full()
            .child(
                div()
                    .font_family(mono)
                    .text_size(px(13.))
                    .min_w(px(0.))
                    .overflow_hidden()
                    .text_ellipsis()
                    .child(address.clone()),
            )
            .child(
                Button::new("proxy-copy")
                    .small()
                    .ghost()
                    .icon(IconName::Copy)
                    .tooltip(t!("session_proxy_copy").to_string())
                    .on_click(move |_, window, cx| {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(address.clone()));
                        Feedback::success(window, cx, t!("feedback_copied").to_string());
                    }),
            )
            .into_any_element();
    }
    div()
        .w_full()
        .h(px(34.))
        .debug_selector(|| "proxy-listen-input".into())
        .child(
            Input::new(&page.port)
                .small()
                .min_h(px(34.))
                .max_h(px(34.))
                .prefix(
                    div()
                        .font_family(mono)
                        .text_size(px(13.))
                        .text_color(cx.theme().foreground)
                        .flex_none()
                        .child("127.0.0.1:"),
                )
                .disabled(page.busy()),
        )
        .into_any_element()
}

fn status(state: &State, cx: &App) -> impl IntoElement {
    let text = match state {
        State::Idle => t!("proxy_idle"),
        State::Ready => t!("proxy_ready"),
        State::Stopped => t!("session_proxy_stopped"),
        State::Testing => t!("proxy_testing"),
        State::Restarting(_) => t!("proxy_restarting"),
        State::Starting(_) => t!("session_proxy_starting"),
        State::Running { .. } => t!("proxy_running"),
        State::Switching { target, .. } => t!("proxy_switching", mode = mode_label(*target)),
        State::Stopping => t!("session_proxy_stopping"),
        State::Failed(_) => t!("proxy_failed"),
    }
    .to_string();
    let color = match state {
        State::Ready | State::Running { .. } => cx.theme().success,
        State::Idle | State::Stopped => cx.theme().muted_foreground,
        State::Failed(_) => cx.theme().danger,
        _ => cx.theme().link,
    };
    h_flex()
        .gap(px(6.))
        .px(px(8.))
        .h(px(23.))
        .bg(color.opacity(0.10))
        .rounded(px(5.))
        .text_size(px(12.))
        .text_color(cx.theme().foreground)
        .child(div().size(px(7.)).rounded_full().bg(color))
        .child(text)
}

fn field(title: &str, basis: f32, content: impl IntoElement, cx: &App) -> gpui::Div {
    v_flex()
        .flex_basis(px(basis))
        .flex_grow(1.)
        .min_w(px(0.))
        .max_w_full()
        .gap_1()
        .child(
            div()
                .text_size(px(12.))
                .text_color(cx.theme().muted_foreground)
                .child(t!(title).to_string()),
        )
        .child(content)
}

fn segment(id: &'static str, content: impl IntoElement, cx: &App) -> gpui::Div {
    h_flex()
        .debug_selector(|| id.into())
        .w_full()
        .min_w(px(0.))
        .h(px(34.))
        .p(px(3.))
        .rounded(px(7.))
        .bg(cx.theme().muted)
        .child(content)
}

fn workspace(
    page: &ProxyToolPage,
    exit: AnyElement,
    actions: AnyElement,
    protocol: AnyElement,
    modes: impl IntoElement,
    cx: &App,
) -> AnyElement {
    let error = page.input_error.clone().or_else(|| match &page.state {
        State::Failed(error) => Some(error.clone()),
        State::Running {
            access_error: Some(error),
            ..
        } => Some(switch_error(error)),
        State::Running { warned: true, .. } => Some(t!("session_proxy_forward_error").to_string()),
        _ => None,
    });
    let help = match page.state {
        State::Stopped => t!("proxy_restart_help").to_string(),
        State::Switching { target, .. } => mode_help(target),
        State::Running {
            access: Access::Manual,
            ..
        } => t!("proxy_manual_running").to_string(),
        _ => mode_help(page.access),
    };
    let header = h_flex()
        .w_full()
        .flex_wrap()
        .gap_3()
        .flex_none()
        .debug_selector(|| "proxy-header".into())
        .child(
            div()
                .text_size(px(21.))
                .font_weight(FontWeight::SEMIBOLD)
                .child(t!("session_proxy").to_string()),
        )
        .child(status(&page.state, cx));
    let exit = field("proxy_egress", 300., exit, cx).flex_grow(2.);
    let endpoint = field("proxy_listen", 235., endpoint(page, cx), cx);
    let modes = segment("proxy-mode-group", modes, cx);
    let row = || {
        h_flex()
            .w_full()
            .gap_4()
            .items_start()
            .flex_wrap()
            .flex_none()
    };
    let form = v_flex()
        .gap_3()
        .w_full()
        .flex_none()
        .debug_selector(|| "proxy-controls".into());
    let form = if page.busy() {
        form.child(
            row()
                .child(exit)
                .child(field("proxy_protocol", 106., protocol, cx).flex_grow(0.))
                .child(endpoint),
        )
        .child(
            h_flex()
                .w_full()
                .gap_3()
                .flex_wrap()
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(cx.theme().muted_foreground)
                        .child(t!("proxy_access").to_string()),
                )
                .child(
                    div()
                        .flex_basis(px(300.))
                        .flex_grow(1.)
                        .max_w(px(348.))
                        .min_w(px(0.))
                        .child(modes),
                ),
        )
    } else {
        form.child(
            row().child(exit).child(field(
                "proxy_probe_target",
                236.,
                Input::new(&page.probe)
                    .small()
                    .min_h(px(34.))
                    .cleanable(true),
                cx,
            )),
        )
        .child(
            row()
                .child(field(
                    "proxy_protocol",
                    206.,
                    segment("proxy-protocol-group", protocol, cx),
                    cx,
                ))
                .child(endpoint)
                .child(field("proxy_access", 294., modes, cx)),
        )
    };
    // Keep all primary actions below the notification layer, including when
    // a successful start immediately changes the action into Stop.
    let footer = h_flex()
        .w_full()
        .gap_3()
        .flex_wrap()
        .justify_end()
        .child(
            h_flex()
                .debug_selector(|| "proxy-mode-help".into())
                .flex_basis(px(280.))
                .flex_grow(1.)
                .min_w(px(0.))
                .items_start()
                .gap_2()
                .text_size(px(12.))
                .line_height(px(18.))
                .text_color(cx.theme().muted_foreground)
                .child(Icon::new(IconName::Info).size(px(14.)).mt(px(2.)))
                .child(div().min_w(px(0.)).flex_1().child(help)),
        )
        .child(actions);
    v_flex()
        .id("ssh-proxy-page")
        .size_full()
        .min_w(px(0.))
        .overflow_y_scroll()
        .p(px(20.))
        .gap_4()
        .text_size(px(13.))
        .text_color(cx.theme().foreground)
        .child(header)
        .child(form.child(footer).when_some(error, |el, message| {
            el.child(
                div()
                    .text_size(px(13.))
                    .text_color(cx.theme().danger)
                    .child(message),
            )
        }))
        .child(div().w_full().flex_none().h(px(1.)).bg(cx.theme().border))
        .child(
            div()
                .w_full()
                .flex_1()
                .min_h(px(254.))
                .child(page.requests.clone()),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};

    struct Preview(ProxyToolPage);

    impl Render for Preview {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let page = &self.0;
            let label = "Regional SSH gateway • West • long-host-name.example.test".repeat(3);
            let (exit, actions) = if page.busy() {
                (
                    exit_summary(label, cx),
                    stop_button(&page.state).into_any_element(),
                )
            } else {
                (
                    picker_button(label, cx).into_any_element(),
                    action_row()
                        .child(test_button(&page.state, true))
                        .child(start_button(&page.state, true))
                        .into_any_element(),
                )
            };
            workspace(
                page,
                exit,
                actions,
                protocol_controls(page, |_, _| {}),
                access_controls(&page.state, page.access, |_, _| {}),
                cx,
            )
        }
    }

    #[gpui::test]
    fn settings_and_logs_fit_normal_and_narrow_proxy_pages(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let default_size = crate::session::config_file::default_ui_font_size();
        for (width, height, running, font_size) in [
            (962., 768., false, default_size),
            (962., 768., true, default_size),
            (944., 740., false, default_size),
            (944., 740., true, default_size),
            (420., 860., false, default_size),
            (420., 860., true, default_size),
            (640., 768., false, 18.),
            (640., 768., true, 18.),
            (420., 768., false, 18.),
            (420., 768., true, 18.),
        ] {
            cx.update(|cx| gpui_component::Theme::global_mut(cx).font_size = px(font_size));
            let size = gpui::size(px(width), px(height));
            let handle = cx.open_window(size, |window, cx| {
                let mut page = ProxyToolPage::initial(window, cx);
                if running {
                    page.access = Access::System;
                    page.state = State::Running {
                        port: 12345,
                        access: Access::System,
                        warned: false,
                        access_error: None,
                    };
                }
                let preview = cx.new(|_| Preview(page));
                Root::new(preview, window, cx)
            });
            let root = handle.root(cx).unwrap();
            let mut visual = VisualTestContext::from_window(handle.into(), cx);
            visual.draw(point(px(0.), px(0.)), size, |_, _| root.into_any_element());
            visual.run_until_parked();
            let header = visual.debug_bounds("proxy-header").unwrap();
            let controls = visual.debug_bounds("proxy-controls").unwrap();
            let panel = visual.debug_bounds("proxy-log-panel").unwrap();
            let search = visual.debug_bounds("proxy-log-search").unwrap();
            let clear = visual.debug_bounds("proxy-log-clear").unwrap();
            let exit = visual
                .debug_bounds(if running {
                    "proxy-exit-summary"
                } else {
                    "proxy-connection"
                })
                .unwrap();
            let tun = visual.debug_bounds("proxy-access-tun").unwrap();
            let help = visual.debug_bounds("proxy-mode-help").unwrap();
            let mut assert_segment = |group_id: &'static str, buttons: &[&'static str]| {
                let group = visual.debug_bounds(group_id).unwrap();
                assert!(
                    group.size.height >= px(32.),
                    "group smaller than adjacent inputs: {group_id} {group:?}"
                );
                let mut previous = group.left();
                for &id in buttons {
                    let button = visual.debug_bounds(id).unwrap();
                    assert!(
                        button.left() >= previous
                            && button.right() <= group.right()
                            && button.top() >= group.top()
                            && button.bottom() <= group.bottom()
                            && (button.center().y - group.center().y).abs() < px(1.),
                        "{width}px {running:?} {group_id} {group:?} does not contain {id} {button:?} on one row"
                    );
                    previous = button.right();
                }
                assert!(group.bottom() < help.top(), "{group_id} overlaps help");
            };
            assert_segment(
                "proxy-mode-group",
                &[
                    "proxy-access-manual",
                    "proxy-access-system",
                    "proxy-access-tun",
                ],
            );
            if !running {
                assert_segment(
                    "proxy-protocol-group",
                    &["proxy-protocol-http", "proxy-protocol-socks"],
                );
                let listen = visual.debug_bounds("proxy-listen-input").unwrap();
                for id in ["proxy-mode-group", "proxy-protocol-group"] {
                    let group = visual.debug_bounds(id).unwrap();
                    assert_eq!(
                        group.size.height, listen.size.height,
                        "{id} misaligned with port input"
                    );
                    if width >= 900. {
                        assert_eq!(
                            group.top(),
                            listen.top(),
                            "{id} is on a different row from port input"
                        );
                    }
                }
            }
            let action = visual
                .debug_bounds(if running { "proxy-stop" } else { "proxy-start" })
                .unwrap();
            assert!(action.top() >= tun.bottom());
            assert!(
                action.left() >= help.right() || action.top() >= help.bottom(),
                "{width}px action {action:?} overlaps help {help:?}"
            );
            assert!(
                action.top() >= px(88.) || action.right() < px(width - 400.),
                "primary action overlaps the top-right notification area {action:?}"
            );
            assert!(header.bottom() <= controls.top() && controls.bottom() < panel.top());
            assert!(
                exit.size.width > px(140.) && exit.right() <= controls.right() + px(1.),
                "{width} {exit:?}"
            );
            assert!(search.right() < clear.left() && clear.right() <= panel.right() + px(1.));
            assert!(tun.right() <= controls.right() + px(1.) && tun.bottom() <= controls.bottom());
            assert!(panel.size.height >= px(250.) && panel.right() <= px(width));
            if width > 700. {
                assert!(
                    panel.size.height >= px(360.) && panel.bottom() <= px(height),
                    "{panel:?}"
                );
            }
        }
    }
}
