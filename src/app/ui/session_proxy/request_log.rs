use super::*;
use crate::backend::ssh::proxy::activity::{LOG_LIMIT, Outcome, RequestEntry, RequestKind};
use gpui::UniformListScrollHandle;
use std::{rc::Rc, time::Instant};

const COMPACT_WIDTH: f32 = 620.;
const REFRESH_INTERVAL: Duration = Duration::from_millis(180);

fn row_height(compact: bool) -> gpui::Pixels {
    px(if compact { 52. } else { 34. })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Filter {
    All,
    Active,
    Failed,
}

fn filtered(mut entries: Vec<RequestEntry>, query: &str, filter: Filter) -> Vec<RequestEntry> {
    let query = query.trim().to_ascii_lowercase();
    entries.retain(|entry| {
        let matches_status = match filter {
            Filter::All => true,
            Filter::Active => entry.outcome.active(),
            Filter::Failed => entry.outcome.failed(),
        };
        matches_status
            && (query.is_empty()
                || entry.host.as_deref().is_some_and(|host| {
                    host.contains(&query)
                        || (query.contains(':')
                            && quick_connect::connection_address(host, entry.port).contains(&query))
                })
                || entry.port.to_string().contains(&query))
    });
    entries
}

pub(super) struct RequestPanel {
    pub(super) log: RequestLog,
    input: Entity<InputState>,
    filter: Filter,
    scroll: UniformListScrollHandle,
    rows: Rc<Vec<RequestEntry>>,
    total: usize,
    compact: bool,
    last_refresh: Option<Instant>,
}

impl RequestPanel {
    pub(super) fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| {
            crate::app::localization::localized_input(window, cx, || {
                t!("proxy_log_search").to_string()
            })
        });
        cx.subscribe(&input, |this, _, event, cx| {
            if matches!(event, InputEvent::Change) {
                this.refresh(true, cx);
            }
        })
        .detach();
        Self {
            log: RequestLog::default(),
            input,
            filter: Filter::All,
            scroll: UniformListScrollHandle::new(),
            rows: Rc::default(),
            total: 0,
            compact: false,
            last_refresh: None,
        }
    }

    pub(super) fn poll(view: &Entity<Self>, cx: &mut App) {
        let panel = view.read(cx);
        if panel.log.dirty()
            && panel
                .last_refresh
                .is_none_or(|last| last.elapsed() >= REFRESH_INTERVAL)
        {
            view.update(cx, |panel, cx| panel.refresh(false, cx));
        }
    }

    fn refresh(&mut self, reset: bool, cx: &mut Context<Self>) {
        let entries = self.log.snapshot();
        self.total = entries.len();
        let rows = filtered(entries, &self.input.read(cx).value(), self.filter);
        // A virtual list has no child bounds for offscreen rows. Anchor by
        // request id and preserve even a partially visible row as traffic arrives.
        let scroll = &self.scroll.0.borrow().base_handle;
        let mut offset = scroll.offset();
        let height = row_height(self.compact);
        let top = (-offset.y / height) as usize;
        if reset {
            offset.y = px(0.);
            scroll.set_offset(offset);
        } else if offset.y < px(0.)
            && let Some(previous) = self.rows.get(top)
            && let Some(index) = rows.iter().position(|entry| entry.id == previous.id)
            && index != top
        {
            offset.y += height * top - height * index;
            scroll.set_offset(offset);
        }
        self.rows = Rc::new(rows);
        self.last_refresh = Some(Instant::now());
        cx.notify();
    }

    fn reset_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.filter = Filter::All;
        self.input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.refresh(true, cx);
    }

    fn toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut filters = h_flex().gap_1();
        for (filter, id, title) in [
            (Filter::All, "proxy-log-all", t!("proxy_log_all")),
            (Filter::Active, "proxy-log-active", t!("proxy_log_active")),
            (Filter::Failed, "proxy-log-failed", t!("failed")),
        ] {
            filters = filters.child(
                Button::new(id)
                    .debug_selector(|| id.into())
                    .small()
                    .ghost()
                    .label(title.to_string())
                    .selected(self.filter == filter)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.filter = filter;
                        this.refresh(true, cx);
                    })),
            );
        }
        h_flex()
            .w_full()
            .flex_none()
            .justify_between()
            .gap_2()
            .flex_wrap()
            .child(
                h_flex()
                    .gap_3()
                    .flex_wrap()
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(15.))
                            .child(t!("proxy_log_title").to_string()),
                    )
                    .child(filters),
            )
            .child(
                h_flex()
                    .gap_2()
                    .max_w_full()
                    .child(
                        div()
                            .w(px(234.))
                            .min_w(px(88.))
                            .debug_selector(|| "proxy-log-search".into())
                            .child(
                                Input::new(&self.input)
                                    .small()
                                    .cleanable(true)
                                    .min_h(px(30.))
                                    .max_h(px(30.))
                                    .prefix(
                                        Icon::new(IconName::Search)
                                            .size(px(15.))
                                            .text_color(cx.theme().muted_foreground),
                                    ),
                            ),
                    )
                    .child(
                        Button::new("proxy-log-clear")
                            .debug_selector(|| "proxy-log-clear".into())
                            .ghost()
                            .small()
                            .label(t!("proxy_log_clear").to_string())
                            .disabled(self.total == 0)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.log.clear();
                                this.reset_filter(window, cx);
                            })),
                    ),
            )
    }

    fn content(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.rows.is_empty() {
            let no_match = self.total != 0;
            return v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .debug_selector(|| "proxy-log-empty".into())
                .text_color(cx.theme().muted_foreground)
                .text_size(px(13.))
                .child(
                    Icon::new(if no_match {
                        IconName::Search
                    } else {
                        IconName::Network
                    })
                    .size(px(22.)),
                )
                .child(
                    if no_match {
                        t!("proxy_log_no_match")
                    } else {
                        t!("proxy_log_empty")
                    }
                    .to_string(),
                )
                .when(no_match, |view| {
                    view.child(
                        Button::new("proxy-log-reset")
                            .debug_selector(|| "proxy-log-reset".into())
                            .small()
                            .ghost()
                            .label(t!("proxy_log_reset").to_string())
                            .on_click(
                                cx.listener(|this, _, window, cx| this.reset_filter(window, cx)),
                            ),
                    )
                })
                .into_any_element();
        }
        let rows = self.rows.clone();
        let compact = self.compact;
        div()
            .relative()
            .size_full()
            .child(
                uniform_list("proxy-log-entries", rows.len(), move |range, _, cx| {
                    range
                        .filter_map(|ix| rows.get(ix).map(|entry| render_row(entry, compact, cx)))
                        .collect::<Vec<_>>()
                })
                .size_full()
                .track_scroll(&self.scroll),
            )
            .child(
                div()
                    .absolute()
                    .top_0()
                    .right_0()
                    .bottom_0()
                    .w(px(12.))
                    .child(Scrollbar::vertical(&self.scroll)),
            )
            .into_any_element()
    }
}

impl Render for RequestPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let compact = self.compact;
        let view = cx.entity().downgrade();
        v_flex()
            .size_full()
            .min_w(px(0.))
            .gap_3()
            .debug_selector(|| "proxy-log-panel".into())
            .on_prepaint(move |bounds, _, cx| {
                let next = bounds.size.width < px(COMPACT_WIDTH);
                if compact != next {
                    let _ = view.update(cx, |panel, cx| {
                        panel.compact = next;
                        cx.notify();
                    });
                }
            })
            .child(self.toolbar(cx))
            .child(
                v_flex()
                    .w_full()
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_hidden()
                    .border_1()
                    .border_color(cx.theme().border)
                    .rounded(px(6.))
                    .child(header(compact, cx))
                    .child(
                        div()
                            .flex_1()
                            .min_h(px(0.))
                            .overflow_hidden()
                            .child(self.content(cx)),
                    ),
            )
            .child(
                h_flex()
                    .flex_none()
                    .justify_between()
                    .gap_2()
                    .flex_wrap()
                    .text_size(px(12.))
                    .text_color(cx.theme().muted_foreground)
                    .child(
                        t!(
                            "proxy_log_count",
                            shown = self.rows.len(),
                            total = self.total
                        )
                        .to_string(),
                    )
                    .child(t!("proxy_log_retention", limit = LOG_LIMIT).to_string()),
            )
    }
}

fn header(compact: bool, cx: &App) -> impl IntoElement {
    h_flex()
        .w_full()
        .h(px(32.))
        .flex_none()
        .px_3()
        .gap_2()
        .text_size(px(12.))
        .font_weight(FontWeight::MEDIUM)
        .bg(cx.theme().muted.opacity(0.55))
        .text_color(cx.theme().muted_foreground)
        .border_b_1()
        .border_color(cx.theme().border)
        .child(cell(76., t!("proxy_log_time").to_string()))
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .text_ellipsis()
                .child(t!("proxy_log_target").to_string()),
        )
        .when(!compact, |row| {
            row.child(cell(54., t!("proxy_log_port").to_string()))
                .child(cell(82., t!("proxy_log_protocol").to_string()))
        })
        .child(cell(96., t!("proxy_log_status").to_string()).when(compact, |el| el.text_right()))
        .when(!compact, |row| {
            row.child(
                cell(78., t!("proxy_log_latency").to_string())
                    .id("proxy-log-elapsed")
                    .text_right()
                    .tooltip(|window, cx| {
                        gpui_component::tooltip::Tooltip::new(
                            t!("proxy_log_latency_hint").to_string(),
                        )
                        .build(window, cx)
                    }),
            )
        })
}

fn cell(width: f32, label: String) -> gpui::Div {
    div()
        .w(px(width))
        .flex_none()
        .overflow_hidden()
        .text_ellipsis()
        .child(label)
}

fn outcome_label(outcome: Outcome) -> String {
    match outcome {
        Outcome::Connecting => t!("proxy_log_connecting").to_string(),
        Outcome::Connected => t!("proxy_log_connected").to_string(),
        Outcome::Completed => t!("proxy_log_completed").to_string(),
        Outcome::Http(status) => format!("HTTP {status}"),
        Outcome::Failed => t!("failed").to_string(),
        Outcome::TimedOut => t!("proxy_log_timeout").to_string(),
        Outcome::Stopped => t!("proxy_log_stopped").to_string(),
    }
}

fn render_row(entry: &RequestEntry, compact: bool, cx: &App) -> AnyElement {
    let kind = match entry.kind {
        RequestKind::Http => "HTTP",
        RequestKind::Connect => "CONNECT",
        RequestKind::Socks5 => "SOCKS5",
    };
    let status = outcome_label(entry.outcome);
    let color = match entry.outcome {
        outcome if outcome.failed() => cx.theme().danger,
        Outcome::Connecting => cx.theme().link,
        Outcome::Stopped => cx.theme().muted_foreground,
        _ => cx.theme().success,
    };
    let elapsed = entry
        .elapsed
        .map(|elapsed| format!("{} ms", elapsed.as_millis()))
        .unwrap_or_else(|| "—".into());
    let mono = cx.theme().mono_font_family.clone();
    let target = entry
        .host
        .as_deref()
        .map(|host| {
            if compact {
                quick_connect::connection_address(host, entry.port)
            } else {
                host.to_owned()
            }
        })
        .unwrap_or_else(|| "—".into());
    let destination = h_flex()
        .id(("proxy-request-host", entry.id as usize))
        .flex_1()
        .min_w(px(0.))
        .gap_1()
        .child(
            div()
                .min_w(px(0.))
                .overflow_hidden()
                .text_ellipsis()
                .child(target),
        )
        .when_some(entry.host.clone(), |label, host| {
            let hint = t!("proxy_log_copy_host", host = host.as_ref()).to_string();
            label
                .cursor_pointer()
                .hover(|label| label.text_color(cx.theme().link))
                .tooltip(move |window, cx| {
                    gpui_component::tooltip::Tooltip::new(hint.clone()).build(window, cx)
                })
                .on_click(move |_, window, cx| {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(host.to_string()));
                    Feedback::success(window, cx, t!("feedback_copied").to_string());
                })
        });
    let time = entry.time.format("%H:%M:%S").to_string();
    let row = h_flex()
        .w_full()
        .h(row_height(compact))
        .px_3()
        .gap_2()
        .text_size(px(12.))
        .line_height(px(18.))
        .border_b_1()
        .border_color(cx.theme().border.opacity(0.55))
        .hover(|row| row.bg(cx.theme().muted.opacity(0.4)));
    if compact {
        return row
            .child(
                v_flex()
                    .w(px(76.))
                    .flex_none()
                    .text_color(cx.theme().muted_foreground)
                    .child(div().font_family(mono).child(time))
                    .child(kind),
            )
            .child(destination)
            .child(
                v_flex()
                    .w(px(96.))
                    .items_end()
                    .flex_none()
                    .child(div().text_color(color).child(status))
                    .child(div().text_color(cx.theme().muted_foreground).child(elapsed)),
            )
            .into_any_element();
    }
    row.child(
        cell(76., time)
            .font_family(mono.clone())
            .text_color(cx.theme().muted_foreground),
    )
    .child(destination)
    .child(cell(54., entry.port.to_string()).font_family(mono.clone()))
    .child(cell(82., kind.into()))
    .child(cell(96., status).text_color(color))
    .child(cell(78., elapsed).font_family(mono).text_right())
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};

    fn sample() -> Vec<RequestEntry> {
        [
            ("api.example.test", 443, Outcome::Connected),
            ("static.example.test", 80, Outcome::Http(404)),
            ("2001:db8::12", 8443, Outcome::Failed),
            ("192.0.2.12", 80, Outcome::Http(200)),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, (host, port, outcome))| RequestEntry {
            id: i as u64,
            time: chrono::Local::now(),
            host: Some(host.into()),
            port,
            kind: RequestKind::Http,
            outcome,
            elapsed: Some(Duration::from_millis(20)),
        })
        .collect()
    }

    #[test]
    fn search_matches_partial_domains_ips_ports_and_status_together() {
        let ids = |query, filter| {
            filtered(sample(), query, filter)
                .into_iter()
                .map(|r| r.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(" ExAmPLE. ", Filter::All), [0, 1]);
        assert_eq!(ids("example", Filter::Failed), [1]);
        assert_eq!(ids("example", Filter::Active), [0]);
        assert_eq!(ids("example.test:443", Filter::All), [0]);
        assert_eq!(ids("80", Filter::All), [1, 3]);
        assert_eq!(ids("[2001:db8::12]:8443", Filter::Failed), [2]);
        assert_eq!(ids("192.0.2", Filter::All), [3]);
        assert!(ids("unknown", Filter::All).is_empty());
        assert_eq!(ids("", Filter::All), [0, 1, 2, 3]);
    }

    fn click(visual: &mut VisualTestContext, selector: &'static str) {
        let bounds = visual.debug_bounds(selector).unwrap();
        visual.simulate_click(bounds.center(), gpui::Modifiers::none());
        visual.run_until_parked();
    }

    #[gpui::test]
    fn typing_filtering_reset_and_clear_affect_the_live_request_table(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let size = gpui::size(px(840.), px(410.));
        let handle = cx.open_window(size, |window, cx| {
            let panel = cx.new(|cx| RequestPanel::new(window, cx));
            for item in sample() {
                panel.read(cx).log.record_fixture(
                    item.kind,
                    item.host.as_deref().unwrap(),
                    item.port,
                    item.outcome,
                );
            }
            RequestPanel::poll(&panel, cx);
            Root::new(panel, window, cx)
        });
        let root = handle.root(cx).unwrap();
        let panel = root.read_with(cx, |root, _| {
            root.view().clone().downcast::<RequestPanel>().unwrap()
        });
        let mut visual = VisualTestContext::from_window(handle.into(), cx);
        visual.draw(point(px(0.), px(0.)), size, |_, _| root.into_any_element());
        let count =
            |visual: &mut VisualTestContext| visual.update(|_, cx| panel.read(cx).rows.len());
        assert_eq!(count(&mut visual), 4);
        click(&mut visual, "proxy-log-search");
        visual.simulate_input("example");
        visual.run_until_parked();
        assert_eq!(count(&mut visual), 2);
        click(&mut visual, "proxy-log-failed");
        assert_eq!(count(&mut visual), 1);
        click(&mut visual, "proxy-log-search");
        visual.simulate_input("missing");
        visual.run_until_parked();
        assert_eq!(count(&mut visual), 0);
        click(&mut visual, "proxy-log-reset");
        assert_eq!(count(&mut visual), 4);
        click(&mut visual, "proxy-log-clear");
        assert_eq!(count(&mut visual), 0);
        assert!(visual.update(|_, cx| panel.read(cx).log.snapshot().is_empty()));
    }

    #[gpui::test]
    fn incoming_requests_preserve_the_visible_row_and_fractional_scroll(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let size = gpui::size(px(850.), px(410.));
        let handle = cx.open_window(size, |window, cx| {
            let panel = cx.new(|cx| RequestPanel::new(window, cx));
            for port in 1..=100 {
                panel.read(cx).log.record_fixture(
                    RequestKind::Http,
                    "example.test",
                    port,
                    Outcome::Http(200),
                );
            }
            RequestPanel::poll(&panel, cx);
            Root::new(panel, window, cx)
        });
        let root = handle.root(cx).unwrap();
        let panel = root.read_with(cx, |root, _| {
            root.view().clone().downcast::<RequestPanel>().unwrap()
        });
        let mut visual = VisualTestContext::from_window(handle.into(), cx);
        visual.draw(point(px(0.), px(0.)), size, |_, _| root.into_any_element());
        let scroll = visual.update(|_, cx| panel.read(cx).scroll.0.borrow().base_handle.clone());
        scroll.set_offset(point(px(0.), px(-40. * 34. - 8.)));
        let append = |visual: &mut VisualTestContext| {
            visual.update(|_, cx| {
                panel.update(cx, |panel, cx| {
                    panel.log.record_fixture(
                        RequestKind::Connect,
                        "new.test",
                        443,
                        Outcome::Completed,
                    );
                    panel.refresh(false, cx);
                })
            });
            visual.run_until_parked();
        };
        append(&mut visual);
        assert_eq!(scroll.offset().y, px(-41. * 34. - 8.));
        assert_eq!(visual.update(|_, cx| panel.read(cx).rows[41].port), 60);
        scroll.set_offset(point(px(0.), px(0.)));
        append(&mut visual);
        assert_eq!(scroll.offset().y, px(0.));
        assert_eq!(visual.update(|_, cx| panel.read(cx).rows[0].port), 443);
    }

    #[gpui::test]
    fn selecting_another_exit_discards_search_and_late_events_but_retesting_does_not(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_component::init);
        let _window = cx.open_window(gpui::size(px(780.), px(400.)), |window, cx| {
            let mut page = ProxyToolPage::initial(window, cx);
            page.select_exit("one".into(), window, cx);
            let old = page.requests.read(cx).log.clone();
            old.record_fixture(RequestKind::Http, "private.test", 80, Outcome::Http(200));
            page.requests
                .read(cx)
                .input
                .clone()
                .update(cx, |input, cx| input.set_value("private", window, cx));
            page.state = State::Stopped;
            page.select_exit("one".into(), window, cx);
            assert_eq!(page.state, State::Stopped);
            page.reset();
            assert_eq!(page.requests.read(cx).log.snapshot().len(), 1);
            page.select_exit("two".into(), window, cx);
            old.record_fixture(RequestKind::Connect, "late.test", 443, Outcome::Stopped);
            let panel = page.requests.read(cx);
            assert!(panel.log.snapshot().is_empty());
            assert!(panel.input.read(cx).value().is_empty());
            Root::new(page.requests, window, cx)
        });
    }
}
