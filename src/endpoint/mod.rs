// SPDX-License-Identifier: AGPL-3.0-only
//! Local MAVLink endpoints: UDP, TCP and serial.
//!
//! Each endpoint reads frames into the bridge and writes the frames the
//! bridge routes to it. Endpoints reconnect on their own; a TCP server gives
//! every accepted client its own endpoint id, so routing treats each client
//! as a separate link, as mavlink-router does.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use tokio::sync::mpsc;

use crate::config::{EndpointConfig, EndpointKind};
use crate::frame::{Frame, UnknownPolicy};

mod serial;
mod tcp;
mod udp;

/// Frames buffered toward one endpoint before new ones are dropped.
pub const ENDPOINT_QUEUE: usize = 512;

/// What endpoints tell the bridge.
#[derive(Debug)]
pub enum LocalEvent {
    /// An endpoint is open and accepts frames on `tx`.
    Open {
        /// Endpoint id.
        id: u32,
        /// Name for logs.
        name: String,
        /// Frames to write.
        tx: mpsc::Sender<Vec<u8>>,
    },
    /// A frame arrived on endpoint `id`.
    Frame {
        /// Endpoint id.
        id: u32,
        /// The frame.
        frame: Frame,
    },
    /// Endpoint `id` closed.
    Closed {
        /// Endpoint id.
        id: u32,
    },
}

/// Shared state for endpoint tasks.
#[derive(Clone)]
pub struct Ctx {
    events: mpsc::Sender<LocalEvent>,
    next_id: Arc<AtomicU32>,
    unknown: UnknownPolicy,
}

impl Ctx {
    /// A context sending to `events`.
    pub fn new(events: mpsc::Sender<LocalEvent>, unknown: UnknownPolicy) -> Self {
        Self {
            events,
            next_id: Arc::new(AtomicU32::new(1)),
            unknown,
        }
    }

    fn id(&self) -> u32 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    async fn emit(&self, e: LocalEvent) {
        let _ = self.events.send(e).await;
    }
}

/// Starts the task for one configured endpoint.
pub fn spawn(cfg: EndpointConfig, index: usize, ctx: Ctx) {
    let name = cfg
        .name
        .clone()
        .unwrap_or_else(|| format!("endpoint-{index}"));
    match cfg.kind {
        EndpointKind::UdpServer => {
            tokio::spawn(udp::server(name, cfg.listen.expect("validated"), ctx));
        }
        EndpointKind::UdpClient => {
            tokio::spawn(udp::client(
                name,
                cfg.remote.clone().expect("validated"),
                cfg.listen,
                ctx,
            ));
        }
        EndpointKind::TcpServer => {
            tokio::spawn(tcp::server(name, cfg.listen.expect("validated"), ctx));
        }
        EndpointKind::TcpClient => {
            tokio::spawn(tcp::client(
                name,
                cfg.remote.clone().expect("validated"),
                ctx,
            ));
        }
        EndpointKind::Serial => {
            tokio::spawn(serial::run(
                name,
                cfg.device.clone().expect("validated"),
                cfg.baud,
                ctx,
            ));
        }
    }
}
