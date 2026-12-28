// SPDX-License-Identifier: AGPL-3.0-only
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio_serial::SerialPortBuilderExt;
use tracing::{info, warn};

use super::{Ctx, LocalEvent, ENDPOINT_QUEUE};
use crate::frame::Scanner;

/// Opens `device` at `baud` (8N1, no flow control), reopening it every 2 s
/// while it is missing (a USB adapter unplugged, a flight controller rebooting).
pub async fn run(name: String, device: String, baud: u32, ctx: Ctx) {
    let id = ctx.id();
    loop {
        match tokio_serial::new(device.as_str(), baud).open_native_async() {
            Ok(port) => {
                info!(endpoint = %name, %device, baud, "serial open");
                let (tx, mut rx) = mpsc::channel::<Vec<u8>>(ENDPOINT_QUEUE);
                ctx.emit(LocalEvent::Open {
                    id,
                    name: name.clone(),
                    tx,
                })
                .await;
                let (mut rd, mut wr) = tokio::io::split(port);
                let mut scanner = Scanner::new(ctx.unknown);
                let mut buf = vec![0u8; 4096];
                loop {
                    tokio::select! {
                        r = rd.read(&mut buf) => match r {
                            Ok(0) => {
                                warn!(endpoint = %name, "serial port returned end of file");
                                break;
                            }
                            Err(e) => {
                                warn!(endpoint = %name, error = %e, "serial read failed");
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
                                warn!(endpoint = %name, error = %e, "serial write failed");
                                break;
                            }
                        }
                    }
                }
                ctx.emit(LocalEvent::Closed { id }).await;
                warn!(endpoint = %name, %device, "serial closed");
            }
            Err(e) => {
                warn!(endpoint = %name, %device, error = %e, "serial open failed; retrying in 2 s")
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}
