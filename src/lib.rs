// SPDX-License-Identifier: AGPL-3.0-only
//! op-mavlink: carry MAVLink between vehicles and ground stations over the
//! Offline Protocol mesh.
//!
//! See README.md and docs/ARCHITECTURE.md.

// One audited exception: mesh::streams::sample reads TCP_INFO (Linux).
#![deny(unsafe_code)]

pub mod bridge;
pub mod clock;
pub mod config;
pub mod endpoint;
pub mod frame;
pub mod mesh;
pub mod policy;
pub mod reorder;
pub mod router;
pub mod scheduler;
pub mod wire;
