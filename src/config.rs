// SPDX-License-Identifier: AGPL-3.0-only
//! TOML configuration. Every option is documented in docs/CONFIGURATION.md.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::frame::message_id_from_name;
use crate::policy::{Class, Policy};

/// The whole configuration file.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// This bridge's identity and storage.
    pub node: NodeConfig,
    /// How this bridge reaches other bridges.
    #[serde(default)]
    pub mesh: MeshConfig,
    /// Local MAVLink endpoints (flight controller, ground station, router).
    #[serde(default, rename = "endpoint")]
    pub endpoints: Vec<EndpointConfig>,
    /// What crosses the mesh, and how often.
    #[serde(default)]
    pub traffic: TrafficConfig,
}

/// `[node]`
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeConfig {
    /// Profile name. Together with `app_label` it selects the identity in
    /// `data_dir`. Letters, digits, `-` and `_`.
    pub name: String,
    /// Directory holding the sealed identity and delivery state.
    pub data_dir: PathBuf,
    /// Application label shared by every bridge in one deployment.
    #[serde(default = "default_app_label")]
    pub app_label: String,
    /// Environment variable holding the 64-hex-digit store key.
    #[serde(default = "default_store_key_env")]
    pub store_key_env: String,
    /// File holding the store key (hex). Used instead of the variable when set.
    #[serde(default)]
    pub store_key_file: Option<PathBuf>,
}

fn default_app_label() -> String {
    "op-mavlink".to_string()
}
fn default_store_key_env() -> String {
    "OFFLINE_PROTOCOL_STORE_KEY".to_string()
}

/// `[mesh]`
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeshConfig {
    /// Address to accept peer streams on, for example `0.0.0.0:14600`.
    /// Leave unset to only dial out.
    #[serde(default)]
    pub listen: Option<SocketAddr>,
    /// Bridges to dial.
    #[serde(default)]
    pub peers: Vec<PeerConfig>,
    /// Addresses (`off1...`) allowed to exchange MAVLink with this bridge.
    /// Addresses in `peers` are allowed automatically.
    #[serde(default)]
    pub allow: Vec<String>,
    /// Addresses allowed to hold a peer stream with this bridge so the SDK
    /// can forward through it, but not to exchange MAVLink with it. Use it
    /// on a relay for the bridges it relays between, and on an end bridge
    /// for a relay that dials it.
    #[serde(default)]
    pub relay_allow: Vec<String>,
    /// Accept any peer that proves an identity. For lab use only: anyone on
    /// the network could then send commands to your vehicle.
    #[serde(default)]
    pub allow_any_peer: bool,
    /// Streams this bridge holds at once.
    #[serde(default = "default_max_streams")]
    pub max_streams: usize,
}

fn default_max_streams() -> usize {
    16
}

impl Default for MeshConfig {
    fn default() -> Self {
        Self {
            listen: None,
            peers: Vec::new(),
            allow: Vec::new(),
            relay_allow: Vec::new(),
            allow_any_peer: false,
            max_streams: default_max_streams(),
        }
    }
}

/// One `[[mesh.peers]]` entry.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerConfig {
    /// `host:port` to dial. Host names are resolved at every dial.
    #[serde(default)]
    pub host: Option<String>,
    /// The peer's address (`off1...`). When set, the stream must prove it.
    #[serde(default)]
    pub address: Option<String>,
    /// Exchange MAVLink with this peer. Set to false for a relay: the stream
    /// is held so the SDK can forward through it, but no MAVLink is sent to
    /// it and none is accepted from it.
    #[serde(default = "d_true")]
    pub mavlink: bool,
}

/// One `[[endpoint]]` entry.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointConfig {
    /// Name used in logs.
    #[serde(default)]
    pub name: Option<String>,
    /// Endpoint kind.
    #[serde(rename = "type")]
    pub kind: EndpointKind,
    /// Local address to bind (udp-server, tcp-server; optional for udp-client).
    #[serde(default)]
    pub listen: Option<SocketAddr>,
    /// Remote address (udp-client, tcp-client). Host names allowed.
    #[serde(default)]
    pub remote: Option<String>,
    /// Serial device path (serial).
    #[serde(default)]
    pub device: Option<String>,
    /// Serial baud rate (serial).
    #[serde(default = "default_baud")]
    pub baud: u32,
}

fn default_baud() -> u32 {
    57600
}

/// Endpoint kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EndpointKind {
    /// Listen on UDP and reply to whoever sent us data (like mavlink-router's server mode).
    UdpServer,
    /// Send to a fixed UDP address (QGroundControl, Mission Planner listen on 14550).
    UdpClient,
    /// Accept TCP connections (each connection is its own endpoint).
    TcpServer,
    /// Connect to a TCP server (ArduPilot SITL on 5760, MAVProxy, mavlink-router).
    TcpClient,
    /// A serial port (flight controller UART, telemetry radio).
    Serial,
}

/// What a latest-class message does when its peer has no direct link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NoLinkTelemetry {
    /// Send through the SDK's acknowledged delivery with a short expiry, so
    /// it can be relayed over more than one hop.
    Reliable,
    /// Do not send telemetry without a direct link.
    Drop,
}

/// `[traffic]`
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrafficConfig {
    /// Byte budget per peer per second, counting estimated overhead.
    #[serde(default = "d_max_bps")]
    pub max_bytes_per_sec: u64,
    /// How often queued frames are sent, in milliseconds.
    #[serde(default = "d_flush")]
    pub flush_interval_ms: u64,
    /// Largest batch of frames in one SDK message, in bytes of MAVLink.
    #[serde(default = "d_batch")]
    pub max_batch_bytes: usize,
    /// Rate for latest-class messages without their own rate, in Hz.
    #[serde(default = "d_rate")]
    pub default_rate_hz: f64,
    /// Rate for HEARTBEAT, in Hz.
    #[serde(default = "d_hb")]
    pub heartbeat_rate_hz: f64,
    /// Expiry of a reliable frame: after this long it is not delivered.
    #[serde(default = "d_cmd_ttl")]
    pub command_ttl_ms: u64,
    /// Expiry of telemetry sent through acknowledged delivery.
    #[serde(default = "d_tel_ttl")]
    pub telemetry_ttl_ms: u64,
    /// A latest-class frame older than this is discarded instead of sent.
    #[serde(default = "d_max_age")]
    pub telemetry_max_age_ms: u64,
    /// What telemetry does toward a peer with no direct link.
    #[serde(default = "d_nolink")]
    pub telemetry_without_direct_link: NoLinkTelemetry,
    /// Reliable frames queued per peer before the oldest are dropped.
    #[serde(default = "d_qcap")]
    pub reliable_queue_frames: usize,
    /// Forward message ids that are not in the bundled dialect.
    #[serde(default = "d_true")]
    pub forward_unknown: bool,
    /// Forward frames between local endpoints, like mavlink-router.
    #[serde(default = "d_true")]
    pub local_forwarding: bool,
    /// Window in which an identical frame is treated as a duplicate.
    #[serde(default = "d_dedup")]
    pub dedup_window_ms: u64,
    /// How long a reliable batch that arrived early waits for the ones sent
    /// before it, before the bridge gives up on them and moves on.
    #[serde(default = "d_reorder_hold")]
    pub reorder_hold_ms: u64,
    /// Per-message rates in Hz, by name or numeric id. 0 means never send.
    #[serde(default)]
    pub rates: BTreeMap<String, f64>,
    /// Per-message class overrides: `reliable`, `latest` or `drop`.
    #[serde(default)]
    pub classes: BTreeMap<String, ClassName>,
    /// How often counters are logged, in seconds. 0 turns it off.
    #[serde(default = "d_stats")]
    pub stats_interval_s: u64,
}

/// A class name in configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ClassName {
    /// See [`Class::Reliable`].
    Reliable,
    /// See [`Class::Latest`].
    Latest,
    /// See [`Class::Drop`].
    Drop,
}

fn d_max_bps() -> u64 {
    16_000
}
fn d_flush() -> u64 {
    50
}
fn d_batch() -> usize {
    2048
}
fn d_rate() -> f64 {
    2.0
}
fn d_hb() -> f64 {
    1.0
}
fn d_cmd_ttl() -> u64 {
    15_000
}
fn d_tel_ttl() -> u64 {
    3_000
}
fn d_max_age() -> u64 {
    3_000
}
fn d_nolink() -> NoLinkTelemetry {
    NoLinkTelemetry::Reliable
}
fn d_qcap() -> usize {
    1024
}
fn d_true() -> bool {
    true
}
fn d_reorder_hold() -> u64 {
    2000
}
fn d_dedup() -> u64 {
    1_000
}
fn d_stats() -> u64 {
    60
}

impl Default for TrafficConfig {
    fn default() -> Self {
        toml::from_str("").expect("empty traffic table uses defaults")
    }
}

impl Config {
    /// Reads and validates a configuration file.
    pub fn load(path: &Path) -> Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("in {}", path.display()))
    }

    /// Parses and validates configuration text.
    pub fn parse(text: &str) -> Result<Self> {
        let config: Config = toml::from_str(text)?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<()> {
        let name_ok = !self.node.name.is_empty()
            && self.node.name.len() <= 64
            && self
                .node
                .name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if !name_ok {
            bail!("node.name must be 1-64 letters, digits, '-' or '_'");
        }
        for addr in self
            .allowed_addresses()
            .iter()
            .chain(&self.relay_addresses())
        {
            if !addr.starts_with("off1") {
                bail!("{addr:?} is not an Offline Protocol address (they start with off1)");
            }
        }
        for (i, p) in self.mesh.peers.iter().enumerate() {
            if p.host.is_none() && p.address.is_none() {
                bail!("mesh.peers[{i}] needs a host, an address, or both");
            }
            if !p.mavlink && p.address.is_none() {
                bail!("mesh.peers[{i}] has mavlink = false and needs an address");
            }
        }
        let mavlink = self.allowed_addresses();
        if let Some(a) = self.relay_addresses().iter().find(|a| mavlink.contains(a)) {
            bail!("{a} is listed both as a MAVLink peer and as a relay only");
        }
        if self.endpoints.is_empty() && (!mavlink.is_empty() || self.mesh.allow_any_peer) {
            bail!("at least one [[endpoint]] is required (only a relay with no MAVLink peers can have none)");
        }
        for (i, e) in self.endpoints.iter().enumerate() {
            let need = |ok: bool, what: &str| -> Result<()> {
                if !ok {
                    bail!("endpoint {i} ({:?}) needs `{what}`", e.kind);
                }
                Ok(())
            };
            match e.kind {
                EndpointKind::UdpServer | EndpointKind::TcpServer => {
                    need(e.listen.is_some(), "listen")?
                }
                EndpointKind::UdpClient | EndpointKind::TcpClient => {
                    need(e.remote.is_some(), "remote")?
                }
                EndpointKind::Serial => need(e.device.is_some(), "device")?,
            }
        }
        let t = &self.traffic;
        if t.max_bytes_per_sec < 256 {
            bail!("traffic.max_bytes_per_sec must be at least 256");
        }
        if t.flush_interval_ms == 0 || t.flush_interval_ms > 5_000 {
            bail!("traffic.flush_interval_ms must be 1-5000");
        }
        if t.max_batch_bytes < crate::frame::MAX_FRAME_LEN || t.max_batch_bytes > 64 * 1024 {
            bail!("traffic.max_batch_bytes must be 280-65536");
        }
        if t.command_ttl_ms < 1_000 {
            bail!("traffic.command_ttl_ms must be at least 1000");
        }
        if t.telemetry_ttl_ms < 1_000 {
            bail!("traffic.telemetry_ttl_ms must be at least 1000");
        }
        let range = |name: &str, v: u64, lo: u64, hi: u64| -> Result<()> {
            if v < lo || v > hi {
                bail!("traffic.{name} must be {lo} to {hi}");
            }
            Ok(())
        };
        const DAY_MS: u64 = 86_400_000;
        range("command_ttl_ms", t.command_ttl_ms, 1_000, DAY_MS)?;
        range("telemetry_ttl_ms", t.telemetry_ttl_ms, 1_000, DAY_MS)?;
        range(
            "telemetry_max_age_ms",
            t.telemetry_max_age_ms,
            100,
            3_600_000,
        )?;
        range(
            "reliable_queue_frames",
            t.reliable_queue_frames as u64,
            1,
            1_000_000,
        )?;
        range("dedup_window_ms", t.dedup_window_ms, 100, 60_000)?;
        range("reorder_hold_ms", t.reorder_hold_ms, 0, 60_000)?;
        range("stats_interval_s", t.stats_interval_s, 0, 86_400)?;
        if self.mesh.max_streams == 0 || self.mesh.max_streams > 1024 {
            bail!("mesh.max_streams must be 1 to 1024");
        }
        let rate = |name: &str, hz: f64| -> Result<()> {
            if !hz.is_finite() || hz < 0.0 {
                bail!("traffic.{name} must be a number of Hz, 0 or more (got {hz})");
            }
            Ok(())
        };
        rate("default_rate_hz", t.default_rate_hz)?;
        rate("heartbeat_rate_hz", t.heartbeat_rate_hz)?;
        for (name, hz) in &t.rates {
            rate(&format!("rates.{name}"), *hz)?;
        }
        for (i, e) in self.endpoints.iter().enumerate() {
            if e.kind == EndpointKind::Serial && e.baud == 0 {
                bail!("endpoint {i} (serial): baud must be more than 0");
            }
        }
        // Two sockets of the same protocol on one address: the second could
        // never bind and would retry forever.
        let mut bound: Vec<(bool, SocketAddr, String)> = Vec::new();
        if let Some(l) = self.mesh.listen {
            bound.push((true, l, "mesh.listen".to_string()));
        }
        for (i, e) in self.endpoints.iter().enumerate() {
            let tcp = match e.kind {
                EndpointKind::TcpServer => true,
                EndpointKind::UdpServer | EndpointKind::UdpClient => false,
                _ => continue,
            };
            if let Some(l) = e.listen {
                bound.push((tcp, l, format!("endpoint {i}")));
            }
        }
        for (i, (tcp, addr, what)) in bound.iter().enumerate() {
            if let Some((_, _, other)) = bound[..i]
                .iter()
                .find(|(t, a, _)| t == tcp && a == addr && addr.port() != 0)
            {
                bail!(
                    "{what} and {other} both use {} {addr}",
                    if *tcp { "TCP" } else { "UDP" }
                );
            }
        }
        self.policy()?;
        Ok(())
    }

    /// Every address allowed to exchange MAVLink with this bridge.
    pub fn allowed_addresses(&self) -> Vec<String> {
        let mut v: Vec<String> = self.mesh.allow.clone();
        v.extend(
            self.mesh
                .peers
                .iter()
                .filter(|p| p.mavlink)
                .filter_map(|p| p.address.clone()),
        );
        v.sort();
        v.dedup();
        v
    }

    /// Addresses allowed to hold a peer stream but not to exchange MAVLink.
    pub fn relay_addresses(&self) -> Vec<String> {
        let mut v: Vec<String> = self.mesh.relay_allow.clone();
        v.extend(
            self.mesh
                .peers
                .iter()
                .filter(|p| !p.mavlink)
                .filter_map(|p| p.address.clone()),
        );
        v.sort();
        v.dedup();
        v
    }

    /// The resolved traffic policy.
    pub fn policy(&self) -> Result<Policy> {
        let t = &self.traffic;
        let mut p = Policy::new(t.default_rate_hz, t.heartbeat_rate_hz, t.forward_unknown);
        for (name, hz) in &t.rates {
            p.set_rate(resolve_id(name)?, *hz);
        }
        for (name, class) in &t.classes {
            let class = match class {
                ClassName::Reliable => Class::Reliable,
                ClassName::Latest => Class::Latest,
                ClassName::Drop => Class::Drop,
            };
            p.set_class(resolve_id(name)?, class);
        }
        Ok(p)
    }

    /// The store key, from the file or the environment.
    pub fn store_key(&self) -> Result<[u8; 32]> {
        let raw = match &self.node.store_key_file {
            Some(path) => std::fs::read_to_string(path)
                .with_context(|| format!("reading store key file {}", path.display()))?,
            None => std::env::var(&self.node.store_key_env).with_context(|| {
                format!(
                    "the store key is missing: set {} (create one with `op-mavlink keygen`)",
                    self.node.store_key_env
                )
            })?,
        };
        let bytes = hex::decode(raw.trim()).context("the store key must be 64 hex digits")?;
        let key: [u8; 32] = bytes
            .try_into()
            .map_err(|_| anyhow::anyhow!("the store key must be 64 hex digits (32 bytes)"))?;
        Ok(key)
    }
}

/// A message id from a name (`ATTITUDE`) or a number (`30`).
pub fn resolve_id(name: &str) -> Result<u32> {
    if let Ok(n) = name.parse::<u32>() {
        if n > 0xFF_FFFF {
            bail!("message id {n} is out of range (MAVLink ids are 0 to 16777215)");
        }
        return Ok(n);
    }
    message_id_from_name(&name.to_ascii_uppercase())
        .with_context(|| format!("unknown MAVLink message name {name:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: &str = r#"
[node]
name = "drone-1"
data_dir = "/tmp/x"

[[endpoint]]
type = "udp-server"
listen = "127.0.0.1:14550"
"#;

    #[test]
    fn minimal_config_uses_defaults() {
        let c = Config::parse(MIN).unwrap();
        assert_eq!(c.node.app_label, "op-mavlink");
        assert_eq!(c.traffic.max_bytes_per_sec, 16_000);
        assert_eq!(
            c.traffic.telemetry_without_direct_link,
            NoLinkTelemetry::Reliable
        );
        assert!(!c.mesh.allow_any_peer);
    }

    #[test]
    fn full_example_parses() {
        for f in [
            "examples/drone.toml",
            "examples/ground.toml",
            "examples/relay.toml",
        ] {
            let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(f);
            Config::load(&path).unwrap_or_else(|e| panic!("{f}: {e:#}"));
        }
    }

    #[test]
    fn rejects_bad_values() {
        let bad = MIN.replace("drone-1", "drone 1");
        assert!(Config::parse(&bad).is_err());
        let bad = format!("{MIN}\n[mesh]\nallow = [\"nope\"]\n");
        assert!(Config::parse(&bad).is_err());
        let bad = format!("{MIN}\n[traffic.rates]\nNOT_A_MESSAGE = 1\n");
        assert!(Config::parse(&bad).is_err());
        let bad = MIN.replace("listen = \"127.0.0.1:14550\"", "");
        assert!(Config::parse(&bad).is_err());
        let bad = format!("{MIN}\n[traffic]\nunknown_option = 1\n");
        assert!(Config::parse(&bad).is_err());
    }

    #[test]
    fn relay_peers_are_not_mavlink_peers() {
        let text = format!(
            "{MIN}\n[mesh]\nrelay_allow = [\"off1r2\"]\n[[mesh.peers]]\naddress = \"off1g\"\n[[mesh.peers]]\nhost = \"10.0.0.1:14600\"\naddress = \"off1r\"\nmavlink = false\n"
        );
        let c = Config::parse(&text).unwrap();
        assert_eq!(c.allowed_addresses(), vec!["off1g".to_string()]);
        assert_eq!(
            c.relay_addresses(),
            vec!["off1r".to_string(), "off1r2".to_string()]
        );
        // mavlink = false needs an address.
        let bad = format!("{MIN}\n[[mesh.peers]]\nhost = \"10.0.0.1:14600\"\nmavlink = false\n");
        assert!(Config::parse(&bad).is_err());
        // One address cannot be both.
        let bad = format!("{MIN}\n[mesh]\nallow = [\"off1g\"]\nrelay_allow = [\"off1g\"]\n");
        assert!(Config::parse(&bad).is_err());
    }

    #[test]
    fn a_pure_relay_needs_no_endpoint() {
        let relay = "[node]\nname = \"r\"\ndata_dir = \"/tmp/r\"\n[mesh]\nlisten = \"0.0.0.0:14600\"\nrelay_allow = [\"off1a\", \"off1b\"]\n";
        let c = Config::parse(relay).unwrap();
        assert!(c.endpoints.is_empty());
        assert!(c.allowed_addresses().is_empty());
        // A bridge with MAVLink peers still needs one.
        let bad = relay.replace("relay_allow", "allow");
        assert!(Config::parse(&bad).is_err());
    }

    #[test]
    fn overrides_resolve_by_name_and_number() {
        let text = format!(
            "{MIN}\n[traffic.rates]\nATTITUDE = 10\n\"33\" = 0\n[traffic.classes]\nGPS_RTCM_DATA = \"latest\"\n"
        );
        let c = Config::parse(&text).unwrap();
        let p = c.policy().unwrap();
        assert_eq!(p.interval_ms(30), Some(100));
        assert_eq!(p.interval_ms(33), None);
    }
}
