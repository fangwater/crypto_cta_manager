//! Backfills historical target batches into a domestic paper account's ledger,
//! so its simulated NAV covers decisions made before it was connected. Paper
//! accounts only: no Exec reads these targets. Dry run unless `--execute`.
use anyhow::{Context, Result, ensure};
use clap::Parser;
use crypto_cta_manager::native_futures::{
    config::Config,
    netting::{self, Initialize, Portfolio, TargetBatch, store},
    paper,
};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

#[derive(Parser)]
#[command(about = "Backfill historical target batches into a CN paper account ledger")]
struct Args {
    #[arg(long, default_value = "config/cn-futures-manager.toml")]
    config: PathBuf,
    #[arg(long)]
    source: String,
    /// The strategy group of lines that name none.
    #[arg(long)]
    group: Option<String>,
    /// JSON lines: {"decision_us", "trading_day", "strategy_group"?, "strategies": {member: {market: lots}}}.
    /// Lines of several groups interleave in decision order.
    #[arg(long)]
    input: PathBuf,
    /// Manager user recorded as the actor.
    #[arg(long)]
    actor: String,
    /// Anchor time of a new paper ledger; defaults to one minute before the first batch.
    #[arg(long)]
    start_us: Option<i64>,
    #[arg(long, default_value = "paper backfill")]
    note: String,
    /// Write to the Manager database; otherwise only print the plan.
    #[arg(long)]
    execute: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Line {
    decision_us: i64,
    trading_day: String,
    #[serde(default)]
    strategy_group: Option<String>,
    strategies: netting::Strategies,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args = Args::parse();
    let config = Config::load(&args.config)?;
    let source = config
        .sources
        .iter()
        .find(|s| s.id == args.source && s.enabled)
        .context("unknown or disabled source")?;
    ensure!(source.is_paper(), "backfill is limited to paper sources");
    let mut lines: Vec<Line> = std::fs::read_to_string(&args.input)?
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()
        .context("decode backfill input")?;
    ensure!(!lines.is_empty(), "empty backfill input");
    ensure!(
        lines
            .windows(2)
            .all(|w| w[0].decision_us < w[1].decision_us),
        "backfill decisions must be strictly increasing"
    );
    let mut groups: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for line in &mut lines {
        let group = line
            .strategy_group
            .clone()
            .or_else(|| args.group.clone())
            .context("a line names no strategy group and --group is absent")?;
        let members: BTreeSet<String> = line.strategies.keys().cloned().collect();
        let roster = groups
            .entry(group.clone())
            .or_insert_with(|| members.clone());
        ensure!(
            *roster == members,
            "every batch of {group} must carry the same complete member roster"
        );
        line.strategy_group = Some(group);
    }
    let start_us = args.start_us.unwrap_or(lines[0].decision_us - 60_000_000);
    ensure!(
        start_us < lines[0].decision_us,
        "start must precede the first batch"
    );
    for line in &lines {
        println!(
            "{} trading_day={} {} {}",
            chrono::DateTime::from_timestamp_micros(line.decision_us)
                .context("decision time")?
                .with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap())
                .format("%Y-%m-%d %H:%M:%S%:z"),
            line.trading_day,
            line.strategy_group.as_deref().unwrap_or_default(),
            serde_json::to_string(&line.strategies)?
        );
    }
    if !args.execute {
        println!(
            "dry run: {} batches for {} / {:?}; add --execute to write",
            lines.len(),
            args.source,
            groups.keys().collect::<Vec<_>>()
        );
        return Ok(());
    }
    let url = std::env::var(&config.database.url_env)
        .with_context(|| format!("{} is not set", config.database.url_env))?;
    let pool = crypto_cta_manager::postgres::connect(&url, 2).await?;
    let actor: i64 =
        sqlx::query_scalar("SELECT user_id FROM cta_users WHERE username=$1 AND NOT disabled")
            .bind(&args.actor)
            .fetch_one(&pool)
            .await
            .context("unknown Manager actor")?;
    if store::load(&pool, &args.source).await?.is_none() {
        let request = Initialize {
            strategy_groups: groups.clone(),
            contracts: BTreeMap::new(),
            positions: BTreeMap::new(),
            note: args.note.clone(),
        };
        let mut anchor = paper::anchor(&args.source, args.note.clone())?;
        anchor.snapshot_us = start_us;
        let state =
            Portfolio::initialize(&args.source, &request, &netting::ExecLedger::new(), anchor)?;
        store::initialize(&pool, &state, &request, actor).await?;
        println!("initialized paper ledger at {start_us}");
    }
    for line in lines {
        let state = store::load(&pool, &args.source)
            .await?
            .context("paper ledger disappeared")?;
        let group = line.strategy_group.context("group resolved above")?;
        let request = TargetBatch {
            batch_id: format!("{group}-backfill-{}", line.decision_us),
            strategy_group: group,
            expected_revision: state.revision,
            decision_us: line.decision_us,
            trading_day: Some(line.trading_day),
            signal_times: BTreeMap::new(),
            strategies: line.strategies,
        };
        let receipt = store::paper_backfill_batch(&pool, &args.source, &request, actor).await?;
        println!("{} revision {}", request.batch_id, receipt["revision"]);
    }
    Ok(())
}
