use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tracing::{info, warn};

use super::{Ctx, LocalEvent, ENDPOINT_QUEUE};
use crate::frame::Scanner;

/// Clients of a UDP server stop receiving after this long without sending.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(60);

/// Listens on `listen`; sends to every address that sent to it recently.
pub async fn server(name: String, listen: SocketAddr, ctx: Ctx) {
    let socket = loop {
        match UdpSocket::bind(listen).await {
            Ok(s) => break s,
            Err(e) => {
                warn!(endpoint = %name, %listen, error = %e, "cannot bind; retrying");
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    };
    info!(endpoint = %name, %listen, "UDP server open");
    let id = ctx.id();
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(ENDPOINT_QUEUE);
    ctx.emit(LocalEvent::Open {
        id,
        name: name.clone(),
        tx,
    })
    .await;
    let mut clients: HashMap<SocketAddr, Instant> = HashMap::new();
    let mut scanner = Scanner::new(ctx.unknown);
    let mut buf = vec![0u8; 65_536];
    loop {
        tokio::select! {
            r = socket.recv_from(&mut buf) => match r {
                Ok((n, from)) => {
                    clients.insert(from, Instant::now());
                    for frame in scanner.push_datagram(&buf[..n]) {
                        ctx.emit(LocalEvent::Frame { id, frame }).await;
                    }
                }
                Err(e) => warn!(endpoint = %name, error = %e, "receive failed"),
            },
            Some(bytes) = rx.recv() => {
                let now = Instant::now();
                clients.retain(|_, t| now.duration_since(*t) < CLIENT_TIMEOUT);
                for addr in clients.keys() {
                    let _ = socket.send_to(&bytes, addr).await;
                }
            }
        }
    }
}

/// Sends to `remote`; accepts frames from any source (a ground station
/// answers from its own port).
pub async fn client(name: String, remote: String, bind: Option<SocketAddr>, ctx: Ctx) {
    let bind = bind.unwrap_or_else(|| "0.0.0.0:0".parse().expect("literal"));
    let socket = loop {
        match UdpSocket::bind(bind).await {
            Ok(s) => break s,
            Err(e) => {
                warn!(endpoint = %name, %bind, error = %e, "cannot bind; retrying");
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    };
    info!(endpoint = %name, %remote, "UDP client open");
    let id = ctx.id();
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(ENDPOINT_QUEUE);
    ctx.emit(LocalEvent::Open {
        id,
        name: name.clone(),
        tx,
    })
    .await;
    let mut scanner = Scanner::new(ctx.unknown);
    let mut buf = vec![0u8; 65_536];
    let mut resolved: Option<(SocketAddr, Instant)> = None;
    loop {
        tokio::select! {
            r = socket.recv_from(&mut buf) => {
                if let Ok((n, _)) = r {
                    for frame in scanner.push_datagram(&buf[..n]) {
                        ctx.emit(LocalEvent::Frame { id, frame }).await;
                    }
                }
            }
            Some(bytes) = rx.recv() => {
                // Re-resolve host names every 30 s.
                let stale = resolved.is_none_or(|(_, t)| t.elapsed() > Duration::from_secs(30));
                if stale {
                    if let Ok(mut addrs) = tokio::net::lookup_host(remote.as_str()).await {
                        if let Some(a) = addrs.next() {
                            resolved = Some((a, Instant::now()));
                        }
                    }
                }
                if let Some((addr, _)) = resolved {
                    let _ = socket.send_to(&bytes, addr).await;
                }
            }
        }
    }
}
