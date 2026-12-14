use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, duplex};

#[tokio::test]
async fn trusted_ssh_opens_terminal_and_forwarding_channels_without_a_writable_lock()
-> anyhow::Result<()> {
    with_test_ssh(async |ssh| {
        let terminal = ssh.channel_open_session().await?;
        let probe = ssh
            .channel_open_direct_tcpip("127.0.0.1", 2002, "127.0.0.1", 0)
            .await?;
        probe.close().await?;
        terminal.close().await?;
        Ok(())
    })
    .await
}

pub(super) async fn with_test_ssh(
    exercise: impl AsyncFnOnce(Connection) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    use super::super::ClientHandler;
    use crate::session::{config::TempWorkspace, host_key::HostKeyVerifier};
    use russh::{Channel, client, server};
    use std::{fs, sync::Arc};

    struct TestServer;

    #[async_trait::async_trait]
    impl server::Handler for TestServer {
        type Error = anyhow::Error;

        async fn auth_password(&mut self, _: &str, _: &str) -> anyhow::Result<server::Auth> {
            Ok(server::Auth::Accept)
        }

        async fn channel_open_session(
            &mut self,
            _: Channel<server::Msg>,
            _: &mut server::Session,
        ) -> anyhow::Result<bool> {
            Ok(true)
        }

        async fn channel_open_direct_tcpip(
            &mut self,
            channel: Channel<server::Msg>,
            host: &str,
            port: u32,
            _: &str,
            _: u32,
            _: &mut server::Session,
        ) -> anyhow::Result<bool> {
            if host != "127.0.0.1" || port != 2002 {
                return Ok(false);
            }
            tokio::spawn(async move {
                let (mut read, mut write) = tokio::io::split(channel.into_stream());
                let _ = tokio::io::copy(&mut read, &mut write).await;
            });
            Ok(true)
        }
    }

    let workspace =
        TempWorkspace::initialize_in(std::env::temp_dir().join("tiny-shell-host-key-tests"))?;
    let path = workspace.path().join("known_hosts");
    let key =
        russh::keys::PrivateKey::random(&mut rand::thread_rng(), ssh_key::Algorithm::Ed25519)?;
    let entry = format!("[example.test]:2002 {}\n", key.public_key().to_openssh()?);
    fs::write(&path, &entry)?;
    fs::create_dir(path.with_extension("lock"))?;
    let handler = ClientHandler {
        host_key_verifier: HostKeyVerifier::in_path("example.test", 2002, path.clone())?,
    };
    let config = Arc::new(server::Config {
        keys: vec![key],
        auth_rejection_time: Duration::ZERO,
        ..Default::default()
    });
    // Use the normal SSH handshake over an in-memory wire with no external host.
    let (local, remote) = duplex(64 * 1024);
    timeout(Duration::from_secs(10), async {
        let (_server, mut ssh) = tokio::try_join!(
            server::run_stream(config, remote, TestServer),
            client::connect_stream(Arc::new(client::Config::default()), local, handler),
        )?;
        assert!(ssh.authenticate_password("test", "test").await?);
        let ssh = Arc::new(ssh);
        exercise(ssh.clone()).await?;
        ssh.disconnect(russh::Disconnect::ByApplication, "done", "")
            .await?;
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    assert_eq!(fs::read_to_string(path)?, entry);
    Ok(())
}

async fn exchange(
    request: &[u8],
    connect: impl Fn(String, u16) -> std::future::Ready<std::io::Result<DuplexStream>>
    + Send
    + Sync
    + 'static,
) -> Vec<u8> {
    exchange_logged(request, RequestLog::default(), connect).await
}

async fn exchange_logged(
    request: &[u8],
    log: RequestLog,
    connect: impl Fn(String, u16) -> std::future::Ready<std::io::Result<DuplexStream>>
    + Send
    + Sync
    + 'static,
) -> Vec<u8> {
    let (mut browser, listener) = duplex(8192);
    let worker = tokio::spawn(serve_client(listener, log, connect));
    browser.write_all(request).await.unwrap();
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(3), browser.read_to_end(&mut response))
        .await
        .unwrap()
        .unwrap();
    drop(browser);
    worker.await.unwrap();
    response
}

#[tokio::test]
async fn logged_http_status_comes_from_origin_and_connect_refusal_is_separate() {
    let log = RequestLog::default();
    let response = exchange_logged(
        b"GET http://Service.Test:8123/private?token=do-not-store HTTP/1.1\r\nHost: unrelated.test\r\nCookie: private\r\n\r\n",
        log.clone(),
        |_, _| {
            let (stream, mut endpoint) = duplex(4096);
            tokio::spawn(async move {
                let mut received = Vec::new();
                while !received.ends_with(b"\r\n\r\n") {
                    received.push(endpoint.read_u8().await.unwrap());
                }
                endpoint.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n").await.unwrap();
            });
            std::future::ready(Ok(stream))
        },
    ).await;
    assert!(response.starts_with(b"HTTP/1.1 403"));
    let response = exchange_logged(
        b"CONNECT blocked.test:443 HTTP/1.1\r\nHost: blocked.test\r\n\r\n",
        log.clone(),
        |_, _| std::future::ready(Err(std::io::ErrorKind::PermissionDenied.into())),
    )
    .await;
    assert!(response.starts_with(b"HTTP/1.1 502"));
    let rows = log.snapshot();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].host.as_deref(), Some("service.test"));
    assert_eq!(rows[1].port, 8123);
    assert_eq!(rows[1].kind, RequestKind::Http);
    assert_eq!(rows[1].outcome, Outcome::Http(403));
    assert!(rows[1].elapsed.is_some());
    assert_eq!(rows[0].kind, RequestKind::Connect);
    assert_eq!(rows[0].outcome, Outcome::Failed);
    assert!(rows[0].time >= rows[1].time);
}

#[tokio::test]
async fn only_loopback_is_bound_and_stopping_releases_the_port_and_client_tasks() {
    let mut first = SessionProxy::bind(0, RequestLog::default()).await.unwrap();
    let addr = first.listener.local_addr().unwrap();
    assert!(addr.ip().is_loopback());
    assert!(
        SessionProxy::bind(addr.port(), RequestLog::default())
            .await
            .is_err()
    );
    let (held, mut peer) = duplex(64);
    first.clients.spawn(async move {
        let _held = held;
        std::future::pending::<bool>().await
    });
    drop(first);
    let mut byte = [0];
    assert_eq!(peer.read(&mut byte).await.unwrap(), 0);
    let second = SessionProxy::bind(addr.port(), RequestLog::default())
        .await
        .unwrap();
    assert_eq!(second.listener.local_addr().unwrap(), addr);
}

#[tokio::test]
async fn http_uses_uri_authority_and_streams_the_post_body() {
    let response = exchange(b"POST http://service.test:8123/api?q=1 HTTP/1.1\r\nHost: other.test\r\nProxy-Authorization: private\r\nConnection: x-secret\r\nX-Secret: private\r\nContent-Length: 5\r\n\r\nhello", |host, port| {
        assert_eq!((host.as_str(), port), ("service.test", 8123));
        let (stream, mut origin) = duplex(4096);
        tokio::spawn(async move {
            let mut received = Vec::new();
            while !received.ends_with(b"hello") {
                let mut buf = [0; 1024];
                let count = origin.read(&mut buf).await.unwrap();
                assert_ne!(count, 0);
                received.extend_from_slice(&buf[..count]);
            }
            let request = String::from_utf8(received).unwrap().to_ascii_lowercase();
            assert!(request.starts_with("post /api?q=1 http/1.1\r\n"));
            assert!(request.contains("host: service.test:8123\r\n"));
            assert!(!request.contains("private"));
            origin.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\ndone").await.unwrap();
        });
        std::future::ready(Ok(stream))
    }).await;
    assert!(response.ends_with(b"done"));
}

#[tokio::test]
async fn connect_preserves_early_tunnel_bytes_and_opens_ipv6_destination() {
    let response = exchange(
        b"CONNECT [::1]:443 HTTP/1.1\r\nHost: [::1]:443\r\n\r\nping",
        |host, port| {
            assert_eq!((host.as_str(), port), ("::1", 443));
            let (stream, mut origin) = duplex(4096);
            tokio::spawn(async move {
                let mut input = [0; 4];
                origin.read_exact(&mut input).await.unwrap();
                assert_eq!(&input, b"ping");
                origin.write_all(b"pong").await.unwrap();
            });
            std::future::ready(Ok(stream))
        },
    )
    .await;
    assert!(response.starts_with(b"HTTP/1.1 200"));
    assert!(response.ends_with(b"pong"));
}

#[test]
fn removes_stale_lengths_and_all_connection_nominated_headers() {
    let mut headers = HeaderMap::new();
    for (name, value) in [
        ("connection", "proxy-connection, x-first"),
        ("proxy-connection", "x-second"),
        ("x-first", "local"),
        ("x-second", "local"),
        ("transfer-encoding", "chunked"),
        ("content-length", "100"),
        ("content-type", "text/plain"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    strip_hop_headers(&mut headers);
    assert_eq!(headers.len(), 1);
    assert_eq!(headers["content-type"], "text/plain");
}

#[tokio::test]
async fn refused_forward_returns_gateway_error_and_origin_form_is_rejected() {
    for (request, status) in [
        (
            "CONNECT example.test:443 HTTP/1.1\r\nHost: example.test\r\n\r\n",
            "502",
        ),
        ("GET / HTTP/1.1\r\nHost: example.test\r\n\r\n", "400"),
    ] {
        let response = exchange(request.as_bytes(), |_, _| {
            std::future::ready(Err(std::io::ErrorKind::PermissionDenied.into()))
        })
        .await;
        assert!(String::from_utf8_lossy(&response).starts_with(&format!("HTTP/1.1 {status}")));
    }
}
