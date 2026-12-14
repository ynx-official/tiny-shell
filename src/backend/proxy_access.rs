//! A separate process owns each change to host networking. EOF on its control
//! connection also occurs if the desktop process crashes.
use crate::backend::ssh::proxy::{Access, Protocol};
use anyhow::{Context, Result, anyhow, bail, ensure};
use std::{
    future::pending,
    net::{IpAddr, Ipv4Addr},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    process::{Child, Command},
    task::JoinSet,
    time::timeout,
};
mod privileged;
mod tun_mode;
pub(crate) use tun_mode::helper_main;

#[derive(Default)]
pub(crate) struct NetworkLease {
    control: Option<Control>,
    tasks: JoinSet<()>,
}
struct Control {
    input: Box<dyn AsyncWrite + Unpin + Send>,
    output: BufReader<Box<dyn AsyncRead + Unpin + Send>>,
    child: Child,
}
impl Control {
    async fn line(&mut self, expected: &str) -> Result<()> {
        let mut message = String::new();
        self.output.read_line(&mut message).await?;
        ensure!(
            message.trim_end() == expected,
            "{}",
            if message.trim().is_empty() {
                rust_i18n::t!("proxy_helper_exit").to_string()
            } else {
                message.trim().to_owned()
            }
        );
        Ok(())
    }
}

impl NetworkLease {
    pub(crate) async fn activate(
        mode: Access,
        protocol: Protocol,
        port: u16,
        peer: IpAddr,
        cancel: &tun2proxy::CancellationToken,
    ) -> Result<Self> {
        let mut tasks = JoinSet::new();
        let control = match mode {
            Access::Manual => None,
            Access::System => start_system(protocol, port, &mut tasks, cancel).await?,
            Access::Tun => tun_mode::launch(protocol, port, peer, cancel).await?,
        };
        let mut lease = Self { control, tasks };
        if let Some(c) = lease.control.as_mut() {
            let ready = timeout(Duration::from_secs(90), c.line("READY"))
                .await
                .context(rust_i18n::t!("proxy_setup_timeout").to_string())
                .and_then(|result| result);
            if let Err(error) = ready {
                if let Some(mut c) = lease.control.take() {
                    drop(c.input);
                    timeout(Duration::from_secs(60), c.child.wait()).await??;
                }
                return Err(error);
            }
        }
        Ok(lease)
    }
    pub(crate) async fn exited(&mut self) -> Result<()> {
        match self.control.as_mut() {
            Some(c) => tokio::select! {
                status = c.child.wait() => { status?; Ok(()) },
                _ = self.tasks.join_next(), if !self.tasks.is_empty() => {
                    bail!("{}", rust_i18n::t!("proxy_access_lost"))
                }
            },
            None => pending().await,
        }
    }
    pub(crate) async fn stop(&mut self) -> Result<()> {
        if let Some(mut c) = self.control.take() {
            let _ = c.input.shutdown().await;
            drop(c.input);
            // Release the listener and ownership lock only after restoration.
            let mut line = String::new();
            timeout(Duration::from_secs(30), c.output.read_line(&mut line)).await??;
            ensure!(
                line.trim() == "DONE",
                "{}",
                rust_i18n::t!("proxy_restore_failed", detail = line.trim())
            );
            timeout(Duration::from_secs(10), c.child.wait()).await??;
        }
        self.tasks.shutdown().await;
        Ok(())
    }
}

async fn start_system(
    protocol: Protocol,
    port: u16,
    tasks: &mut JoinSet<()>,
    cancel: &tun2proxy::CancellationToken,
) -> Result<Option<Control>> {
    let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let path = format!("/{}.pac", uuid::Uuid::new_v4().simple());
    let url = format!("http://{}{}", server.local_addr()?, path);
    let directive = match protocol {
        Protocol::Http => "PROXY",
        Protocol::Socks5 => "SOCKS5",
    };
    let script = format!(
        "function FindProxyForURL(url,host) {{ return \"{directive} 127.0.0.1:{port}\"; }}\n"
    );
    tasks.spawn(serve_pac(server, path, script));
    if cancel.is_cancelled() {
        return Ok(None);
    }
    #[cfg(target_os = "macos")]
    {
        privileged::launch("--ssh-proxy-system", [url], cancel).await
    }
    #[cfg(not(target_os = "macos"))]
    {
        spawn_system_watchdog(&url).map(Some)
    }
}

#[cfg(not(target_os = "macos"))]
fn spawn_system_watchdog(url: &str) -> Result<Control> {
    let mut cmd = system_command(url)?;
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let input = child.stdin.take().context("system proxy input")?;
    let output = child.stdout.take().context("system proxy output")?;
    Ok(Control {
        input: Box::new(input),
        output: BufReader::new(Box::new(output)),
        child,
    })
}

async fn serve_pac(listener: TcpListener, path: String, script: String) {
    use http_body_util::Full;
    use hyper::{
        Method, Request, Response, StatusCode,
        body::{Bytes, Incoming},
        service::service_fn,
    };
    use hyper_util::rt::TokioIo;
    let mut clients = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept(), if clients.len() < 16 => {
                let Ok((socket, _)) = accepted else { break };
                let path = path.clone();
                let script = script.clone();
                clients.spawn(async move {
                    let service = service_fn(|req: Request<Incoming>| {
                        let mut response = Response::new(Full::new(Bytes::new()));
                        if req.method() == Method::GET && req.uri().path() == path {
                            *response.body_mut() = Full::new(Bytes::copy_from_slice(script.as_bytes()));
                            let headers = response.headers_mut();
                            headers.insert("content-type", hyper::header::HeaderValue::from_static(
                                "application/x-ns-proxy-autoconfig",
                            ));
                            headers.insert("cache-control", hyper::header::HeaderValue::from_static("no-store"));
                        } else {
                            *response.status_mut() = StatusCode::NOT_FOUND;
                        }
                        async move { Ok::<_, std::convert::Infallible>(response) }
                    });
                    let mut server = hyper::server::conn::http1::Builder::new();
                    server.keep_alive(false);
                    let task = server.serve_connection(TokioIo::new(socket), service);
                    let _ = timeout(Duration::from_secs(5), task).await;
                });
            }
            _ = clients.join_next(), if !clients.is_empty() => {}
        }
    }
}

#[cfg(windows)]
fn powershell(script: &str) -> Result<Command> {
    use base64::Engine;
    use std::os::windows::ffi::OsStringExt;
    let mut buffer = [0u16; 1024];
    // The helper also runs elevated. Resolve the system interpreter via Win32.
    let len = unsafe {
        windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW(
            buffer.as_mut_ptr(),
            buffer.len() as u32,
        )
    } as usize;
    ensure!(len > 0 && len < buffer.len(), "Windows system directory");
    let system_dir = std::path::PathBuf::from(std::ffi::OsString::from_wide(&buffer[..len]));
    let mut cmd = Command::new(system_dir.join("WindowsPowerShell/v1.0/powershell.exe"));
    cmd.current_dir(&system_dir);
    let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-EncodedCommand",
        &base64::engine::general_purpose::STANDARD.encode(bytes),
    ])
    .creation_flags(0x08000000);
    Ok(cmd)
}
#[cfg(not(target_os = "macos"))]
fn system_command(url: &str) -> Result<Command> {
    #[cfg(windows)]
    let mut cmd = powershell(include_str!("proxy_access/system-windows.ps1"))?;
    #[cfg(unix)]
    let mut cmd = {
        let mut cmd = Command::new("/bin/sh");
        #[cfg(target_os = "linux")]
        cmd.arg("-c")
            .arg(include_str!("proxy_access/system-linux.sh").replace("\r\n", "\n"));
        cmd
    };
    cmd.env("TINYSHELL_PAC", url);
    Ok(cmd)
}

#[cfg(target_os = "macos")]
async fn macos_system_helper(args: &[String]) -> Result<()> {
    use std::os::{fd::OwnedFd, unix::process::CommandExt};
    let [control, token, url] = args else {
        bail!("invalid system proxy arguments")
    };
    let uri: hyper::Uri = url.parse()?;
    let path = uri
        .path()
        .strip_prefix('/')
        .and_then(|s| s.strip_suffix(".pac"));
    ensure!(
        uri.scheme_str() == Some("http")
            && uri.host() == Some("127.0.0.1")
            && uri.port_u16().is_some_and(|p| p != 0)
            && uri.query().is_none()
            && path.is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())),
        "invalid PAC address"
    );
    let socket = privileged::connect_owner(control.parse()?, token.parse()?)
        .await?
        .into_std()?;
    socket.set_nonblocking(false)?;
    let input = OwnedFd::from(socket.try_clone()?);
    let output = OwnedFd::from(socket);
    // Replace the authorized helper so it owns the snapshot and can restore on EOF.
    Err(std::process::Command::new("/bin/sh")
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("TINYSHELL_PAC", url)
        .arg("-c")
        .arg(include_str!("proxy_access/system-macos.sh").replace("\r\n", "\n"))
        .stdin(Stdio::from(input))
        .stdout(Stdio::from(output))
        .exec()
        .into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pac_is_served_only_at_the_current_path() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let script = "function FindProxyForURL(){return 'PROXY 127.0.0.1:1234';}";
        let server = tokio::spawn(serve_pac(listener, "/active.pac".into(), script.into()));
        for (path, expected) in [("/active.pac", 200), ("/old.pac", 404)] {
            let mut client = TcpStream::connect(addr).await.unwrap();
            let request =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            client.write_all(request.as_bytes()).await.unwrap();
            let mut response = String::new();
            timeout(Duration::from_secs(5), client.read_to_string(&mut response))
                .await
                .unwrap()
                .unwrap();
            assert!(response.starts_with(&format!("HTTP/1.1 {expected} ")));
            assert_eq!(response.ends_with(script), expected == 200);
        }
        server.abort();
    }
}
