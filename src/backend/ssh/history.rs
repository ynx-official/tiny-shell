use std::{sync::Arc, time::Duration};

use anyhow::{Context, Result, bail};
use russh::{Channel, ChannelMsg, client};
use tokio::{sync::Mutex, time};

use super::ClientHandler;
use crate::{sftp::shell_quote, terminal::command_history::Capture};

const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(3);
const CLOSE_TIMEOUT: Duration = Duration::from_millis(200);
const MAX_PROBE_OUTPUT: usize = 4096;
const BASH_INIT: &str = include_str!("command_history.bash");

type Connection = Arc<Mutex<client::Handle<ClientHandler>>>;
type TerminalChannel = Channel<client::Msg>;

pub(super) async fn open_terminal(
    handle: &Connection,
    cols: u16,
    rows: u16,
) -> Result<(TerminalChannel, Option<Capture>)> {
    let capture = Capture::new();
    if supports_bash(handle, capture.nonce()).await
        && let Ok(channel) = open_bash(handle, cols, rows, capture.nonce()).await
    {
        return Ok((channel, Some(capture)));
    }

    let channel = open_pty(handle, cols, rows).await?;
    channel.request_shell(true).await.context("request shell")?;
    Ok((channel, None))
}

async fn open_pty(handle: &Connection, cols: u16, rows: u16) -> Result<TerminalChannel> {
    let channel = handle
        .lock()
        .await
        .channel_open_session()
        .await
        .context("open session")?;
    channel
        .request_pty(true, "xterm-256color", cols.into(), rows.into(), 0, 0, &[])
        .await
        .context("request pty")?;
    Ok(channel)
}

async fn supports_bash(handle: &Connection, nonce: &str) -> bool {
    let deadline = time::Instant::now() + PROBE_TIMEOUT;
    let Ok(Ok(mut channel)) = time::timeout_at(deadline, async {
        handle.lock().await.channel_open_session().await
    })
    .await
    else {
        return false;
    };

    let marker = format!("tinyshell-history-{nonce}");
    // Require a Bash builtin as well as the version variable. Restricted accounts
    // and servers without exec support keep the ordinary SSH shell path.
    let probe = format!(
        "case $- in *r*) exit 1;; esac; \
         [ -n \"${{BASH_VERSION-}}\" ] && [ -x \"${{BASH-}}\" ] && [ -r /dev/fd/0 ] && \
         builtin shopt >/dev/null && ! builtin shopt -qo posix && builtin printf '%s\\n' {}",
        shell_quote(&marker),
    );
    let result = time::timeout_at(deadline, async {
        if channel.exec(true, probe).await.is_err() {
            return false;
        }
        let mut output = Vec::new();
        let mut status = None;
        while let Some(message) = channel.wait().await {
            match message {
                ChannelMsg::Data { data } => {
                    if output.len() + data.len() > MAX_PROBE_OUTPUT {
                        return false;
                    }
                    output.extend_from_slice(&data);
                }
                ChannelMsg::ExitStatus { exit_status } => status = Some(exit_status),
                ChannelMsg::Failure => return false,
                ChannelMsg::Close => break,
                _ => {}
            }
        }
        confirmed_bash(status, &output, &marker)
    })
    .await;
    let _ = time::timeout(CLOSE_TIMEOUT, channel.close()).await;
    result.unwrap_or(false)
}

fn confirmed_bash(status: Option<u32>, output: &[u8], marker: &str) -> bool {
    status == Some(0)
        && output
            .split(|byte| *byte == b'\n')
            .any(|line| line == marker.as_bytes())
}

async fn open_bash(
    handle: &Connection,
    cols: u16,
    rows: u16,
    nonce: &str,
) -> Result<TerminalChannel> {
    let deadline = time::Instant::now() + STARTUP_TIMEOUT;
    let mut channel = time::timeout_at(deadline, open_pty(handle, cols, rows)).await??;
    let command = bash_command(nonce);
    let start = time::timeout_at(deadline, async {
        wait_for_acceptance(&mut channel).await?;
        channel.exec(true, command).await?;
        wait_for_acceptance(&mut channel).await
    })
    .await
    .context("SSH history startup timed out")
    .flatten();
    if start.is_err() {
        let _ = time::timeout(CLOSE_TIMEOUT, channel.close()).await;
    }
    start.map(|()| channel)
}

async fn wait_for_acceptance(channel: &mut TerminalChannel) -> Result<()> {
    while let Some(message) = channel.wait().await {
        match message {
            ChannelMsg::Success => return Ok(()),
            ChannelMsg::Failure | ChannelMsg::Close | ChannelMsg::Eof => break,
            _ => {}
        }
    }
    bail!("SSH server did not accept the history startup request")
}

fn bash_command(nonce: &str) -> String {
    // Send the init script as an SSH exec request, outside the interactive input stream.
    let init = BASH_INIT.replace("__TINYSHELL_NONCE__", nonce);
    format!(
        "exec \"$BASH\" --noprofile --init-file <(builtin printf '%s' {}) -i",
        shell_quote(&init)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bash_probe_requires_a_complete_matching_marker_and_success() {
        let marker = "tinyshell-history-fresh";
        assert!(confirmed_bash(
            Some(0),
            b"banner\ntinyshell-history-fresh\n",
            marker
        ));
        assert!(!confirmed_bash(
            Some(0),
            b"echo tinyshell-history-fresh\n",
            marker
        ));
        assert!(!confirmed_bash(Some(0), b"tinyshell-history-old\n", marker));
        assert!(!confirmed_bash(
            Some(1),
            b"tinyshell-history-fresh\n",
            marker
        ));
    }
}
