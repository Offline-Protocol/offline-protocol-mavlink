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
