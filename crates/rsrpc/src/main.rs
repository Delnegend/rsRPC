//! Command-line entry point for the Discord-compatible RPC server.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use clap::Parser;
use rsrpc_core::{RPCConfig, RPCServer, RpcError};
use std::path::PathBuf;

/// Options for choosing the detectable games list and process scanner.
#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Args {
    /// Load detectable games from this JSON file instead of Discord.
    #[arg(short, long, conflicts_with = "no_process_scan")]
    detectable_file: Option<PathBuf>,
    /// Disable detection of games from the process list.
    #[arg(short, long)]
    no_process_scan: bool,
}

/// Construct the server with the activity list selected by the command line.
fn build_client(args: &Args) -> Result<RPCServer, RpcError> {
    let config = RPCConfig {
        enable_process_scanner: !args.no_process_scan,
        ..Default::default()
    };

    if args.no_process_scan {
        RPCServer::from_json_str("[]", config)
    } else if let Some(file) = &args.detectable_file {
        RPCServer::from_file(file, config)
    } else {
        let detectable = ureq::get("https://discord.com/api/v9/applications/detectable")
            .call()
            .map_err(|err| RpcError::Io(std::io::Error::other(err.to_string())))?
            .into_body()
            .with_config()
            .limit(32 * 1024 * 1024)
            .read_to_string()
            .map_err(|err| RpcError::Io(std::io::Error::other(err.to_string())))?;
        RPCServer::from_json_str(detectable, config)
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let filter = std::env::var("RUST_LOG").map_or_else(
        |_| {
            if matches!(std::env::var("RSRPC_LOGS_ENABLED"), Ok(val) if val == "0") {
                tracing_subscriber::EnvFilter::new("off")
            } else {
                tracing_subscriber::EnvFilter::new("info")
            }
        },
        tracing_subscriber::EnvFilter::new,
    );
    tracing_subscriber::fmt().with_env_filter(filter).init();
    let args = Args::parse();
    let mut client = build_client(&args)?;

    // Starts the other threads (process detector, client connector, etc)
    client.start()?;

    let (tx, rx) = std::sync::mpsc::channel();
    ctrlc::set_handler(move || {
        let _ = tx.send(());
    })?;

    tracing::info!("Press Ctrl+C to exit");
    let _ = rx.recv();

    tracing::info!("Shutting down...");
    drop(client);

    // giving them a bit so they can clean up (e.g. drop BoundListener)
    std::thread::sleep(std::time::Duration::from_millis(100));

    Ok(())
}
