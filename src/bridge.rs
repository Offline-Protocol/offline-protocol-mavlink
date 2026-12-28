// SPDX-License-Identifier: AGPL-3.0-only
//! The bridge: local endpoints on one side, mesh peers on the other.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::clock::{wait_for_clock, PeerClock, WallWatch, CLOCK_WAIT, WARN_MS};
use crate::config::{Config, NoLinkTelemetry};
use crate::endpoint::{self, LocalEvent};
use crate::frame::{parse_one, Frame, UnknownPolicy};
use crate::mesh::engine::{self, Command, EngineSettings, Output, SendMode};
use crate::mesh::streams::{Admission, Backlog, LinkEvent, Streams};
use crate::policy::{Class, LatestKey, Policy};
use crate::reorder::{next_session, Reorder, Sequencer};
use crate::router::{Dedup, Origin, Router, Source};
use crate::scheduler::{backlog_hold_bytes, Limits, PeerQueue};
use crate::wire;

/// How long a learned route stays valid without traffic.
const ROUTE_TTL: Duration = Duration::from_secs(60);
/// How often a bridge waiting for a new peer's clock sends it its own.
const BEACON_EVERY: Duration = Duration::from_millis(250);

/// Bridge-wide counters.
#[derive(Debug, Default, Clone, Copy)]
pub struct Counters {
    /// Frames read from local endpoints.
    pub local_in: u64,
    /// Frames received from the mesh.
    pub mesh_in: u64,
    /// Duplicate frames from the mesh, dropped.
    pub duplicates: u64,
    /// Frames from a local endpoint that were our own mesh deliveries echoed back.
    pub echoes: u64,
    /// Frames not sent over the mesh because their class is drop.
    pub policy_dropped: u64,
    /// Frames dropped because an endpoint queue was full.
    pub endpoint_overflow: u64,
    /// Batches from addresses that are not allowed.
    pub refused_senders: u64,
    /// Malformed batches or frames from the mesh.
    pub malformed: u64,
    /// Sends the SDK refused or failed.
    pub send_failures: u64,
}

struct Peer {
    queue: PeerQueue,
    linked: bool,
    seq: Sequencer,
    reorder: Reorder,
    clock: PeerClock,
    /// Clock offset last warned about.
    clock_warned: Option<i64>,
    /// When the current stream to this peer came up, or its secure session
    /// became ready after that.
    linked_at: Option<Instant>,
    /// When a clock beacon last went to this peer.
    beacon_at: Option<Instant>,
}

/// Expiry for a message handed to the SDK at `sent_ms` (this bridge's
/// wall clock), with `allowance_ms` for the peer's clock being ahead. One
/// clock reading per flush is used for the jump check, the batch's
/// `sent_ms` and this, so a clock step cannot fall between them.
fn expiry_ms(sent_ms: u64, ttl_ms: u64, allowance_ms: u64) -> i64 {
    i64::try_from(sent_ms.saturating_add(ttl_ms).saturating_add(allowance_ms)).unwrap_or(i64::MAX)
}

fn wall_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

struct State {
    /// What is on its way to a peer and not yet acknowledged.
    backlog: Box<dyn Fn(&str) -> Backlog + Send>,
    /// Above this backlog, only reliable frames leave.
    backlog_hold: usize,
    policy: Policy,
    router: Router,
    dedup: Dedup,
    endpoints: BTreeMap<u32, (String, mpsc::Sender<Vec<u8>>)>,
    peers: HashMap<String, Peer>,
    admission: Admission,
    limits: Limits,
    nolink: NoLinkTelemetry,
    command_ttl_ms: u64,
    telemetry_ttl_ms: u64,
    session: u64,
    reorder_hold: Duration,
    counters: Counters,
    wall: WallWatch,
}

impl State {
    fn peer(&mut self, address: &str, now: Instant) -> &mut Peer {
        let limits = self.limits;
        let (session, hold) = (self.session, self.reorder_hold);
        self.peers
            .entry(address.to_string())
            .or_insert_with(|| Peer {
                queue: PeerQueue::new(limits, now),
                linked: false,
                seq: Sequencer::new(session),
                reorder: Reorder::new(hold),
                clock: PeerClock::default(),
                clock_warned: None,
                linked_at: None,
                beacon_at: None,
            })
    }

    fn write_local(&mut self, ids: &[u32], bytes: &[u8]) {
        for id in ids {
            if let Some((name, tx)) = self.endpoints.get(id) {
                if tx.try_send(bytes.to_vec()).is_err() {
                    self.counters.endpoint_overflow += 1;
                    debug!(endpoint = %name, "endpoint queue full; frame dropped");
                }
            }
        }
    }

    fn on_local(&mut self, id: u32, frame: Frame, now: Instant) {
        self.counters.local_in += 1;
        if self.dedup.check(&frame.bytes, now) == Some(Origin::FromMesh) {
            // Something on the local side echoed a frame we delivered from
            // the mesh. Sending it back would loop.
            self.counters.echoes += 1;
            return;
        }
        let source = Source::Endpoint(id);
        self.router.learn_frame(&frame, &source, now);
        let target = frame.target();
        let endpoint_ids: Vec<u32> = self.endpoints.keys().copied().collect();
        let t = self.router.route(&source, target, &endpoint_ids, now);
        self.write_local(&t.endpoints, &frame.bytes);
        if !t.to_mesh {
            return;
        }
        let class = self.policy.class_of(&frame);
        if class == Class::Drop {
            self.counters.policy_dropped += 1;
            return;
        }
        let dests: Vec<String> = match t.peers {
            Some(p) => p,
            None => self.peers.keys().cloned().collect(),
        };
        if dests.is_empty() {
            return;
        }
        self.dedup.remember(&frame.bytes, Origin::SentToMesh, now);
        let critical = Policy::is_critical(frame.msgid);
        let interval = self.policy.interval_ms(frame.msgid);
        let key = LatestKey::of(&frame);
        let nolink = self.nolink;
        for d in dests {
            let peer = self.peer(&d, now);
            match class {
                Class::Reliable => peer
                    .queue
                    .push_reliable_at(frame.bytes.clone(), critical, now),
                Class::Latest => {
                    if interval.is_some() && (peer.linked || nolink == NoLinkTelemetry::Reliable) {
                        peer.queue
                            .push_latest(key.clone(), frame.bytes.clone(), now);
                    }
                }
                Class::Drop => {}
            }
        }
    }

    fn on_mesh(&mut self, from: String, content: &str, now: Instant) {
        if !self.admission.admits(&from) {
            self.counters.refused_senders += 1;
            warn!(peer = %from, "batch from an address that is not allowed to exchange MAVLink; dropped");
            return;
        }
        let (kind, header, frames) = match wire::decode(content) {
            Ok(b) => b,
            Err(_) => {
                self.counters.malformed += 1;
                return;
            }
        };
        if kind == wire::Kind::Reliable {
            debug!(peer = %from, batch = header.batch, reliable = header.reliable, frames = frames.len(), "reliable batch in");
        }
        let peer = self.peer(&from, now);
        let ready = peer.reorder.accept(kind, header, frames, now);
        if peer.reorder.session() == Some(header.session) {
            peer.clock
                .sample(header.session, header.sent_ms, wall_ms(), now);
            if let Some(ahead) = peer.clock.ahead_ms(now) {
                let worth = peer.clock.settled(now)
                    && ahead.abs() >= WARN_MS
                    && peer
                        .clock_warned
                        .is_none_or(|w| (w - ahead).abs() >= WARN_MS.max(ahead.abs() / 10));
                if worth {
                    peer.clock_warned = Some(ahead);
                    warn!(
                        peer = %from,
                        ahead_ms = ahead,
                        "this peer's clock differs from ours; message expiry is adjusted for it, but keep the clocks in sync (see docs/TROUBLESHOOTING.md)"
                    );
                }
            }
        }
        for frames in ready {
            self.deliver(&from, frames, now);
        }
    }

    /// Writes frames that came from a mesh peer to the local endpoints.
    fn deliver(&mut self, from: &str, frames: Vec<Vec<u8>>, now: Instant) {
        let source = Source::Peer(from.to_string());
        let endpoint_ids: Vec<u32> = self.endpoints.keys().copied().collect();
        for bytes in frames {
            let Some(frame) = parse_one(&bytes) else {
                self.counters.malformed += 1;
                continue;
            };
            self.counters.mesh_in += 1;
            if self.dedup.check(&frame.bytes, now).is_some() {
                self.counters.duplicates += 1;
                continue;
            }
            self.dedup.remember(&frame.bytes, Origin::FromMesh, now);
            self.router.learn_frame(&frame, &source, now);
            let t = self
                .router
                .route(&source, frame.target(), &endpoint_ids, now);
            self.write_local(&t.endpoints, &frame.bytes);
        }
    }

    fn flush(&mut self, now: Instant, engine: &std::sync::mpsc::Sender<Command>) {
        let fallback = match self.nolink {
            NoLinkTelemetry::Reliable => Some(self.telemetry_ttl_ms),
            NoLinkTelemetry::Drop => None,
        };
        let mut ready = Vec::new();
        for (address, peer) in self.peers.iter_mut() {
            for frames in peer.reorder.tick(now) {
                ready.push((address.clone(), frames));
            }
        }
        for (from, frames) in ready {
            self.deliver(&from, frames, now);
        }
        let sent_ms = wall_ms();
        if let Some(jump) = self.wall.check(now, sent_ms) {
            warn!(
                jump_ms = jump,
                "this bridge's clock jumped; peer clock estimates moved with it"
            );
            for peer in self.peers.values_mut() {
                peer.clock.shift(-jump);
            }
        }
        for (address, peer) in self.peers.iter_mut() {
            let known = peer.clock.ahead_ms(now).is_some();
            // Right after a peer's session is ready, tell it our clock with
            // empty telemetry batches, which carry the clock and nothing
            // else, so neither side has to wait for the other's traffic.
            let fresh = peer
                .linked_at
                .is_some_and(|t| now.saturating_duration_since(t) < CLOCK_WAIT);
            if fresh
                && peer
                    .beacon_at
                    .is_none_or(|t| now.saturating_duration_since(t) >= BEACON_EVERY)
            {
                peer.beacon_at = Some(now);
                let mut header = peer.seq.stamp(wire::Kind::Latest);
                header.sent_ms = sent_ms;
                let _ = engine.send(Command::Send {
                    peer: address.clone(),
                    content: wire::encode(wire::Kind::Latest, header, &[]),
                    mode: SendMode::Telemetry {
                        fallback_expires_at_ms: None,
                    },
                });
            }
            if wait_for_clock(peer.linked_at, known, now) {
                // Nothing is lost by waiting: frames stay queued here.
                continue;
            }
            // The SDK's expiry is judged by the receiver's clock: allow for
            // how far ahead it is (see crate::clock).
            let allowance = peer.clock.expiry_allowance_ms(now);
            let expires = |ttl_ms: u64| expiry_ms(sent_ms, ttl_ms, allowance);
            // A stream that cannot keep up gets reliable frames only; see
            // crate::scheduler::backlog_hold_bytes.
            let room = (self.backlog)(address).room(self.backlog_hold);
            let ttl = Duration::from_millis(self.command_ttl_ms);
            for batch in peer.queue.poll_with_ttl(now, &self.policy, room, ttl) {
                let mode = match batch.kind {
                    wire::Kind::Reliable => SendMode::Reliable {
                        critical: batch.critical,
                        expires_at_ms: expires((ttl - batch.reliable_age).as_millis() as u64),
                    },
                    wire::Kind::Latest => {
                        if !peer.linked && fallback.is_none() {
                            continue;
                        }
                        SendMode::Telemetry {
                            fallback_expires_at_ms: fallback.map(expires),
                        }
                    }
                };
                let mut header = peer.seq.stamp(batch.kind);
                header.sent_ms = sent_ms;
                if batch.kind == wire::Kind::Reliable {
                    debug!(peer = %address, batch = header.batch, reliable = header.reliable, frames = batch.frames.len(), "reliable batch out");
                }
                let content = wire::encode(batch.kind, header, &batch.frames);
                let _ = engine.send(Command::Send {
                    peer: address.clone(),
                    content,
                    mode,
                });
            }
        }
    }

    fn log_stats(&mut self) {
        let c = &self.counters;
        info!(
            local_in = c.local_in,
            mesh_in = c.mesh_in,
            duplicates = c.duplicates,
            echoes = c.echoes,
            policy_dropped = c.policy_dropped,
            endpoint_overflow = c.endpoint_overflow,
            refused = c.refused_senders,
            malformed = c.malformed,
            send_failures = c.send_failures,
            endpoints = self.endpoints.len(),
            "stats"
        );
        let now = Instant::now();
        for (address, p) in self.peers.iter_mut() {
            let clock = p
                .clock
                .ahead_ms(now)
                .map_or_else(|| "unknown".to_string(), |v| v.to_string());
            let s = p.queue.stats;
            info!(
                peer = %address,
                linked = p.linked,
                reliable_queued = p.queue.reliable_len(),
                reliable_overflow = s.reliable_overflow,
                reliable_expired = s.reliable_expired,
                latest_waiting = p.queue.latest_len(),
                coalesced = s.coalesced,
                expired = s.expired,
                keys_refused = s.keys_refused,
                backlogged = s.backlogged,
                overtaken = s.overtaken,
                frames_out = s.frames_out,
                bytes_out = s.bytes_out,
                held = p.reorder.stats.held,
                skipped = p.reorder.stats.skipped,
                late = p.reorder.stats.late,
                stale = p.reorder.stats.stale,
                repeated = p.reorder.stats.repeated,
                restarts = p.reorder.stats.restarts,
                clock_ahead_ms = clock,
                "peer stats"
            );
        }
    }
}

/// Engine settings from a configuration.
pub fn engine_settings(config: &Config) -> Result<EngineSettings> {
    Ok(EngineSettings {
        app_label: config.node.app_label.clone(),
        profile: config.node.name.clone(),
        data_dir: config.node.data_dir.clone(),
        store_key: config.store_key()?,
    })
}

/// Runs the bridge until SIGINT or SIGTERM.
pub async fn run(config: Config) -> Result<()> {
    let settings = engine_settings(&config)?;
    let policy = config.policy()?;
    let (out_tx, out_rx) = mpsc::unbounded_channel();
    let engine = engine::spawn(settings, out_tx)?;
    run_with_engine(config, policy, engine, out_rx).await
}

async fn run_with_engine(
    config: Config,
    policy: Policy,
    engine: engine::EngineHandle,
    mut out_rx: mpsc::UnboundedReceiver<Output>,
) -> Result<()> {
    info!(address = %engine.address, "this bridge's address");

    let allowed: HashSet<String> = config.allowed_addresses().into_iter().collect();
    let relay: HashSet<String> = config.relay_addresses().into_iter().collect();
    let admission = Admission {
        allow: allowed.clone(),
        relay: relay.clone(),
        any: config.mesh.allow_any_peer,
    };
    if admission.any {
        warn!("mesh.allow_any_peer is on: any device except an explicit relay that reaches this bridge can exchange MAVLink with it");
    } else if allowed.is_empty() && relay.is_empty() {
        warn!("no peers are allowed (mesh.allow, mesh.relay_allow and mesh.peers[].address are empty): nothing will cross the mesh");
    } else if allowed.is_empty() {
        info!(relayed = relay.len(), "relay only: this bridge holds streams for the SDK to forward through and exchanges no MAVLink");
    }

    let (link_tx, mut link_rx) = mpsc::unbounded_channel();
    let streams = Streams::new(
        engine.address.clone(),
        engine.assertion.clone(),
        admission.clone(),
        config.mesh.max_streams,
        engine.commands.clone(),
        link_tx,
    );
    if let Some(listen) = config.mesh.listen {
        let listener = tokio::net::TcpListener::bind(listen)
            .await
            .with_context(|| format!("binding mesh.listen {listen}"))?;
        info!(%listen, "accepting peer streams");
        tokio::spawn(streams.clone().listen(listener));
    }
    for p in &config.mesh.peers {
        if let Some(host) = &p.host {
            tokio::spawn(streams.clone().dial(host.clone(), p.address.clone()));
        }
    }

    let (local_tx, mut local_rx) = mpsc::channel(4096);
    let unknown = if config.traffic.forward_unknown {
        UnknownPolicy::Forward
    } else {
        UnknownPolicy::Drop
    };
    let ctx = endpoint::Ctx::new(local_tx, unknown);
    for (i, e) in config.endpoints.iter().enumerate() {
        endpoint::spawn(e.clone(), i, ctx.clone());
    }

    let session_file = config
        .node
        .data_dir
        .join(format!("session-{}", config.node.name));
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let (session, err) = next_session(&session_file, now_ms);
    if let Some(e) = err {
        warn!(file = %session_file.display(), error = %e, "cannot save the session id; if this bridge restarts with its clock set back, peers take a few seconds longer to accept its telemetry");
    }
    debug!(session, "session id");

    let t = &config.traffic;
    let now = Instant::now();
    let backlog_streams = streams.clone();
    let mut state = State {
        backlog: Box::new(move |a| backlog_streams.backlog(a)),
        backlog_hold: backlog_hold_bytes(t.max_bytes_per_sec),
        policy,
        router: Router::new(ROUTE_TTL, t.local_forwarding),
        dedup: Dedup::new(Duration::from_millis(t.dedup_window_ms)),
        endpoints: BTreeMap::new(),
        peers: HashMap::new(),
        admission,
        limits: Limits {
            bytes_per_sec: t.max_bytes_per_sec,
            max_batch_bytes: t.max_batch_bytes,
            reliable_cap: t.reliable_queue_frames,
            max_age: Duration::from_millis(t.telemetry_max_age_ms),
        },
        nolink: t.telemetry_without_direct_link,
        command_ttl_ms: t.command_ttl_ms,
        telemetry_ttl_ms: t.telemetry_ttl_ms,
        session,
        reorder_hold: Duration::from_millis(t.reorder_hold_ms),
        counters: Counters::default(),
        wall: WallWatch::default(),
    };
    for a in &allowed {
        state.peer(a, now);
    }

    let mut flush = tokio::time::interval(Duration::from_millis(t.flush_interval_ms));
    flush.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let stats_every = t.stats_interval_s;
    let mut stats = tokio::time::interval(Duration::from_secs(stats_every.max(1)));
    stats.tick().await;
    let mut failures_logged = Instant::now() - Duration::from_secs(60);

    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);

    loop {
        tokio::select! {
            Some(ev) = local_rx.recv() => {
                let now = Instant::now();
                match ev {
                    LocalEvent::Open { id, name, tx } => {
                        state.endpoints.insert(id, (name, tx));
                    }
                    LocalEvent::Frame { id, frame } => state.on_local(id, frame, now),
                    LocalEvent::Closed { id } => {
                        state.endpoints.remove(&id);
                        state.router.forget_endpoint(id);
                    }
                }
            }
            out = out_rx.recv() => {
                // The engine thread owns the only sender. Without it no
                // traffic can cross the mesh and the supervisor must restart us.
                let out = out.context("the mesh engine stopped unexpectedly")?;
                let now = Instant::now();
                match out {
                    Output::Inbound { from, content } => {
                        streams.vouch(&from);
                        state.on_mesh(from, &content, now)
                    }
                    Output::Wire { to, body } => {
                        if !streams.send(&to, body) {
                            debug!(peer = %to, "no stream holds this address; body dropped");
                        }
                    }
                    Output::SessionReady(p) => {
                        streams.vouch(&p);
                        // Nothing reaches the peer before its session is
                        // ready, so the wait for its clock counts from here.
                        if let Some(peer) = state.peers.get_mut(&p) {
                            if peer.linked {
                                peer.linked_at = Some(now);
                            }
                        }
                        debug!(peer = %p, "session ready");
                    }
                    Output::SendFailed { peer, reason } => {
                        state.counters.send_failures += 1;
                        if failures_logged.elapsed() > Duration::from_secs(10) {
                            failures_logged = Instant::now();
                            debug!(%peer, %reason, "send failed");
                        }
                    }
                }
            }
            Some(link) = link_rx.recv() => {
                let now = Instant::now();
                match link {
                    // Only MAVLink peers are tracked; a relay's stream is
                    // the SDK's business.
                    LinkEvent::Up(p) if state.admission.admits(&p) => {
                        let peer = state.peer(&p, now);
                        peer.linked = true;
                        peer.linked_at = Some(now);
                    }
                    LinkEvent::Down(p) => {
                        if let Some(peer) = state.peers.get_mut(&p) {
                            peer.linked = false;
                            peer.linked_at = None;
                        }
                    }
                    LinkEvent::Up(_) => {}
                }
            }
            _ = flush.tick() => state.flush(Instant::now(), &engine.commands),
            _ = stats.tick(), if stats_every > 0 => state.log_stats(),
            _ = &mut shutdown => {
                info!("shutting down");
                break;
            }
        }
    }
    state.log_stats();
    tokio::task::spawn_blocking(move || engine.shutdown())
        .await
        .ok();
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn engine_exit_stops_the_bridge() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::parse(include_str!("../examples/relay.toml")).unwrap();
        cfg.node.data_dir = dir.path().to_owned();
        cfg.mesh.listen = None;
        let policy = cfg.policy().unwrap();
        let settings = EngineSettings {
            app_label: cfg.node.app_label.clone(),
            profile: cfg.node.name.clone(),
            data_dir: cfg.node.data_dir.clone(),
            store_key: [42; 32],
        };
        let (tx, rx) = mpsc::unbounded_channel();
        let engine = engine::spawn(settings, tx).unwrap();
        // Stop the engine independently, without signalling the bridge.
        engine.commands.send(Command::Shutdown).unwrap();
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            run_with_engine(cfg, policy, engine, rx),
        )
        .await
        .expect("the bridge kept running after its engine exited")
        .unwrap_err();
        assert!(error.to_string().contains("engine stopped unexpectedly"));
    }

    #[test]
    fn reliable_ttl_includes_time_waiting_for_flush() {
        use crate::frame::tests::{encode, heartbeat};
        let mut state = State {
            backlog: Box::new(|_| Backlog::default()),
            backlog_hold: 4096,
            policy: Policy::new(2.0, 1.0, true),
            router: Router::new(ROUTE_TTL, false),
            dedup: Dedup::new(Duration::from_secs(1)),
            endpoints: BTreeMap::new(),
            peers: HashMap::new(),
            admission: Admission {
                allow: HashSet::new(),
                relay: HashSet::new(),
                any: true,
            },
            limits: Limits {
                bytes_per_sec: 4096,
                max_batch_bytes: 512,
                reliable_cap: 8,
                max_age: Duration::from_secs(1),
            },
            nolink: NoLinkTelemetry::Drop,
            command_ttl_ms: 1000,
            telemetry_ttl_ms: 3000,
            session: 1,
            reorder_hold: Duration::from_secs(1),
            counters: Counters::default(),
            wall: WallWatch::default(),
        };
        state.policy.set_class(0, Class::Reliable);
        let start = Instant::now();
        state.peer("peer", start);
        let frame = |seq| {
            let bytes = encode(&heartbeat(), 1, 1, seq, mavlink::MavlinkVersion::V2);
            parse_one(&bytes).unwrap()
        };
        state.on_local(1, frame(1), start);
        state.on_local(1, frame(2), start + Duration::from_millis(750));
        let (tx, rx) = std::sync::mpsc::channel();
        state.flush(start + Duration::from_secs(1), &tx);
        let Command::Send {
            content,
            mode: SendMode::Reliable { expires_at_ms, .. },
            ..
        } = rx.try_recv().unwrap()
        else {
            panic!("expected a reliable batch")
        };
        let (_, header, frames) = wire::decode(&content).unwrap();
        assert_eq!(frames, vec![frame(2).bytes]);
        assert_eq!(expires_at_ms - header.sent_ms as i64, 750);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn the_expiry_is_fixed_from_the_flush_clock_reading() {
        // The engine thread used to add the TTL to its own reading. With
        // the clock stepped 30 s back in between, a message got
        // (W - 30 s) + TTL + allowance-for-W: 15 s in the past at the peer.
        // The expiry now comes from the reading the allowance was made for.
        let w = 1_798_409_000_000u64;
        assert_eq!(expiry_ms(w, 15_000, 0), 1_798_409_015_000);
        assert_eq!(expiry_ms(w, 15_000, 30_000), 1_798_409_045_000);
        assert_eq!(expiry_ms(u64::MAX, 1, 1), i64::MAX);
    }
}
