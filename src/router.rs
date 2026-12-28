// SPDX-License-Identifier: AGPL-3.0-only
//! Routing by system and component id, and loop prevention.
//!
//! The bridge learns where each system lives from the frames it sees: a
//! system that sends from a local endpoint lives there, a system whose
//! frames arrive from a mesh peer lives behind that peer. A frame with a
//! target system goes only toward where that system lives; a broadcast
//! frame (target 0, or a message without target fields) goes everywhere
//! except back where it came from. Frames that arrived from the mesh are
//! never sent to the mesh again: relaying across hops is the SDK's job.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

use crate::frame::Frame;

/// Where a frame came from.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Source {
    /// A local endpoint, by id.
    Endpoint(u32),
    /// A mesh peer, by address.
    Peer(String),
}

#[derive(Debug, Clone)]
struct Seen {
    at: Instant,
}

#[derive(Debug)]
struct LocalRoute {
    system: Seen,
    components: HashMap<u8, Seen>,
}

/// Routing tables.
#[derive(Debug)]
pub struct Router {
    route_ttl: Duration,
    local_forwarding: bool,
    /// sysid -> endpoint -> system and component sightings
    local: HashMap<u8, HashMap<u32, LocalRoute>>,
    /// sysid -> peer -> last seen
    remote: HashMap<u8, HashMap<String, Seen>>,
}

/// Where a frame goes.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Targets {
    /// Local endpoint ids.
    pub endpoints: Vec<u32>,
    /// Mesh peers; `None` means every peer.
    pub peers: Option<Vec<String>>,
    /// Whether the frame goes to the mesh at all.
    pub to_mesh: bool,
}

impl Router {
    /// Empty tables.
    pub fn new(route_ttl: Duration, local_forwarding: bool) -> Self {
        Self {
            route_ttl,
            local_forwarding,
            local: HashMap::new(),
            remote: HashMap::new(),
        }
    }

    /// Records that `sysid`/`compid` sent a frame from `source`.
    pub fn learn(&mut self, sysid: u8, compid: u8, source: &Source, now: Instant) {
        match source {
            Source::Endpoint(id) => {
                let e = self
                    .local
                    .entry(sysid)
                    .or_default()
                    .entry(*id)
                    .or_insert_with(|| LocalRoute {
                        system: Seen { at: now },
                        components: HashMap::new(),
                    });
                e.system.at = now;
                e.components.insert(compid, Seen { at: now });
            }
            Source::Peer(p) => {
                self.remote
                    .entry(sysid)
                    .or_default()
                    .insert(p.clone(), Seen { at: now });
            }
        }
    }

    /// Records where the sender of `frame` lives, as [`Router::learn`] does,
    /// if the frame is one whose CRC was checked. A frame with a message id
    /// outside the bundled dialect cannot be checked, and line noise or a
    /// random datagram parses as many of those, each with a random system
    /// id. Learning from them would let noise claim the vehicle's or the
    /// ground station's id and hold its traffic on the wrong side for the
    /// route lifetime (60 s). Such frames are still forwarded (if
    /// `forward_unknown` is on); they just never move a route.
    pub fn learn_frame(&mut self, frame: &Frame, source: &Source, now: Instant) {
        if frame.known {
            self.learn(frame.sysid, frame.compid, source, now);
        }
    }

    /// Forgets an endpoint (a TCP client left).
    pub fn forget_endpoint(&mut self, id: u32) {
        for m in self.local.values_mut() {
            m.remove(&id);
        }
    }

    fn fresh(&self, seen: &Seen, now: Instant) -> bool {
        now.saturating_duration_since(seen.at) <= self.route_ttl
    }

    /// Local endpoints where `sysid` lives (and, if known, `compid`).
    fn local_homes(&self, sysid: u8, compid: u8, now: Instant) -> Vec<u32> {
        let Some(m) = self.local.get(&sysid) else {
            return Vec::new();
        };
        let mut systems = Vec::new();
        let mut exact = Vec::new();
        for (&id, route) in m {
            if self.fresh(&route.system, now) {
                systems.push(id);
                if compid != 0
                    && route
                        .components
                        .get(&compid)
                        .is_some_and(|s| self.fresh(s, now))
                {
                    exact.push(id);
                }
            }
        }
        let mut homes = if exact.is_empty() { systems } else { exact };
        homes.sort_unstable();
        homes
    }

    fn remote_homes(&self, sysid: u8, now: Instant) -> Vec<String> {
        let mut v: Vec<String> = self
            .remote
            .get(&sysid)
            .map(|m| {
                m.iter()
                    .filter(|(_, s)| self.fresh(s, now))
                    .map(|(p, _)| p.clone())
                    .collect()
            })
            .unwrap_or_default();
        v.sort();
        v
    }

    /// Where a frame from `source`, addressed to `target`, goes.
    /// `all_endpoints` is every local endpoint currently open.
    pub fn route(
        &self,
        source: &Source,
        target: (u8, u8),
        all_endpoints: &[u32],
        now: Instant,
    ) -> Targets {
        let (tsys, tcomp) = target;
        let from_endpoint = match source {
            Source::Endpoint(id) => Some(*id),
            Source::Peer(_) => None,
        };
        let others: Vec<u32> = all_endpoints
            .iter()
            .copied()
            .filter(|e| Some(*e) != from_endpoint)
            .collect();

        let local_allowed = from_endpoint.is_none() || self.local_forwarding;

        if tsys == 0 {
            return Targets {
                endpoints: if local_allowed { others } else { Vec::new() },
                peers: None,
                to_mesh: from_endpoint.is_some(),
            };
        }

        let local = self.local_homes(tsys, tcomp, now);
        if !local.is_empty() {
            // The target lives on this side. It never crosses the mesh.
            return Targets {
                endpoints: if local_allowed {
                    local
                        .into_iter()
                        .filter(|e| Some(*e) != from_endpoint)
                        .collect()
                } else {
                    Vec::new()
                },
                peers: None,
                to_mesh: false,
            };
        }
        let remote = self.remote_homes(tsys, now);
        match from_endpoint {
            Some(_) => Targets {
                // Unknown target: offer it locally too, as mavlink-router does
                // for systems it has not heard from yet.
                endpoints: if remote.is_empty() && local_allowed {
                    others
                } else {
                    Vec::new()
                },
                peers: if remote.is_empty() {
                    None
                } else {
                    Some(remote)
                },
                to_mesh: true,
            },
            None => Targets {
                // From the mesh, for a system we have not seen locally yet.
                endpoints: others,
                peers: None,
                to_mesh: false,
            },
        }
    }
}

/// Remembers recently seen frames to drop duplicates and echoes.
///
/// Every frame a local endpoint sends passes through here, so each step is
/// constant time however many frames are in the window.
#[derive(Debug)]
pub struct Dedup {
    window: Duration,
    /// Sightings in time order: when, and the frame's hash.
    order: VecDeque<(Instant, u64)>,
    /// Hash -> how it was last seen, and when.
    seen: HashMap<u64, (Origin, Instant)>,
}

/// How a remembered frame was seen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// This bridge sent it to the mesh.
    SentToMesh,
    /// It arrived from the mesh.
    FromMesh,
}

/// Most sightings held, whatever the window.
pub const DEDUP_CAP: usize = 65_536;

impl Dedup {
    /// An empty memory with the given window.
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            order: VecDeque::new(),
            seen: HashMap::new(),
        }
    }

    fn hash(bytes: &[u8]) -> u64 {
        let mut h = DefaultHasher::new();
        bytes.hash(&mut h);
        h.finish()
    }

    /// Forgets the oldest sighting. The frame itself is forgotten only if
    /// this was its latest sighting.
    fn pop(&mut self) {
        if let Some((at, h)) = self.order.pop_front() {
            if self.seen.get(&h).is_some_and(|(_, last)| *last == at) {
                self.seen.remove(&h);
            }
        }
    }

    fn expire(&mut self, now: Instant) {
        while let Some((at, _)) = self.order.front() {
            if now.saturating_duration_since(*at) <= self.window {
                break;
            }
            self.pop();
        }
        // Hard cap on memory.
        while self.order.len() > DEDUP_CAP {
            self.pop();
        }
    }

    /// Whether `bytes` was seen within the window, and how.
    pub fn check(&mut self, bytes: &[u8], now: Instant) -> Option<Origin> {
        self.expire(now);
        self.seen.get(&Self::hash(bytes)).map(|(o, _)| *o)
    }

    /// Remembers `bytes`.
    pub fn remember(&mut self, bytes: &[u8], origin: Origin, now: Instant) {
        self.expire(now);
        let h = Self::hash(bytes);
        self.seen.insert(h, (origin, now));
        self.order.push_back((now, h));
    }

    /// Frames remembered now.
    pub fn len(&self) -> usize {
        self.seen.len()
    }

    /// Whether nothing is remembered.
    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ep(id: u32) -> Source {
        Source::Endpoint(id)
    }
    fn peer(p: &str) -> Source {
        Source::Peer(p.to_string())
    }

    #[test]
    fn broadcast_goes_everywhere_but_back() {
        let r = Router::new(Duration::from_secs(60), true);
        let now = Instant::now();
        let t = r.route(&ep(1), (0, 0), &[1, 2, 3], now);
        assert_eq!(t.endpoints, vec![2, 3]);
        assert!(t.to_mesh);
        assert_eq!(t.peers, None);
    }

    #[test]
    fn from_mesh_never_back_to_mesh() {
        let r = Router::new(Duration::from_secs(60), true);
        let t = r.route(&peer("off1a"), (0, 0), &[1, 2], Instant::now());
        assert_eq!(t.endpoints, vec![1, 2]);
        assert!(!t.to_mesh);
    }

    #[test]
    fn targeted_to_local_system_stays_local() {
        let mut r = Router::new(Duration::from_secs(60), true);
        let now = Instant::now();
        r.learn(1, 1, &ep(5), now); // flight controller on endpoint 5
                                    // GCS on endpoint 6 commands system 1.
        let t = r.route(&ep(6), (1, 1), &[5, 6, 7], now);
        assert_eq!(t.endpoints, vec![5]);
        assert!(!t.to_mesh);
        // The same command from the mesh goes only to endpoint 5.
        let t = r.route(&peer("off1g"), (1, 1), &[5, 6, 7], now);
        assert_eq!(t.endpoints, vec![5]);
        assert!(!t.to_mesh);
    }

    #[test]
    fn targeted_to_remote_system_goes_to_its_peer_only() {
        let mut r = Router::new(Duration::from_secs(60), true);
        let now = Instant::now();
        r.learn(2, 1, &peer("off1b"), now);
        r.learn(3, 1, &peer("off1c"), now);
        let t = r.route(&ep(1), (2, 1), &[1, 9], now);
        assert_eq!(t.peers, Some(vec!["off1b".to_string()]));
        assert!(t.endpoints.is_empty());
        assert!(t.to_mesh);
    }

    #[test]
    fn unknown_target_goes_to_all_peers() {
        let r = Router::new(Duration::from_secs(60), true);
        let t = r.route(&ep(1), (42, 0), &[1, 2], Instant::now());
        assert!(t.to_mesh);
        assert_eq!(t.peers, None);
        assert_eq!(t.endpoints, vec![2]);
    }

    #[test]
    fn routes_expire() {
        let mut r = Router::new(Duration::from_secs(1), true);
        let t0 = Instant::now();
        r.learn(2, 1, &peer("off1b"), t0);
        let later = t0 + Duration::from_secs(5);
        let t = r.route(&ep(1), (2, 1), &[1], later);
        assert_eq!(t.peers, None, "stale route falls back to all peers");
    }

    #[test]
    fn component_routing() {
        let mut r = Router::new(Duration::from_secs(60), true);
        let now = Instant::now();
        r.learn(1, 1, &ep(5), now); // autopilot
        r.learn(1, 100, &ep(6), now); // camera on another link
        let t = r.route(&peer("off1g"), (1, 100), &[5, 6], now);
        assert_eq!(t.endpoints, vec![6]);
        let t = r.route(&peer("off1g"), (1, 0), &[5, 6], now);
        assert_eq!(t.endpoints, vec![5, 6]);
    }

    #[test]
    fn component_route_expires_independently_of_its_system() {
        let mut r = Router::new(Duration::from_secs(60), true);
        let start = Instant::now();
        let now = start + Duration::from_secs(61);
        r.learn(1, 100, &ep(5), start);
        r.learn(1, 1, &ep(5), now);
        r.learn(1, 100, &ep(6), now);
        let target = r.route(&peer("station"), (1, 100), &[5, 6], now);
        assert_eq!(target.endpoints, vec![6]);
        let system = r.route(&peer("station"), (1, 0), &[5, 6], now);
        assert_eq!(system.endpoints, vec![5, 6]);
    }

    #[test]
    fn local_forwarding_off() {
        let r = Router::new(Duration::from_secs(60), false);
        let t = r.route(&ep(1), (0, 0), &[1, 2], Instant::now());
        assert!(t.endpoints.is_empty());
        assert!(t.to_mesh);
    }

    #[test]
    fn forget_endpoint() {
        let mut r = Router::new(Duration::from_secs(60), true);
        let now = Instant::now();
        r.learn(1, 1, &ep(5), now);
        r.forget_endpoint(5);
        let t = r.route(&ep(6), (1, 1), &[6], now);
        assert!(t.to_mesh);
    }

    #[test]
    fn dedup_window() {
        let mut d = Dedup::new(Duration::from_millis(1000));
        let t0 = Instant::now();
        assert_eq!(d.check(b"abc", t0), None);
        d.remember(b"abc", Origin::SentToMesh, t0);
        assert_eq!(
            d.check(b"abc", t0 + Duration::from_millis(500)),
            Some(Origin::SentToMesh)
        );
        assert_eq!(d.check(b"abd", t0), None);
        assert_eq!(d.check(b"abc", t0 + Duration::from_millis(1500)), None);
    }
}
