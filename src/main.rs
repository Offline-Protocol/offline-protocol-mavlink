// SPDX-License-Identifier: AGPL-3.0-only
use std::io::IsTerminal;
use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

use op_mavlink::bridge;
use op_mavlink::config::Config;
use op_mavlink::mesh::engine;

/// Carry MAVLink between vehicles and ground stations over the Offline Protocol mesh.
#[derive(Parser)]
#[command(name = "op-mavlink", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the bridge.
    Run {
        /// Configuration file.
        #[arg(short, long)]
        config: PathBuf,
    },
    /// Print this bridge's address (creating its identity on first use).
    Identity {
        /// Configuration file.
        #[arg(short, long)]
        config: PathBuf,
    },
    /// Print a new random store key (64 hex digits).
    Keygen,
    /// Validate a configuration file and print the resolved traffic policy.
    Check {
        /// Configuration file.
        #[arg(short, long)]
        config: PathBuf,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_env("OP_MAVLINK_LOG")
                .unwrap_or_else(|_| EnvFilter::new("info,offline_protocol=warn,openmls=warn")),
        )
        .with_target(false)
        .with_ansi(std::io::stderr().is_terminal())
        .with_writer(std::io::stderr)
        .init();
    match cli.command {
        Cmd::Run { config } => {
            let config = Config::load(&config)?;
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()?;
            rt.block_on(bridge::run(config))
        }
        Cmd::Identity { config } => {
            let config = Config::load(&config)?;
            let address = engine::identity(&bridge::engine_settings(&config)?)?;
            println!("{address}");
            Ok(())
        }
        Cmd::Keygen => {
            let mut key = [0u8; 32];
            getrandom::getrandom(&mut key).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
            println!("{}", hex::encode(key));
            Ok(())
        }
        Cmd::Check { config } => {
            let c = Config::load(&config)?;
            let p = c.policy()?;
            println!("configuration OK");
            println!("endpoints: {}", c.endpoints.len());
            println!("allowed peers: {}", c.allowed_addresses().len());
            println!("relay-only peers: {}", c.relay_addresses().len());
            println!("allow_any_peer: {}", c.mesh.allow_any_peer);
            println!("budget per peer: {} bytes/s", c.traffic.max_bytes_per_sec);
            println!("default telemetry rate: {} Hz", p.default_rate_hz);
            Ok(())
        }
    }
}
