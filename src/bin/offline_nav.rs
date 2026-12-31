//! Offline NAV system: export on the trading host, import and serve elsewhere.
use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use crypto_cta_manager::{
    config::AppConfig,
    offline_nav::{self, Held, history, roles, settings},
};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufWriter, stdout};
use std::net::SocketAddr;
use std::path::PathBuf;

#[derive(Parser)]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Write one account's fills and ownership anchors to stdout (read-only).
    Export {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        source: String,
        /// `FILLS:SHA256` from `held`: send only later fills if these are unchanged.
        #[arg(long)]
        held: Option<String>,
    },
    /// Print what an export for this account may leave out (empty when unknown).
    Held {
        #[arg(long)]
        data: PathBuf,
        #[arg(long)]
        source: String,
    },
    /// Add trades older than the opening snapshot from Binance's exported CSV.
    ImportHistory {
        #[arg(long)]
        data: PathBuf,
        #[arg(long)]
        source: String,
        /// First UTC day the export covers.
        #[arg(long)]
        start: chrono::NaiveDate,
        /// `SYMBOL=PRICE` at the start, for positions already held then.
        #[arg(long)]
        opening_price: Vec<String>,
        /// Export files covering consecutive ranges.
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    /// Take the Maker/Taker that synced fills lack from Binance's exported CSV.
    ImportRoles {
        #[arg(long)]
        data: PathBuf,
        #[arg(long)]
        source: String,
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    /// Verify an export file and publish it as the account's current data.
    Import {
        #[arg(long)]
        data: PathBuf,
        file: PathBuf,
    },
    /// Print the account's full-history report at latest-fill prices, in the
    /// same format as the online `nav_rebuild`, for reconciliation.
    Report {
        #[arg(long)]
        data: PathBuf,
        #[arg(long)]
        source: String,
    },
    /// List accounts whose configured sync time has come.
    Due {
        #[arg(long)]
        data: PathBuf,
    },
    /// Record that a sync started, succeeded or failed.
    RecordSync {
        #[arg(long)]
        data: PathBuf,
        #[arg(long)]
        source: String,
        result: SyncResult,
    },
    /// Create a page user or reset a password, read from standard input.
    SetPassword {
        #[arg(long)]
        data: PathBuf,
        #[arg(long)]
        user: String,
    },
    /// Serve the offline page; the default is loopback only.
    Serve {
        #[arg(long)]
        data: PathBuf,
        #[arg(long)]
        web: PathBuf,
        #[arg(long, default_value = "127.0.0.1:18301")]
        bind: SocketAddr,
        /// Socket directory of the PostgreSQL that keeps the page's labels.
        #[arg(long)]
        labels: Option<PathBuf>,
    },
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum SyncResult {
    Started,
    Ok,
    Failed,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,sqlx=warn".into()),
        )
        .init();
    match Args::parse().command {
        Command::Export {
            config,
            source,
            held,
        } => {
            let held = held
                .map(|text| -> Result<_> {
                    let (fills, sha256) = text.split_once(':').context("--held is FILLS:SHA256")?;
                    Ok(Held {
                        fills: fills.parse()?,
                        sha256: sha256.into(),
                    })
                })
                .transpose()?;
            crypto_cta_manager::position_archive::cold::manager::lower_priority();
            let config = AppConfig::load(&config)?;
            let totals = offline_nav::export(
                config,
                &source,
                held.as_ref(),
                BufWriter::new(stdout().lock()),
            )
            .await?;
            eprintln!("{}", serde_json::to_string(&totals)?);
        }
        Command::Held { data, source } => {
            if let Some(held) = offline_nav::held(&data, &source)? {
                println!("{}:{}", held.fills, held.sha256);
            }
        }
        Command::ImportHistory {
            data,
            source,
            start,
            opening_price,
            files,
        } => {
            let prices = opening_price
                .iter()
                .map(|text| {
                    let (symbol, price) = text.split_once('=').context("use SYMBOL=PRICE")?;
                    Ok((symbol.to_string(), price.parse::<f64>()?))
                })
                .collect::<Result<BTreeMap<_, _>>>()?;
            let start_us = start
                .and_time(chrono::NaiveTime::MIN)
                .and_utc()
                .timestamp_micros();
            let inputs = files
                .iter()
                .map(File::open)
                .collect::<Result<Vec<_>, _>>()?;
            let review = history::import(&data, &source, start_us, inputs, |symbol, _| {
                Ok(prices.get(symbol).copied())
            })?;
            println!("{}", serde_json::to_string(&review)?);
        }
        Command::ImportRoles {
            data,
            source,
            files,
        } => {
            let inputs = files
                .iter()
                .map(File::open)
                .collect::<Result<Vec<_>, _>>()?;
            let review = roles::import(&data, &source, inputs)?;
            println!("{}", serde_json::to_string(&review)?);
        }
        Command::Import { data, file } => {
            let account = offline_nav::import(&data, File::open(file)?)?;
            println!("{}", serde_json::to_string(&account.totals)?);
        }
        Command::Report { data, source } => {
            let generation =
                offline_nav::current(&data, &source)?.context("account is not imported")?;
            let (_, cache) = offline_nav::load(&generation)?;
            println!("{}", serde_json::to_string(&cache.dashboard_report())?);
        }
        Command::Due { data } => {
            for source in settings::due(&data, chrono::Utc::now().timestamp_millis())? {
                println!("{source}");
            }
        }
        Command::RecordSync {
            data,
            source,
            result,
        } => {
            let now = chrono::Utc::now().timestamp_millis();
            match result {
                SyncResult::Started => settings::record_start(&data, &source, now)?,
                SyncResult::Ok => settings::record_finish(&data, &source, now, true)?,
                SyncResult::Failed => settings::record_finish(&data, &source, now, false)?,
            }
        }
        Command::SetPassword { data, user } => {
            let mut password = String::new();
            std::io::stdin().read_line(&mut password)?;
            settings::update(&data, |settings| {
                settings.set_password(&user, password.trim_end_matches(['\r', '\n']))
            })?;
            println!("password saved for {user}");
        }
        Command::Serve {
            data,
            web,
            bind,
            labels,
        } => offline_nav::serve::run(&data, &web, bind, labels.as_deref()).await?,
    }
    Ok(())
}
