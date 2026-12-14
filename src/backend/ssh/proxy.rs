//! Loopback HTTP and SOCKS listeners owned by an independent SSH connection.
use std::{convert::Infallible, future::Future, net::Ipv4Addr, time::Duration};

use http_body_util::{Either, Empty};
use hyper::{
    HeaderMap, Method, Request, Response, StatusCode, Uri, Version,
    body::{Bytes, Incoming},
    client::conn::http1 as client_http,
    header::{CONNECTION, HOST, HeaderName, HeaderValue},
    server::conn::http1 as server_http,
    service::service_fn,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt, copy_bidirectional},
    net::TcpListener,
    sync::Mutex,
    task::JoinSet,
    time::timeout,
};

use super::Connection;
use activity::{Outcome, RequestKind, RequestLog};
pub(crate) mod activity;
mod socks;
mod worker;
pub(crate) use worker::{Access, Protocol, StartOptions, State, Worker};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_CLIENTS: usize = 64;

struct SessionProxy {
    listener: TcpListener,
    clients: JoinSet<bool>,
    requests: RequestLog,
}

impl SessionProxy {
    async fn bind(port: u16, requests: RequestLog) -> std::io::Result<Self> {
        Ok(Self {
            listener: TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?,
            clients: JoinSet::new(),
            requests,
        })
    }
    pub(super) async fn next(
        &mut self,
        handle: &Connection,
        protocol: Protocol,
    ) -> std::io::Result<bool> {
        let listener = &self.listener;
        tokio::select! {
            accepted = listener.accept(), if self.clients.len() < MAX_CLIENTS => {
                let (socket, peer) = accepted?;
                let handle = handle.clone();
                let requests = self.requests.clone();
                self.clients.spawn(async move {
                    let connect = move |host, port| {
                        let handle = handle.clone();
                        async move {
                            let channel = handle.channel_open_direct_tcpip(
                                host, u32::from(port), peer.ip().to_string(), u32::from(peer.port()),
                            ).await?;
                            Ok::<_, russh::Error>(channel.into_stream())
                        }
                    };
                    match protocol {
                        Protocol::Http => serve_client(socket, requests, connect).await,
                        Protocol::Socks5 => socks::serve(socket, requests, connect).await,
                    }
                });
            }
            result = self.clients.join_next(), if !self.clients.is_empty() => {
                if matches!(result, Some(Ok(true))) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

type ProxyBody = Either<Incoming, Empty<Bytes>>;

fn empty(status: StatusCode) -> Response<ProxyBody> {
    let mut response = Response::new(Either::Right(Empty::new()));
    *response.status_mut() = status;
    response
}

fn destination(method: &Method, uri: &Uri) -> Option<(String, u16)> {
    let tunnel = method == Method::CONNECT;
    if tunnel {
        if uri.scheme().is_some() || uri.path_and_query().is_some() {
            return None;
        }
    } else if uri.scheme_str() != Some("http") {
        return None;
    }
    let authority = uri.authority()?;
    if authority.as_str().contains('@') || authority.host().is_empty() {
        return None;
    }
    let suffix = authority.as_str().strip_prefix(authority.host())?;
    let port = if suffix.is_empty() && !tunnel {
        80
    } else {
        suffix
            .strip_prefix(':')?
            .parse::<u16>()
            .ok()
            .filter(|p| *p != 0)?
    };
    let host = authority
        .host()
        .trim_start_matches('[')
        .trim_end_matches(']');
    Some((host.to_owned(), port))
}

fn strip_hop_headers(headers: &mut HeaderMap) {
    // Hyper decodes transfer framing. A stale length must not be reused when
    // the next hop serializes that body with fresh framing.
    if headers.contains_key("transfer-encoding") {
        headers.remove("content-length");
    }
    // Connection can name additional private headers on either hop.
    let names = ["connection", "proxy-connection"]
        .into_iter()
        .flat_map(|header| headers.get_all(header).iter())
        .flat_map(|value| value.as_bytes().split(|byte| *byte == b','))
        .filter_map(|name| HeaderName::from_bytes(name.trim_ascii()).ok())
        .collect::<Vec<_>>();
    for name in names {
        headers.remove(name);
    }
    for name in [
        "connection",
        "proxy-connection",
        "keep-alive",
        "proxy-authorization",
        "proxy-authenticate",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ] {
        headers.remove(name);
    }
}

async fn forward_http<S>(
    mut request: Request<Incoming>,
    upstream: S,
    drivers: &Mutex<JoinSet<()>>,
) -> Option<Response<ProxyBody>>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let host = HeaderValue::from_str(request.uri().authority()?.as_str()).ok()?;
    let path = request
        .uri()
        .path_and_query()
        .map_or("/", |value| value.as_str());
    let origin_uri = if path.starts_with('?') {
        format!("/{path}").parse().ok()?
    } else {
        path.parse().ok()?
    };
    *request.uri_mut() = origin_uri;
    *request.version_mut() = Version::HTTP_11;
    strip_hop_headers(request.headers_mut());
    request.headers_mut().insert(HOST, host);
    request
        .headers_mut()
        .insert(CONNECTION, HeaderValue::from_static("close"));
    let (mut sender, connection) = client_http::handshake(TokioIo::new(upstream)).await.ok()?;
    drivers.lock().await.spawn(async move {
        let _ = connection.await;
    });
    let mut response = sender.send_request(request).await.ok()?;
    if response.status() == StatusCode::SWITCHING_PROTOCOLS {
        return None;
    }
    strip_hop_headers(response.headers_mut());
    Some(response.map(Either::Left))
}

async fn serve_client<I, S, F, E>(
    socket: I,
    requests: RequestLog,
    connect: impl Fn(String, u16) -> F + Send + Sync,
) -> bool
where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    F: Future<Output = Result<S, E>> + Send,
{
    let tunnel = Mutex::new(None);
    let drivers = Mutex::new(JoinSet::new());
    let failed = std::sync::atomic::AtomicBool::new(false);
    let service = service_fn(|request: Request<Incoming>| async {
        let response = if let Some((host, port)) = destination(request.method(), request.uri()) {
            let kind = if request.method() == Method::CONNECT {
                RequestKind::Connect
            } else {
                RequestKind::Http
            };
            let mut entry = requests.begin(kind, &host, port);
            match timeout(CONNECT_TIMEOUT, connect(host, port)).await {
                Ok(Ok(stream)) if kind == RequestKind::Connect => {
                    entry.connected();
                    *tunnel.lock().await = Some((stream, entry));
                    empty(StatusCode::OK)
                }
                Ok(Ok(stream)) => match forward_http(request, stream, &drivers).await {
                    Some(response) => {
                        entry.finish(Outcome::Http(response.status().as_u16()));
                        response
                    }
                    None => {
                        entry.finish(Outcome::Failed);
                        empty(StatusCode::BAD_GATEWAY)
                    }
                },
                Ok(Err(_)) => {
                    entry.finish(Outcome::Failed);
                    empty(StatusCode::BAD_GATEWAY)
                }
                Err(_) => {
                    entry.finish(Outcome::TimedOut);
                    empty(StatusCode::GATEWAY_TIMEOUT)
                }
            }
        } else {
            empty(StatusCode::BAD_REQUEST)
        };
        if response.status().is_server_error() && matches!(response.body(), Either::Right(_)) {
            failed.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        Ok::<_, Infallible>(response)
    });
    // Handle exactly one proxy request per socket. Hyper owns HTTP framing on
    // both hops; CONNECT takes over only after the success response is flushed.
    let parts = server_http::Builder::new()
        .keep_alive(false)
        .half_close(true)
        .timer(TokioTimer::new())
        .header_read_timeout(Duration::from_secs(15))
        .serve_connection(TokioIo::new(socket), service)
        .without_shutdown()
        .await;
    let upstream = tunnel.lock().await.take();
    if let Some((mut stream, entry)) = upstream {
        let completed = if let Ok(parts) = parts {
            let mut socket = parts.io.into_inner();
            stream.write_all(&parts.read_buf).await.is_ok()
                && copy_bidirectional(&mut socket, &mut stream).await.is_ok()
        } else {
            false
        };
        entry.finish(if completed {
            Outcome::Completed
        } else {
            Outcome::Failed
        });
    }
    failed.load(std::sync::atomic::Ordering::Relaxed)
}

#[cfg(test)]
mod tests;
