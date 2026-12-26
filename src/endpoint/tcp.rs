use std::net::SocketAddr;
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
    loop {
        match listener.accept().await {
            Ok((socket, remote)) => {
                let ctx = ctx.clone();
                let client = format!("{name}/{remote}");
                tokio::spawn(async move {
                    let id = ctx.id();
                    info!(endpoint = %client, "TCP client connected");
                    pump(&client, id, socket, &ctx).await;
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
