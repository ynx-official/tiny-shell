//! Per-window metadata for the SSH proxy. Never retain a URI, request body,
//! authentication data, client address or raw transport error.
use chrono::{DateTime, Local};
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

pub(crate) const LOG_LIMIT: usize = 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RequestKind {
    Http,
    Connect,
    Socks5,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Connecting,
    Connected,
    Completed,
    Http(u16),
    Failed,
    TimedOut,
    Stopped,
}

impl Outcome {
    pub(crate) fn failed(self) -> bool {
        matches!(self, Self::Failed | Self::TimedOut | Self::Http(400..))
    }

    pub(crate) fn active(self) -> bool {
        matches!(self, Self::Connecting | Self::Connected)
    }
}

#[derive(Clone)]
pub(crate) struct RequestEntry {
    pub id: u64,
    pub time: DateTime<Local>,
    pub host: Option<Arc<str>>,
    pub port: u16,
    pub kind: RequestKind,
    pub outcome: Outcome,
    pub elapsed: Option<Duration>,
}

#[derive(Default)]
struct History {
    entries: VecDeque<RequestEntry>,
    next_id: u64,
}

#[derive(Default)]
struct Inner {
    history: Mutex<History>,
    dirty: AtomicBool,
}

#[derive(Clone, Default)]
pub(crate) struct RequestLog(Arc<Inner>);

impl RequestLog {
    #[cfg(test)]
    pub(crate) fn record_fixture(
        &self,
        kind: RequestKind,
        host: &str,
        port: u16,
        outcome: Outcome,
    ) {
        self.begin(kind, host, port).finish(outcome);
    }

    fn lock(&self) -> MutexGuard<'_, History> {
        self.0.history.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn dirty(&self) -> bool {
        self.0.dirty.load(Ordering::Acquire)
    }

    pub(crate) fn snapshot(&self) -> Vec<RequestEntry> {
        let history = self.lock();
        self.0.dirty.store(false, Ordering::Release);
        history.entries.iter().rev().cloned().collect()
    }

    pub(crate) fn clear(&self) {
        self.lock().entries.clear();
        self.0.dirty.store(true, Ordering::Release);
    }

    pub(super) fn begin(&self, kind: RequestKind, host: &str, port: u16) -> RequestSpan {
        let start = Instant::now();
        let time = Local::now();
        let host = log_host(host);
        let mut history = self.lock();
        let id = history.next_id;
        history.next_id = history.next_id.wrapping_add(1);
        if history.entries.len() == LOG_LIMIT {
            history.entries.pop_front();
        }
        history.entries.push_back(RequestEntry {
            id,
            time,
            host,
            port,
            kind,
            outcome: Outcome::Connecting,
            elapsed: None,
        });
        self.0.dirty.store(true, Ordering::Release);
        RequestSpan {
            log: self.clone(),
            id,
            start,
            finished: false,
        }
    }
}

fn log_host(host: &str) -> Option<Arc<str>> {
    // SOCKS domain fields are arbitrary bytes. Do not echo userinfo or paths
    // even if another application submitted them as part of a destination.
    if host.is_empty() || host.len() > 255 {
        return None;
    }
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return Some(ip.to_string().into());
    }
    host.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        .then(|| host.to_ascii_lowercase().into())
}

pub(super) struct RequestSpan {
    log: RequestLog,
    id: u64,
    start: Instant,
    finished: bool,
}

impl RequestSpan {
    pub(super) fn connected(&mut self) {
        self.update(Outcome::Connected);
    }

    pub(super) fn finish(mut self, outcome: Outcome) {
        self.update(outcome);
        self.finished = true;
    }

    fn update(&self, outcome: Outcome) {
        let mut history = self.log.lock();
        // Entries are contiguous. Clearing the deque deliberately doesn't reset
        // next_id, so finishing a previously cleared tunnel cannot revive it.
        let Some(first) = history.entries.front() else {
            return;
        };
        let index = self.id.wrapping_sub(first.id);
        if index < history.entries.len() as u64 {
            let entry = &mut history.entries[index as usize];
            entry.elapsed.get_or_insert_with(|| self.start.elapsed());
            entry.outcome = outcome;
            self.log.0.dirty.store(true, Ordering::Release);
        }
    }
}

impl Drop for RequestSpan {
    fn drop(&mut self) {
        if !self.finished {
            self.update(Outcome::Stopped);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stores_only_normalized_targets_and_never_opaque_socks_strings() {
        let log = RequestLog::default();
        for name in [
            "api.Example.TEST",
            "secret:token@private",
            "host/path?key=secret",
            "2001:db8::2",
        ] {
            log.begin(RequestKind::Socks5, name, 443)
                .finish(Outcome::Completed);
        }
        let rows = log.snapshot();
        assert_eq!(rows[0].host.as_deref(), Some("2001:db8::2"));
        assert_eq!(rows[1].host, None);
        assert_eq!(rows[2].host, None);
        assert_eq!(rows[3].host.as_deref(), Some("api.example.test"));
    }

    #[test]
    fn bounded_history_does_not_resurrect_evicted_or_cleared_requests() {
        let log = RequestLog::default();
        let old = log.begin(RequestKind::Connect, "old.test", 443);
        for port in 1..=LOG_LIMIT {
            log.begin(RequestKind::Http, "service.test", port as u16)
                .finish(Outcome::Http(200));
        }
        old.finish(Outcome::Failed);
        let rows = log.snapshot();
        assert_eq!(rows.len(), LOG_LIMIT);
        assert_eq!(rows.first().unwrap().port as usize, LOG_LIMIT);
        assert_eq!(rows.last().unwrap().port, 1);
        assert!(rows.iter().all(|row| !row.outcome.failed()));
        let active = log.begin(RequestKind::Connect, "cleared.test", 443);
        log.clear();
        log.begin(RequestKind::Http, "retained.test", 80)
            .finish(Outcome::Http(404));
        active.finish(Outcome::Completed);
        let visible = log.snapshot();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].outcome, Outcome::Http(404));
        assert!(visible[0].outcome.failed());
    }

    #[test]
    fn tunnel_is_visible_before_close_and_never_stays_active_on_cancellation() {
        let log = RequestLog::default();
        let mut tunnel = log.begin(RequestKind::Connect, "relay.test", 443);
        assert!(log.dirty());
        assert_eq!(log.snapshot()[0].outcome, Outcome::Connecting);
        assert!(!log.dirty());
        tunnel.connected();
        let connected = log.snapshot();
        assert!(connected[0].outcome.active());
        assert!(connected[0].elapsed.is_some());
        drop(tunnel);
        let closed = log.snapshot();
        assert_eq!(closed[0].outcome, Outcome::Stopped);
        assert_eq!(closed[0].elapsed, connected[0].elapsed);
    }
}
