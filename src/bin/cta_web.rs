use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::Parser;
use crypto_cta_manager::config::AppConfig;
use crypto_cta_manager::{postgres, web};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(name = "cta_web")]
#[command(about = "Serve the CTA NAV dashboard API")]
struct Args {
    /// Runtime configuration file.
    #[arg(long, default_value = "config/cta-manager.toml")]
    config: PathBuf,

    /// Loopback address used by the user-managed reverse proxy.
    #[arg(long, default_value = "127.0.0.1:18201")]
    bind: SocketAddr,

    /// Rebuild the cached dashboard at this interval. Defaults to dashboard.refresh_secs.
    #[arg(long)]
    refresh_secs: Option<u64>,

    /// Initialize a new, empty Manager database, register sources, and exit.
    #[arg(long)]
    init_db: bool,

    /// Validate immutable allocation fingerprints and exit without starting services.
    #[arg(long, conflicts_with_all = ["init_db", "bnb_preview_source"])]
    check_allocations: bool,

    /// Read-only BNB balance/settings preview; does not start Manager or trading.
    #[arg(long, conflicts_with = "init_db")]
    bnb_preview_source: Option<String>,
}

// Bound tokio's blocking pool (default 512) so bursts of RocksDB/NAV work cannot
// spawn hundreds of threads on CPUs shared with trading. No cta_web task holds a
// blocking slot permanently, but historical NAV queries park blocking threads in
// `nav::daily::replay_lock()` while an async holder of that permit may await
// `spawn_blocking`; position-archive writes share this pool too. Keep the cap far
// above plausible concurrent parked waiters rather than at the CPU count.
const MAX_BLOCKING_THREADS: usize = 128;
const BLOCKING_THREAD_KEEP_ALIVE: std::time::Duration = std::time::Duration::from_secs(2);

fn main() -> Result<()> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .max_blocking_threads(MAX_BLOCKING_THREADS)
        .thread_keep_alive(BLOCKING_THREAD_KEEP_ALIVE)
        .build()
        .context("failed to build tokio runtime")?
        .block_on(run())
}

async fn run() -> Result<()> {
    tracing_subscriber::fmt()
        // No color escape codes in journald/pmdaemon log files.
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()))
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("crypto_cta_manager=info,tower_http=info")),
        )
        .init();

    let args = Args::parse();
    let config = AppConfig::load(&args.config)?;
    if args.check_allocations {
        let pool =
            postgres::connect(&config.database_url()?, config.database.max_connections).await?;
        let allocations = crypto_cta_manager::nav::allocation::load(&pool).await?;
        for (source, snapshots) in &allocations {
            crypto_cta_manager::nav::allocation::resolve(snapshots)
                .with_context(|| format!("validate allocation fingerprints for {source}"))?;
        }
        println!(
            "validated immutable allocation fingerprints for {} sources",
            allocations.len()
        );
        return Ok(());
    }
    if let Some(source_id) = &args.bnb_preview_source {
        let status = crypto_cta_manager::bnb_auto::preview_source(&config, source_id).await?;
        println!("{}", serde_json::to_string_pretty(&status)?);
        return Ok(());
    }
    if args.init_db {
        let database_url = config.database_url()?;
        let pool = postgres::connect(&database_url, config.database.max_connections).await?;
        postgres::initialize(&pool).await?;
        postgres::register_sources(&pool, &config.sources).await?;
        tracing::info!(
            sources = config.sources.len(),
            "Manager schema initialization and source registration complete"
        );
        return Ok(());
    }
    let refresh_secs = args.refresh_secs.unwrap_or(config.dashboard.refresh_secs);
    web::serve(config, args.bind, refresh_secs).await
}
