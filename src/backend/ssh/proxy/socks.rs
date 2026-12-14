//! RFC 1928 CONNECT, with destination names resolved by the SSH server.
use super::*;
use std::net::{Ipv4Addr, Ipv6Addr};
use tokio::io::AsyncReadExt;

async fn negotiate<I: AsyncRead + AsyncWrite + Unpin>(
    io: &mut I,
) -> std::io::Result<Option<(String, u16)>> {
    if io.read_u8().await? != 5 {
        return Ok(None);
    }
    let mut methods = vec![0; usize::from(io.read_u8().await?)];
    io.read_exact(&mut methods).await?;
    if !methods.contains(&0) {
        io.write_all(&[5, 255]).await?;
        return Ok(None);
    }
    io.write_all(&[5, 0]).await?;
    let mut head = [0; 4];
    io.read_exact(&mut head).await?;
    if head[0] != 5 || head[2] != 0 {
        return Ok(None);
    }
    if head[1] != 1 {
        reply(io, 7).await?;
        return Ok(None);
    }
    let host = match head[3] {
        1 => Ipv4Addr::from(io.read_u32().await?).to_string(),
        4 => Ipv6Addr::from(io.read_u128().await?).to_string(),
        3 => {
            let mut name = vec![0; usize::from(io.read_u8().await?)];
            io.read_exact(&mut name).await?;
            if name.is_empty() || !name.iter().all(u8::is_ascii_graphic) {
                reply(io, 8).await?;
                return Ok(None);
            }
            String::from_utf8(name).map_err(std::io::Error::other)?
        }
        _ => {
            reply(io, 8).await?;
            return Ok(None);
        }
    };
    Ok(Some((host, io.read_u16().await?)))
}

async fn reply(io: &mut (impl AsyncWrite + Unpin), code: u8) -> std::io::Result<()> {
    io.write_all(&[5, code, 0, 1, 0, 0, 0, 0, 0, 0]).await
}

pub(super) async fn serve<I, S, F, E>(
    mut io: I,
    requests: RequestLog,
    connect: impl FnOnce(String, u16) -> F,
) -> bool
where
    I: AsyncRead + AsyncWrite + Unpin,
    S: AsyncRead + AsyncWrite + Unpin,
    F: Future<Output = Result<S, E>>,
{
    let Ok(Ok(Some((host, port)))) = timeout(CONNECT_TIMEOUT, negotiate(&mut io)).await else {
        return false;
    };
    let mut entry = requests.begin(RequestKind::Socks5, &host, port);
    let upstream = timeout(CONNECT_TIMEOUT, connect(host, port)).await;
    let Ok(Ok(mut stream)) = upstream else {
        entry.finish(if upstream.is_err() {
            Outcome::TimedOut
        } else {
            Outcome::Failed
        });
        let _ = reply(&mut io, 4).await;
        return true;
    };
    entry.connected();
    let completed =
        reply(&mut io, 0).await.is_ok() && copy_bidirectional(&mut io, &mut stream).await.is_ok();
    entry.finish(if completed {
        Outcome::Completed
    } else {
        Outcome::Failed
    });
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn records_the_requested_domain_when_forwarding_is_refused() {
        let log = RequestLog::default();
        let (mut client, server) = tokio::io::duplex(128);
        client
            .write_all(b"\x05\x01\x00\x05\x01\x00\x03\x10Api.Example.test\x01\xbb")
            .await
            .unwrap();
        let refused = serve(server, log.clone(), |host, port| async move {
            assert_eq!((host.as_str(), port), ("Api.Example.test", 443));
            Err::<tokio::io::DuplexStream, _>(())
        })
        .await;
        assert!(refused);
        let rows = log.snapshot();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].kind, RequestKind::Socks5);
        assert_eq!(rows[0].host.as_deref(), Some("api.example.test"));
        assert_eq!(rows[0].port, 443);
        assert_eq!(rows[0].outcome, Outcome::Failed);
    }

    #[tokio::test]
    async fn negotiates_remote_name_and_rejects_udp() {
        for command in [1, 3] {
            let (mut client, mut server) = tokio::io::duplex(128);
            client
                .write_all(&[5, 1, 0, 5, command, 0, 3, 3, b'w', b'e', b'b', 1, 187])
                .await
                .unwrap();
            let target = negotiate(&mut server).await.unwrap();
            let mut greeting = [0; 2];
            client.read_exact(&mut greeting).await.unwrap();
            assert_eq!(greeting, [5, 0]);
            if command == 1 {
                assert_eq!(target, Some(("web".into(), 443)));
            } else {
                assert!(target.is_none());
                let mut response = [0; 10];
                client.read_exact(&mut response).await.unwrap();
                assert_eq!(response[1], 7);
            }
        }
    }
}
