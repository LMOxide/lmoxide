//! Shared TCP plumbing: accept loop and a framed RPC connection.

use std::{future::Future, net::SocketAddr, sync::Arc};

use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use lmoxide_net::{Endpoint, Frame, FrameCodec, Rpc, proto::ProtoEndpoint};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::codec::Framed;
use tracing::{Instrument, debug, info, info_span, warn};

use crate::Config;

/// Largest frame accepted from a client (the length prefix makes the codec reserve it).
const MAX_CLIENT_FRAME: usize = 1024 * 1024;

/// How long a connection may stay unauthenticated (from connecting, not per frame).
const AUTH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Frames an unauthenticated connection may send (a login takes two or three).
const MAX_PRE_AUTH_FRAMES: u32 = 16;

/// Bytes of a client's data written into a log line, at most (the rest is only counted).
pub const LOGGED_BYTES: usize = 64;

pub struct Conn {
    framed: Framed<TcpStream, FrameCodec>,
    pub peer: SocketAddr,
    /// Set by the handler once the client proved who it is; until then it has
    /// [`AUTH_TIMEOUT`] from connecting and [`MAX_PRE_AUTH_FRAMES`] frames.
    pub authenticated: bool,
    auth_deadline: tokio::time::Instant,
    pre_auth_frames: u32,
    /// Our endpoint, used as the caller in outgoing RPCs.
    pub local: Endpoint,
    /// The client's endpoint as it identified itself (caller of its last RPC).
    pub remote: Option<ProtoEndpoint>,
}

impl Conn {
    fn new(sock: TcpStream, peer: SocketAddr) -> Self {
        Conn {
            framed: Framed::new(sock, FrameCodec::new(MAX_CLIENT_FRAME)),
            peer,
            authenticated: false,
            auth_deadline: tokio::time::Instant::now() + AUTH_TIMEOUT,
            pre_auth_frames: 0,
            local: Endpoint::UniverseAgent,
            remote: None,
        }
    }

    /// Next RPC from the client, or `None` on disconnect.
    pub async fn recv(&mut self) -> anyhow::Result<Option<Rpc>> {
        let body = loop {
            let next = if self.authenticated {
                self.framed.next().await
            } else {
                let next = tokio::time::timeout_at(self.auth_deadline, self.framed.next())
                    .await
                    .map_err(|_| anyhow::anyhow!("no authentication within {AUTH_TIMEOUT:?}"))?;
                self.pre_auth_frames += 1;
                anyhow::ensure!(self.pre_auth_frames <= MAX_PRE_AUTH_FRAMES, "more than {MAX_PRE_AUTH_FRAMES} frames without authenticating");
                next
            };
            match next.transpose()? {
                None => return Ok(None),
                Some(Frame::Rpc(body)) => break body,
                Some(Frame::Flagged(raw)) => {
                    warn!(len = raw.len(), hex = %hex_head(&raw), "control frame (bit 31 set), ignored");
                }
            }
        };
        debug!(len = body.len(), hex = %hex(&body), "frame in");
        let rpc = Rpc::decode(body)?;
        info!(
            caller = ?rpc.header.caller_id,
            args = rpc.args.len(),
            "<- {}",
            rpc.describe()
        );
        self.remote = Some(rpc.header.caller_id);
        Ok(Some(rpc))
    }

    /// Calls `method` on the client's `target` endpoint.
    pub async fn send(&mut self, target: Endpoint, method: u32, args: Bytes) -> anyhow::Result<()> {
        self.send_as(None, target, method, args).await
    }

    /// Like [`Conn::send`], identifying our endpoint with `caller_instance` (some handlers
    /// check it, e.g. `AckAuthenticate` requires it to equal the player instance).
    pub async fn send_as(
        &mut self,
        caller_instance: Option<u32>,
        target: Endpoint,
        method: u32,
        args: Bytes,
    ) -> anyhow::Result<()> {
        let instance = self.remote.and_then(|r| r.instance);
        let rpc = Rpc::new(self.local.proto(caller_instance), target.proto(instance), method, args);
        info!(args = rpc.args.len(), "-> {}", rpc.describe());
        let body = rpc.encode();
        debug!(hex = %hex(&body), "frame out");
        self.framed.send(Frame::Rpc(body)).await?;
        Ok(())
    }
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// [`hex`] of at most [`LOGGED_BYTES`] of `b`, for log lines about what a client sent.
pub fn hex_head(b: &[u8]) -> String {
    hex(&b[..b.len().min(LOGGED_BYTES)])
}

/// At most [`LOGGED_BYTES`] characters of a client-sent string, for log lines.
pub fn text_head(s: &str) -> &str {
    s.char_indices().nth(LOGGED_BYTES).map_or(s, |(i, _)| &s[..i])
}

/// Binds `addr`, or takes over a listening socket inherited for its port: LMOXIDE_LISTEN_FDS =
/// "port:fd,..." (tools/keep-listening.py holds the sockets across server restarts, so a client
/// reconnecting meanwhile waits in the backlog instead of being refused).
pub async fn bind(addr: SocketAddr) -> anyhow::Result<TcpListener> {
    let inherited = std::env::var("LMOXIDE_LISTEN_FDS").ok().and_then(|v| {
        v.split(',').filter_map(|e| e.split_once(':')).find(|(port, _)| port.parse() == Ok(addr.port())).and_then(|(_, fd)| fd.parse::<i32>().ok())
    });
    match inherited {
        Some(fd) => {
            use std::os::fd::FromRawFd;
            // SAFETY: the supervisor passed this fd as an open listening socket for this port,
            // and nothing else in the process uses it
            let std = unsafe { std::net::TcpListener::from_raw_fd(fd) };
            std.set_nonblocking(true)?;
            info!(port = addr.port(), fd, "using the inherited listening socket");
            Ok(TcpListener::from_std(std)?)
        }
        None => Ok(TcpListener::bind(addr).await?),
    }
}

pub async fn listen<F, Fut>(
    name: &'static str,
    addr: SocketAddr,
    cfg: Arc<Config>,
    handler: F,
) -> anyhow::Result<()>
where
    F: Fn(Conn, Arc<Config>) -> Fut + Copy + Send + 'static,
    Fut: Future<Output = anyhow::Result<()>> + Send,
{
    let listener = bind(addr).await?;
    info!("{name} listening on {addr}");
    loop {
        let (mut sock, proxy) = match listener.accept().await {
            Ok(a) => a,
            Err(e) => {
                // e.g. out of file descriptors: keep listening
                warn!("{name}: accept failed: {e}");
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                continue;
            }
        };
        let cfg = cfg.clone();
        tokio::spawn(async move {
            // the player's address: from a trusted TCP proxy's PROXY header (proxy.rs)
            let peer = match crate::proxy::client_addr(&mut sock, proxy, &cfg.proxy_protocol_from).await {
                Ok(peer) => peer,
                Err(e) => {
                    warn!(%proxy, "{name}: {e:#}; closed");
                    return;
                }
            };
            let Some(guard) = crate::security::connection(peer.ip(), cfg.max_connections_per_ip) else {
                warn!(%peer, "{name}: too many connections from this address, refused");
                return;
            };
            let span = info_span!("conn", %name, %peer);
            async move {
                let _guard = guard;
                info!("connected");
                sock.set_nodelay(true).ok();
                let conn = Conn::new(sock, peer);
                match handler(conn, cfg).await {
                    Ok(()) => info!("disconnected"),
                    Err(e) => warn!("connection error: {e:#}"),
                }
            }
            .instrument(span)
            .await
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A connected pair: the server's [`Conn`] and the client's framed socket.
    async fn pair() -> (Conn, Framed<TcpStream, FrameCodec>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (sock, peer) = listener.accept().await.unwrap();
        (Conn::new(sock, peer), Framed::new(client, FrameCodec::new(MAX_CLIENT_FRAME)))
    }

    #[tokio::test(start_paused = true)]
    async fn the_auth_deadline_counts_from_connecting() {
        let (mut conn, mut client) = pair().await;
        let started = tokio::time::Instant::now();
        let sender = tokio::spawn(async move {
            // a control frame every 20 s, which never makes recv return
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(20)).await;
                if client.send(Frame::Flagged(Bytes::from_static(b"keepalive"))).await.is_err() {
                    break;
                }
            }
        });
        assert!(conn.recv().await.is_err());
        assert!(started.elapsed() < std::time::Duration::from_secs(31));
        sender.abort();
    }

    #[tokio::test]
    async fn too_many_frames_before_authenticating() {
        let (mut conn, mut client) = pair().await;
        for _ in 0..=MAX_PRE_AUTH_FRAMES {
            client.send(Frame::Flagged(Bytes::from_static(b"x"))).await.unwrap();
        }
        let e = conn.recv().await.unwrap_err();
        assert!(e.to_string().contains("without authenticating"), "{e}");
    }

    /// A login (a few RPCs, then authenticated) goes through as before, and once authenticated
    /// a connection has neither the frame limit nor the deadline.
    #[tokio::test(start_paused = true)]
    async fn logged_in_connections_are_not_limited() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client_sock = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (sock, peer) = listener.accept().await.unwrap();
        let (mut conn, mut client) = (Conn::new(sock, peer), Conn::new(client_sock, listener.local_addr().unwrap()));
        for _ in 0..3 {
            client.send(Endpoint::UniverseAgent, 1, Bytes::from_static(b"login")).await.unwrap();
            assert_eq!(conn.recv().await.unwrap().unwrap().args, Bytes::from_static(b"login"));
        }
        conn.authenticated = true;
        tokio::time::advance(AUTH_TIMEOUT * 2).await;
        for _ in 0..MAX_PRE_AUTH_FRAMES * 2 {
            client.send(Endpoint::UniverseAgent, 1, Bytes::new()).await.unwrap();
            assert!(conn.recv().await.unwrap().is_some());
        }
    }

    #[test]
    fn log_heads_are_short() {
        assert_eq!(hex_head(&[0xab; 1000]).len(), 2 * LOGGED_BYTES);
        assert_eq!(text_head(&"é".repeat(1000)).chars().count(), LOGGED_BYTES);
        assert_eq!(text_head("short"), "short");
        // short ones are logged whole
        assert_eq!(hex_head(&[0xab, 0xcd]), "abcd");
        assert_eq!(text_head(&"x".repeat(LOGGED_BYTES)).len(), LOGGED_BYTES);
    }
}
