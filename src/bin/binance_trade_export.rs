//! Download official Binance USD-M trade-history exports for offline NAV.
//! Every `request --apply` spends one of the account's five monthly exports.
use anyhow::{Context, Result};
use chrono::{NaiveDate, Utc};
use clap::{Parser, Subcommand};
use crypto_cta_manager::{
    config::AppConfig,
    trade_export::{self, FetchOutcome, JobState, MONTHLY_LIMIT, Store},
};
use std::{net::IpAddr, path::PathBuf};

#[derive(Parser)]
struct Args {
    #[arg(long, default_value = "config/cta-manager.toml")]
    config: PathBuf,
    #[arg(long)]
    source: String,
    /// Absolute private directory for job records and downloaded files.
    #[arg(long)]
    output_dir: PathBuf,
    /// Explicit exception: use this trading address of the account itself.
    #[arg(long)]
    trading_ip: Option<IpAddr>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Apply for an export. Without --apply, only run the local checks.
    Request {
        /// First UTC day, inclusive.
        #[arg(long)]
        start: NaiveDate,
        /// Last UTC day, exclusive.
        #[arg(long)]
        end: NaiveDate,
        /// Send the request and spend one monthly export.
        #[arg(long)]
        apply: bool,
        /// Send again although an earlier attempt may already have used quota.
        #[arg(long)]
        retry_unknown: bool,
    },
    /// Check pending exports once and download those that are ready.
    Fetch,
    /// Show recorded exports. No network.
    Status,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let config = AppConfig::load(&args.config)?;
    let source = config
        .sources
        .iter()
        .find(|source| source.id == args.source)
        .context("source is not configured")?;
    let store = Store::open(&args.output_dir, source)?;
    match args.command {
        Command::Request {
            start,
            end,
            apply,
            retry_unknown,
        } => {
            let jobs = store.jobs()?;
            trade_export::validate_egress(&config, source, args.trading_ip)?;
            trade_export::check_request(&jobs, start, end, Utc::now(), retry_unknown)?;
            println!(
                "checks passed: {} {start}..{end} UTC, {}/{MONTHLY_LIMIT} recorded this month \
                 (website exports are not counted here)",
                source.id,
                trade_export::used_this_month(&jobs, Utc::now())
            );
            if !apply {
                println!("dry run; pass --apply to spend one monthly export");
                return Ok(());
            }
            let client = trade_export::connect(&config, source, args.trading_ip).await?;
            trade_export::request(&client, source, &store, start, end, retry_unknown).await?;
            println!("submitted; run fetch later (the link lasts 7 days)");
        }
        Command::Fetch => {
            let mut jobs = store.jobs()?;
            jobs.retain(|job| job.state == JobState::Submitted);
            if jobs.is_empty() {
                println!("no pending exports");
                return Ok(());
            }
            let client = trade_export::connect(&config, source, args.trading_ip).await?;
            for job in &mut jobs {
                let outcome = trade_export::fetch(&client, source, &store, job).await?;
                let text = match outcome {
                    FetchOutcome::Processing => "still processing".to_string(),
                    FetchOutcome::Expired => "link expired; request the range again".to_string(),
                    FetchOutcome::Downloaded(path) => format!("saved {}", path.display()),
                };
                println!("{}..{} {text}", job.start, job.end);
            }
        }
        Command::Status => {
            for job in store.jobs()? {
                println!("{}", serde_json::to_string(&job)?);
            }
        }
    }
    Ok(())
}
