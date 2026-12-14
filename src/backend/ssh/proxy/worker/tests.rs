use super::*;
use crate::session::config::TempWorkspace;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::{mpsc, oneshot},
};

fn test_worker() -> Worker {
    let (state, _) = watch::channel(State::Testing);
    Worker {
        state,
        cancel: CancellationToken::new(),
    }
}

#[test]
fn cancelling_an_initial_test_does_not_allow_starting_without_a_result() {
    assert_eq!(State::Testing.after_exit(Ok(())), State::Idle);
    assert!(!State::Testing.after_exit(Ok(())).can_start());
    let finished = State::Stopping.after_exit(Ok(()));
    assert_eq!(finished, State::Stopped);
    assert!(finished.can_start());
    assert!(
        !State::Stopping
            .after_exit(Err(anyhow!("restore failed")))
            .can_start()
    );
}

#[tokio::test]
async fn restart_rechecks_forwarding_and_releases_the_same_port_on_each_stop() -> Result<()> {
    let workspace =
        TempWorkspace::initialize_in(std::env::temp_dir().join("tiny-shell-net-tests"))?;
    let path = workspace.path().join("sessions.network.lock");
    let requests = RequestLog::default();
    let port = SessionProxy::bind(0, RequestLog::default())
        .await?
        .listener
        .local_addr()?
        .port();
    for access in [
        Access::Manual,
        Access::System,
        Access::System,
        Access::Tun,
        Access::Tun,
    ] {
        super::super::tests::with_test_ssh(async |ssh| {
            let worker = test_worker();
            let options = StartOptions {
                protocol: Protocol::Http,
                port,
                access,
            };
            worker.state.send_replace(State::testing(Some(options)));
            let mut states = worker.state.subscribe();
            let controller = run_connected(
                ssh,
                ("127.0.0.1".into(), 2002),
                &path,
                &worker.state,
                &worker.cancel,
                requests.clone(),
                |mode, protocol, bound| {
                    assert_eq!((mode, protocol, bound), (access, Protocol::Http, port));
                    std::future::ready(Ok(NetworkLease::default()))
                },
            );
            let exercise = async {
                assert_eq!(running(&mut states, access, false).await, port);
                assert!(
                    SessionProxy::bind(port, RequestLog::default())
                        .await
                        .is_err()
                );
                let mut client = connect(port, Protocol::Http).await?;
                echo(&mut client).await?;
                client.shutdown().await?;
                worker.stop();
                Ok::<_, anyhow::Error>(())
            };
            tokio::try_join!(controller, exercise)?;
            assert_eq!(worker.state().after_exit(Ok(())), State::Stopped);
            assert!(lock_network(&path).is_ok());
            Ok(())
        })
        .await?;
    }
    assert!(
        SessionProxy::bind(port, RequestLog::default())
            .await
            .is_ok()
    );
    assert_eq!(
        requests.snapshot().len(),
        5,
        "retain real client requests across restarts without recording probes"
    );
    Ok(())
}

#[tokio::test]
async fn restart_does_not_activate_network_settings_after_a_failed_probe() -> Result<()> {
    super::super::tests::with_test_ssh(async |ssh| {
        let worker = test_worker();
        let workspace =
            TempWorkspace::initialize_in(std::env::temp_dir().join("tiny-shell-net-tests"))?;
        let path = workspace.path().join("sessions.network.lock");
        worker.state.send_replace(State::testing(Some(StartOptions {
            protocol: Protocol::Socks5,
            port: 0,
            access: Access::Tun,
        })));
        let outcome = run_connected(
            ssh,
            ("rejected.test".into(), 2002),
            &path,
            &worker.state,
            &worker.cancel,
            RequestLog::default(),
            |_, _, _| {
                std::future::ready::<Result<NetworkLease>>(Err(anyhow!("unexpected activation")))
            },
        )
        .await;
        assert!(outcome.is_err());
        assert!(!path.exists());
        assert!(matches!(
            worker.state().after_exit(outcome),
            State::Failed(_)
        ));
        Ok(())
    })
    .await
}

async fn running(states: &mut watch::Receiver<State>, expected: Access, failed: bool) -> u16 {
    let state = states
        .wait_for(|s| matches!(s, State::Running { .. }))
        .await
        .unwrap();
    let State::Running {
        port,
        access,
        access_error,
        ..
    } = &*state
    else {
        unreachable!()
    };
    assert_eq!(*access, expected);
    assert_eq!(access_error.is_some(), failed);
    *port
}

async fn connect(port: u16, protocol: Protocol) -> Result<TcpStream> {
    let mut socket = TcpStream::connect(("127.0.0.1", port)).await?;
    match protocol {
        Protocol::Http => {
            socket
                .write_all(b"CONNECT 127.0.0.1:2002 HTTP/1.1\r\nHost: 127.0.0.1:2002\r\n\r\n")
                .await?;
            let mut response = Vec::new();
            while !response.ends_with(b"\r\n\r\n") && response.len() < 4096 {
                response.push(socket.read_u8().await?);
            }
            assert!(response.starts_with(b"HTTP/1.1 200"));
        }
        Protocol::Socks5 => {
            socket
                .write_all(&[5, 1, 0, 5, 1, 0, 1, 127, 0, 0, 1, 7, 210])
                .await?;
            let mut response = [0; 12];
            socket.read_exact(&mut response).await?;
            assert_eq!(&response[..4], &[5, 0, 5, 0]);
        }
    }
    Ok(socket)
}

async fn echo(client: &mut TcpStream) -> Result<()> {
    client.write_all(b"still open").await?;
    let mut data = [0; 10];
    client.read_exact(&mut data).await?;
    assert_eq!(&data, b"still open");
    Ok(())
}

#[tokio::test]
async fn live_switch_preserves_ssh_port_and_clients_and_recovers_after_denial() -> Result<()> {
    for protocol in [Protocol::Http, Protocol::Socks5] {
        super::super::tests::with_test_ssh(async |ssh| {
            let workspace =
                TempWorkspace::initialize_in(std::env::temp_dir().join("tiny-shell-net-tests"))?;
            let path = workspace.path().join("sessions.network.lock");
            let worker = test_worker();
            let mut states = worker.state.subscribe();
            // Only replace the side effect that would change the user's network.
            let (requests, mut pending) = mpsc::unbounded_channel();
            let traffic = RequestLog::default();
            let controller = run_connected(
                ssh,
                ("127.0.0.1".into(), 2002),
                &path,
                &worker.state,
                &worker.cancel,
                traffic.clone(),
                |mode, scheme, port| {
                    let (reply, wait) = oneshot::channel();
                    if mode == Access::Manual {
                        assert!(reply.send(Ok(NetworkLease::default())).is_ok());
                    } else {
                        assert!(requests.send((mode, scheme, port, reply)).is_ok());
                    }
                    async move { wait.await? }
                },
            );
            let exercise = async {
                let options = StartOptions {
                    protocol,
                    port: 0,
                    access: Access::Manual,
                };
                assert!(!worker.start(options));
                let _ = states.wait_for(|s| *s == State::Ready).await?;
                assert!(worker.start(options));
                assert!(!worker.start(options));
                let port = running(&mut states, Access::Manual, false).await;
                assert_ne!(port, 0);
                assert!(!path.exists());
                let mut client = connect(port, protocol).await?;
                echo(&mut client).await?;
                let snapshot = traffic.snapshot();
                assert_eq!(snapshot.len(), 1);
                assert_eq!(snapshot[0].host.as_deref(), Some("127.0.0.1"));
                assert_eq!(snapshot[0].port, 2002);
                assert_eq!(snapshot[0].outcome, super::super::Outcome::Connected);
                assert_eq!(
                    snapshot[0].kind,
                    match protocol {
                        Protocol::Http => super::super::RequestKind::Connect,
                        Protocol::Socks5 => super::super::RequestKind::Socks5,
                    }
                );
                for (target, deny) in [
                    (Access::System, false),
                    (Access::Tun, true),
                    (Access::Tun, false),
                ] {
                    assert!(worker.switch_access(target));
                    assert!(!worker.switch_access(Access::Manual));
                    let (mode, scheme, endpoint, reply) = pending.recv().await.unwrap();
                    assert_eq!((mode, scheme, endpoint), (target, protocol, port));
                    assert!(lock_network(&path).is_err());
                    echo(&mut client).await?;
                    echo(&mut connect(port, protocol).await?).await?;
                    let result = if deny {
                        Err(anyhow!("authorization declined"))
                    } else {
                        Ok(NetworkLease::default())
                    };
                    assert!(reply.send(result).is_ok());
                    let expected = if deny { Access::Manual } else { target };
                    assert_eq!(running(&mut states, expected, deny).await, port);
                    assert_eq!(lock_network(&path).is_ok(), deny);
                    echo(&mut client).await?;
                }
                assert!(worker.switch_access(Access::Manual));
                assert_eq!(running(&mut states, Access::Manual, false).await, port);
                let other = lock_network(&path)?;
                assert!(worker.switch_access(Access::System));
                assert_eq!(running(&mut states, Access::Manual, true).await, port);
                assert!(pending.try_recv().is_err());
                echo(&mut client).await?;
                drop(other);
                worker.stop();
                assert!(!worker.switch_access(Access::System));
                Ok::<_, anyhow::Error>(())
            };
            tokio::try_join!(exercise, controller)?;
            assert_eq!(worker.state(), State::Stopping);
            Ok(())
        })
        .await?;
    }
    Ok(())
}
