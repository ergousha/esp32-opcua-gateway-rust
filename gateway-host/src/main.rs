//! `gateway-host`: runs the exact same `gateway-core` + `gateway-opcua` +
//! `gateway-runtime` stack as the ESP32-S3 firmware on Linux/macOS/Docker,
//! plus `gateway-host browse` for zero-cloud-cost real PLC tag discovery.

mod metrics;
mod mqtt;
mod run;
mod store;

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand, ValueEnum};
use gateway_opcua::browse::{self, BrowseOptions};

#[derive(Debug, Parser)]
#[command(
    name = "gateway-host",
    about = "Local/Docker OPC UA gateway daemon and PLC tag discovery CLI",
    args_conflicts_with_subcommands = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    #[command(flatten)]
    run: RunArgs,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the gateway daemon (default when no subcommand is specified).
    Run(RunArgs),
    /// Browse an OPC UA server's address space and export import-ready tags.
    Browse(BrowseArgs),
}

#[derive(Debug, Clone, Args)]
pub struct RunArgs {
    /// Thing name used in shadow and telemetry topics.
    #[arg(long, env = "GATEWAY_THING", default_value = "local-gw")]
    pub thing: String,

    /// MQTT broker hostname.
    #[arg(long, env = "MQTT_HOST", default_value = "127.0.0.1")]
    pub mqtt_host: String,

    /// MQTT broker TCP port.
    #[arg(long, env = "MQTT_PORT", default_value_t = 1883)]
    pub mqtt_port: u16,

    /// Directory holding persisted settings and tag bundle.
    #[arg(long, env = "GATEWAY_STATE_DIR", default_value = "/tmp/gateway-host")]
    pub state_dir: PathBuf,

    /// Maximum tag count accepted in a bundle (advertised in `reported.caps`).
    #[arg(
        long,
        env = "GATEWAY_MAX_TAGS",
        default_value_t = 250,
        value_parser = clap::value_parser!(u32).range(1..)
    )]
    pub max_tags: u32,

    /// Maximum bundle size in bytes (advertised in `reported.caps`).
    #[arg(
        long,
        env = "GATEWAY_MAX_BUNDLE_BYTES",
        default_value_t = 10_240,
        value_parser = clap::value_parser!(u32).range(64..)
    )]
    pub max_bundle_bytes: u32,

    /// Store-and-forward ring-buffer cap in bytes (default 512 KiB).
    #[arg(long, env = "GATEWAY_STORE_FORWARD_BYTES", default_value_t = 524_288)]
    pub store_forward_bytes: usize,

    /// Initial telemetry publishing switch (overridden by local `platform` shadow).
    #[arg(
        long,
        env = "GATEWAY_TELEMETRY_ENABLED",
        default_value_t = true,
        action = clap::ArgAction::Set
    )]
    pub telemetry_enabled: bool,

    /// Rolling-minute publish limit simulating `platform.toml` `[limits]`.
    #[arg(
        long,
        env = "GATEWAY_LIMITER_PER_MIN",
        default_value_t = 10,
        value_parser = clap::value_parser!(u32).range(1..)
    )]
    pub limiter_per_min: u32,

    /// Maximum single MQTT publish payload size in bytes.
    #[arg(long, env = "GATEWAY_LIMITER_MAX_BYTES", default_value_t = 5_120)]
    pub limiter_max_bytes: usize,

    /// Optional HTTP port exposing JSON `/metrics` and `/healthz`.
    #[arg(long, env = "GATEWAY_METRICS_PORT")]
    pub metrics_port: Option<u16>,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum OutputFormat {
    Csv,
    Json,
    /// Full `BrowseReport` JSON including `truncated`, `visited_nodes`, and `failed_nodes`.
    JsonReport,
}

#[derive(Debug, Clone, Args)]
struct BrowseArgs {
    /// Target `opc.tcp://` endpoint URL.
    #[arg(long)]
    endpoint: String,

    /// Optional root NodeId (defaults to `ObjectsFolder`, `i=85`).
    #[arg(long)]
    root: Option<String>,

    /// Maximum browse recursion depth.
    #[arg(long, default_value_t = 8)]
    max_depth: usize,

    /// Maximum total nodes visited.
    #[arg(long, default_value_t = 1_000)]
    max_nodes: usize,

    /// Default `scan_rate_ms` written for each discovered tag.
    #[arg(long, default_value_t = 1_000)]
    default_scan_ms: u32,

    /// Output format (`csv` or `json`).
    #[arg(long, value_enum, default_value_t = OutputFormat::Csv)]
    format: OutputFormat,

    /// Optional output file path (writes to stdout if omitted).
    #[arg(long)]
    out: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(
        "info,opcua_client=warn,opcua_server=warn,opcua_crypto=off,tracing::span=warn",
    ))
    .init();

    // Match ESP32 boot order so the ~9 KB OPC UA ExtensionObject type table is
    // initialized identically on host and device.
    gateway_opcua::preload_types();

    let cli = Cli::parse();
    match cli.command {
        Some(Command::Browse(args)) => run_browse(args).await,
        Some(Command::Run(args)) => run::execute(args).await,
        None => run::execute(cli.run).await,
    }
}

async fn run_browse(args: BrowseArgs) -> Result<()> {
    let report = browse::browse_endpoint(&BrowseOptions {
        endpoint: args.endpoint,
        root_node_id: args.root,
        max_depth: args.max_depth,
        max_nodes: args.max_nodes,
        default_scan_rate_ms: args.default_scan_ms,
        keepalive_ms: 5_000,
    })
    .await?;

    if report.truncated || report.failed_nodes > 0 {
        eprintln!(
            "warning: browse incomplete (visited={}, truncated={}, failed_nodes={})",
            report.visited_nodes, report.truncated, report.failed_nodes
        );
    }

    let rendered = match args.format {
        OutputFormat::Csv => browse::format_csv(&report.tags),
        OutputFormat::Json => browse::format_json(&report.tags)?,
        OutputFormat::JsonReport => serde_json::to_string_pretty(&report)?,
    };

    if let Some(path) = args.out {
        std::fs::write(&path, rendered)
            .with_context(|| format!("writing browse output to {}", path.display()))?;
        log::info!(
            "wrote {} discovered tags to {}",
            report.tags.len(),
            path.display()
        );
    } else {
        print!("{rendered}");
    }
    Ok(())
}
