// SPDX-License-Identifier: AGPL-3.0-only
//! Peer streams over TCP: the SDK's peer-stream framing
//! (`docs/spec/stream-framing.md` in the SDK) on sockets this bridge owns.
//!
//! Every stream starts with each side's identity assertion; the SDK's
//! `PeerStreamReader` verifies it and yields the peer's proved address.
//! Nothing is announced to the engine until then, and a stream whose
//! address is not allowed is closed before the engine hears of it.
//!
//! One stream per address: of two streams proving one address, the one
//! opened by the lower address is kept (the rule every SDK implementation
//! that dials over a LAN uses), and of two opened by the same side, the
//! newer. A stream refused or superseded is never reported lost.
//!
//! The assertion is static and replayable (the SDK says so), so it proves
//! that the peer once held the key, not that it is the peer. Two rules keep
//! a copied assertion from breaking a working link:
//!
//! - A listener sends its assertion only after the dialer's has verified and
//!   been admitted, so connecting to a listening port does not hand it out.
//! - Once a stream has held its address for [`RACE`], and while the engine
//!   keeps accepting authenticated messages from that address
//!   ([`Streams::vouch`], at least once every [`LIVE`]), no new stream can
//!   replace it. A held stream that has carried nothing authenticated for
//!   [`LIVE`] (a half-open socket after the peer moved, say) is replaced as
//!   before.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use offline_protocol_mls::verify_identity_assertion;
use offline_protocol_transport::{frame, PeerStreamReader, StreamEvent};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use crate::mesh::engine::Command;

/// How long a new stream has to deliver its preamble.
const PREAMBLE_DEADLINE: Duration = Duration::from_secs(10);
/// Inbound streams held at once.
const MAX_INBOUND: usize = 12;
/// Streams from one remote IP held at once.
const MAX_PER_IP: usize = 4;
/// How long sent data may stay unacknowledged before the kernel drops the
/// connection (Linux `TCP_USER_TIMEOUT`). After an outage TCP's
/// retransmission timer may have backed off to a minute or more, and an open
/// stream carries nothing until it fires; a fresh connection starts over.
/// Long enough that a lossy but working link (20% loss, 300 ms delay) is not
/// dropped for an ordinary run of lost retransmissions.
pub const USER_TIMEOUT: Duration = Duration::from_secs(15);
/// Longest wait between dials to a configured peer, so a link that comes
/// back is used within seconds. A dial to an absent peer is one SYN.
pub const MAX_BACKOFF: Duration = Duration::from_secs(5);
/// A held stream younger than this is still in the window where both
/// bridges may have dialled each other; the lower-address rule decides.
const RACE: Duration = Duration::from_secs(3);
/// A held stream that carried authenticated traffic this recently is live.
const LIVE: Duration = Duration::from_secs(10);
/// Outbound bodies buffered per stream.
const WRITE_QUEUE: usize = 1024;
/// How often a stream's writer re-reads the kernel's view of the stream
/// while data is unacknowledged.
const KERNEL_SAMPLE: Duration = Duration::from_millis(50);

/// A stream's write queue, and how many bytes are in it and in the kernel.
#[derive(Clone)]
struct Writer {
    tx: mpsc::Sender<Vec<u8>>,
    /// Bytes in the write queue.
    queued: Arc<AtomicUsize>,
    /// Bytes written to the socket and not yet acknowledged by the peer,
    /// unsent ones included, as last read by the writer task (Linux; 0
    /// elsewhere).
    kernel: Arc<AtomicUsize>,
    /// How much the stream's smoothed round trip exceeds its minimum, in
    /// ms: time data spends queued along the path (Linux; 0 elsewhere).
    queue_delay_ms: Arc<AtomicU64>,
}

/// What is on its way to a peer and not yet acknowledged
/// ([`Streams::backlog`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Backlog {
    /// Bytes in the write queue.
    pub queued: usize,
    /// Bytes written to the socket and not acknowledged.
    pub in_flight: usize,
    /// Smoothed round trip minus the minimum round trip: how long data now
    /// waits in queues along the path.
    pub queue_delay: Duration,
}

/// Above this queueing delay, with data in flight, only reliable frames
/// leave: telemetry would otherwise keep a command waiting behind it.
pub const QUEUE_DELAY_HOLD: Duration = Duration::from_millis(300);

impl Backlog {
    /// Whether more telemetry may go: at most `hold_bytes` on its way, and
    /// while anything is in flight, no more than [`QUEUE_DELAY_HOLD`] of
    /// queueing on the path. A byte count alone cannot tell a slow link
    /// (16 kbit/s: 4 KB is two seconds) from a long one (a satellite link
    /// with 600 ms round trips needs more in flight); the queueing delay
    /// can. With nothing in flight the delay is old news and is ignored.
    pub fn room(&self, hold_bytes: usize) -> bool {
        self.queued + self.in_flight <= hold_bytes
            && !(self.in_flight > 0 && self.queue_delay > QUEUE_DELAY_HOLD)
    }
}

impl Writer {
    fn new(tx: mpsc::Sender<Vec<u8>>) -> Self {
        Self {
            tx,
            queued: Arc::new(AtomicUsize::new(0)),
            kernel: Arc::new(AtomicUsize::new(0)),
            queue_delay_ms: Arc::new(AtomicU64::new(0)),
        }
    }
}

/// Link changes the bridge hears about.
#[derive(Debug, Clone)]
pub enum LinkEvent {
    /// A stream to `0` is up.
    Up(String),
    /// The stream to `0` ended.
    Down(String),
}

/// Who may connect.
#[derive(Debug, Clone)]
pub struct Admission {
    /// Addresses allowed to exchange MAVLink; empty with `any` false means
    /// nobody.
    pub allow: HashSet<String>,
    /// Addresses allowed to hold a stream (so the SDK can forward through
    /// them) but not to exchange MAVLink.
    pub relay: HashSet<String>,
    /// Admit any proved address except explicit relays.
    pub any: bool,
}

impl Admission {
    /// Whether `address` may exchange MAVLink with this bridge.
    pub fn admits(&self, address: &str) -> bool {
        !self.relay.contains(address) && (self.any || self.allow.contains(address))
    }

    /// Whether `address` may hold a peer stream with this bridge.
    pub fn admits_stream(&self, address: &str) -> bool {
        self.admits(address) || self.relay.contains(address)
    }
}

struct Held {
    conn: u64,
    dialed: bool,
    writer: Writer,
    close: watch::Sender<bool>,
    /// When this stream claimed the address.
    since: Instant,
    /// When authenticated traffic from the address last arrived while this
    /// stream held it.
    vouched: Option<Instant>,
}

#[derive(Default)]
struct Table {
    by_address: HashMap<String, Held>,
    open: HashMap<u64, (IpAddr, bool)>,
}

/// The stream table and everything shared by the stream tasks.
#[derive(Clone)]
pub struct Streams {
    inner: Arc<Inner>,
}

struct Inner {
    local: String,
    assertion: Vec<u8>,
    admission: Admission,
    max_streams: usize,
    table: Mutex<Table>,
    next_conn: AtomicU64,
    engine: std::sync::mpsc::Sender<Command>,
    links: mpsc::UnboundedSender<LinkEvent>,
}

/// What claiming an address decided.
#[derive(Debug, PartialEq, Eq)]
enum Claim {
    /// This stream holds the address and the engine must hear of it.
    Announce,
    /// This stream replaced an older one for the same address; the engine
    /// already knows the peer.
    Superseded,
    /// Refused.
    Refused(&'static str),
}

/// Whether a new stream for `peer` should replace the one held, by the
/// lower-address rule.
fn prefer_new(local: &str, peer: &str, held_dialed: bool, new_dialed: bool) -> bool {
    // The stream "opened by the lower address": dialed by us if we are lower.
    let we_are_lower = local.as_bytes() < peer.as_bytes();
    let preferred_dialed = we_are_lower;
    match (
        held_dialed == preferred_dialed,
        new_dialed == preferred_dialed,
    ) {
        (true, false) => false,
        (false, true) => true,
        // Same side opened both: the newer wins.
        _ => true,
    }
}

impl Streams {
    /// A table for this bridge.
    pub fn new(
        local: String,
        assertion: Vec<u8>,
        admission: Admission,
        max_streams: usize,
        engine: std::sync::mpsc::Sender<Command>,
        links: mpsc::UnboundedSender<LinkEvent>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                local,
                assertion,
                admission,
                max_streams,
                table: Mutex::new(Table::default()),
                next_conn: AtomicU64::new(1),
                engine,
                links,
            }),
        }
    }

    /// Writes `body` on the stream holding `to`. Returns false if none does.
    pub fn send(&self, to: &str, body: Vec<u8>) -> bool {
        let writer = {
            let t = self.inner.table.lock().expect("stream table");
            t.by_address.get(to).map(|h| h.writer.clone())
        };
        match writer {
            Some(w) => {
                let n = body.len();
                // Counted before the writer task can take it off.
                w.queued.fetch_add(n, Ordering::Relaxed);
                match w.tx.try_send(body) {
                    Ok(()) => true,
                    Err(_) => {
                        w.queued.fetch_sub(n, Ordering::Relaxed);
                        warn!(peer = %to, "stream write queue full; body dropped (the SDK retries reliable messages)");
                        false
                    }
                }
            }
            None => false,
        }
    }

    /// Bytes on their way to `to` and not yet acknowledged: in the write
    /// queue of the stream holding it, and (Linux) written to the socket
    /// but not acknowledged by the peer, whether still in the kernel or
    /// in flight in a queue along the path (0 if no stream holds it).
    ///
    /// Counting data in flight matters: a radio or shaper with a deep
    /// queue holds sent packets for seconds without dropping any, so TCP
    /// keeps sending and the kernel's unsent data stays small (16 kbit/s in
    /// CI: batches 20 s late while the write queue was nearly empty).
    pub fn backlog(&self, to: &str) -> Backlog {
        let t = self.inner.table.lock().expect("stream table");
        t.by_address
            .get(to)
            .map_or_else(Backlog::default, |h| Backlog {
                queued: h.writer.queued.load(Ordering::Relaxed),
                in_flight: h.writer.kernel.load(Ordering::Relaxed),
                queue_delay: Duration::from_millis(h.writer.queue_delay_ms.load(Ordering::Relaxed)),
            })
    }

    /// Whether a stream holds `address` now.
    pub fn holds(&self, address: &str) -> bool {
        self.inner
            .table
            .lock()
            .expect("stream table")
            .by_address
            .contains_key(address)
    }

    /// Addresses held now.
    pub fn linked(&self) -> Vec<String> {
        let t = self.inner.table.lock().expect("stream table");
        let mut v: Vec<String> = t.by_address.keys().cloned().collect();
        v.sort();
        v
    }

    fn admit_socket(&self, ip: IpAddr, inbound: bool) -> Option<u64> {
        let mut t = self.inner.table.lock().expect("stream table");
        if t.open.len() >= self.inner.max_streams {
            return None;
        }
        if inbound {
            let inbound_count = t.open.values().filter(|(_, i)| *i).count();
            let same_ip = t.open.values().filter(|(a, _)| *a == ip).count();
            if inbound_count >= MAX_INBOUND || same_ip >= MAX_PER_IP {
                return None;
            }
        }
        let id = self.inner.next_conn.fetch_add(1, Ordering::Relaxed);
        t.open.insert(id, (ip, inbound));
        Some(id)
    }

    /// Notes that the engine accepted authenticated traffic from `address`
    /// (an MLS message only its key could have sent), so the stream holding
    /// it is the real peer's.
    pub fn vouch(&self, address: &str) {
        self.vouch_at(address, Instant::now());
    }

    fn vouch_at(&self, address: &str, now: Instant) {
        let mut t = self.inner.table.lock().expect("stream table");
        if let Some(h) = t.by_address.get_mut(address) {
            h.vouched = Some(now);
        }
    }

    fn claim(
        &self,
        conn: u64,
        address: &str,
        dialed: bool,
        writer: Writer,
        close: watch::Sender<bool>,
        now: Instant,
    ) -> Claim {
        if address == self.inner.local {
            return Claim::Refused("the stream proves this bridge's own address");
        }
        if !self.inner.admission.admits_stream(address) {
            return Claim::Refused("the address is not on the allow list");
        }
        let mut t = self.inner.table.lock().expect("stream table");
        let held = Held {
            conn,
            dialed,
            writer,
            close,
            since: now,
            vouched: None,
        };
        match t.by_address.get(address) {
            None => {
                t.by_address.insert(address.to_string(), held);
                Claim::Announce
            }
            Some(old) => {
                // The identity assertion is static and replayable, so a new
                // stream proving the address may be someone who copied it.
                // Once the race window is over, a stream that is carrying
                // authenticated traffic is kept.
                let live = now.saturating_duration_since(old.since) >= RACE
                    && old
                        .vouched
                        .is_some_and(|v| now.saturating_duration_since(v) < LIVE);
                if live {
                    Claim::Refused("a live stream already holds this address")
                } else if prefer_new(&self.inner.local, address, old.dialed, dialed) {
                    let old = t
                        .by_address
                        .insert(address.to_string(), held)
                        .expect("held");
                    let _ = old.close.send(true);
                    Claim::Superseded
                } else {
                    Claim::Refused("another stream already holds this address")
                }
            }
        }
    }

    /// Releases a stream. Returns true if it held `address` (report a loss).
    fn release(&self, conn: u64, address: Option<&str>) -> bool {
        let mut t = self.inner.table.lock().expect("stream table");
        t.open.remove(&conn);
        if let Some(a) = address {
            if t.by_address.get(a).is_some_and(|h| h.conn == conn) {
                t.by_address.remove(a);
                return true;
            }
        }
        false
    }

    /// Runs one stream to its end. `expected` is the address a dial target
    /// names, if any. Returns the address the stream proved, if it did, even
    /// when the stream was then refused.
    pub async fn run_stream(
        &self,
        socket: TcpStream,
        remote: SocketAddr,
        dialed: bool,
        expected: Option<String>,
    ) -> Option<String> {
        let Some(conn) = self.admit_socket(remote.ip(), !dialed) else {
            debug!(%remote, "stream refused: limits reached");
            return None;
        };
        tune(&socket);
        let (mut rd, mut wr) = socket.into_split();

        // Preamble first, in both directions.
        let preamble = match frame(&self.inner.assertion) {
            Ok(f) => f,
            Err(e) => {
                warn!(error = %e, "cannot frame the identity assertion");
                self.release(conn, None);
                return None;
            }
        };
        let (wtx, mut wrx) = mpsc::channel::<Vec<u8>>(WRITE_QUEUE);
        let wtx = Writer::new(wtx);
        let queued = wtx.queued.clone();
        let kernel = wtx.kernel.clone();
        let queue_delay_ms = wtx.queue_delay_ms.clone();
        let (kernel_end, delay_end) = (wtx.kernel.clone(), wtx.queue_delay_ms.clone());
        let observe = move |wr: &tokio::net::tcp::OwnedWriteHalf| {
            let s = sample(wr.as_ref());
            kernel.store(s.in_flight, Ordering::Relaxed);
            queue_delay_ms.store(s.queue_delay.as_millis() as u64, Ordering::Relaxed);
            s.in_flight
        };
        let (close_tx, mut close_rx) = watch::channel(false);
        // The dialer sends its assertion at once. The listener sends its own
        // only after the dialer's has verified and been admitted, so whoever
        // connects to a listening port cannot copy the listener's assertion
        // to present elsewhere.
        let (go_tx, go_rx) = tokio::sync::oneshot::channel::<()>();
        let mut go_tx = if dialed {
            let _ = go_tx.send(());
            None
        } else {
            Some(go_tx)
        };
        let writer = tokio::spawn(async move {
            if go_rx.await.is_err() {
                return;
            }
            if wr.write_all(&preamble).await.is_err() {
                return;
            }
            let mut in_flight = 0usize;
            loop {
                // While data is unacknowledged, look again now and then, so
                // the counts fall as the peer acknowledges.
                let body = if in_flight > 0 {
                    tokio::select! {
                        b = wrx.recv() => b,
                        _ = tokio::time::sleep(KERNEL_SAMPLE) => {
                            in_flight = observe(&wr);
                            continue;
                        }
                    }
                } else {
                    wrx.recv().await
                };
                let Some(body) = body else { break };
                let n = body.len();
                let written = match frame(&body) {
                    Ok(f) => wr.write_all(&f).await.is_ok(),
                    Err(_) => true,
                };
                in_flight = observe(&wr);
                queued.fetch_sub(n, Ordering::Relaxed);
                if !written {
                    break;
                }
            }
            kernel_end.store(0, Ordering::Relaxed);
            delay_end.store(0, Ordering::Relaxed);
            let _ = wr.shutdown().await;
        });

        let verifier =
            Box::new(|b: &[u8]| verify_identity_assertion(b).ok().map(|a| a.to_string()));
        let mut reader = PeerStreamReader::new(verifier);
        if let Some(e) = &expected {
            reader = reader.expecting(e.clone());
        }
        let mut buf = vec![0u8; 64 * 1024];
        let mut announced: Option<String> = None;
        let mut proved: Option<String> = None;
        let deadline = tokio::time::sleep(PREAMBLE_DEADLINE);
        tokio::pin!(deadline);

        'outer: loop {
            let n = tokio::select! {
                r = rd.read(&mut buf) => match r {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                },
                _ = &mut deadline, if announced.is_none() => {
                    debug!(%remote, "stream closed: no preamble within the deadline");
                    break;
                }
                _ = close_rx.changed() => {
                    debug!(%remote, "stream superseded by a newer one");
                    break;
                }
            };
            for event in reader.feed(&buf[..n]) {
                match event {
                    StreamEvent::Announced(address) => {
                        proved = Some(address.clone());
                        match self.claim(
                            conn,
                            &address,
                            dialed,
                            wtx.clone(),
                            close_tx.clone(),
                            Instant::now(),
                        ) {
                            Claim::Announce => {
                                if let Some(go) = go_tx.take() {
                                    let _ = go.send(());
                                }
                                info!(peer = %address, %remote, dialed, "peer stream up");
                                let _ = self.inner.engine.send(Command::StreamUp(address.clone()));
                                let _ = self.inner.links.send(LinkEvent::Up(address.clone()));
                                announced = Some(address);
                            }
                            Claim::Superseded => {
                                if let Some(go) = go_tx.take() {
                                    let _ = go.send(());
                                }
                                debug!(peer = %address, %remote, "peer stream replaced an older one");
                                announced = Some(address);
                            }
                            Claim::Refused(why) => {
                                warn!(peer = %address, %remote, "peer stream refused: {why}");
                                break 'outer;
                            }
                        }
                    }
                    StreamEvent::Message { from, body } => {
                        let _ = self.inner.engine.send(Command::StreamBody(from, body));
                    }
                    StreamEvent::Closed(reason) => {
                        debug!(%remote, %reason, "peer stream closed by framing");
                        break 'outer;
                    }
                }
            }
        }
        drop(wtx);
        writer.abort();
        if self.release(conn, announced.as_deref()) {
            let address = announced.clone().expect("announced");
            info!(peer = %address, %remote, "peer stream down");
            let _ = self.inner.engine.send(Command::StreamDown(address.clone()));
            let _ = self.inner.links.send(LinkEvent::Down(address));
        }
        proved
    }

    /// Accepts streams forever.
    pub async fn listen(self, listener: TcpListener) {
        loop {
            match listener.accept().await {
                Ok((socket, remote)) => {
                    let me = self.clone();
                    tokio::spawn(async move {
                        me.run_stream(socket, remote, false, None).await;
                    });
                }
                Err(e) => {
                    warn!(error = %e, "accept failed");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        }
    }

    /// Keeps one stream to `host` up, reconnecting with backoff.
    pub async fn dial(self, host: String, mut expected: Option<String>) {
        let mut backoff = Duration::from_secs(1);
        loop {
            // Another stream (probably the peer dialling us) already holds the
            // address: nothing to do until it goes.
            if let Some(a) = &expected {
                if self.holds(a) {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
            }
            let started = std::time::Instant::now();
            let connected =
                tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(host.as_str()))
                    .await;
            match connected {
                Ok(Ok(socket)) => {
                    let remote = socket
                        .peer_addr()
                        .unwrap_or_else(|_| ([0, 0, 0, 0], 0).into());
                    if let Some(proved) = self
                        .run_stream(socket, remote, true, expected.clone())
                        .await
                    {
                        // The peer proved its identity, so this was a real
                        // stream that has now gone (usually the peer
                        // restarting): try again soon, not after the
                        // backoff built up by earlier failures.
                        backoff = Duration::from_secs(1);
                        if expected.is_none() {
                            // Learn who lives there, so a stream they open to
                            // us is recognised and we stop dialling meanwhile.
                            expected = Some(proved);
                        }
                    }
                }
                Ok(Err(e)) => debug!(%host, error = %e, "dial failed"),
                Err(_) => debug!(%host, "dial timed out"),
            }
            if started.elapsed() > Duration::from_secs(30) {
                backoff = Duration::from_secs(1);
            }
            tokio::time::sleep(backoff).await;
            backoff = next_backoff(backoff);
        }
    }
}

/// The wait before the next dial after one that failed.
fn next_backoff(backoff: Duration) -> Duration {
    (backoff * 2).min(MAX_BACKOFF)
}

fn tune(socket: &TcpStream) {
    let _ = socket.set_nodelay(true);
    let sock = socket2::SockRef::from(socket);
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(10))
        .with_interval(Duration::from_secs(5));
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let keepalive = keepalive.with_retries(3);
    let _ = sock.set_tcp_keepalive(&keepalive);
    #[cfg(target_os = "linux")]
    let _ = sock.set_tcp_user_timeout(Some(USER_TIMEOUT));
    // A peer stream is thin (few segments in flight), so a lost segment is
    // recovered by the retransmission timer, which doubles on each loss: at
    // 20 % loss a few losses in a row held a direction for 15 s, until
    // USER_TIMEOUT dropped the stream with commands in it. Linux keeps the
    // timer linear for the first retransmissions of a thin stream. In CI,
    // 20 % loss and 300 ms delay, 8 runs each: commands lost 64 of 840
    // without, 4 of 840 with; longest HEARTBEAT gap 29.1 s without, 10.2 s
    // with.
    #[cfg(target_os = "linux")]
    let _ = sock.set_thin_linear_timeouts(true);
}

/// The kernel's view of a peer stream.
#[derive(Debug, Clone, Copy, Default)]
struct Sample {
    /// Bytes written and not acknowledged, unsent ones included
    /// (unacknowledged segments times the segment size, plus unsent bytes).
    in_flight: usize,
    /// Smoothed round trip minus the minimum seen (0 if unknown).
    queue_delay: Duration,
}

/// Reads `TCP_INFO` for `socket`. Neither the standard library, tokio,
/// socket2 nor nix offers it; this is the crate's only `unsafe`. `None` if
/// the call fails or the answer is not real (QEMU's user-mode emulation
/// returns all zeros); other fields a kernel does not fill stay zero.
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn try_sample(socket: &TcpStream) -> Option<Sample> {
    use std::os::fd::AsRawFd;
    // SAFETY: `tcp_info` is plain integers, so all-zero is a valid value.
    let mut info: libc::tcp_info = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::tcp_info>() as libc::socklen_t;
    // SAFETY: `socket` is borrowed for the whole call, so its descriptor is
    // open and is a TCP socket. The kernel writes at most `len` bytes into
    // `info`, which is a live, writable `tcp_info` of that size on this
    // stack frame, and stores the length it wrote in `len`.
    let rc = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_INFO,
            (&mut info as *mut libc::tcp_info).cast::<libc::c_void>(),
            &mut len,
        )
    };
    // An established TCP connection always has a segment size; QEMU's
    // user-mode emulation returns success with every field zero.
    if rc != 0 || info.tcpi_snd_mss == 0 {
        return None;
    }
    let in_flight = (info.tcpi_unacked as usize) * (info.tcpi_snd_mss as usize)
        + info.tcpi_notsent_bytes as usize;
    let queue_delay = if info.tcpi_min_rtt > 0 && info.tcpi_rtt > info.tcpi_min_rtt {
        Duration::from_micros(u64::from(info.tcpi_rtt - info.tcpi_min_rtt))
    } else {
        Duration::ZERO
    };
    Some(Sample {
        in_flight,
        queue_delay,
    })
}

/// Not available: only the write queue counts (see [`Streams::backlog`]).
#[cfg(not(target_os = "linux"))]
fn try_sample(_socket: &TcpStream) -> Option<Sample> {
    None
}

/// [`try_sample`], all zero where it is not available, so only the write
/// queue counts.
fn sample(socket: &TcpStream) -> Sample {
    try_sample(socket).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lower_address_rule() {
        // We are lower: keep the stream we dialled.
        assert!(!prefer_new("off1a", "off1b", true, false));
        assert!(prefer_new("off1a", "off1b", false, true));
        // We are higher: keep the stream they dialled (inbound).
        assert!(!prefer_new("off1b", "off1a", false, true));
        assert!(prefer_new("off1b", "off1a", true, false));
        // Same side twice: the newer wins.
        assert!(prefer_new("off1a", "off1b", true, true));
        assert!(prefer_new("off1a", "off1b", false, false));
    }

    fn table(local: &str) -> Streams {
        let (engine, _) = std::sync::mpsc::channel();
        let (links, _) = mpsc::unbounded_channel();
        let admission = Admission {
            allow: HashSet::new(),
            relay: HashSet::new(),
            any: true,
        };
        Streams::new(local.to_string(), vec![7; 96], admission, 16, engine, links)
    }

    fn claim(s: &Streams, conn: u64, dialed: bool, now: Instant) -> (Claim, watch::Receiver<bool>) {
        let (w, _) = mpsc::channel(1);
        let (c, rx) = watch::channel(false);
        (s.claim(conn, "off1a", dialed, Writer::new(w), c, now), rx)
    }

    #[test]
    fn the_backlog_counts_bytes_in_the_write_queue() {
        let s = table("off1b");
        let (w, mut rx) = mpsc::channel(2);
        let (c, _closed) = watch::channel(false);
        let writer = Writer::new(w);
        let queued = writer.queued.clone();
        assert_eq!(
            s.claim(1, "off1a", false, writer, c, Instant::now()),
            Claim::Announce
        );
        assert_eq!(s.backlog("off1a").queued, 0);
        assert!(s.send("off1a", vec![0; 300]));
        assert!(s.send("off1a", vec![0; 200]));
        assert_eq!(s.backlog("off1a").queued, 500);
        // A full queue refuses the body and does not count it.
        assert!(!s.send("off1a", vec![0; 100]));
        assert_eq!(s.backlog("off1a").queued, 500);
        // The writer task takes one off and writes it.
        let body = rx.try_recv().expect("queued body");
        queued.fetch_sub(body.len(), Ordering::Relaxed);
        assert_eq!(s.backlog("off1a").queued, 200);
        assert_eq!(s.backlog("off1c"), Backlog::default());
    }

    /// Peer streams use linear retransmission timeouts while thin (Linux).
    /// QEMU's user-mode emulation does not pass the option on, so this runs
    /// on x86_64 only.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[tokio::test]
    async fn peer_streams_retransmit_on_a_linear_timer() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let at = listener.local_addr().expect("addr");
        let dial = tokio::spawn(async move { TcpStream::connect(at).await.expect("connect") });
        let (_peer, _) = listener.accept().await.expect("accept");
        let c = dial.await.expect("dial");
        let sock = socket2::SockRef::from(&c);
        assert!(!sock.thin_linear_timeouts().expect("read option"));
        tune(&c);
        assert!(sock.thin_linear_timeouts().expect("read option"));
    }

    /// Data the peer has not acknowledged is seen, whether in flight or
    /// still unsent because the peer stopped reading.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn unacknowledged_bytes_are_seen_when_the_peer_stops_reading() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let at = listener.local_addr().expect("addr");
        let dial = tokio::spawn(async move { TcpStream::connect(at).await.expect("connect") });
        let (_peer, _) = listener.accept().await.expect("accept");
        let c = dial.await.expect("dial");
        let Some(idle) = try_sample(&c) else {
            eprintln!("TCP_INFO is not available here (QEMU user mode); skipped");
            return;
        };
        assert_eq!(idle.in_flight, 0);
        // The peer never reads: fill its receive window and our send buffer.
        let chunk = vec![0u8; 64 * 1024];
        let mut sent = 0usize;
        while sent < (64 << 20) {
            match c.try_write(&chunk) {
                Ok(n) => sent += n,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("write: {e}"),
            }
        }
        let held = sample(&c).in_flight;
        // Counted in whole segments, so up to one segment over.
        assert!(
            held > 0 && held <= sent + 65_536,
            "held {held} of {sent} sent"
        );
    }

    #[test]
    fn telemetry_waits_for_bytes_or_for_queueing_on_the_path() {
        let ms = Duration::from_millis;
        let b = |queued, in_flight, delay| Backlog {
            queued,
            in_flight,
            queue_delay: ms(delay),
        };
        assert!(b(0, 0, 0).room(4096));
        assert!(b(1000, 3000, 0).room(4096));
        assert!(!b(1000, 3500, 0).room(4096), "over the byte hold");
        // A slow link: few bytes, but they wait in a queue along the path.
        assert!(b(0, 1200, 250).room(4096));
        assert!(!b(0, 1200, 400).room(4096), "queued on the path");
        // Nothing in flight: an old round-trip estimate does not hold.
        assert!(b(200, 0, 2000).room(4096));
    }

    #[test]
    fn a_copied_assertion_cannot_take_a_live_stream() {
        let s = table("off1b");
        let t0 = Instant::now();
        let (first, closed) = claim(&s, 1, false, t0);
        assert_eq!(first, Claim::Announce);
        // The stream carries authenticated traffic.
        s.vouch_at("off1a", t0 + Duration::from_secs(4));
        // Someone presents the same (replayable) assertion from the same
        // side. Before, the newer stream won and the working one was closed.
        let (second, _) = claim(&s, 2, false, t0 + Duration::from_secs(5));
        assert!(matches!(second, Claim::Refused(_)), "{second:?}");
        assert!(!*closed.borrow(), "the working stream was closed");
        // From the other side as well.
        let (third, _) = claim(&s, 3, true, t0 + Duration::from_secs(6));
        assert!(matches!(third, Claim::Refused(_)), "{third:?}");
        // A held stream that has carried nothing authenticated for LIVE (its
        // peer is gone, for example a half-open socket) can be replaced.
        let late = t0 + Duration::from_secs(4) + LIVE + Duration::from_secs(1);
        let (fourth, _) = claim(&s, 4, false, late);
        assert_eq!(fourth, Claim::Superseded);
        assert!(*closed.borrow());
    }

    #[test]
    fn the_dial_race_still_follows_the_lower_address_rule() {
        // Both bridges dial at once: while the held stream is young the
        // lower-address rule decides, even if it has carried traffic, so
        // both ends keep the same stream.
        let s = table("off1b");
        let t0 = Instant::now();
        assert_eq!(claim(&s, 1, true, t0).0, Claim::Announce);
        s.vouch_at("off1a", t0 + Duration::from_millis(500));
        // We are higher: the stream they dialled (inbound) wins.
        assert_eq!(
            claim(&s, 2, false, t0 + Duration::from_secs(1)).0,
            Claim::Superseded
        );
        // And the one we dialled does not displace it.
        assert!(matches!(
            claim(&s, 3, true, t0 + Duration::from_secs(2)).0,
            Claim::Refused(_)
        ));
        // A held stream that never carried authenticated traffic is
        // replaced by the rule as before, however old.
        let s = table("off1b");
        assert_eq!(claim(&s, 1, false, t0).0, Claim::Announce);
        assert_eq!(
            claim(&s, 2, false, t0 + Duration::from_secs(60)).0,
            Claim::Superseded
        );
    }

    #[tokio::test]
    async fn a_listener_keeps_its_assertion_until_the_dialer_proves_itself() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let at = listener.local_addr().expect("addr");
        tokio::spawn(table("off1b").listen(listener));
        let mut c = TcpStream::connect(at).await.expect("connect");
        let mut buf = [0u8; 256];
        // Before, the listener sent its assertion to whoever connected, so
        // anyone could copy it and present it elsewhere.
        let got = tokio::time::timeout(Duration::from_millis(1500), c.read(&mut buf)).await;
        assert!(
            got.is_err(),
            "the listener sent {:?} before the dialer proved anything",
            got
        );
        // A preamble that does not verify closes the stream, still without
        // the listener's assertion.
        c.write_all(&frame(&[1u8; 96]).expect("frame"))
            .await
            .expect("write");
        let n = tokio::time::timeout(Duration::from_secs(5), c.read(&mut buf))
            .await
            .expect("closed in time")
            .unwrap_or(0);
        assert_eq!(
            n, 0,
            "the listener sent {n} bytes to a dialer that proved nothing"
        );
    }

    #[test]
    fn a_peer_is_redialled_within_seconds_after_a_long_outage() {
        let mut b = Duration::from_secs(1);
        for _ in 0..20 {
            b = next_backoff(b);
        }
        assert!(b <= Duration::from_secs(5), "dial backoff grows to {b:?}");
    }

    /// After an outage, TCP's retransmission timer may have backed off to a
    /// minute or more, and a stream that is still open carries nothing until
    /// it fires. With a user timeout the kernel drops a connection whose data
    /// has gone unacknowledged that long, and the dialler starts a fresh one.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn streams_give_up_on_unacknowledged_data() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let at = listener.local_addr().expect("addr");
        let c = TcpStream::connect(at).await.expect("connect");
        tune(&c);
        let t = socket2::SockRef::from(&c)
            .tcp_user_timeout()
            .expect("read option");
        assert_eq!(t, Some(USER_TIMEOUT));
        assert!(USER_TIMEOUT <= Duration::from_secs(20), "{USER_TIMEOUT:?}");
    }

    #[test]
    fn admission() {
        let a = Admission {
            allow: ["off1x".to_string()].into_iter().collect(),
            relay: ["off1r".to_string()].into_iter().collect(),
            any: false,
        };
        assert!(a.admits("off1x"));
        assert!(a.admits_stream("off1x"));
        assert!(!a.admits("off1y"));
        assert!(!a.admits_stream("off1y"));
        // A relay holds a stream but exchanges no MAVLink.
        assert!(a.admits_stream("off1r"));
        assert!(!a.admits("off1r"));
        let any = Admission {
            allow: HashSet::new(),
            relay: a.relay,
            any: true,
        };
        assert!(any.admits("off1y"));
        assert!(any.admits_stream("off1r"));
        assert!(!any.admits("off1r"));
    }
}
