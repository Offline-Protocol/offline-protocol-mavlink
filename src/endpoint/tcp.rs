// SPDX-License-Identifier: AGPL-3.0-only
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use super::{Ctx, LocalEvent, ENDPOINT_QUEUE};
use crate::frame::Scanner;

async fn pump(name: &str, id: u32, socket: TcpStream, ctx: &Ctx) {
    let _ = socket.set_nodelay(true);
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(ENDPOINT_QUEUE);
    ctx.emit(LocalEvent::Open {
        id,
        name: name.to_string(),
        tx,
    })
    .await;
    let (mut rd, mut wr) = socket.into_split();
    let mut scanner = Scanner::new(ctx.unknown);
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        tokio::select! {
            r = rd.read(&mut buf) => match r {
                Ok(0) => {
                    debug!(endpoint = %name, "TCP peer closed the connection");
                    break;
                }
                Err(e) => {
                    warn!(endpoint = %name, error = %e, "TCP read failed");
                    break;
                }
                Ok(n) => {
                    for frame in scanner.push(&buf[..n]) {
                        ctx.emit(LocalEvent::Frame { id, frame }).await;
                    }
                }
            },
            Some(bytes) = rx.recv() => {
                if let Err(e) = wr.write_all(&bytes).await {
                    warn!(endpoint = %name, error = %e, "TCP write failed");
                    break;
                }
            }
        }
    }
    ctx.emit(LocalEvent::Closed { id }).await;
}

/// Most clients a TCP server holds at once; more are refused.
pub const MAX_TCP_CLIENTS: usize = 16;

/// Accepts clients; each is its own endpoint.
pub async fn server(name: String, listen: SocketAddr, ctx: Ctx) {
    let listener = loop {
        match TcpListener::bind(listen).await {
            Ok(l) => break l,
            Err(e) => {
                warn!(endpoint = %name, %listen, error = %e, "cannot bind; retrying");
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    };
    info!(endpoint = %name, %listen, "TCP server open");
    let open = Arc::new(AtomicUsize::new(0));
    loop {
        match listener.accept().await {
            Ok((socket, remote)) => {
                if open.fetch_add(1, Ordering::SeqCst) >= MAX_TCP_CLIENTS {
                    open.fetch_sub(1, Ordering::SeqCst);
                    warn!(endpoint = %name, %remote, max = MAX_TCP_CLIENTS, "TCP client refused: too many clients");
                    drop(socket);
                    continue;
                }
                let ctx = ctx.clone();
                let open = Arc::clone(&open);
                let client = format!("{name}/{remote}");
                tokio::spawn(async move {
                    let id = ctx.id();
                    info!(endpoint = %client, "TCP client connected");
                    pump(&client, id, socket, &ctx).await;
                    open.fetch_sub(1, Ordering::SeqCst);
                    info!(endpoint = %client, "TCP client left");
                });
            }
            Err(e) => {
                warn!(endpoint = %name, error = %e, "accept failed");
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }
}

/// Connects to `remote`, reconnecting every 2 s while it is down.
pub async fn client(name: String, remote: String, ctx: Ctx) {
    let id = ctx.id();
    let mut failures = 0u32;
    loop {
        let attempt =
            tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(remote.as_str())).await;
        match attempt {
            Ok(Ok(socket)) => {
                failures = 0;
                info!(endpoint = %name, %remote, "TCP connected");
                pump(&name, id, socket, &ctx).await;
                warn!(endpoint = %name, %remote, "TCP connection lost; reconnecting");
            }
            Ok(Err(e)) => {
                failures += 1;
                if failures == 1 || failures.is_multiple_of(15) {
                    warn!(endpoint = %name, %remote, error = %e, attempts = failures, "TCP connect failed; retrying every 2 s");
                }
            }
            Err(_) => {
                failures += 1;
                warn!(endpoint = %name, %remote, "TCP connect timed out; retrying");
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::UnknownPolicy;

    async fn next_open_or_closed(rx: &mut mpsc::Receiver<LocalEvent>) -> Option<bool> {
        loop {
            match tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
                Ok(Some(LocalEvent::Open { .. })) => return Some(true),
                Ok(Some(LocalEvent::Closed { .. })) => return Some(false),
                Ok(Some(_)) => continue,
                Ok(None) | Err(_) => return None,
            }
        }
    }

    async fn is_closed_by_server(s: &mut TcpStream) -> bool {
        let mut b = [0u8; 1];
        matches!(
            tokio::time::timeout(Duration::from_secs(2), s.read(&mut b)).await,
            Ok(Ok(0)) | Ok(Err(_))
        )
    }

    #[tokio::test]
    async fn the_server_holds_at_most_max_clients() {
        let listen = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let (tx, mut rx) = mpsc::channel(1024);
        tokio::spawn(server(
            "t".into(),
            listen,
            Ctx::new(tx, UnknownPolicy::Forward),
        ));
        let connect = || async {
            for _ in 0..50 {
                if let Ok(s) = TcpStream::connect(listen).await {
                    return s;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            panic!("server never listened");
        };
        let mut held = Vec::new();
        for _ in 0..MAX_TCP_CLIENTS {
            held.push(connect().await);
            assert_eq!(next_open_or_closed(&mut rx).await, Some(true));
        }
        // One more is refused: closed by the server, never opened.
        let mut extra = connect().await;
        assert!(is_closed_by_server(&mut extra).await);
        assert_eq!(next_open_or_closed(&mut rx).await, None);
        // When a client leaves, a new one is accepted.
        drop(held.pop());
        assert_eq!(next_open_or_closed(&mut rx).await, Some(false));
        let mut again = connect().await;
        assert_eq!(next_open_or_closed(&mut rx).await, Some(true));
        assert!(!is_closed_by_server(&mut again).await);
    }
}
