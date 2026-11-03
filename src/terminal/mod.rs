pub(crate) mod command_history;
pub(crate) mod custom_blocks;
pub(crate) mod directory_report;
pub(crate) mod element;
pub(crate) mod highlight;
pub(crate) mod input;

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError},
    },
};

use alacritty_terminal::{
    event::{Event, EventListener},
    grid::{Dimensions, Scroll},
    index::{Column, Line, Point, Side},
    selection::{Selection, SelectionRange, SelectionType},
    term::{
        Config, LineDamageBounds, Term, TermDamage, TermMode, cell::Cell, point_to_viewport,
        viewport_to_point,
    },
    vte::ansi::{CursorShape, Processor},
};
use gpui::Keystroke;

use crate::backend::remote_desktop::{CertificateRequest, FrameMailbox};
use crate::session::{config::Session, highlight_rules::HighlightRule};
use crate::sftp::{
    RemoteEntry,
    text_file::{RemoteFileRevision, RemoteTextFile},
};
use crate::system::SystemSnapshot;

#[derive(Debug)]
struct HighlightCache {
    compiled: Option<Arc<highlight::CompiledRuleSet>>,
    highlights: Arc<highlight::HighlightMap>,
    pending_damage: RenderDamage,
}

impl Default for HighlightCache {
    fn default() -> Self {
        Self {
            compiled: None,
            highlights: Arc::new(HashMap::new()),
            pending_damage: RenderDamage::Full,
        }
    }
}

impl HighlightCache {
    fn note_render_damage(&mut self, damage: &RenderDamage) {
        self.pending_damage.merge_render(damage);
    }

    fn resolve(
        &mut self,
        cells: &[RenderCell],
        rows: usize,
        fingerprint: u64,
        rules: &[HighlightRule],
    ) -> Arc<highlight::HighlightMap> {
        let rules_changed = self
            .compiled
            .as_ref()
            .is_none_or(|compiled| compiled.fingerprint() != fingerprint);
        if rules_changed {
            self.compiled = Some(Arc::new(highlight::CompiledRuleSet::compile(
                fingerprint,
                rules,
            )));
            self.pending_damage = RenderDamage::Full;
        }

        let Some(compiled) = self.compiled.as_ref() else {
            return Arc::new(HashMap::new());
        };
        let damage = std::mem::take(&mut self.pending_damage);
        let computed = match damage {
            RenderDamage::Full => highlight::highlight_cells(cells, rows, compiled),
            RenderDamage::Partial(lines) if lines.is_empty() => return self.highlights.clone(),
            RenderDamage::Partial(lines) => {
                let damaged_rows = lines.into_iter().map(|line| line.line).collect::<Vec<_>>();
                highlight::update_highlights_for_rows(
                    cells,
                    rows,
                    compiled,
                    self.highlights.as_ref(),
                    &damaged_rows,
                )
            }
        };
        self.highlights = Arc::new(computed);
        self.highlights.clone()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TabKind {
    Local,
    Ssh,
    Rdp,
}

#[derive(Debug)]
pub(crate) enum BackendCommand {
    Input(Vec<u8>),
    Resize {
        cols: u16,
        rows: u16,
    },
    #[cfg_attr(not(tiny_shell_freerdp_backend), allow(dead_code))]
    RemoteDesktopResize {
        width: u32,
        height: u32,
    },
    #[cfg_attr(not(tiny_shell_freerdp_backend), allow(dead_code))]
    RemoteDesktopInput(RemoteDesktopInput),
    #[cfg_attr(not(tiny_shell_freerdp_backend), allow(dead_code))]
    RemoteDesktopClipboard(String),
    #[cfg_attr(not(tiny_shell_freerdp_backend), allow(dead_code))]
    RemoteDesktopClipboardFiles(Vec<std::path::PathBuf>),
    SampleMetrics,
    Docker(crate::docker::DockerRequest),
    Close,
}

impl BackendCommand {
    fn kind(&self) -> &'static str {
        match self {
            Self::Input(_) => "input",
            Self::Resize { .. } => "resize",
            Self::RemoteDesktopResize { .. } => "remote-desktop-resize",
            Self::RemoteDesktopInput(_) => "remote-desktop-input",
            Self::RemoteDesktopClipboard(_) => "remote-desktop-clipboard",
            Self::RemoteDesktopClipboardFiles(_) => "remote-desktop-clipboard-files",
            Self::SampleMetrics => "sample-metrics",
            Self::Docker(_) => "docker",
            Self::Close => "close",
        }
    }
}

#[derive(Debug, Clone, Copy)]
#[cfg_attr(not(tiny_shell_freerdp_backend), allow(dead_code))]
pub(crate) enum RemoteDesktopInput {
    Key {
        scancode: u32,
        down: bool,
        extended: bool,
    },
    MouseMove {
        x: u16,
        y: u16,
    },
    MouseButton {
        flags: u16,
        x: u16,
        y: u16,
    },
    MouseWheel {
        flags: u16,
        x: u16,
        y: u16,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct BackendEventEnvelope {
    pub(crate) event: BackendEvent,
    pub(crate) generation: u64,
    pub(crate) sequence: u64,
}

#[derive(Debug, Clone)]
pub(crate) enum BackendEvent {
    Output {
        tab_id: String,
        bytes: Vec<u8>,
    },
    #[cfg_attr(not(tiny_shell_freerdp_backend), allow(dead_code))]
    RemoteDesktopFrameReady {
        tab_id: String,
        sequence: u64,
    },
    Status {
        tab_id: String,
        text: String,
    },
    #[cfg_attr(not(tiny_shell_freerdp_backend), allow(dead_code))]
    RemoteDesktopCertificateRequest(Box<CertificateRequest>),
    #[cfg_attr(not(tiny_shell_freerdp_backend), allow(dead_code))]
    RemoteDesktopClipboard {
        tab_id: String,
        text: String,
    },
    #[cfg_attr(not(tiny_shell_freerdp_backend), allow(dead_code))]
    RemoteDesktopClosed {
        tab_id: String,
        reason: String,
        retryable: bool,
    },
    Connected {
        tab_id: String,
    },
    SftpEntries {
        tab_id: String,
        path: String,
        entries: Vec<RemoteEntry>,
    },
    SftpDirectoryEntries {
        tab_id: String,
        path: String,
        entries: Vec<RemoteEntry>,
    },
    SftpStatus {
        tab_id: String,
        text: String,
    },
    /// Final outcome of an explicit file operation; progress remains in SftpStatus.
    SftpOperationFinished {
        tab_id: String,
        result: Result<String, String>,
    },
    SftpLatency {
        tab_id: String,
        latency_ms: Option<u64>,
    },
    SftpTimeZone {
        tab_id: String,
        connection_id: uuid::Uuid,
        timezone: crate::sftp::timezone::SftpTimeZone,
    },
    /// 文件内容与远程版本信息已下载，供内置编辑器使用。
    SftpFileContent {
        tab_id: String,
        remote_path: String,
        file: Box<RemoteTextFile>,
    },
    /// 文件已通过版本校验并原子替换完成。
    SftpContentUploaded {
        tab_id: String,
        remote_path: String,
        revision: RemoteFileRevision,
    },
    /// 保存前检测到远程内容已发生变化。
    SftpContentConflict {
        tab_id: String,
        remote_path: String,
        remote_file: Box<RemoteTextFile>,
    },
    /// 内存中的文件内容上传失败。
    SftpContentUploadFailed {
        tab_id: String,
        remote_path: String,
        error: String,
    },
    RemoteSystem {
        tab_id: String,
        snapshot: Box<SystemSnapshot>,
    },
    RemoteSystemUnavailable {
        tab_id: String,
        reason: String,
    },
    DockerResult {
        tab_id: String,
        response: crate::docker::DockerResponse,
    },
    SftpHome {
        tab_id: String,
        connection_id: uuid::Uuid,
        home: String,
        home_confirmed: bool,
    },
    TransferProgress {
        tab_id: String,
        id: String,
        transferred: u64,
        total: Option<u64>,
        state: TransferState,
    },
    TransferStarted {
        tab_id: String,
        info: Box<TransferInfo>,
    },
    Closed {
        tab_id: String,
        reason: String,
    },
    TerminalTitleChanged {
        tab_id: String,
        title: String,
    },
    SyncFinished {
        result: Box<crate::sync::SyncResult>,
        task_id: u64,
    },
}

impl BackendEvent {
    pub(crate) fn tab_id(&self) -> Option<&str> {
        match self {
            Self::Output { tab_id, .. }
            | Self::RemoteDesktopFrameReady { tab_id, .. }
            | Self::Status { tab_id, .. } => Some(tab_id),
            Self::RemoteDesktopCertificateRequest(request) => Some(&request.tab_id),
            Self::RemoteDesktopClipboard { tab_id, .. }
            | Self::RemoteDesktopClosed { tab_id, .. } => Some(tab_id),
            Self::Connected { tab_id }
            | Self::SftpEntries { tab_id, .. }
            | Self::SftpDirectoryEntries { tab_id, .. }
            | Self::SftpStatus { tab_id, .. }
            | Self::SftpOperationFinished { tab_id, .. }
            | Self::SftpLatency { tab_id, .. }
            | Self::SftpTimeZone { tab_id, .. }
            | Self::SftpFileContent { tab_id, .. }
            | Self::SftpContentUploaded { tab_id, .. }
            | Self::SftpContentConflict { tab_id, .. }
            | Self::SftpContentUploadFailed { tab_id, .. }
            | Self::RemoteSystem { tab_id, .. }
            | Self::RemoteSystemUnavailable { tab_id, .. }
            | Self::DockerResult { tab_id, .. }
            | Self::SftpHome { tab_id, .. }
            | Self::TransferProgress { tab_id, .. }
            | Self::TransferStarted { tab_id, .. }
            | Self::Closed { tab_id, .. }
            | Self::TerminalTitleChanged { tab_id, .. } => Some(tab_id),
            Self::SyncFinished { .. } => None,
        }
    }

    pub(crate) fn is_reliable_lifecycle(&self) -> bool {
        // Frame-ready is a coalesced mailbox wake-up, not a frame payload. At
        // most one is outstanding per RDP tab, and the downstream router must
        // preserve it when evicting ordinary events from a full owner queue.
        matches!(
            self,
            Self::Connected { .. }
                | Self::RemoteDesktopFrameReady { .. }
                | Self::RemoteDesktopCertificateRequest(_)
                | Self::RemoteDesktopClipboard { .. }
                | Self::RemoteDesktopClosed { .. }
                | Self::Closed { .. }
                | Self::SftpFileContent { .. }
                | Self::SftpContentUploaded { .. }
                | Self::SftpContentConflict { .. }
                | Self::SftpContentUploadFailed { .. }
                | Self::SftpOperationFinished { .. }
                | Self::SftpHome { .. }
                | Self::SftpTimeZone { .. }
                | Self::RemoteSystem { .. }
                | Self::RemoteSystemUnavailable { .. }
                | Self::DockerResult { .. }
                | Self::TransferStarted { .. }
                | Self::SyncFinished { .. }
                | Self::TransferProgress {
                    state: TransferState::Paused
                        | TransferState::Completed
                        | TransferState::Failed(_)
                        | TransferState::Interrupted(_)
                        | TransferState::Recoverable(_)
                        | TransferState::Zombie(_),
                    ..
                }
        )
    }
}

const OUTPUT_QUEUE_BYTE_CAPACITY: usize = 8 * 1024 * 1024;
const OUTPUT_QUEUE_EVENT_CAPACITY: usize = 1_024;
const MAX_COALESCED_OUTPUT_BYTES: usize = 64 * 1024;
const LIFECYCLE_QUEUE_CAPACITY: usize = 4_096;
const CONTROL_QUEUE_CAPACITY: usize = 4_096;

#[derive(Default)]
struct OutputEventQueue {
    events: VecDeque<BackendEventEnvelope>,
    queued_bytes: usize,
}

impl OutputEventQueue {
    fn push(&mut self, envelope: BackendEventEnvelope) -> Result<(), BackendEventEnvelope> {
        let BackendEvent::Output {
            tab_id: incoming_tab,
            bytes: incoming_bytes,
        } = &envelope.event
        else {
            return Err(envelope);
        };
        let incoming_len = incoming_bytes.len();
        if incoming_len > OUTPUT_QUEUE_BYTE_CAPACITY
            || self.queued_bytes.saturating_add(incoming_len) > OUTPUT_QUEUE_BYTE_CAPACITY
        {
            return Err(envelope);
        }

        if let Some(previous) = self.events.back_mut()
            && previous.generation == envelope.generation
            && previous.sequence.checked_add(1) == Some(envelope.sequence)
            && let BackendEvent::Output {
                tab_id,
                bytes: previous_bytes,
            } = &mut previous.event
            && tab_id == incoming_tab
            && previous_bytes.len().saturating_add(incoming_len) <= MAX_COALESCED_OUTPUT_BYTES
        {
            previous_bytes.extend_from_slice(incoming_bytes);
            previous.sequence = envelope.sequence;
            self.queued_bytes += incoming_len;
            return Ok(());
        }

        if self.events.len() >= OUTPUT_QUEUE_EVENT_CAPACITY {
            return Err(envelope);
        }
        self.queued_bytes += incoming_len;
        self.events.push_back(envelope);
        Ok(())
    }

    fn pop_front(&mut self) -> Option<BackendEventEnvelope> {
        let event = self.events.pop_front()?;
        self.queued_bytes = self.queued_bytes.saturating_sub(output_event_bytes(&event));
        Some(event)
    }

    fn coalesce_earlier_for(
        &mut self,
        tab_id: &str,
        generation: u64,
        sequence: u64,
    ) -> Option<BackendEventEnvelope> {
        let mut retained = VecDeque::with_capacity(self.events.len());
        let mut merged: Option<BackendEventEnvelope> = None;
        while let Some(event) = self.events.pop_front() {
            let should_merge = event.generation == generation
                && event.sequence < sequence
                && matches!(
                    &event.event,
                    BackendEvent::Output {
                        tab_id: output_tab,
                        ..
                    } if output_tab == tab_id
                );
            if !should_merge {
                retained.push_back(event);
                continue;
            }

            self.queued_bytes = self.queued_bytes.saturating_sub(output_event_bytes(&event));
            if let Some(current) = merged.as_mut() {
                if let (
                    BackendEvent::Output { bytes, .. },
                    BackendEvent::Output {
                        bytes: incoming, ..
                    },
                ) = (&mut current.event, &event.event)
                {
                    bytes.extend_from_slice(incoming);
                    current.sequence = event.sequence;
                } else {
                    retained.push_back(event);
                }
            } else {
                merged = Some(event);
            }
        }
        self.events = retained;
        merged
    }
}

fn output_event_bytes(event: &BackendEventEnvelope) -> usize {
    match &event.event {
        BackendEvent::Output { bytes, .. } => bytes.len(),
        _ => 0,
    }
}

pub(crate) struct BackendEventReceiver {
    lifecycle: Receiver<BackendEventEnvelope>,
    control: Receiver<BackendEventEnvelope>,
    output: Arc<Mutex<OutputEventQueue>>,
    control_streak: usize,
    pending_lifecycle: Option<BackendEventEnvelope>,
    pending_control: Option<BackendEventEnvelope>,
}

impl BackendEventReceiver {
    pub(crate) fn try_recv(&mut self) -> Result<BackendEventEnvelope, TryRecvError> {
        const CONTROL_BURST: usize = 32;

        if self.pending_lifecycle.is_none() {
            self.pending_lifecycle = self.lifecycle.try_recv().ok();
        }
        if let Some(lifecycle) = self.pending_lifecycle.take() {
            let lifecycle_generation = lifecycle.generation;
            let lifecycle_sequence = lifecycle.sequence;
            if self.pending_control.is_none() {
                self.pending_control = self.control.try_recv().ok();
            }
            if self
                .pending_control
                .as_ref()
                .is_some_and(|control| control.sequence < lifecycle.sequence)
            {
                self.pending_lifecycle = Some(lifecycle.clone());
                self.control_streak = self.control_streak.saturating_add(1);
                if let Some(control) = self.pending_control.take() {
                    return Ok(control);
                }
            }
            if let BackendEvent::Closed { tab_id, .. } = &lifecycle.event {
                let earlier_output = self
                    .output
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .coalesce_earlier_for(tab_id, lifecycle_generation, lifecycle_sequence);
                if let Some(output) = earlier_output {
                    self.pending_lifecycle = Some(lifecycle);
                    self.control_streak = 0;
                    return Ok(output);
                }
            }
            self.control_streak = self.control_streak.saturating_add(1);
            return Ok(lifecycle);
        }

        if self.control_streak >= CONTROL_BURST
            && let Some(output) = self
                .output
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .pop_front()
        {
            self.control_streak = 0;
            return Ok(output);
        }
        let control = self
            .pending_control
            .take()
            .or_else(|| self.control.try_recv().ok());
        if let Some(control) = control {
            self.control_streak = self.control_streak.saturating_add(1);
            return Ok(control);
        }
        if let Some(output) = self
            .output
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop_front()
        {
            self.control_streak = 0;
            return Ok(output);
        }
        Err(TryRecvError::Empty)
    }
}
#[derive(Clone)]
pub(crate) struct BackendEventSender {
    lifecycle_events: SyncSender<BackendEventEnvelope>,
    control_events: SyncSender<BackendEventEnvelope>,
    output_events: Arc<Mutex<OutputEventQueue>>,
    send_order: Arc<Mutex<()>>,
    wake_generation: Arc<AtomicU64>,
    sequence: Arc<AtomicU64>,
    sent_events: Arc<AtomicU64>,
    rejected_events: Arc<AtomicU64>,
    wake: tokio::sync::watch::Sender<u64>,
    default_generation: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct BackendEventSendStats {
    pub(crate) sent: u64,
    pub(crate) rejected: u64,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct BackendEventSendError;

impl BackendEventSender {
    pub fn send(&self, event: BackendEvent) -> Result<(), BackendEventSendError> {
        self.send_with_generation(event, self.default_generation)
    }

    pub(crate) fn with_generation(&self, generation: u64) -> Self {
        let mut sender = self.clone();
        sender.default_generation = generation;
        sender
    }

    pub(crate) fn send_with_generation(
        &self,
        event: BackendEvent,
        generation: u64,
    ) -> Result<(), BackendEventSendError> {
        if matches!(&event, BackendEvent::RemoteDesktopFrameReady { .. }) {
            // EndPaint runs on FreeRDP's event thread. Bypass send_order
            // because another reliable event may hold that lock while waiting
            // for lifecycle capacity. A failed try_send re-arms the mailbox.
            let envelope = BackendEventEnvelope {
                event,
                generation,
                sequence: self.sequence.fetch_add(1, Ordering::Relaxed),
            };
            let result = self
                .lifecycle_events
                .try_send(envelope)
                .map_err(|_| BackendEventSendError);
            return self.record_send_result(result);
        }

        let _send_guard = self
            .send_order
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let envelope = BackendEventEnvelope {
            event,
            generation,
            sequence: self.sequence.fetch_add(1, Ordering::Relaxed),
        };
        let result = if matches!(&envelope.event, BackendEvent::Output { .. }) {
            self.output_events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(envelope)
                .map_err(|_| BackendEventSendError)
        } else if envelope.event.is_reliable_lifecycle() {
            self.lifecycle_events
                .send(envelope)
                .map_err(|_| BackendEventSendError)
        } else {
            self.control_events
                .try_send(envelope)
                .map_err(|_| BackendEventSendError)
        };
        self.record_send_result(result)
    }

    fn record_send_result(
        &self,
        result: Result<(), BackendEventSendError>,
    ) -> Result<(), BackendEventSendError> {
        match result {
            Ok(()) => {
                self.sent_events.fetch_add(1, Ordering::Relaxed);
                let generation = self.wake_generation.fetch_add(1, Ordering::AcqRel) + 1;
                self.wake.send_replace(generation);
                Ok(())
            }
            Err(error) => {
                self.rejected_events.fetch_add(1, Ordering::Relaxed);
                Err(error)
            }
        }
    }

    pub(crate) fn stats(&self) -> BackendEventSendStats {
        BackendEventSendStats {
            sent: self.sent_events.load(Ordering::Relaxed),
            rejected: self.rejected_events.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        self.wake.subscribe()
    }
}

pub(crate) fn backend_event_channel() -> (BackendEventSender, BackendEventReceiver) {
    // Lifecycle events are bounded separately from ordinary controls. Sending
    // them may briefly apply backpressure, but it cannot grow memory without
    // limit while the UI is stalled.
    let (lifecycle_events, lifecycle) = mpsc::sync_channel(LIFECYCLE_QUEUE_CAPACITY);
    let (control_events, control) = mpsc::sync_channel(CONTROL_QUEUE_CAPACITY);
    let output = Arc::new(Mutex::new(OutputEventQueue::default()));
    let (wake, _) = tokio::sync::watch::channel(0);
    (
        BackendEventSender {
            lifecycle_events,
            control_events,
            output_events: output.clone(),
            send_order: Arc::new(Mutex::new(())),
            wake_generation: Arc::new(AtomicU64::new(0)),
            sequence: Arc::new(AtomicU64::new(0)),
            sent_events: Arc::new(AtomicU64::new(0)),
            rejected_events: Arc::new(AtomicU64::new(0)),
            wake,
            default_generation: 0,
        },
        BackendEventReceiver {
            lifecycle,
            control,
            output,
            control_streak: 0,
            pending_lifecycle: None,
            pending_control: None,
        },
    )
}

#[cfg(test)]
mod backend_event_tests {
    use super::{BackendEvent, LIFECYCLE_QUEUE_CAPACITY, backend_event_channel};

    #[test]
    fn control_event_is_received_before_queued_output() {
        let (sender, mut receiver) = backend_event_channel();
        sender
            .send(BackendEvent::Output {
                tab_id: "session-a".to_string(),
                bytes: b"output".to_vec(),
            })
            .unwrap();
        sender
            .send(BackendEvent::Closed {
                tab_id: "session-a".to_string(),
                reason: "closed".to_string(),
            })
            .unwrap();

        assert!(matches!(
            receiver.try_recv().unwrap().event,
            BackendEvent::Output { .. }
        ));
        assert!(matches!(
            receiver.try_recv().unwrap().event,
            BackendEvent::Closed { .. }
        ));
    }

    #[test]
    fn remote_desktop_frame_wakeup_is_reliable() {
        assert!(
            BackendEvent::RemoteDesktopFrameReady {
                tab_id: "rdp-a".to_string(),
                sequence: 1,
            }
            .is_reliable_lifecycle()
        );
    }

    #[test]
    fn remote_desktop_frame_wakeup_does_not_block_when_lifecycle_queue_is_full() {
        let (sender, receiver) = backend_event_channel();
        for sequence in 0..LIFECYCLE_QUEUE_CAPACITY {
            sender
                .send(BackendEvent::RemoteDesktopFrameReady {
                    tab_id: format!("rdp-{sequence}"),
                    sequence: sequence as u64,
                })
                .unwrap();
        }

        let (result_tx, result_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = sender.send(BackendEvent::RemoteDesktopFrameReady {
                tab_id: "rdp-overflow".to_string(),
                sequence: LIFECYCLE_QUEUE_CAPACITY as u64,
            });
            let _ = result_tx.send(result);
        });

        let result = result_rx
            .recv_timeout(std::time::Duration::from_secs(1))
            .expect("frame wake-up send must not block on a full lifecycle queue");
        assert!(result.is_err());
        drop(receiver);
    }

    #[test]
    fn remote_desktop_frame_wakeup_bypasses_blocked_reliable_sender() {
        let (sender, receiver) = backend_event_channel();
        for sequence in 0..LIFECYCLE_QUEUE_CAPACITY {
            sender
                .send(BackendEvent::RemoteDesktopFrameReady {
                    tab_id: format!("rdp-{sequence}"),
                    sequence: sequence as u64,
                })
                .unwrap();
        }

        let blocking_sender = sender.clone();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let blocked = std::thread::spawn(move || {
            let _ = started_tx.send(());
            blocking_sender.send(BackendEvent::Connected {
                tab_id: "ssh-blocked".to_string(),
            })
        });
        started_rx.recv().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(25));
        assert!(!blocked.is_finished());

        let (result_tx, result_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = sender.send(BackendEvent::RemoteDesktopFrameReady {
                tab_id: "rdp-overflow".to_string(),
                sequence: LIFECYCLE_QUEUE_CAPACITY as u64,
            });
            let _ = result_tx.send(result);
        });

        let result = result_rx
            .recv_timeout(std::time::Duration::from_secs(1))
            .expect("frame wake-up must bypass a blocked reliable sender");
        assert!(result.is_err());

        drop(receiver);
        assert!(blocked.join().unwrap().is_err());
    }

    #[test]
    fn output_is_not_starved_by_control_flood() {
        let (sender, mut receiver) = backend_event_channel();
        sender
            .send(BackendEvent::Output {
                tab_id: "a".into(),
                bytes: vec![1],
            })
            .unwrap();
        for _ in 0..40 {
            sender
                .send(BackendEvent::Status {
                    tab_id: "a".into(),
                    text: "status".into(),
                })
                .unwrap();
        }
        let mut saw_output = false;
        for _ in 0..40 {
            if matches!(
                receiver.try_recv().unwrap().event,
                BackendEvent::Output { .. }
            ) {
                saw_output = true;
                break;
            }
        }
        assert!(saw_output);
    }
    #[test]
    fn control_event_remains_sendable_when_output_queue_is_full() {
        let (sender, mut receiver) = backend_event_channel();
        for _ in 0..16_384 {
            sender
                .send(BackendEvent::Output {
                    tab_id: "session-a".to_string(),
                    bytes: vec![b'x'],
                })
                .unwrap();
        }

        sender
            .send(BackendEvent::Closed {
                tab_id: "session-a".to_string(),
                reason: "closed".to_string(),
            })
            .unwrap();
        assert!(matches!(
            receiver.try_recv().unwrap().event,
            BackendEvent::Output { .. }
        ));
        assert_eq!(sender.stats().rejected, 0);
    }
}

#[derive(Clone)]
pub(crate) enum BackendTx {
    Local {
        commands: SyncSender<BackendCommand>,
        close: Arc<AtomicBool>,
        resize: Arc<Mutex<Option<(u16, u16)>>>,
    },
    Ssh {
        commands: tokio::sync::mpsc::Sender<BackendCommand>,
        close: tokio::sync::watch::Sender<bool>,
        resize: tokio::sync::watch::Sender<Option<(u16, u16)>>,
    },
    Rdp {
        commands: tokio::sync::mpsc::Sender<BackendCommand>,
        close: tokio::sync::watch::Sender<bool>,
        resize: tokio::sync::watch::Sender<Option<(u16, u16)>>,
        mouse_move: Arc<Mutex<Option<(u16, u16)>>>,
        stop_requested: Arc<AtomicBool>,
    },
}

pub(crate) const BACKEND_COMMAND_QUEUE_CAPACITY: usize = 1_024;
static REJECTED_BACKEND_COMMANDS: AtomicU64 = AtomicU64::new(0);

impl BackendTx {
    pub fn send(&self, command: BackendCommand) -> bool {
        let command_kind = command.kind();
        let sent = match (self, command) {
            (Self::Local { close, .. }, BackendCommand::Close) => {
                close.store(true, Ordering::Release);
                true
            }
            (Self::Local { resize, .. }, BackendCommand::Resize { cols, rows }) => {
                *resize
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((cols, rows));
                true
            }
            (Self::Local { commands, .. }, command) => commands.try_send(command).is_ok(),
            (Self::Ssh { close, .. }, BackendCommand::Close) => close.send(true).is_ok(),
            (Self::Ssh { resize, .. }, BackendCommand::Resize { cols, rows }) => {
                resize.send(Some((cols, rows))).is_ok()
            }
            (Self::Ssh { commands, .. }, command) => commands.try_send(command).is_ok(),
            (
                Self::Rdp {
                    close,
                    stop_requested,
                    ..
                },
                BackendCommand::Close,
            ) => {
                stop_requested.store(true, Ordering::Release);
                let _ = close.send(true);
                true
            }
            (Self::Rdp { resize, .. }, BackendCommand::Resize { cols, rows }) => {
                resize.send(Some((cols, rows))).is_ok()
            }
            (
                Self::Rdp { mouse_move, .. },
                BackendCommand::RemoteDesktopInput(RemoteDesktopInput::MouseMove { x, y }),
            ) => {
                *mouse_move
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((x, y));
                true
            }
            (Self::Rdp { commands, .. }, command) => commands.try_send(command).is_ok(),
        };
        if !sent {
            let rejected = REJECTED_BACKEND_COMMANDS.fetch_add(1, Ordering::Relaxed) + 1;
            if rejected.is_power_of_two() {
                tracing::warn!(
                    command = command_kind,
                    rejected,
                    "backend command queue is full or closed"
                );
            }
        }
        sent
    }
}

pub(crate) struct TerminalTab {
    pub id: String,
    pub title: String,
    pub dynamic_title: String,
    pub kind: TabKind,
    pub status: String,
    pub connected: bool,
    pub disconnected_reason: Option<String>,
    /// Incremented each time the tab is reconnected. Used to ignore stale
    /// `BackendEvent::Closed` from the previous backend after a retry.
    pub backend_generation: u64,
    pub session: Option<Session>,
    pub(crate) directory_report: Option<Box<directory_report::DirectoryReport>>,
    processor: Processor,
    term: Term<TerminalListener>,
    pending_title: Arc<Mutex<Option<String>>>,
    pub cols: u16,
    pub rows: u16,
    pub backend: std::sync::Arc<std::sync::Mutex<BackendTx>>,
    /// Latest decoded RDP frame. The renderer consumes this mailbox without
    /// placing frame-sized buffers on the generic backend event queue.
    pub(crate) remote_desktop_mailbox: Option<Arc<FrameMailbox>>,
    remote_desktop_size: Option<(u32, u32)>,
    pub scroll_pixel_y: f32,
    highlight_cache: std::cell::RefCell<HighlightCache>,
    render_revision: u64,
    render_cache: std::cell::RefCell<Option<(u64, bool, u64, RenderSnapshot)>>,
    pending_render_damage: std::cell::RefCell<RenderDamage>,
}

#[derive(Debug, Clone)]
enum RenderDamage {
    Full,
    Partial(Vec<LineDamageBounds>),
}

impl Default for RenderDamage {
    fn default() -> Self {
        Self::Partial(Vec::new())
    }
}

impl RenderDamage {
    fn merge(&mut self, damage: TermDamage<'_>) {
        match damage {
            TermDamage::Full => *self = Self::Full,
            TermDamage::Partial(lines) => {
                let Self::Partial(pending) = self else {
                    return;
                };
                for line in lines {
                    if let Some(existing) = pending.iter_mut().find(|item| item.line == line.line) {
                        existing.left = existing.left.min(line.left);
                        existing.right = existing.right.max(line.right);
                    } else {
                        pending.push(line);
                    }
                }
            }
        }
    }

    fn merge_render(&mut self, damage: &Self) {
        match damage {
            Self::Full => *self = Self::Full,
            Self::Partial(lines) => {
                let Self::Partial(pending) = self else {
                    return;
                };
                for line in lines {
                    if let Some(existing) = pending.iter_mut().find(|item| item.line == line.line) {
                        existing.left = existing.left.min(line.left);
                        existing.right = existing.right.max(line.right);
                    } else {
                        pending.push(*line);
                    }
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct CursorState {
    pub row: usize,
    pub col: usize,
    pub shape: CursorShape,
}

#[derive(Clone, PartialEq)]
pub(crate) struct RenderCell {
    pub row: i32,
    pub col: i32,
    pub cell: Cell,
}

#[derive(Clone)]
pub(crate) struct RenderSnapshot {
    /// Shared between frames so an idle terminal does not clone its viewport
    /// on every GPUI prepaint pass.
    pub cells: Arc<Vec<RenderCell>>,
    pub cursor: Option<CursorState>,
    pub selection: Option<ViewportSelection>,
    pub display_offset: usize,
    pub history_size: usize,
    pub rows: usize,
    pub cols: usize,
    pub highlights: Arc<highlight::HighlightMap>,
}

#[derive(Clone, Copy)]
pub(crate) struct ViewportSelection {
    pub start_row: usize,
    pub start_col: usize,
    pub end_row: usize,
    pub end_col: usize,
    pub is_block: bool,
}

#[derive(Clone, Default)]
pub(crate) struct SftpUiState {
    pub current_path: String,
    pub status: String,
    pub entries: Vec<RemoteEntry>,
    pub directory_entries: std::collections::HashMap<String, Vec<RemoteEntry>>,
    pub expanded_directories: std::collections::HashSet<String>,
    pub selected_path: Option<String>,
    pub selected_entries: std::collections::HashSet<String>,
    pub home_dir: String,
    pub home_confirmed: bool,
    pub follow_terminal_cwd: bool,
    pub initial_terminal_cwd_synced: bool,
    pub latency_ms: Option<u64>,
    pub timezone: crate::sftp::timezone::SftpTimeZone,
}

impl TerminalTab {
    pub fn new_local(
        id: String,
        title: String,
        backend: BackendTx,
        events: BackendEventSender,
    ) -> Self {
        Self::new(
            id,
            title,
            TabKind::Local,
            "local shell".into(),
            backend,
            events,
        )
    }

    pub fn new_ssh(
        id: String,
        session: &Session,
        backend: BackendTx,
        events: BackendEventSender,
    ) -> Self {
        let mut tab = Self::new(
            id,
            session.name.clone(),
            TabKind::Ssh,
            format!(
                "connecting {}@{}:{}",
                session.user, session.host, session.port
            ),
            backend,
            events,
        );
        tab.session = Some(session.clone());
        tab.connected = false;
        tab
    }

    #[cfg(not(target_os = "windows"))]
    pub fn new_rdp(
        id: String,
        session: &Session,
        backend: BackendTx,
        events: BackendEventSender,
        mailbox: Arc<FrameMailbox>,
    ) -> Self {
        let mut tab = Self::new(
            id,
            session.name.clone(),
            TabKind::Rdp,
            format!(
                "connecting RDP {}@{}:{}",
                session.user, session.host, session.port
            ),
            backend,
            events,
        );
        tab.session = Some(session.clone());
        tab.connected = false;
        tab.remote_desktop_mailbox = Some(mailbox);
        tab
    }

    fn new(
        id: String,
        title: String,
        kind: TabKind,
        status: String,
        backend: BackendTx,
        events: BackendEventSender,
    ) -> Self {
        let shared_backend = std::sync::Arc::new(std::sync::Mutex::new(backend));
        let pending_title = Arc::new(Mutex::new(None));
        let mut term = new_term(
            100,
            30,
            shared_backend.clone(),
            id.clone(),
            events.clone(),
            pending_title.clone(),
        );
        term.reset_damage();
        Self {
            id: id.clone(),
            title: title.clone(),
            dynamic_title: title,
            kind,
            status,
            connected: matches!(kind, TabKind::Local),
            disconnected_reason: None,
            backend_generation: 1,
            session: None,
            directory_report: (kind == TabKind::Ssh).then(Box::default),
            processor: Processor::new(),
            term,
            pending_title,
            cols: 100,
            rows: 30,
            backend: shared_backend,
            remote_desktop_mailbox: None,
            remote_desktop_size: None,
            scroll_pixel_y: 0.0,
            highlight_cache: std::cell::RefCell::new(HighlightCache::default()),
            render_revision: 0,
            render_cache: std::cell::RefCell::new(None),
            pending_render_damage: std::cell::RefCell::new(RenderDamage::Full),
        }
    }

    fn invalidate_render_cache(&mut self) {
        self.render_revision = self.render_revision.wrapping_add(1);
    }

    fn mark_full_render_damage(&mut self) {
        *self.pending_render_damage.get_mut() = RenderDamage::Full;
        self.invalidate_render_cache();
    }

    pub fn feed(&mut self, bytes: &[u8]) -> bool {
        self.invalidate_render_cache();
        self.processor.advance(&mut self.term, bytes);
        {
            let damage = self.term.damage();
            self.pending_render_damage.get_mut().merge(damage);
        }
        self.term.reset_damage();

        let title = self
            .pending_title
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        let Some(title) = title else {
            return false;
        };
        if self.dynamic_title == title {
            return false;
        }
        self.dynamic_title = title;
        true
    }

    pub fn feed_status_line(&mut self, text: &str) {
        let mut line = String::with_capacity(text.len() + 2);
        for character in text.chars() {
            if character == '\t' || !character.is_control() {
                line.push(character);
            } else if matches!(character, '\r' | '\n') && !line.ends_with(' ') {
                line.push(' ');
            }
        }
        line.push_str("\r\n");
        self.feed(line.as_bytes());
    }

    /// Send a command to the backend. Thread-safe via the shared Arc<Mutex>.
    pub fn send_backend(&self, command: BackendCommand) -> bool {
        match self.backend.lock() {
            Ok(backend) => backend.send(command),
            Err(poisoned) => {
                tracing::warn!("terminal backend command lock was poisoned; recovering");
                poisoned.into_inner().send(command)
            }
        }
    }

    /// Replace the backend with a new one. The `Term`'s internal listener
    /// shares the same `Arc`, so user input is automatically routed to the
    /// new backend. The old backend must be closed by the caller.
    pub fn set_backend(&self, new_backend: BackendTx) {
        if let Ok(mut backend) = self.backend.lock() {
            *backend = new_backend;
        }
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        let new_cols = cols.max(1);
        let new_rows = rows.max(1);
        if self.cols != new_cols || self.rows != new_rows {
            self.cols = new_cols;
            self.rows = new_rows;
            self.mark_full_render_damage();
            tracing::info!(
                "[ui] terminal resized to {}x{} (cols x rows)",
                self.cols,
                self.rows
            );
            self.term.resize(TerminalSize::new(self.cols, self.rows));
            self.term.reset_damage();
            self.send_backend(BackendCommand::Resize { cols, rows });
        }
    }

    pub(crate) fn resize_remote_desktop(&mut self, width: u32, height: u32) {
        let width = width.max(1);
        let height = height.max(1);
        if self.remote_desktop_size == Some((width, height)) {
            return;
        }
        self.remote_desktop_size = Some((width, height));
        self.send_backend(BackendCommand::RemoteDesktopResize { width, height });
    }

    pub fn cursor_state(&self) -> Option<CursorState> {
        let content = self.term.renderable_content();
        if matches!(content.cursor.shape, CursorShape::Hidden) || content.display_offset > 0 {
            return None;
        }
        let row = content.cursor.point.line.0;
        if row < 0 {
            return None;
        }
        let row = row as usize;
        if row >= self.rows as usize {
            return None;
        }

        Some(CursorState {
            row,
            col: content.cursor.point.column.0,
            shape: content.cursor.shape,
        })
    }

    pub fn app_cursor_mode(&self) -> bool {
        self.term.mode().contains(TermMode::APP_CURSOR)
    }

    pub fn mode(&self) -> TermMode {
        *self.term.mode()
    }

    pub fn is_alternate_screen(&self) -> bool {
        self.term.mode().contains(TermMode::ALT_SCREEN)
    }

    pub fn render_snapshot(
        &self,
        keyword_highlight: bool,
        highlight_rules: &[HighlightRule],
        highlight_rules_fingerprint: u64,
    ) -> RenderSnapshot {
        // Full-screen TUIs such as vim/htop own their color semantics. Keeping
        // persistent keyword rules out of the alternate screen avoids
        // repainting application UI labels while URL hit-testing still works.
        let keyword_highlight = keyword_highlight && !self.is_alternate_screen();
        let effective_fingerprint = if keyword_highlight {
            highlight_rules_fingerprint
        } else {
            0
        };
        if let Some((revision, cached_keyword_highlight, cached_fingerprint, snapshot)) =
            self.render_cache.borrow().as_ref()
            && *revision == self.render_revision
            && *cached_keyword_highlight == keyword_highlight
            && *cached_fingerprint == effective_fingerprint
        {
            return snapshot.clone();
        }

        let rows = self.rows;
        let cols = self.cols;
        let content = self.term.renderable_content();
        let display_offset = content.display_offset as i32;
        let previous = self.render_cache.borrow_mut().take();
        let damage = std::mem::take(&mut *self.pending_render_damage.borrow_mut());
        let can_reuse = previous.as_ref().is_some_and(|(_, _, _, snapshot)| {
            snapshot.rows == rows as usize
                && snapshot.cols == cols as usize
                && snapshot.display_offset == content.display_offset
                && snapshot.cells.len() == rows as usize * cols as usize
        });
        let render_damage = if can_reuse {
            damage
        } else {
            RenderDamage::Full
        };
        self.highlight_cache
            .borrow_mut()
            .note_render_damage(&render_damage);
        let mut cells = if can_reuse {
            match previous {
                Some((_, _, _, snapshot)) => {
                    Arc::try_unwrap(snapshot.cells).unwrap_or_else(|cells| cells.as_ref().clone())
                }
                None => Vec::new(),
            }
        } else {
            Vec::with_capacity((rows as usize) * (cols as usize))
        };

        let damaged_lines = match render_damage {
            RenderDamage::Full => {
                cells.clear();
                Some((0..rows as usize).collect::<Vec<_>>())
            }
            RenderDamage::Partial(lines) if can_reuse => Some(
                lines
                    .into_iter()
                    .filter(|line| line.line < rows as usize)
                    .map(|line| line.line)
                    .collect::<Vec<_>>(),
            ),
            RenderDamage::Partial(_) => {
                cells.clear();
                Some((0..rows as usize).collect::<Vec<_>>())
            }
        };

        if let Some(damaged_lines) = damaged_lines {
            let grid = self.term.grid();
            if cells.is_empty() {
                cells.resize_with(rows as usize * cols as usize, || RenderCell {
                    row: 0,
                    col: 0,
                    cell: Cell::default(),
                });
            }
            for row in damaged_lines {
                let line = Line(row as i32 - display_offset);
                for col in 0..cols as usize {
                    cells[row * cols as usize + col] = RenderCell {
                        row: row as i32,
                        col: col as i32,
                        cell: grid[Point::new(line, Column(col))].clone(),
                    };
                }
            }
        }

        let highlights = if keyword_highlight {
            self.highlight_cache.borrow_mut().resolve(
                &cells,
                rows as usize,
                highlight_rules_fingerprint,
                highlight_rules,
            )
        } else {
            Arc::new(HashMap::new())
        };

        let snapshot = RenderSnapshot {
            cells: Arc::new(cells),
            cursor: self.cursor_state(),
            selection: viewport_selection_from_range(
                content.display_offset,
                self.rows as usize,
                self.cols as usize,
                &content.selection,
            ),
            display_offset: content.display_offset,
            history_size: self.term.grid().history_size(),
            rows: self.rows as usize,
            cols: self.cols as usize,
            highlights,
        };
        *self.render_cache.borrow_mut() = Some((
            self.render_revision,
            keyword_highlight,
            effective_fingerprint,
            snapshot.clone(),
        ));
        snapshot
    }

    /// Return `(grid_line_base, rows_data)` for the **entire** terminal buffer
    /// including scrollback history. `grid_line_base` is the grid line index of
    /// the first row (typically `-history_size`). Each entry in `rows_data` is
    /// a sorted `Vec<(col, char)>` for that row.
    pub fn full_grid_rows(&self) -> (i32, Vec<Vec<(i32, char)>>) {
        let grid = self.term.grid();
        let history = grid.history_size() as i32;
        let screen = grid.screen_lines() as i32;
        let total = history + screen;
        let cols = self.cols as i32;
        let start_line = -history;

        let mut rows_data: Vec<Vec<(i32, char)>> = Vec::with_capacity(total as usize);
        for line_idx in start_line..(start_line + total) {
            let line = Line(line_idx);
            let mut cells: Vec<(i32, char)> = Vec::new();
            for col_idx in 0..cols {
                let point = Point::new(line, Column(col_idx as usize));
                let c = grid[point].c;
                if c != ' ' && c != '\0' {
                    cells.push((col_idx, c));
                }
            }
            rows_data.push(cells);
        }
        (start_line, rows_data)
    }

    pub fn scroll_history(&mut self, delta: i32) {
        if delta != 0 {
            self.mark_full_render_damage();
            self.term.scroll_display(Scroll::Delta(delta));
            self.term.reset_damage();
        }
    }

    pub fn scroll_up_by(&mut self, lines: usize) {
        if lines != 0 {
            self.mark_full_render_damage();
            self.term.scroll_display(Scroll::Delta(lines as i32));
            self.term.reset_damage();
        }
    }

    pub fn scroll_down_by(&mut self, lines: usize) {
        if lines != 0 {
            self.mark_full_render_damage();
            self.term.scroll_display(Scroll::Delta(-(lines as i32)));
            self.term.reset_damage();
        }
    }

    pub fn scroll_to_bottom(&mut self) {
        self.mark_full_render_damage();
        self.term.scroll_display(Scroll::Bottom);
        self.term.reset_damage();
    }

    /// 轻量获取当前视口的滚动偏移量（是否在回看历史）。
    ///
    /// 替代此前为判断 `display_offset > 0` 而调用完整 `render_snapshot()`
    /// （含 cell 迭代 + 高亮计算）的重型做法。
    pub fn display_offset(&self) -> usize {
        self.term.grid().display_offset()
    }

    pub fn clear_selection(&mut self) {
        self.invalidate_render_cache();
        self.term.selection = None;
    }

    pub fn clear_contents(&mut self) {
        self.processor
            .advance(&mut self.term, b"\x1b[2J\x1b[3J\x1b[H");
        self.mark_full_render_damage();
        self.term.reset_damage();
        self.scroll_pixel_y = 0.0;
        self.clear_selection();
        *self.highlight_cache.borrow_mut() = HighlightCache::default();
        self.send_backend(BackendCommand::Input(vec![b'\x0c']));
    }

    pub fn selection_text(&self) -> Option<String> {
        self.term
            .selection_to_string()
            .filter(|text| !text.is_empty())
    }

    pub fn begin_selection(
        &mut self,
        row: usize,
        col: usize,
        side: Side,
        selection_type: SelectionType,
    ) {
        self.invalidate_render_cache();
        let point = viewport_to_point(
            self.term.grid().display_offset(),
            Point::new(row, Column(col)),
        );
        self.term.selection = Some(Selection::new(selection_type, point, side));
    }

    pub fn update_selection(&mut self, row: usize, col: usize, side: Side) {
        self.invalidate_render_cache();
        let point = viewport_to_point(
            self.term.grid().display_offset(),
            Point::new(row, Column(col)),
        );
        if let Some(selection) = self.term.selection.as_mut() {
            selection.update(point, side);
        }
    }

    pub fn paste_text(&mut self, text: &str) -> bool {
        let bracketed = self.term.mode().contains(TermMode::BRACKETED_PASTE);
        let paste_text = normalize_terminal_paste(text);

        let mut bytes = Vec::new();
        if bracketed {
            bytes.extend_from_slice(b"\x1b[200~");
        }
        bytes.extend_from_slice(paste_text.as_bytes());
        if bracketed {
            bytes.extend_from_slice(b"\x1b[201~");
        }

        self.send_backend(BackendCommand::Input(bytes))
    }
}

pub(crate) fn normalize_terminal_paste(text: &str) -> String {
    text.replace('\x1b', "")
        .replace("\r\n", "\r")
        .replace('\n', "\r")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::highlight_rules::default_highlight_rules;

    #[test]
    fn terminal_title_is_available_in_the_same_output_cycle() {
        let (backend_tx, _backend_rx) =
            std::sync::mpsc::sync_channel(BACKEND_COMMAND_QUEUE_CAPACITY);
        let (event_tx, _event_rx) = backend_event_channel();
        let mut tab = TerminalTab::new_local(
            "test".to_string(),
            "Test".to_string(),
            BackendTx::Local {
                commands: backend_tx,
                close: Arc::new(AtomicBool::new(false)),
                resize: Arc::new(Mutex::new(None)),
            },
            event_tx,
        );

        assert!(tab.feed(b"\x1b]0;root@host:/srv/app\x07"));
        assert_eq!(tab.dynamic_title, "root@host:/srv/app");
    }

    #[test]
    fn clear_contents_removes_viewport_and_scrollback() {
        let (backend_tx, backend_rx) =
            std::sync::mpsc::sync_channel(BACKEND_COMMAND_QUEUE_CAPACITY);
        let (event_tx, _event_rx) = backend_event_channel();
        let mut tab = TerminalTab::new_local(
            "test".to_string(),
            "Test".to_string(),
            BackendTx::Local {
                commands: backend_tx,
                close: Arc::new(AtomicBool::new(false)),
                resize: Arc::new(Mutex::new(None)),
            },
            event_tx,
        );

        for line in 0..40 {
            tab.feed(format!("line {line}\r\n").as_bytes());
        }
        tab.scroll_pixel_y = 7.0;
        assert!(tab.render_snapshot(false, &[], 0).history_size > 0);

        tab.clear_contents();

        let snapshot = tab.render_snapshot(false, &[], 0);
        assert_eq!(snapshot.history_size, 0);
        assert_eq!(snapshot.display_offset, 0);
        assert_eq!(
            snapshot.cursor.map(|cursor| (cursor.row, cursor.col)),
            Some((0, 0))
        );
        assert!(
            snapshot
                .cells
                .iter()
                .all(|cell| matches!(cell.cell.c, ' ' | '\0'))
        );
        assert_eq!(tab.scroll_pixel_y, 0.0);
        assert!(matches!(
            backend_rx.try_recv(),
            Ok(BackendCommand::Input(bytes)) if bytes == vec![b'\x0c']
        ));
    }

    #[test]
    fn idle_snapshot_reuses_shared_cells_until_terminal_changes() {
        let (backend_tx, _backend_rx) =
            std::sync::mpsc::sync_channel(BACKEND_COMMAND_QUEUE_CAPACITY);
        let (event_tx, _event_rx) = backend_event_channel();
        let mut tab = TerminalTab::new_local(
            "test".to_string(),
            "Test".to_string(),
            BackendTx::Local {
                commands: backend_tx,
                close: Arc::new(AtomicBool::new(false)),
                resize: Arc::new(Mutex::new(None)),
            },
            event_tx,
        );

        tab.feed(b"hello");
        let first = tab.render_snapshot(false, &[], 0);
        let second = tab.render_snapshot(false, &[], 0);
        assert!(Arc::ptr_eq(&first.cells, &second.cells));

        tab.feed(b" world");
        let changed = tab.render_snapshot(false, &[], 0);
        assert!(!Arc::ptr_eq(&first.cells, &changed.cells));
    }

    #[test]
    fn keyword_highlight_can_be_enabled_after_a_plain_snapshot() {
        let (backend_tx, _backend_rx) =
            std::sync::mpsc::sync_channel(BACKEND_COMMAND_QUEUE_CAPACITY);
        let (event_tx, _event_rx) = backend_event_channel();
        let mut tab = TerminalTab::new_local(
            "test".to_string(),
            "Test".to_string(),
            BackendTx::Local {
                commands: backend_tx,
                close: Arc::new(AtomicBool::new(false)),
                resize: Arc::new(Mutex::new(None)),
            },
            event_tx,
        );
        let rules = default_highlight_rules();
        tab.feed(b"ERROR");

        let plain = tab.render_snapshot(false, &rules, 11);
        let highlighted = tab.render_snapshot(true, &rules, 11);

        assert!(plain.highlights.is_empty());
        assert!((0..5).all(|col| highlighted.highlights.contains_key(&(0, col))));
    }

    #[test]
    fn alternate_screen_preserves_tui_color_semantics() {
        let (backend_tx, _backend_rx) =
            std::sync::mpsc::sync_channel(BACKEND_COMMAND_QUEUE_CAPACITY);
        let (event_tx, _event_rx) = backend_event_channel();
        let mut tab = TerminalTab::new_local(
            "test".to_string(),
            "Test".to_string(),
            BackendTx::Local {
                commands: backend_tx,
                close: Arc::new(AtomicBool::new(false)),
                resize: Arc::new(Mutex::new(None)),
            },
            event_tx,
        );
        let rules = default_highlight_rules();

        tab.feed(b"\x1b[?1049hERROR");
        let snapshot = tab.render_snapshot(true, &rules, 12);

        assert!(tab.is_alternate_screen());
        assert!(snapshot.highlights.is_empty());
    }

    #[test]
    fn rule_fingerprint_invalidates_styles_without_recompiling_on_terminal_damage() {
        let (backend_tx, _backend_rx) =
            std::sync::mpsc::sync_channel(BACKEND_COMMAND_QUEUE_CAPACITY);
        let (event_tx, _event_rx) = backend_event_channel();
        let mut tab = TerminalTab::new_local(
            "test".to_string(),
            "Test".to_string(),
            BackendTx::Local {
                commands: backend_tx,
                close: Arc::new(AtomicBool::new(false)),
                resize: Arc::new(Mutex::new(None)),
            },
            event_tx,
        );
        let rules = default_highlight_rules();
        tab.feed(b"ERROR");
        let first = tab.render_snapshot(true, &rules, 21);
        let first_compiled = tab
            .highlight_cache
            .borrow()
            .compiled
            .as_ref()
            .cloned()
            .unwrap();

        tab.feed(b"!");
        let second = tab.render_snapshot(true, &rules, 21);
        let second_compiled = tab
            .highlight_cache
            .borrow()
            .compiled
            .as_ref()
            .cloned()
            .unwrap();
        let after_rule_change = tab.render_snapshot(true, &[], 22);

        assert!(!first.highlights.is_empty());
        assert!(!second.highlights.is_empty());
        assert!(Arc::ptr_eq(&first_compiled, &second_compiled));
        assert!(after_rule_change.highlights.is_empty());
        assert_eq!(
            tab.highlight_cache
                .borrow()
                .compiled
                .as_ref()
                .map(|compiled| compiled.fingerprint()),
            Some(22)
        );
    }

    #[test]
    fn terminal_damage_tracks_only_touched_rows_for_simple_output() {
        let (backend_tx, _backend_rx) =
            std::sync::mpsc::sync_channel(BACKEND_COMMAND_QUEUE_CAPACITY);
        let (event_tx, _event_rx) = backend_event_channel();
        let mut tab = TerminalTab::new_local(
            "test".to_string(),
            "Test".to_string(),
            BackendTx::Local {
                commands: backend_tx,
                close: Arc::new(AtomicBool::new(false)),
                resize: Arc::new(Mutex::new(None)),
            },
            event_tx,
        );
        let _ = tab.render_snapshot(false, &[], 0);

        tab.feed(b"hello");

        let damage = tab.pending_render_damage.borrow();
        assert!(matches!(
            &*damage,
            RenderDamage::Partial(lines)
                if !lines.is_empty() && lines.iter().all(|line| line.line == 0)
        ));
    }

    #[test]
    #[ignore = "manual performance benchmark"]
    fn benchmark_incremental_terminal_rendering() {
        let (backend_tx, _backend_rx) =
            std::sync::mpsc::sync_channel(BACKEND_COMMAND_QUEUE_CAPACITY);
        let (event_tx, _event_rx) = backend_event_channel();
        let mut tab = TerminalTab::new_local(
            "benchmark".to_string(),
            "Benchmark".to_string(),
            BackendTx::Local {
                commands: backend_tx,
                close: Arc::new(AtomicBool::new(false)),
                resize: Arc::new(Mutex::new(None)),
            },
            event_tx,
        );
        let rules = crate::session::highlight_rules::default_highlight_rules();
        let fingerprint = crate::session::config::ConfigStore::rules_fingerprint(&rules);
        let _ = tab.render_snapshot(true, &rules, fingerprint);
        let started = std::time::Instant::now();
        for _ in 0..10_000 {
            tab.feed(b"x");
            std::hint::black_box(tab.render_snapshot(true, &rules, fingerprint));
        }
        eprintln!(
            "10k incremental terminal renders with {} rules: {:?}",
            rules.len(),
            started.elapsed()
        );
    }
}

fn viewport_selection_from_range(
    display_offset: usize,
    rows: usize,
    cols: usize,
    selection: &Option<SelectionRange>,
) -> Option<ViewportSelection> {
    let SelectionRange {
        start,
        end,
        is_block,
    } = selection.as_ref().copied()?;

    let top_point = viewport_to_point(display_offset, Point::new(0, Column(0)));
    let bottom_point = viewport_to_point(
        display_offset,
        Point::new(rows.saturating_sub(1), Column(0)),
    );

    let top_line = top_point.line;
    let bottom_line = bottom_point.line;

    let start_vp = if start.line < top_line {
        Point::new(0, Column(0))
    } else if start.line > bottom_line {
        Point::new(rows.saturating_sub(1), Column(cols.saturating_sub(1)))
    } else {
        point_to_viewport(display_offset, start).unwrap_or(Point::new(0, Column(0)))
    };

    let end_vp = if end.line < top_line {
        Point::new(0, Column(0))
    } else if end.line > bottom_line {
        Point::new(rows.saturating_sub(1), Column(cols.saturating_sub(1)))
    } else {
        point_to_viewport(display_offset, end).unwrap_or(Point::new(
            rows.saturating_sub(1),
            Column(cols.saturating_sub(1)),
        ))
    };

    Some(ViewportSelection {
        start_row: start_vp.line,
        start_col: start_vp.column.0,
        end_row: end_vp.line,
        end_col: end_vp.column.0,
        is_block,
    })
}

#[derive(Clone)]
struct TerminalListener {
    tab_id: String,
    backend: std::sync::Arc<std::sync::Mutex<BackendTx>>,
    events: BackendEventSender,
    pending_title: Arc<Mutex<Option<String>>>,
}

impl EventListener for TerminalListener {
    fn send_event(&self, event: Event) {
        match event {
            Event::PtyWrite(output) => {
                if let Ok(backend) = self.backend.lock() {
                    backend.send(BackendCommand::Input(output.into_bytes()));
                }
            }
            Event::TextAreaSizeRequest(format) => {
                let size = alacritty_terminal::event::WindowSize {
                    num_lines: 30,
                    num_cols: 100,
                    cell_width: 8,
                    cell_height: 16,
                };
                if let Ok(backend) = self.backend.lock() {
                    backend.send(BackendCommand::Input(format(size).into_bytes()));
                }
            }
            Event::Title(title) => {
                *self
                    .pending_title
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(title.clone());
                let _ = self.events.send(BackendEvent::TerminalTitleChanged {
                    tab_id: self.tab_id.clone(),
                    title,
                });
            }
            _ => {}
        }
    }
}

fn new_term(
    cols: u16,
    rows: u16,
    backend: std::sync::Arc<std::sync::Mutex<BackendTx>>,
    tab_id: String,
    events: BackendEventSender,
    pending_title: Arc<Mutex<Option<String>>>,
) -> Term<TerminalListener> {
    Term::new(
        Config {
            scrolling_history: 2000,
            ..Config::default()
        },
        &TerminalSize::new(cols, rows),
        TerminalListener {
            tab_id,
            backend,
            events,
            pending_title,
        },
    )
}

struct TerminalSize {
    cols: usize,
    rows: usize,
}

impl TerminalSize {
    fn new(cols: u16, rows: u16) -> Self {
        Self {
            cols: cols.max(1) as usize,
            rows: rows.max(1) as usize,
        }
    }
}

impl Dimensions for TerminalSize {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.cols
    }
}

pub(crate) fn encode_key(
    keystroke: &Keystroke,
    app_cursor_mode: bool,
    option_as_meta: bool,
) -> Option<Vec<u8>> {
    zed_like_to_esc_str(keystroke, app_cursor_mode, option_as_meta)
        .map(|text| text.into_owned().into_bytes())
}

#[derive(Debug, PartialEq, Eq)]
enum TerminalModifiers {
    None,
    Alt,
    Ctrl,
    Shift,
    CtrlShift,
    Other,
}

impl TerminalModifiers {
    fn new(ks: &Keystroke) -> Self {
        match (
            ks.modifiers.alt,
            ks.modifiers.control,
            ks.modifiers.shift,
            ks.modifiers.platform,
        ) {
            (false, false, false, false) => Self::None,
            (true, false, false, false) => Self::Alt,
            (false, true, false, false) => Self::Ctrl,
            (false, false, true, false) => Self::Shift,
            (false, true, true, false) => Self::CtrlShift,
            _ => Self::Other,
        }
    }

    fn any(&self) -> bool {
        !matches!(self, Self::None)
    }
}

fn zed_like_to_esc_str(
    keystroke: &Keystroke,
    app_cursor_mode: bool,
    option_as_meta: bool,
) -> Option<std::borrow::Cow<'static, str>> {
    let modifiers = TerminalModifiers::new(keystroke);
    let key = keystroke.key.to_ascii_lowercase();

    let manual_esc_str = match (key.as_str(), &modifiers) {
        ("tab", TerminalModifiers::None) => Some("\x09"),
        ("tab", TerminalModifiers::Shift) => Some("\x1b[Z"),
        ("escape", TerminalModifiers::None) => Some("\x1b"),
        ("enter", TerminalModifiers::None) => Some("\x0d"),
        ("enter", TerminalModifiers::Shift) => Some("\x0a"),
        ("enter", TerminalModifiers::Alt) => Some("\x1b\x0d"),
        ("backspace", TerminalModifiers::None) => Some("\x7f"),
        ("backspace", TerminalModifiers::Ctrl) => Some("\x08"),
        ("backspace", TerminalModifiers::Alt) => Some("\x1b\x7f"),
        ("backspace", TerminalModifiers::Shift) => Some("\x7f"),
        ("space", TerminalModifiers::Ctrl) => Some("\x00"),
        ("home", TerminalModifiers::None) if app_cursor_mode => Some("\x1bOH"),
        ("home", TerminalModifiers::None) if !app_cursor_mode => Some("\x1b[H"),
        ("end", TerminalModifiers::None) if app_cursor_mode => Some("\x1bOF"),
        ("end", TerminalModifiers::None) if !app_cursor_mode => Some("\x1b[F"),
        ("up", TerminalModifiers::None) if app_cursor_mode => Some("\x1bOA"),
        ("up", TerminalModifiers::None) if !app_cursor_mode => Some("\x1b[A"),
        ("down", TerminalModifiers::None) if app_cursor_mode => Some("\x1bOB"),
        ("down", TerminalModifiers::None) if !app_cursor_mode => Some("\x1b[B"),
        ("right", TerminalModifiers::None) if app_cursor_mode => Some("\x1bOC"),
        ("right", TerminalModifiers::None) if !app_cursor_mode => Some("\x1b[C"),
        ("left", TerminalModifiers::None) if app_cursor_mode => Some("\x1bOD"),
        ("left", TerminalModifiers::None) if !app_cursor_mode => Some("\x1b[D"),
        ("insert", TerminalModifiers::None) => Some("\x1b[2~"),
        ("delete", TerminalModifiers::None) => Some("\x1b[3~"),
        ("pageup", TerminalModifiers::None) => Some("\x1b[5~"),
        ("pagedown", TerminalModifiers::None) => Some("\x1b[6~"),
        ("a", TerminalModifiers::Ctrl) | ("A", TerminalModifiers::CtrlShift) => Some("\x01"),
        ("b", TerminalModifiers::Ctrl) | ("B", TerminalModifiers::CtrlShift) => Some("\x02"),
        ("c", TerminalModifiers::Ctrl) | ("C", TerminalModifiers::CtrlShift) => Some("\x03"),
        ("d", TerminalModifiers::Ctrl) | ("D", TerminalModifiers::CtrlShift) => Some("\x04"),
        ("e", TerminalModifiers::Ctrl) | ("E", TerminalModifiers::CtrlShift) => Some("\x05"),
        ("f", TerminalModifiers::Ctrl) | ("F", TerminalModifiers::CtrlShift) => Some("\x06"),
        ("g", TerminalModifiers::Ctrl) | ("G", TerminalModifiers::CtrlShift) => Some("\x07"),
        ("h", TerminalModifiers::Ctrl) | ("H", TerminalModifiers::CtrlShift) => Some("\x08"),
        ("i", TerminalModifiers::Ctrl) | ("I", TerminalModifiers::CtrlShift) => Some("\x09"),
        ("j", TerminalModifiers::Ctrl) | ("J", TerminalModifiers::CtrlShift) => Some("\x0a"),
        ("k", TerminalModifiers::Ctrl) | ("K", TerminalModifiers::CtrlShift) => Some("\x0b"),
        ("l", TerminalModifiers::Ctrl) | ("L", TerminalModifiers::CtrlShift) => Some("\x0c"),
        ("m", TerminalModifiers::Ctrl) | ("M", TerminalModifiers::CtrlShift) => Some("\x0d"),
        ("n", TerminalModifiers::Ctrl) | ("N", TerminalModifiers::CtrlShift) => Some("\x0e"),
        ("o", TerminalModifiers::Ctrl) | ("O", TerminalModifiers::CtrlShift) => Some("\x0f"),
        ("p", TerminalModifiers::Ctrl) | ("P", TerminalModifiers::CtrlShift) => Some("\x10"),
        ("q", TerminalModifiers::Ctrl) | ("Q", TerminalModifiers::CtrlShift) => Some("\x11"),
        ("r", TerminalModifiers::Ctrl) | ("R", TerminalModifiers::CtrlShift) => Some("\x12"),
        ("s", TerminalModifiers::Ctrl) | ("S", TerminalModifiers::CtrlShift) => Some("\x13"),
        ("t", TerminalModifiers::Ctrl) | ("T", TerminalModifiers::CtrlShift) => Some("\x14"),
        ("u", TerminalModifiers::Ctrl) | ("U", TerminalModifiers::CtrlShift) => Some("\x15"),
        ("v", TerminalModifiers::Ctrl) | ("V", TerminalModifiers::CtrlShift) => Some("\x16"),
        ("w", TerminalModifiers::Ctrl) | ("W", TerminalModifiers::CtrlShift) => Some("\x17"),
        ("x", TerminalModifiers::Ctrl) | ("X", TerminalModifiers::CtrlShift) => Some("\x18"),
        ("y", TerminalModifiers::Ctrl) | ("Y", TerminalModifiers::CtrlShift) => Some("\x19"),
        ("z", TerminalModifiers::Ctrl) | ("Z", TerminalModifiers::CtrlShift) => Some("\x1a"),
        ("@", TerminalModifiers::Ctrl) => Some("\x00"),
        ("[", TerminalModifiers::Ctrl) => Some("\x1b"),
        ("\\", TerminalModifiers::Ctrl) => Some("\x1c"),
        ("]", TerminalModifiers::Ctrl) => Some("\x1d"),
        ("^", TerminalModifiers::Ctrl) => Some("\x1e"),
        ("_", TerminalModifiers::Ctrl) => Some("\x1f"),
        ("?", TerminalModifiers::Ctrl) => Some("\x7f"),
        _ => None,
    };
    if let Some(esc) = manual_esc_str {
        return Some(esc.into());
    }

    if modifiers.any() {
        let modifier_code = modifier_code(keystroke);
        let modified = match key.as_str() {
            "up" => Some(format!("\x1b[1;{}A", modifier_code)),
            "down" => Some(format!("\x1b[1;{}B", modifier_code)),
            "right" => Some(format!("\x1b[1;{}C", modifier_code)),
            "left" => Some(format!("\x1b[1;{}D", modifier_code)),
            "insert" => Some(format!("\x1b[2;{}~", modifier_code)),
            "pageup" => Some(format!("\x1b[5;{}~", modifier_code)),
            "pagedown" => Some(format!("\x1b[6;{}~", modifier_code)),
            "end" => Some(format!("\x1b[1;{}F", modifier_code)),
            "home" => Some(format!("\x1b[1;{}H", modifier_code)),
            _ => None,
        };
        if let Some(esc) = modified {
            return Some(esc.into());
        }
    }

    if !cfg!(target_os = "macos") || option_as_meta {
        let is_alt_lowercase_ascii =
            modifiers == TerminalModifiers::Alt && keystroke.key.is_ascii();
        let is_alt_uppercase_ascii =
            keystroke.modifiers.alt && keystroke.modifiers.shift && keystroke.key.is_ascii();
        if is_alt_lowercase_ascii || is_alt_uppercase_ascii {
            let key = if is_alt_uppercase_ascii {
                keystroke.key.to_ascii_uppercase()
            } else {
                keystroke.key.clone()
            };
            return Some(format!("\x1b{}", key).into());
        }
    }

    if let Some(text) = &keystroke.key_char {
        return Some(text.clone().into());
    }

    if keystroke.key.len() == 1 {
        return Some(keystroke.key.clone().into());
    }

    None
}

fn modifier_code(keystroke: &Keystroke) -> u32 {
    let mut modifier_code = 0;
    if keystroke.modifiers.shift {
        modifier_code |= 1;
    }
    if keystroke.modifiers.alt {
        modifier_code |= 1 << 1;
    }
    if keystroke.modifiers.control {
        modifier_code |= 1 << 2;
    }
    modifier_code + 1
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum TransferType {
    Upload,
    Download,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) enum TransferState {
    Running,
    Paused,
    Completed,
    Failed(String),
    Interrupted(String), // 用户主动中断，默认保留临时文件以便后续恢复
    Recoverable(String), // 连接或进程中断，具备断点恢复条件
    Zombie(String),      // 旧版本任务没有足够恢复信息
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
enum TransferStateCompat {
    Running,
    Paused,
    Completed,
    Failed(String),
    Interrupted(String),
    Recoverable(String),
    Zombie(String),
    Cancelled,
}

impl From<TransferStateCompat> for TransferState {
    fn from(value: TransferStateCompat) -> Self {
        match value {
            TransferStateCompat::Running => Self::Running,
            TransferStateCompat::Paused => Self::Paused,
            TransferStateCompat::Completed => Self::Completed,
            TransferStateCompat::Failed(reason) => Self::Failed(reason),
            TransferStateCompat::Interrupted(reason) => Self::Interrupted(reason),
            TransferStateCompat::Recoverable(reason) => Self::Recoverable(reason),
            TransferStateCompat::Zombie(reason) => Self::Zombie(reason),
            TransferStateCompat::Cancelled => Self::Interrupted("Cancelled".to_string()),
        }
    }
}

impl<'de> serde::Deserialize<'de> for TransferState {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        TransferStateCompat::deserialize(deserializer).map(Into::into)
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct TransferInfo {
    pub id: String,
    pub name: String,
    pub source: String,
    pub target: String,
    pub kind: TransferType,
    pub total_bytes: Option<u64>,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub partial_path: Option<String>,
    #[serde(default)]
    pub source_size: Option<u64>,
    #[serde(default)]
    pub source_modified: Option<u64>,
    #[serde(default)]
    pub resumable: bool,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct Transfer {
    pub tab_id: String,
    pub tab_title: String,
    pub info: TransferInfo,
    pub transferred: u64,
    pub total: Option<u64>,
    pub state: TransferState,
}
