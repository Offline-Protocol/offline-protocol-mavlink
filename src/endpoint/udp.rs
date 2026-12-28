// SPDX-License-Identifier: AGPL-3.0-only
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

/// Most clients a UDP server sends to. When a new address sends and the
/// table is full, clients that timed out are removed first, then the one
/// heard from least recently.
pub const MAX_UDP_CLIENTS: usize = 32;

/// The addresses a UDP server sends to.
#[derive(Debug, Default)]
pub struct Clients {
    seen: HashMap<SocketAddr, Instant>,
}

impl Clients {
    /// Notes that `from` sent something at `now`.
    pub fn heard(&mut self, from: SocketAddr, now: Instant) {
        if !self.seen.contains_key(&from) && self.seen.len() >= MAX_UDP_CLIENTS {
            self.prune(now);
            if self.seen.len() >= MAX_UDP_CLIENTS {
                if let Some(oldest) = self.seen.iter().min_by_key(|(_, t)| **t).map(|(a, _)| *a) {
                    self.seen.remove(&oldest);
                }
            }
        }
        self.seen.insert(from, now);
    }

    /// Removes clients that timed out.
    pub fn prune(&mut self, now: Instant) {
        self.seen
            .retain(|_, t| now.duration_since(*t) < CLIENT_TIMEOUT);
    }

    /// Clients to send to now.
    pub fn live(&mut self, now: Instant) -> Vec<SocketAddr> {
        self.prune(now);
        self.seen.keys().copied().collect()
    }

    /// Number of clients held.
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.seen.len()
    }

    /// Whether no client is held.
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }
}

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
    let mut clients = Clients::default();
    let mut scanner = Scanner::new(ctx.unknown);
    let mut buf = vec![0u8; 65_536];
    loop {
        tokio::select! {
            r = socket.recv_from(&mut buf) => match r {
                Ok((n, from)) => {
                    clients.heard(from, Instant::now());
                    for frame in scanner.push_datagram(&buf[..n]) {
                        ctx.emit(LocalEvent::Frame { id, frame }).await;
                    }
                }
                Err(e) => warn!(endpoint = %name, error = %e, "receive failed"),
            },
            Some(bytes) = rx.recv() => {
                for addr in clients.live(Instant::now()) {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(port: u16) -> SocketAddr {
        SocketAddr::from(([10, 0, 0, 1], port))
    }

    #[test]
    fn the_client_table_is_bounded() {
        let t0 = Instant::now();
        let mut c = Clients::default();
        for p in 0..(MAX_UDP_CLIENTS as u16 * 4) {
            c.heard(addr(p), t0 + Duration::from_millis(p as u64));
        }
        assert_eq!(c.len(), MAX_UDP_CLIENTS);
        // The most recent senders are the ones kept.
        let live = c.live(t0 + Duration::from_secs(1));
        assert!(live.contains(&addr(MAX_UDP_CLIENTS as u16 * 4 - 1)));
        assert!(!live.contains(&addr(0)));
    }

    #[test]
    fn a_known_client_is_kept_when_the_table_is_full() {
        let t0 = Instant::now();
        let mut c = Clients::default();
        for p in 0..MAX_UDP_CLIENTS as u16 {
            c.heard(addr(p), t0);
        }
        c.heard(addr(0), t0 + Duration::from_secs(1));
        assert_eq!(c.len(), MAX_UDP_CLIENTS);
        // A new one pushes out the least recent, not the one just heard.
        c.heard(addr(999), t0 + Duration::from_secs(2));
        let live = c.live(t0 + Duration::from_secs(2));
        assert!(live.contains(&addr(0)));
        assert!(live.contains(&addr(999)));
        assert_eq!(live.len(), MAX_UDP_CLIENTS);
    }

    #[test]
    fn silent_clients_time_out() {
        let t0 = Instant::now();
        let mut c = Clients::default();
        c.heard(addr(1), t0);
        c.heard(addr(2), t0 + CLIENT_TIMEOUT);
        assert_eq!(c.live(t0 + CLIENT_TIMEOUT), vec![addr(2)]);
        assert!(c.live(t0 + CLIENT_TIMEOUT * 3).is_empty());
        assert!(c.is_empty());
    }
}
