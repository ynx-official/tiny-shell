use super::{Connection, RequestLog, SessionProxy};
use crate::backend::proxy_access::NetworkLease;
use crate::session::config::{ConfigStore, Session};
use anyhow::{Context, Result, anyhow, bail};
use std::{fs::File, future::Future, path::Path, sync::Arc, time::Duration};
use tokio::sync::watch;
use tun2proxy::CancellationToken;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Protocol {
    #[default]
    Http,
    Socks5,
}
impl Protocol {
    pub(crate) fn scheme(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Socks5 => "socks5",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Access {
    #[default]
    Manual,
    System,
    Tun,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StartOptions {
    pub port: u16,
    pub protocol: Protocol,
    pub access: Access,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum State {
    #[default]
    Idle,
    Testing,
    Ready,
    Restarting(StartOptions),
    Starting(StartOptions),
    Running {
        port: u16,
        access: Access,
        warned: bool,
        access_error: Option<String>,
    },
    Switching {
        port: u16,
        target: Access,
    },
    Stopping,
    Stopped,
    Failed(String),
}

impl State {
    pub(crate) fn testing(start_after_test: Option<StartOptions>) -> Self {
        start_after_test.map_or(Self::Testing, Self::Restarting)
    }

    pub(crate) fn can_start(&self) -> bool {
        matches!(self, Self::Ready | Self::Stopped)
    }

    pub(crate) fn finished(&self) -> bool {
        matches!(self, Self::Idle | Self::Stopped | Self::Failed(_))
    }

    fn after_exit(&self, result: Result<()>) -> State {
        match result {
            Err(error) => State::Failed(format!("{error:#}")),
            // Cancelling the first test grants no permission to auto-start.
            Ok(()) if *self == Self::Testing => Self::Idle,
            Ok(()) => Self::Stopped,
        }
    }
}

pub(crate) struct Worker {
    state: watch::Sender<State>,
    cancel: CancellationToken,
}
impl Worker {
    pub(crate) fn test(
        runtime: &tokio::runtime::Handle,
        session: Session,
        config: ConfigStore,
        probe: (String, u16),
        start_after_test: Option<StartOptions>,
        requests: RequestLog,
    ) -> Self {
        let (state, _) = watch::channel(State::testing(start_after_test));
        let state_tx = state.clone();
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        runtime.spawn(async move {
            let result = run(session, config, probe, &token, &state_tx, requests).await;
            let finished = state_tx.borrow().after_exit(result);
            state_tx.send_replace(finished);
        });
        Self { state, cancel }
    }
    pub(crate) fn state(&self) -> State {
        self.state.borrow().clone()
    }
    pub(crate) fn start(&self, options: StartOptions) -> bool {
        self.state.send_if_modified(|state| {
            if *state != State::Ready || self.cancel.is_cancelled() {
                return false;
            }
            *state = State::Starting(options);
            true
        })
    }
    // Publish the pending operation synchronously. A second click cannot
    // overwrite a switch awaiting confirmation from the network helper.
    pub(crate) fn switch_access(&self, target: Access) -> bool {
        self.state.send_if_modified(|state| {
            let State::Running { port, access, .. } = *state else {
                return false;
            };
            if target == access || self.cancel.is_cancelled() {
                return false;
            }
            *state = State::Switching { port, target };
            true
        })
    }
    pub(crate) fn stop(&self) {
        self.cancel.cancel();
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn test_forwarding(handle: &Connection, probe: (String, u16)) -> Result<()> {
    let channel = tokio::time::timeout(
        super::CONNECT_TIMEOUT,
        handle.channel_open_direct_tcpip(&*probe.0, u32::from(probe.1), "127.0.0.1", 0),
    )
    .await
    .context(rust_i18n::t!("proxy_probe_timeout").to_string())?
    .with_context(|| {
        rust_i18n::t!("proxy_probe_failed", host = probe.0, port = probe.1).to_string()
    })?;
    channel.close().await?;
    Ok(())
}

async fn run(
    session: Session,
    config: ConfigStore,
    probe: (String, u16),
    cancel: &CancellationToken,
    state: &watch::Sender<State>,
    requests: RequestLog,
) -> Result<()> {
    let lock_path = config.network_lock_path();
    let (handle, peer) = tokio::select! {
        _ = cancel.cancelled() => return Ok(()),
        result = super::super::connect_and_authenticate(&session, &config, |_| {}) => result?,
    };
    drop(session);
    drop(config);
    run_connected(
        Arc::new(handle),
        probe,
        &lock_path,
        state,
        cancel,
        requests,
        |access, protocol, port| NetworkLease::activate(access, protocol, port, peer, cancel),
    )
    .await
}

async fn run_connected<F: Future<Output = Result<NetworkLease>>>(
    handle: Connection,
    probe: (String, u16),
    lock_path: &Path,
    state: &watch::Sender<State>,
    cancel: &CancellationToken,
    log: RequestLog,
    mut activate: impl FnMut(Access, Protocol, u16) -> F,
) -> Result<()> {
    // A restart always verifies the new SSH transport before opening the
    // listener or applying system settings. Stop never keeps an idle SSH.
    tokio::select! {
        _ = cancel.cancelled() => return Ok(()),
        result = test_forwarding(&handle, probe) => result?,
    }
    let initial = state.borrow().clone();
    let options = if let State::Restarting(options) = initial {
        state.send_replace(State::Starting(options));
        options
    } else {
        let mut requests = state.subscribe();
        state.send_replace(State::Ready);
        let mut tick = tokio::time::interval(Duration::from_millis(300));
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return Ok(()),
                result = requests.changed() => {
                    result?;
                    if let State::Starting(options) = *requests.borrow_and_update() {
                        break options;
                    }
                }
                _ = tick.tick() => {
                    if handle.is_closed() {
                        bail!("{}", rust_i18n::t!("proxy_ssh_lost"));
                    }
                }
            }
        }
    };
    if cancel.is_cancelled() {
        return Ok(());
    }
    let mut listener = SessionProxy::bind(options.port, log)
        .await
        .context(rust_i18n::t!("proxy_bind_failed").to_string())?;
    let port = listener.listener.local_addr()?.port();
    // Keep accepting local connections while a helper is awaiting authorization
    // or restoring settings. The listener outlives every network lease.
    let network = manage_access(options.access, port, lock_path, state, cancel, |access| {
        activate(access, options.protocol, port)
    });
    tokio::pin!(network);
    tokio::select! {
        result = &mut network => result,
        result = serve(&mut listener, &handle, options.protocol, state) => {
            cancel.cancel();
            network.await.and(result)
        }
    }
}

async fn serve(
    listener: &mut SessionProxy,
    handle: &Connection,
    protocol: Protocol,
    state: &watch::Sender<State>,
) -> Result<()> {
    let mut tick = tokio::time::interval(Duration::from_millis(300));
    loop {
        tokio::select! {
            _ = tick.tick() => {
                if handle.is_closed() {
                    bail!("{}", rust_i18n::t!("proxy_ssh_lost"));
                }
            }
            result = listener.next(handle, protocol) => {
                if result? {
                    state.send_if_modified(|s| match s {
                        State::Running { warned, .. } if !*warned => {
                            *warned = true;
                            true
                        }
                        _ => false,
                    });
                }
            }
        }
    }
}

fn lock_network(path: &Path) -> Result<File> {
    let lock = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .context(rust_i18n::t!("proxy_network_lock_failed").to_string())?;
    lock.try_lock()
        .context(rust_i18n::t!("proxy_network_busy").to_string())?;
    Ok(lock)
}

async fn manage_access<F: Future<Output = Result<NetworkLease>>>(
    mut target: Access,
    port: u16,
    lock_path: &Path,
    state: &watch::Sender<State>,
    cancel: &CancellationToken,
    mut activate: impl FnMut(Access) -> F,
) -> Result<()> {
    let mut requests = state.subscribe();
    let mut lock = None;
    let mut initial = true;
    while !cancel.is_cancelled() {
        let activation = async {
            if target != Access::Manual && lock.is_none() {
                lock = Some(lock_network(lock_path)?);
            }
            activate(target).await
        }
        .await;
        let (mut lease, access, access_error) = match activation {
            Ok(lease) => (lease, target, None),
            Err(error) if initial => return Err(error),
            Err(error) => (
                NetworkLease::default(),
                Access::Manual,
                Some(format!("{error:#}")),
            ),
        };
        if access == Access::Manual {
            lock = None;
        }
        if !cancel.is_cancelled() {
            state.send_replace(State::Running {
                port,
                access,
                warned: false,
                access_error,
            });
        }
        let request = loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break Ok(None),
                result = lease.exited() => {
                    break result.and(Err(anyhow!("{}", rust_i18n::t!("proxy_access_lost"))));
                }
                changed = requests.changed() => {
                    changed?;
                    if let State::Switching { target, .. } = *requests.borrow_and_update() {
                        break Ok(Some(target));
                    }
                }
            }
        };
        if !matches!(request, Ok(Some(_))) {
            state.send_replace(State::Stopping);
        }
        // Never run two helpers together. Hold the same cross-process lock
        // across system ↔ TUN and abort if restoration cannot be confirmed.
        lease.stop().await?;
        let Some(next) = request? else { break };
        initial = false;
        target = next;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
