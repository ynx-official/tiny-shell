use super::*;
use crate::{
    app::connection_manager::quick_connect,
    backend::ssh::proxy::{Access, Protocol, StartOptions, State, Worker, activity::RequestLog},
    feedback::{Feedback, FeedbackKind},
    session::config::{ConnectionType, Session},
};
use gpui::{App, Entity};
use gpui_component::input::{InputEvent, InputState};
mod request_log;
mod view;
use request_log::RequestPanel;

pub(crate) struct ProxyToolPage {
    selected: Option<String>,
    tested_label: Option<String>,
    probe: Entity<InputState>,
    port: Entity<InputState>,
    protocol: Protocol,
    access: Access,
    state: State,
    worker: Option<Worker>,
    tested_settings: Option<[u8; 32]>,
    input_error: Option<String>,
    requests: Entity<RequestPanel>,
}
impl ProxyToolPage {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<TinyShell>) -> Self {
        let page = Self::initial(window, cx);
        cx.subscribe_in(&page.probe, window, |this, _, evt, _, cx| {
            if matches!(evt, InputEvent::Change) && !this.proxy_tool.busy() {
                this.proxy_tool.reset();
                cx.notify();
            }
        })
        .detach();
        page
    }

    fn initial(window: &mut Window, cx: &mut App) -> Self {
        let probe = cx.new(|cx| {
            crate::app::localization::localized_input(window, cx, || {
                t!("proxy_default_target").to_string()
            })
        });
        let port = cx.new(|cx| {
            crate::app::localization::localized_input(window, cx, || {
                t!("session_proxy_auto").to_string()
            })
        });
        Self {
            selected: None,
            tested_label: None,
            probe,
            port,
            protocol: Protocol::Http,
            access: Access::Manual,
            state: State::Idle,
            worker: None,
            tested_settings: None,
            input_error: None,
            requests: cx.new(|cx| RequestPanel::new(window, cx)),
        }
    }
    fn busy(&self) -> bool {
        matches!(
            self.state,
            State::Restarting(_)
                | State::Starting(_)
                | State::Running { .. }
                | State::Switching { .. }
                | State::Stopping
        )
    }
    fn reset(&mut self) {
        self.worker = None;
        self.tested_label = None;
        self.state = State::Idle;
        self.tested_settings = None;
        self.input_error = None;
    }

    fn apply_state(&mut self, next: State, visible: bool) -> Option<(FeedbackKind, String)> {
        let message = match &next {
            State::Running {
                port,
                access,
                access_error,
                ..
            } => {
                self.access = *access;
                match &self.state {
                    State::Switching { .. } => Some(match access_error {
                        Some(error) => (FeedbackKind::Error, switch_error(error)),
                        None => (
                            FeedbackKind::Success,
                            t!("proxy_switched", mode = mode_label(*access)).to_string(),
                        ),
                    }),
                    State::Restarting(_) | State::Starting(_) => Some((
                        FeedbackKind::Success,
                        t!("session_proxy_started", port = port).to_string(),
                    )),
                    _ => None,
                }
            }
            State::Stopped => Some((
                FeedbackKind::Success,
                t!("session_proxy_stopped").to_string(),
            )),
            State::Failed(error) => Some((FeedbackKind::Error, error.clone())),
            _ => None,
        };
        if next.finished() {
            self.worker = None;
        }
        self.state = next;
        // The live state, bound address and selected mode already confirm
        // success here. A toast would obscure the address and its copy button.
        message.filter(|(kind, _)| !visible || *kind != FeedbackKind::Success)
    }

    fn select_exit(&mut self, id: String, window: &mut Window, cx: &mut App) {
        if self.busy() || self.selected.as_ref() == Some(&id) {
            return;
        }
        self.reset();
        self.selected = Some(id);
        // Replace the panel to isolate late events and search history from
        // the previous exit. A stop or retest retains this same panel.
        self.requests = cx.new(|cx| RequestPanel::new(window, cx));
    }
}

fn start_button(state: &State, has_session: bool) -> Button {
    Button::new("proxy-start")
        .debug_selector(|| "proxy-start".into())
        .primary()
        .icon(IconName::Play)
        .label(t!("session_proxy_start").to_string())
        .disabled(!has_session || !state.can_start())
}

fn exit_label(session: &Session) -> String {
    format!(
        "{} · {}@{}",
        session.name,
        session.user,
        quick_connect::connection_address(&session.host, session.port)
    )
}

// Only the surrounding fields can wrap. Distribute the available width
// between the choices, independent of the current font or selected option.
fn choice_row() -> gpui::Div {
    h_flex().w_full().min_w(px(0.)).gap(px(3.))
}

fn choice(id: &'static str, label: impl Into<gpui::SharedString>, selected: bool) -> Button {
    Button::new(id)
        .debug_selector(|| id.into())
        .small()
        .flex_1()
        .min_w(px(0.))
        .h(px(28.))
        .px(px(3.))
        .rounded(px(5.))
        .when_else(selected, |b| b.primary(), |b| b.ghost())
        .label(label)
}

fn access_controls(
    state: &State,
    current: Access,
    select: impl Fn(Access, &mut App) + Clone + 'static,
) -> impl IntoElement {
    let running = matches!(state, State::Running { .. });
    let locked = matches!(
        state,
        State::Restarting(_) | State::Starting(_) | State::Switching { .. } | State::Stopping
    );
    let mut modes = choice_row();
    for (mode, id) in [
        (Access::Manual, "proxy-access-manual"),
        (Access::System, "proxy-access-system"),
        (Access::Tun, "proxy-access-tun"),
    ] {
        let select = select.clone();
        modes = modes.child(
            choice(id, mode_label(mode), current == mode)
                .disabled(locked)
                .on_click(move |_, window, cx| {
                    if current == mode || locked {
                        return;
                    }
                    if !running || mode == Access::Manual {
                        select(mode, cx);
                        return;
                    }
                    let select = select.clone();
                    let prompt = format!("{}\n\n{}", mode_help(mode), t!("proxy_switch_help"));
                    crate::app::confirmation_dialog::ConfirmationDialog::new(
                        mode_label(mode),
                        prompt,
                    )
                    .confirm_label(t!("proxy_switch_confirm").to_string())
                    .on_ok(move |_, _, cx| {
                        select(mode, cx);
                        true
                    })
                    .open(window, cx);
                }),
        );
    }
    modes
}

fn probe_target(raw: &str, port: u16) -> Option<(String, u16)> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Some(("127.0.0.1".into(), port));
    }
    let authority = raw.parse::<hyper::http::uri::Authority>().ok()?;
    if authority.as_str().contains('@') || authority.host().is_empty() {
        return None;
    }
    Some((
        authority.host().trim_matches(['[', ']']).to_owned(),
        authority.port_u16().filter(|p| *p != 0)?,
    ))
}
fn protocol_name(value: Protocol) -> &'static str {
    match value {
        Protocol::Http => "HTTP/HTTPS",
        Protocol::Socks5 => "SOCKS5",
    }
}
fn mode_label(mode: Access) -> String {
    match mode {
        Access::Manual => t!("proxy_manual"),
        Access::System => t!("proxy_system"),
        Access::Tun => t!("proxy_tun"),
    }
    .to_string()
}
fn switch_error(error: &str) -> String {
    t!("proxy_switch_failed", detail = error).to_string()
}

fn mode_help(mode: Access) -> String {
    match mode {
        Access::Manual => t!("proxy_manual_help"),
        #[cfg(target_os = "macos")]
        Access::System => {
            return format!(
                "{} {}",
                t!("proxy_system_help"),
                t!("proxy_system_macos_permission")
            );
        }
        #[cfg(not(target_os = "macos"))]
        Access::System => t!("proxy_system_help"),
        Access::Tun => t!("proxy_tun_help"),
    }
    .to_string()
}

impl TinyShell {
    pub(in crate::app) fn proxy_selection(&self) -> Option<&str> {
        self.proxy_tool.selected.as_deref()
    }

    pub(in crate::app) fn select_proxy_session(
        &mut self,
        id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .config
            .get(&id)
            .is_some_and(|s| s.connection_type == ConnectionType::Ssh)
        {
            self.proxy_tool.select_exit(id, window, cx);
            cx.notify();
        }
    }

    fn proxy_session(&self) -> Option<Session> {
        let id = self.proxy_tool.selected.as_deref()?;
        let mut session = self
            .config
            .get(id)
            .filter(|s| s.connection_type == ConnectionType::Ssh)?
            .clone();
        self.config.resolve_managed_key(&mut session);
        Some(session)
    }

    fn proxy_fingerprint(&self, session: &Session, cx: &App) -> Option<[u8; 32]> {
        use sha2::{Digest, Sha256};
        let mut session = session.clone();
        session.last_used = None;
        let probe = self.proxy_tool.probe.read(cx).value();
        let cfg = &self.config.cache;
        let bytes = serde_json::to_vec(&(
            session,
            probe.to_string(),
            cfg.read_env_proxy,
            cfg.use_proxy,
            &cfg.global_proxy_type,
            &cfg.global_proxy_host,
            cfg.global_proxy_port,
            &cfg.global_proxy_user,
            &cfg.global_proxy_password,
        ))
        .ok()?;
        Some(Sha256::digest(bytes).into())
    }
    fn test_proxy(
        &mut self,
        start_after_test: Option<StartOptions>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.proxy_tool.busy() {
            return;
        }
        self.proxy_tool.reset();
        let Some(session) = self.proxy_session() else {
            return;
        };
        if session.requires_credential_prompt() {
            let Some(original) = self.config.get(&session.id).cloned() else {
                return;
            };
            self.proxy_tool.input_error = Some(t!("session_credentials_required").to_string());
            cx.notify();
            let owner = cx.entity();
            window.defer(cx, move |_, cx| {
                crate::app::connection_manager::ssh_editor_window::open(
                    owner,
                    crate::app::connection_manager::ssh_editor_window::SshEditorRequest::Edit {
                        session: original,
                    },
                    cx,
                )
            });
            return;
        }
        let Some(target) = probe_target(&self.proxy_tool.probe.read(cx).value(), session.port)
        else {
            self.proxy_tool.input_error = Some(t!("proxy_bad_target").to_string());
            cx.notify();
            return;
        };
        self.proxy_tool.tested_label = Some(exit_label(&session));
        self.proxy_tool.tested_settings = self.proxy_fingerprint(&session, cx);
        self.proxy_tool.worker = Some(Worker::test(
            self.runtime.handle(),
            session,
            self.config.clone(),
            target,
            start_after_test,
            self.proxy_tool.requests.read(cx).log.clone(),
        ));
        self.proxy_tool.state = State::testing(start_after_test);
        cx.notify();
    }

    fn confirm_proxy_start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.proxy_tool.state.can_start() {
            return;
        }
        let mode = self.proxy_tool.access;
        if mode == Access::Manual {
            self.start_proxy(window, cx);
            return;
        }
        let owner = cx.entity();
        crate::app::confirmation_dialog::ConfirmationDialog::new(mode_label(mode), mode_help(mode))
            .confirm_label(t!("session_proxy_start").to_string())
            .on_ok(move |_, window, cx| {
                owner.update(cx, |this, cx| this.start_proxy(window, cx));
                true
            })
            .open(window, cx);
    }
    fn start_proxy(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.proxy_tool.state.can_start() {
            return;
        }
        let fingerprint = self
            .proxy_session()
            .and_then(|s| self.proxy_fingerprint(&s, cx));
        if fingerprint.is_none() || fingerprint != self.proxy_tool.tested_settings {
            self.proxy_tool.reset();
            self.proxy_tool.input_error = Some(t!("proxy_retest_required").to_string());
            cx.notify();
            return;
        }
        let input = self.proxy_tool.port.read(cx).value();
        let port = if input.trim().is_empty() {
            0
        } else if let Some(value) = input.trim().parse::<u16>().ok().filter(|p| *p != 0) {
            value
        } else {
            self.proxy_tool.input_error = Some(t!("session_proxy_invalid_port").to_string());
            cx.notify();
            return;
        };
        let page = &mut self.proxy_tool;
        let options = StartOptions {
            port,
            protocol: page.protocol,
            access: page.access,
        };
        if page.state == State::Stopped {
            self.test_proxy(Some(options), window, cx);
            return;
        }
        if page.worker.as_ref().is_some_and(|w| w.start(options)) {
            page.state = State::Starting(options);
            page.input_error = None;
        }
        cx.notify();
    }
    pub(in crate::app) fn poll_proxy_tool(&mut self, cx: &mut Context<Self>) -> bool {
        let visible = self.home_page == HomePage::SshProxy
            && (self.home_page_open || self.workspace().active_tab_id().is_none());
        if visible {
            RequestPanel::poll(&self.proxy_tool.requests, cx);
        }
        let page = &mut self.proxy_tool;
        let Some(worker) = page.worker.as_ref() else {
            return false;
        };
        let next = worker.state();
        if next == page.state || (page.state == State::Stopping && !next.finished()) {
            return false;
        }
        if let Some((kind, message)) = page.apply_state(next, visible) {
            Feedback::show_for_workspace(&cx.entity(), cx, kind, message);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};
    use gpui_component::WindowExt as _;
    use std::{cell::Cell, rc::Rc};

    struct AccessHost {
        state: State,
        selected: Rc<Cell<Access>>,
    }

    impl Render for AccessHost {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let selected = self.selected.clone();
            div()
                .size_full()
                .child(access_controls(
                    &self.state,
                    selected.get(),
                    move |mode, _| {
                        selected.set(mode);
                    },
                ))
                .children(Root::render_dialog_layer(window, cx))
        }
    }

    fn mode_picker(cx: &mut TestAppContext, state: State) -> (VisualTestContext, Rc<Cell<Access>>) {
        cx.update(gpui_component::init);
        let selected = Rc::new(Cell::new(Access::Manual));
        let size = gpui::size(px(500.), px(360.));
        let handle = cx.open_window(size, |window, cx| {
            let host = cx.new(|_| AccessHost {
                state,
                selected: selected.clone(),
            });
            Root::new(host, window, cx)
        });
        let root = handle.root(cx).unwrap();
        let mut visual = VisualTestContext::from_window(handle.into(), cx);
        visual.draw(point(px(0.), px(0.)), size, |_, _| root.into_any_element());
        (visual, selected)
    }

    fn click(visual: &mut VisualTestContext, id: &'static str) {
        let bounds = visual.debug_bounds(id).unwrap();
        visual.simulate_click(bounds.center(), gpui::Modifiers::none());
        visual.run_until_parked();
    }

    #[gpui::test]
    fn visible_status_replaces_success_banner_but_keeps_errors_and_background_notices(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_component::init);
        let _window = cx.open_window(gpui::size(px(962.), px(768.)), |window, cx| {
            let mut page = ProxyToolPage::initial(window, cx);
            let start = StartOptions {
                port: 0,
                protocol: Protocol::Http,
                access: Access::Manual,
            };
            let running = State::Running {
                port: 51515,
                access: Access::Manual,
                warned: false,
                access_error: None,
            };
            let switching = State::Switching {
                port: 51515,
                target: Access::Manual,
            };
            for (before, after) in [
                (State::Starting(start), running.clone()),
                (State::Restarting(start), running.clone()),
                (switching.clone(), running.clone()),
                (State::Stopping, State::Stopped),
            ] {
                page.state = before.clone();
                assert_eq!(page.apply_state(after.clone(), true), None, "{before:?}");
                assert_eq!(page.state, after);
                page.state = before;
                assert!(matches!(
                    page.apply_state(after, false),
                    Some((FeedbackKind::Success, _))
                ));
            }
            page.state = switching;
            let denied = State::Running {
                port: 51515,
                access: Access::Manual,
                warned: false,
                access_error: Some("denied".into()),
            };
            assert!(matches!(
                page.apply_state(denied, true),
                Some((FeedbackKind::Error, _))
            ));
            assert!(matches!(
                page.apply_state(State::Failed("offline".into()), true),
                Some((FeedbackKind::Error, _))
            ));
            Root::new(page.requests, window, cx)
        });
    }

    #[gpui::test]
    fn stopped_proxy_can_start_again_but_untested_sessions_cannot(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        struct StartHost {
            clicks: Rc<Cell<usize>>,
            state: State,
            selected: bool,
        }
        impl Render for StartHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let counter = self.clicks.clone();
                div()
                    .size_full()
                    .child(
                        start_button(&self.state, self.selected).on_click(move |_, _, _| {
                            counter.set(counter.get() + 1);
                        }),
                    )
            }
        }
        let size = gpui::size(px(430.), px(220.));
        for (state, selected, expected) in [
            (State::Stopped, true, 1),
            (State::Ready, true, 1),
            (State::Stopped, false, 0),
            (State::Idle, true, 0),
            (State::Failed("probe refused".into()), true, 0),
        ] {
            let clicks = Rc::new(Cell::new(0));
            let handle = cx.open_window(size, |window, cx| {
                let host = cx.new(|_| StartHost {
                    clicks: clicks.clone(),
                    state: state.clone(),
                    selected,
                });
                Root::new(host, window, cx)
            });
            let root = handle.root(cx).unwrap();
            let mut visual = VisualTestContext::from_window(handle.into(), cx);
            visual.draw(point(px(0.), px(0.)), size, |_, _| root.into_any_element());
            click(&mut visual, "proxy-start");
            assert_eq!(
                clicks.get(),
                expected,
                "Start proxy from {state:?}, selected={selected}"
            );
        }
    }

    #[gpui::test]
    fn running_proxy_allows_system_and_tun_after_confirmation(cx: &mut TestAppContext) {
        let (mut visual, selected) = mode_picker(
            cx,
            State::Running {
                port: 8080,
                access: Access::Manual,
                warned: false,
                access_error: None,
            },
        );
        for (mode, id) in [
            (Access::System, "proxy-access-system"),
            (Access::Tun, "proxy-access-tun"),
        ] {
            let before = selected.get();
            click(&mut visual, id);
            assert!(
                visual.update(|window, cx| window.has_active_dialog(cx)),
                "{mode:?} is not clickable"
            );
            assert_eq!(selected.get(), before);
            visual.simulate_keystrokes("enter");
            visual.run_until_parked();
            assert_eq!(selected.get(), mode);
        }
        click(&mut visual, "proxy-access-manual");
        assert_eq!(selected.get(), Access::Manual);
    }

    #[gpui::test]
    fn cancelling_a_live_switch_keeps_the_current_mode(cx: &mut TestAppContext) {
        let (mut visual, selected) = mode_picker(
            cx,
            State::Running {
                port: 8080,
                access: Access::Manual,
                warned: false,
                access_error: None,
            },
        );
        click(&mut visual, "proxy-access-tun");
        assert!(visual.update(|window, cx| window.has_active_dialog(cx)));
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        assert!(!visual.update(|window, cx| window.has_active_dialog(cx)));
        assert_eq!(selected.get(), Access::Manual);
    }

    #[gpui::test]
    fn switching_proxy_does_not_queue_a_second_change(cx: &mut TestAppContext) {
        let (mut visual, selected) = mode_picker(
            cx,
            State::Switching {
                port: 8080,
                target: Access::System,
            },
        );
        click(&mut visual, "proxy-access-tun");
        assert!(!visual.update(|window, cx| window.has_active_dialog(cx)));
        assert_eq!(selected.get(), Access::Manual);
    }

    #[gpui::test]
    fn ready_proxy_lets_user_select_an_access_mode_before_start(cx: &mut TestAppContext) {
        let (mut visual, selected) = mode_picker(cx, State::Ready);
        for (mode, id) in [
            (Access::System, "proxy-access-system"),
            (Access::Tun, "proxy-access-tun"),
            (Access::Manual, "proxy-access-manual"),
        ] {
            click(&mut visual, id);
            assert!(!visual.update(|window, cx| window.has_active_dialog(cx)));
            assert_eq!(selected.get(), mode);
        }
    }

    #[test]
    fn probe_supports_default_ipv6_and_explicit_ports() {
        assert_eq!(probe_target("", 2222), Some(("127.0.0.1".into(), 2222)));
        assert_eq!(probe_target("[::1]:443", 22), Some(("::1".into(), 443)));
        assert!(probe_target("user@server:22", 22).is_none());
        assert!(probe_target("example.test", 22).is_none());
    }
}
