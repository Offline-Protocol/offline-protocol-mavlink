// SPDX-License-Identifier: AGPL-3.0-only
//! The Offline Protocol engine, on its own thread.
//!
//! The engine is the SDK's `OfflineProtocol`. It owns identity, MLS
//! sessions, acknowledgement, retry and store-and-forward. This bridge feeds
//! it the peer streams it holds (the engine's peer-stream slot, the same one
//! the SDK's Android, iOS and Python managers fill) and hands it batches of
//! MAVLink frames to send. The engine is driven the way the SDK's own Rust
//! host example drives it: `process()` on a timer, then queued inbound
//! messages, then outbound bodies for the streams.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use offline_protocol::{
    account_storage_namespace, Error as SdkError, Event, FileStorePair, OfflineProtocol,
    ProtocolConfig, SendMessageOptions, StaticStoreKey,
};
use offline_protocol_core::MessagePriority;
use offline_protocol_transport::{
    Error as TransportError, Transport, TransportStatus, TransportType, WifiDirectTransport,
};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, info, warn};

use crate::wire;

/// How often the engine runs its timers when nothing else wakes it.
const TICK: Duration = Duration::from_millis(10);
/// Inbound messages handed to the engine per tick.
const MAX_RECEIVES_PER_TICK: usize = 200;
/// An SDK call that keeps the engine thread this long is reported: nothing
/// reaches or leaves the mesh meanwhile, in either direction.
const SLOW_CALL: Duration = Duration::from_millis(250);
/// Slow calls are summed and reported at most this often.
const SLOW_REPORT: Duration = Duration::from_secs(10);

/// What the engine is asked to do.
#[derive(Debug)]
pub enum Command {
    /// A stream proved `peer`.
    StreamUp(String),
    /// One body from the stream holding `peer`.
    StreamBody(String, Vec<u8>),
    /// The stream holding `peer` ended.
    StreamDown(String),
    /// Send content to `peer`.
    Send {
        /// Recipient address.
        peer: String,
        /// Encoded batch.
        content: String,
        /// How.
        mode: SendMode,
    },
    /// Stop the engine.
    Shutdown,
}

/// How a batch is sent.
#[derive(Debug, Clone, Copy)]
pub enum SendMode {
    /// Acknowledged and retried until delivered or expired.
    Reliable {
        /// Use the SDK's critical priority.
        critical: bool,
        /// Expiry, ms since the Unix epoch. Fixed by the bridge from the
        /// same clock reading as the allowance for the peer's clock (see
        /// `crate::clock`): stamped here instead, a clock step between the
        /// two put a post-step time under a pre-step allowance, and the
        /// peer dropped the message as long expired.
        expires_at_ms: i64,
    },
    /// Latest-value telemetry: once over the direct link, never retried.
    /// With `fallback_expires_at_ms`, a peer with no direct link gets it
    /// reliably with that expiry instead.
    Telemetry {
        /// Expiry of the reliable fallback, if any (ms since the epoch).
        fallback_expires_at_ms: Option<i64>,
    },
}

/// What the engine reports.
#[derive(Debug)]
pub enum Output {
    /// A batch from `from` (a proved, MLS-authenticated sender).
    Inbound {
        /// Sender address.
        from: String,
        /// Content as sent.
        content: String,
    },
    /// A body to write on the stream holding `to`.
    Wire {
        /// Stream address.
        to: String,
        /// Body.
        body: Vec<u8>,
    },
    /// A secure session with `peer` is ready.
    SessionReady(String),
    /// A send was refused or failed.
    SendFailed {
        /// Recipient.
        peer: String,
        /// Why.
        reason: String,
    },
}

/// Engine settings from the configuration.
#[derive(Debug, Clone)]
pub struct EngineSettings {
    /// SDK app label.
    pub app_label: String,
    /// Profile name.
    pub profile: String,
    /// `data_dir`.
    pub data_dir: std::path::PathBuf,
    /// The store key.
    pub store_key: [u8; 32],
}

/// A running engine.
pub struct EngineHandle {
    /// Commands in.
    pub commands: Sender<Command>,
    /// This bridge's address.
    pub address: String,
    /// The stream preamble body (identity assertion).
    pub assertion: Vec<u8>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl EngineHandle {
    /// Stops the engine and waits for it.
    pub fn shutdown(mut self) {
        let _ = self.commands.send(Command::Shutdown);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn store_pair(s: &EngineSettings) -> Result<FileStorePair> {
    let mls_root = s.data_dir.join("identity");
    let state_root = s.data_dir.join("state");
    for d in [&mls_root, &state_root] {
        std::fs::create_dir_all(d).with_context(|| format!("creating {}", d.display()))?;
        restrict(d);
    }
    let namespace = account_storage_namespace(&s.app_label, &s.profile);
    FileStorePair::open(
        &mls_root,
        &state_root,
        &namespace,
        &StaticStoreKey::new(s.store_key),
    )
    .map_err(|e| {
        anyhow!(
            "opening the identity store in {}: {e}",
            s.data_dir.display()
        )
    })
}

#[cfg(unix)]
fn restrict(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
}
#[cfg(not(unix))]
fn restrict(_dir: &Path) {}

fn build(s: &EngineSettings) -> Result<(OfflineProtocol, FileStorePair, String)> {
    let mut config = ProtocolConfig::new(s.app_label.clone(), s.profile.clone());
    config.transport.ble_enabled = false;
    config.transport.internet_enabled = false;
    config.transport.reticulum_enabled = false;
    config.transport.nostr_enabled = false;
    config.transport.wifi_direct_enabled = true;
    let mut protocol = OfflineProtocol::new(config).map_err(|e| anyhow!("engine config: {e}"))?;
    // Placeholder id until the identity exists, then rebuilt on the address,
    // as the SDK's own hosts do.
    protocol.transport_manager_mut().add_transport(
        TransportType::WiFiDirect,
        Box::new(WifiDirectTransport::new(s.profile.as_str())),
    );
    let pair = store_pair(s)?;
    protocol
        .initialize_mls(pair.secure_storage(), pair.state_storage())
        .map_err(|e| anyhow!("initialising identity: {e}"))?;
    let address = protocol
        .local_address()
        .ok_or_else(|| anyhow!("the engine has no address after initialising"))?
        .to_string();
    protocol.transport_manager_mut().add_transport(
        TransportType::WiFiDirect,
        Box::new(WifiDirectTransport::new(address.as_str())),
    );
    Ok((protocol, pair, address))
}

/// Opens the identity store and returns this bridge's address, without
/// starting anything. Fails if a running bridge holds the store.
pub fn identity(s: &EngineSettings) -> Result<String> {
    let (_protocol, pair, address) = build(s)?;
    pair.close();
    Ok(address)
}

/// Starts the engine thread.
pub fn spawn(s: EngineSettings, out: UnboundedSender<Output>) -> Result<EngineHandle> {
    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(String, Vec<u8>)>>();
    let thread = std::thread::Builder::new()
        .name("op-engine".into())
        .spawn(move || {
            let mut engine = match Engine::start(&s) {
                Ok(e) => e,
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                    return;
                }
            };
            let assertion = match engine.assertion() {
                Ok(a) => a,
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                    return;
                }
            };
            let _ = ready_tx.send(Ok((engine.address.clone(), assertion)));
            engine.run(cmd_rx, out);
        })?;
    let (address, assertion) = ready_rx
        .recv()
        .map_err(|_| anyhow!("the engine thread exited during start"))??;
    Ok(EngineHandle {
        commands: cmd_tx,
        address,
        assertion,
        thread: Some(thread),
    })
}

struct Engine {
    protocol: OfflineProtocol,
    pair: FileStorePair,
    events: Arc<Mutex<VecDeque<Event>>>,
    address: String,
    slow: SlowCalls,
}

/// SDK calls that held the engine thread for [`SLOW_CALL`] or longer, since
/// the last report.
#[derive(Default)]
struct SlowCalls {
    count: u64,
    total: Duration,
    worst: Duration,
    worst_kind: &'static str,
    reported: Option<Instant>,
}

impl SlowCalls {
    fn note(&mut self, kind: &'static str, took: Duration, now: Instant) {
        if took >= SLOW_CALL {
            self.count += 1;
            self.total += took;
            if took > self.worst {
                self.worst = took;
                self.worst_kind = kind;
            }
        }
        if self.count > 0 && self.reported.is_none_or(|t| now - t >= SLOW_REPORT) {
            warn!(
                calls = self.count,
                total_ms = self.total.as_millis() as u64,
                worst_ms = self.worst.as_millis() as u64,
                worst = self.worst_kind,
                "the SDK held the engine thread; nothing crossed the mesh meanwhile (a slow disk under data_dir is the usual cause)"
            );
            *self = Self {
                reported: Some(now),
                ..Self::default()
            };
        }
    }
}

impl Engine {
    fn start(s: &EngineSettings) -> Result<Self> {
        let (mut protocol, pair, address) = build(s)?;
        let events = Arc::new(Mutex::new(VecDeque::new()));
        let sink = Arc::clone(&events);
        protocol.on_event(move |event| {
            if let Ok(mut q) = sink.lock() {
                q.push_back(event);
            }
        });
        protocol
            .start()
            .map_err(|e| anyhow!("starting the engine: {e}"))?;
        let engine = Self {
            protocol,
            pair,
            events,
            address,
            slow: SlowCalls::default(),
        };
        // The peer-stream layer is up for as long as the bridge runs.
        if let Some(slot) = engine.slot() {
            slot.on_status_changed(TransportStatus::Available);
        }
        info!(address = %engine.address, "engine started");
        Ok(engine)
    }

    fn assertion(&self) -> Result<Vec<u8>> {
        let manager = self
            .protocol
            .mls_manager()
            .ok_or_else(|| anyhow!("no MLS manager"))?;
        let guard = manager
            .read()
            .map_err(|_| anyhow!("MLS manager lock poisoned"))?;
        guard
            .identity_assertion(&[])
            .map_err(|e| anyhow!("identity assertion: {e}"))
    }

    fn slot(&self) -> Option<Arc<dyn Transport>> {
        self.protocol
            .transport_manager()
            .get_transport(TransportType::WiFiDirect)
    }

    fn with_wifi_direct<T>(&self, f: impl FnOnce(&WifiDirectTransport) -> T) -> Option<T> {
        let slot = self.slot()?;
        slot.as_any().downcast_ref::<WifiDirectTransport>().map(f)
    }

    fn run(&mut self, commands: Receiver<Command>, out: UnboundedSender<Output>) {
        loop {
            match commands.recv_timeout(TICK) {
                Ok(Command::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
                Ok(cmd) => {
                    self.timed_handle(cmd, &out);
                    // Handle everything already queued before ticking.
                    while let Ok(cmd) = commands.try_recv() {
                        if matches!(cmd, Command::Shutdown) {
                            self.stop();
                            return;
                        }
                        self.timed_handle(cmd, &out);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
            let start = Instant::now();
            self.tick(&out);
            let now = Instant::now();
            self.slow.note("tick", now - start, now);
        }
        self.stop();
    }

    fn stop(&mut self) {
        let _ = self.protocol.stop();
        self.pair.close();
        info!("engine stopped");
    }

    fn timed_handle(&mut self, cmd: Command, out: &UnboundedSender<Output>) {
        let kind = match &cmd {
            Command::StreamUp(_) => "stream up",
            Command::StreamBody(..) => "received",
            Command::StreamDown(_) => "stream down",
            Command::Send { .. } => "send",
            Command::Shutdown => "shutdown",
        };
        let start = Instant::now();
        self.handle(cmd, out);
        let now = Instant::now();
        self.slow.note(kind, now - start, now);
    }

    fn handle(&mut self, cmd: Command, out: &UnboundedSender<Output>) {
        match cmd {
            Command::StreamUp(peer) => {
                self.with_wifi_direct(|t| t.on_peer_connected(peer.clone()));
                self.protocol.on_neighbor_discovered(&peer);
            }
            Command::StreamBody(peer, body) => {
                let Some(slot) = self.slot() else { return };
                if let Err(e) = slot.on_data_received_from(body, peer.clone()) {
                    debug!(%peer, error = %e, "the transport refused a frame");
                    return;
                }
                // Drained before the reachability notice, as the SDK's own
                // hosts do, so a handshake confirmation lands first.
                while self.protocol.receive_message().is_some() {}
                self.protocol.on_neighbor_discovered(&peer);
            }
            Command::StreamDown(peer) => {
                let held = self
                    .with_wifi_direct(|t| t.on_peer_disconnected(&peer))
                    .unwrap_or(false);
                if held {
                    self.protocol.on_neighbor_lost(&peer);
                }
            }
            Command::Send {
                peer,
                content,
                mode,
            } => self.send(peer, content, mode, out),
            Command::Shutdown => {}
        }
        self.drain(out);
    }

    fn send(
        &mut self,
        peer: String,
        content: String,
        mode: SendMode,
        out: &UnboundedSender<Output>,
    ) {
        let reliable = |protocol: &mut OfflineProtocol, critical: bool, expires_at_ms: i64| {
            protocol.send_message_with(
                peer.as_str(),
                content.as_str(),
                SendMessageOptions {
                    priority: Some(if critical {
                        MessagePriority::Critical
                    } else {
                        MessagePriority::High
                    }),
                    expires_at_ms: Some(expires_at_ms),
                    ..Default::default()
                },
            )
        };
        let result = match mode {
            SendMode::Reliable {
                critical,
                expires_at_ms,
            } => reliable(&mut self.protocol, critical, expires_at_ms),
            SendMode::Telemetry {
                fallback_expires_at_ms,
            } => {
                let first = self.protocol.send_message_with(
                    peer.as_str(),
                    content.as_str(),
                    SendMessageOptions {
                        priority: Some(MessagePriority::Low),
                        ephemeral: true,
                        ..Default::default()
                    },
                );
                match (first, fallback_expires_at_ms) {
                    (Err(SdkError::Transport(TransportError::PeerNotReachable(_))), Some(at)) => {
                        // No direct link: let the SDK carry it over the mesh,
                        // briefly. Low priority keeps it behind commands.
                        self.protocol.send_message_with(
                            peer.as_str(),
                            content.as_str(),
                            SendMessageOptions {
                                priority: Some(MessagePriority::Low),
                                expires_at_ms: Some(at),
                                ..Default::default()
                            },
                        )
                    }
                    (r, _) => r,
                }
            }
        };
        if let Err(e) = result {
            let _ = out.send(Output::SendFailed {
                peer,
                reason: e.to_string(),
            });
        }
    }

    fn tick(&mut self, out: &UnboundedSender<Output>) {
        if let Err(e) = self.protocol.process() {
            debug!(error = %e, "engine process");
        }
        for _ in 0..MAX_RECEIVES_PER_TICK {
            if self.protocol.receive_message().is_none() {
                break;
            }
        }
        self.drain(out);
    }

    fn drain(&mut self, out: &UnboundedSender<Output>) {
        // Outbound bodies for the streams.
        if let Some(slot) = self.slot() {
            loop {
                match slot.get_next_message() {
                    Ok(Some((to, body))) => {
                        let _ = out.send(Output::Wire { to, body });
                    }
                    Ok(None) => break,
                    Err(e) => debug!(error = %e, "an outbound message failed"),
                }
            }
        }
        // Events.
        let events: Vec<Event> = match self.events.lock() {
            Ok(mut q) => q.drain(..).collect(),
            Err(_) => Vec::new(),
        };
        for event in events {
            match event {
                Event::MessageReceived {
                    sender, content, ..
                } => {
                    if wire::is_ours(&content) {
                        let _ = out.send(Output::Inbound {
                            from: sender,
                            content,
                        });
                    }
                }
                Event::SecureSessionEstablished {
                    peer_id,
                    is_session: true,
                    ..
                } => {
                    info!(peer = %peer_id, "secure session ready");
                    let _ = out.send(Output::SessionReady(peer_id));
                }
                Event::MessageFailed { reason, .. } => {
                    debug!(%reason, "message failed");
                }
                Event::SecureSessionFailed { peer_id, reason } => {
                    warn!(peer = %peer_id, %reason, "secure session failed");
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod slow_call_tests {
    use super::*;

    #[test]
    fn slow_calls_are_summed_and_reported_at_most_every_ten_seconds() {
        let t0 = Instant::now();
        let mut s = SlowCalls::default();
        s.note("send", Duration::from_millis(5), t0);
        assert_eq!(s.count, 0);
        assert!(s.reported.is_none(), "a fast call is not reported");
        s.note("send", Duration::from_millis(300), t0);
        assert_eq!(
            s.reported,
            Some(t0),
            "the first slow call is reported at once"
        );
        assert_eq!(s.count, 0);
        s.note(
            "received",
            Duration::from_millis(900),
            t0 + Duration::from_secs(1),
        );
        s.note(
            "tick",
            Duration::from_millis(400),
            t0 + Duration::from_secs(2),
        );
        assert_eq!(s.count, 2, "held until ten seconds after the last report");
        assert_eq!(s.worst_kind, "received");
        assert_eq!(s.total, Duration::from_millis(1300));
        s.note("tick", Duration::ZERO, t0 + Duration::from_secs(10));
        assert_eq!(s.count, 0);
        assert_eq!(s.reported, Some(t0 + Duration::from_secs(10)));
    }
}
