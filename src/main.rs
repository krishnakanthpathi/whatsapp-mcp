mod config;
mod gateway;
mod markdown;
mod mcp;
mod opencode;
mod state;
mod wa;

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::config::Config;

#[derive(Parser)]
#[command(
    name = "tvbox-wa-bridge",
    version,
    about = "Native Rust WhatsApp bridge, HTTP gateway, CLI, and OpenCode MCP server"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run the persistent WhatsApp bridge daemon and local HTTP gateway (default for systemd)
    Serve,
    /// Interactive terminal login using QR code (or optional 8-character phone pairing code)
    Login {
        /// Phone number in international format without + to also mint an 8-char pair code
        #[arg(long, short)]
        phone: Option<String>,
        /// Optional custom 8-character Crockford Base32 pair code
        #[arg(long, short)]
        code: Option<String>,
    },
    /// Unlink device on WhatsApp servers and clear local auth database and session state
    Logout,
    /// Show live bridge connection status, linked user, active turns, and OpenCode status
    Status,
    /// Run the JSON-RPC 2.0 MCP server over stdio for OpenCode
    Mcp,
}

fn init_logging() {
    env_logger::Builder::from_env(
        env_logger::Env::default()
            .default_filter_or("tvbox_wa_bridge=info,whatsapp_rust=warn,wacore=warn,ureq=warn,rustls=warn"),
    )
    .format_timestamp_secs()
    .init();
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let config = Config::load();

    match cli.command {
        Commands::Mcp => mcp::run_stdio_mcp(&config),
        Commands::Serve => {
            init_logging();
            build_runtime()?.block_on(wa::run_serve(config))
        }
        Commands::Login { phone, code } => {
            init_logging();
            build_runtime()?.block_on(wa::run_login(config, phone, code))
        }
        Commands::Logout => {
            init_logging();
            build_runtime()?.block_on(wa::run_logout(config))
        }
        Commands::Status => build_runtime()?.block_on(wa::run_status(config)),
    }
}

fn build_runtime() -> Result<tokio::runtime::Runtime> {
    let threads = std::thread::available_parallelism()
        .map_or(2, |n| n.get().min(2));
    Ok(tokio::runtime::Builder::new_multi_thread()
        .worker_threads(threads)
        .enable_all()
        .build()?)
}
