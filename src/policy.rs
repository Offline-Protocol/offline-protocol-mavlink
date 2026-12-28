// SPDX-License-Identifier: AGPL-3.0-only
//! Which messages cross the mesh, how, and how often.
//!
//! Every MAVLink message id falls in one of three classes:
//!
//! - **Reliable**: commands, acknowledgements, the mission, parameter and
//!   fence/rally protocols, status text. Each frame is delivered once and in
//!   order through the SDK's acknowledged, retried delivery, ahead of any
//!   telemetry, with an expiry so a stale command is never acted on late.
//! - **Latest**: everything else (telemetry). Only the newest frame per
//!   (system, component, message id[, instance]) is kept, and it is sent at
//!   most at the configured rate. Older values are overwritten, not queued.
//! - **Drop**: manual control streams and bulk transfers that cannot work
//!   over a link of a few kilobytes per second. Never sent over the mesh.

use std::collections::HashMap;

use mavlink::dialects::ardupilotmega::MavMessage;
use mavlink::{MavlinkVersion, Message};

use crate::frame::{Frame, Version};

/// How a message crosses the mesh.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Class {
    /// Acknowledged, retried, in order, ahead of telemetry.
    Reliable,
    /// Latest value only, rate limited.
    Latest,
    /// Not forwarded over the mesh.
    Drop,
}

/// Message ids forwarded reliably by default.
pub const DEFAULT_RELIABLE: &[u32] = &[
    11,  // SET_MODE
    20,  // PARAM_REQUEST_READ
    21,  // PARAM_REQUEST_LIST
    22,  // PARAM_VALUE
    23,  // PARAM_SET
    37,  // MISSION_REQUEST_PARTIAL_LIST
    38,  // MISSION_WRITE_PARTIAL_LIST
    39,  // MISSION_ITEM
    40,  // MISSION_REQUEST
    41,  // MISSION_SET_CURRENT
    43,  // MISSION_REQUEST_LIST
    44,  // MISSION_COUNT
    45,  // MISSION_CLEAR_ALL
    46,  // MISSION_ITEM_REACHED
    47,  // MISSION_ACK
    48,  // SET_GPS_GLOBAL_ORIGIN
    51,  // MISSION_REQUEST_INT
    66,  // REQUEST_DATA_STREAM
    73,  // MISSION_ITEM_INT
    75,  // COMMAND_INT
    76,  // COMMAND_LONG
    77,  // COMMAND_ACK
    80,  // COMMAND_CANCEL
    110, // FILE_TRANSFER_PROTOCOL
    148, // AUTOPILOT_VERSION
    160, // FENCE_POINT
    161, // FENCE_FETCH_POINT
    175, // RALLY_POINT
    176, // RALLY_FETCH_POINT
    183, // AUTOPILOT_VERSION_REQUEST
    243, // SET_HOME_POSITION
    253, // STATUSTEXT
    320, // PARAM_EXT_REQUEST_READ
    321, // PARAM_EXT_REQUEST_LIST
    322, // PARAM_EXT_VALUE
    323, // PARAM_EXT_SET
    324, // PARAM_EXT_ACK
];

/// Message ids never forwarded over the mesh by default.
pub const DEFAULT_DROP: &[u32] = &[
    4,   // PING
    69,  // MANUAL_CONTROL
    70,  // RC_CHANNELS_OVERRIDE
    81,  // MANUAL_SETPOINT
    82,  // SET_ATTITUDE_TARGET
    111, // TIMESYNC
    119, // LOG_REQUEST_DATA
    120, // LOG_DATA
    123, // GPS_INJECT_DATA
    130, // DATA_TRANSMISSION_HANDSHAKE
    131, // ENCAPSULATED_DATA
    233, // GPS_RTCM_DATA
    266, // LOGGING_DATA_ACKED
    267, // LOGGING_DATA
    268, // LOGGING_ACK
];

/// Command-family ids sent at the SDK's critical priority (the rest of the
/// reliable class goes at high priority).
pub const CRITICAL: &[u32] = &[75, 76, 77, 80, 11];

/// The resolved traffic policy.
#[derive(Debug, Clone)]
pub struct Policy {
    classes: HashMap<u32, Class>,
    rates: HashMap<u32, f64>,
    /// Rate for latest-class messages without their own rate, in Hz.
    pub default_rate_hz: f64,
    /// Whether messages outside the bundled dialect are forwarded (latest class).
    pub forward_unknown: bool,
}

impl Policy {
    /// The default policy with the given default rate and heartbeat rate.
    pub fn new(default_rate_hz: f64, heartbeat_rate_hz: f64, forward_unknown: bool) -> Self {
        let mut classes = HashMap::new();
        for id in DEFAULT_RELIABLE {
            classes.insert(*id, Class::Reliable);
        }
        for id in DEFAULT_DROP {
            classes.insert(*id, Class::Drop);
        }
        let mut rates = HashMap::new();
        rates.insert(0, heartbeat_rate_hz);
        Self {
            classes,
            rates,
            default_rate_hz,
            forward_unknown,
        }
    }

    /// Overrides the class of one message id.
    pub fn set_class(&mut self, msgid: u32, class: Class) {
        self.classes.insert(msgid, class);
    }

    /// Overrides the rate of one message id (Hz). Zero or less drops it.
    pub fn set_rate(&mut self, msgid: u32, hz: f64) {
        self.rates.insert(msgid, hz);
    }

    /// The class of a frame.
    pub fn class_of(&self, frame: &Frame) -> Class {
        if let Some(c) = self.classes.get(&frame.msgid) {
            return *c;
        }
        if !frame.known && !self.forward_unknown {
            return Class::Drop;
        }
        Class::Latest
    }

    /// The minimum interval between two sends of a latest-class message.
    /// `None` means never send.
    pub fn interval_ms(&self, msgid: u32) -> Option<u64> {
        let hz = self
            .rates
            .get(&msgid)
            .copied()
            .unwrap_or(self.default_rate_hz);
        if hz <= 0.0 || !hz.is_finite() {
            return None;
        }
        Some((1000.0 / hz).round().max(1.0) as u64)
    }

    /// Whether a reliable message goes at the SDK's critical priority.
    pub fn is_critical(msgid: u32) -> bool {
        CRITICAL.contains(&msgid)
    }
}

/// The latest-value key of a telemetry frame.
///
/// Messages that carry several instances under one id (one per battery,
/// sensor or named value) get the instance in the key, so one battery's
/// status does not overwrite another's.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LatestKey {
    /// Sender system id.
    pub sysid: u8,
    /// Sender component id.
    pub compid: u8,
    /// Message id.
    pub msgid: u32,
    /// Instance within the message id (0 when there is only one).
    pub instance: u64,
}

impl LatestKey {
    /// The key of a frame.
    pub fn of(frame: &Frame) -> Self {
        Self {
            sysid: frame.sysid,
            compid: frame.compid,
            msgid: frame.msgid,
            instance: instance_of(frame),
        }
    }
}

fn instance_of(frame: &Frame) -> u64 {
    // Only the ids below have instances; skip the decode for everything else.
    const MULTI: &[u32] = &[36, 132, 147, 250, 251, 252, 254];
    if !frame.known || !MULTI.contains(&frame.msgid) {
        return 0;
    }
    let version = match frame.version {
        Version::V1 => MavlinkVersion::V1,
        Version::V2 => MavlinkVersion::V2,
    };
    let Ok(msg) = MavMessage::parse(version, frame.msgid, frame.payload()) else {
        return 0;
    };
    let _ = msg.message_id();
    match msg {
        MavMessage::SERVO_OUTPUT_RAW(m) => m.port as u64,
        MavMessage::DISTANCE_SENSOR(m) => m.id as u64,
        MavMessage::BATTERY_STATUS(m) => m.id as u64,
        MavMessage::DEBUG_VECT(m) => name_hash(&m.name[..]),
        MavMessage::NAMED_VALUE_FLOAT(m) => name_hash(&m.name[..]),
        MavMessage::NAMED_VALUE_INT(m) => name_hash(&m.name[..]),
        MavMessage::DEBUG(m) => m.ind as u64,
        _ => 0,
    }
}

fn name_hash(name: &[u8]) -> u64 {
    // FNV-1a: stable, no allocation.
    let mut h: u64 = 0xcbf29ce484222325;
    for b in name {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::parse_one;
    use crate::frame::tests::{command_long, encode, heartbeat};
    use mavlink::dialects::ardupilotmega as apm;

    fn frame(msg: &MavMessage) -> Frame {
        parse_one(&encode(msg, 1, 1, 0, MavlinkVersion::V2)).unwrap()
    }

    #[test]
    fn default_classes() {
        let p = Policy::new(2.0, 1.0, true);
        assert_eq!(p.class_of(&frame(&command_long(1, 1))), Class::Reliable);
        assert_eq!(p.class_of(&frame(&heartbeat())), Class::Latest);
        let att = MavMessage::ATTITUDE(apm::ATTITUDE_DATA::default());
        assert_eq!(p.class_of(&frame(&att)), Class::Latest);
        let rc = MavMessage::RC_CHANNELS_OVERRIDE(apm::RC_CHANNELS_OVERRIDE_DATA::default());
        assert_eq!(p.class_of(&frame(&rc)), Class::Drop);
        let ack = MavMessage::MISSION_ACK(apm::MISSION_ACK_DATA::default());
        assert_eq!(p.class_of(&frame(&ack)), Class::Reliable);
    }

    #[test]
    fn overrides_and_rates() {
        let mut p = Policy::new(2.0, 1.0, true);
        assert_eq!(p.interval_ms(0), Some(1000));
        assert_eq!(p.interval_ms(30), Some(500));
        p.set_rate(30, 10.0);
        assert_eq!(p.interval_ms(30), Some(100));
        p.set_rate(30, 0.0);
        assert_eq!(p.interval_ms(30), None);
        p.set_class(233, Class::Latest);
        let rtcm = MavMessage::GPS_RTCM_DATA(apm::GPS_RTCM_DATA_DATA::default());
        assert_eq!(p.class_of(&frame(&rtcm)), Class::Latest);
    }

    #[test]
    fn unknown_ids_follow_forward_unknown() {
        let f = Frame {
            bytes: vec![],
            version: Version::V2,
            msgid: 0xABCDE,
            sysid: 1,
            compid: 1,
            seq: 0,
            signed: false,
            known: false,
        };
        assert_eq!(Policy::new(2.0, 1.0, true).class_of(&f), Class::Latest);
        assert_eq!(Policy::new(2.0, 1.0, false).class_of(&f), Class::Drop);
    }

    #[test]
    fn instances_are_kept_apart() {
        let b0 = MavMessage::BATTERY_STATUS(apm::BATTERY_STATUS_DATA {
            id: 0,
            ..Default::default()
        });
        let b1 = MavMessage::BATTERY_STATUS(apm::BATTERY_STATUS_DATA {
            id: 1,
            ..Default::default()
        });
        assert_ne!(LatestKey::of(&frame(&b0)), LatestKey::of(&frame(&b1)));
        let h1 = LatestKey::of(&frame(&heartbeat()));
        assert_eq!(h1.instance, 0);
    }

    #[test]
    fn critical_ids() {
        assert!(Policy::is_critical(76));
        assert!(!Policy::is_critical(22));
    }
}
