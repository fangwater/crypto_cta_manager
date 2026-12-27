use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::env;
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use base64::Engine;
use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use iceoryx2::prelude::*;
use iceoryx2::service::ipc;
use reqwest::{Client, StatusCode, Url};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::task::JoinSet;
use tracing::{info, warn};

use crate::bbo::parse_ask_bid_spread;
use crate::config::{AppConfig, DingTalkConfig, MonitorConfig, SourceConfig};
use crate::model::{
    ORDER_UPDATES_CF, ORDER_UPDATES_UNMATCHED_CF, TRADE_UPDATES_CF, TRADE_UPDATES_UNMATCHED_CF,
    UniformOrderEvent, decode_order_update, decode_trade_update, decode_uniform_order,
};
use crate::redis_runtime::{ExecTargetSnapshot, RedisRuntime};
use crate::rocks_source::{RawRocksRecord, ReaderPool, latest_column_families};
use crate::viz_snapshot::{ExecStateSnapshot, VizSnapshotClient};

pub mod disk;
mod ledger_drift;
mod marks;

pub(crate) const RECENT_COLUMN_FAMILIES: [&str; 5] = [
    "uniform_orders",
    ORDER_UPDATES_CF,
    TRADE_UPDATES_CF,
    ORDER_UPDATES_UNMATCHED_CF,
    TRADE_UPDATES_UNMATCHED_CF,
];
const NATIVE_FILL_REPAIRS_CF: &str = "native_fill_repairs";
const MARKET_PAYLOAD_BYTES: usize = 128;
const MARKET_HISTORY_SIZE: usize = 100;
const MARKET_MAX_SUBSCRIBERS: usize = 64;
const MARKET_SUBSCRIBER_BUFFER: usize = 8_192;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorIssue {
    pub key: String,
    pub source_id: String,
    pub category: String,
    pub message: String,
    /// Delay the first notification while a transient condition settles.
    pub initial_delay_secs: u64,
    /// Send once per observed transition, without repeat/recovery or fault counts.
    pub informational: bool,
    /// Transition token for informational events, evidence generation for
    /// ledger faults. A new ledger generation never bypasses the repeat timer.
    pub notification_value: Option<String>,
    /// A held discrepancy remains open while waiting for comparable quantities.
    pub awaiting_recheck: bool,
}

impl MonitorIssue {
    fn new(category: &str, scope: &str, source_id: &str, message: impl Into<String>) -> Self {
        Self {
            key: format!("{category}:{scope}:{source_id}"),
            source_id: source_id.to_string(),
            category: category.to_string(),
            message: message.into(),
            initial_delay_secs: 0,
            informational: false,
            notification_value: None,
            awaiting_recheck: false,
        }
    }

    fn notification_only(mut self, value: impl Into<String>) -> Self {
        self.informational = true;
        self.notification_value = Some(value.into());
        self
    }

    fn with_initial_delay(mut self, seconds: u64) -> Self {
        self.initial_delay_secs = seconds;
        self
    }
}

/// Issue scoped to one configured source; the account alias is prepended to
/// the message so pushed alerts identify which account produced them.
fn issue(
    category: &str,
    scope: &str,
    source: &SourceConfig,
    message: impl Into<String>,
) -> MonitorIssue {
    let label = source
        .alias
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            let account = source.account.trim();
            (!account.is_empty()).then_some(account)
        })
        .unwrap_or(source.id.as_str());
    MonitorIssue::new(
        category,
        scope,
        &source.id,
        format!("[{label}] {}", message.into()),
    )
}

#[derive(Default)]
struct NotReadyTracker {
    first_seen_by_source: HashMap<String, i64>,
}

impl NotReadyTracker {
    fn observe(
        &mut self,
        source: &SourceConfig,
        monitor: &MonitorConfig,
        snapshot: Option<&ExecStateSnapshot>,
        now_us: i64,
    ) -> Option<MonitorIssue> {
        let snapshot = match snapshot {
            Some(snapshot)
                if snapshot.source_id == source.id
                    && position_snapshot_fresh(snapshot, monitor, now_us) =>
            {
                snapshot
            }
            _ => {
                self.first_seen_by_source.remove(&source.id);
                return None;
            }
        };
        if snapshot.position_ready {
            self.first_seen_by_source.remove(&source.id);
            return None;
        }
        let first_seen = *self
            .first_seen_by_source
            .entry(source.id.clone())
            .or_insert(now_us);
        let elapsed_us = now_us.saturating_sub(first_seen);
        if elapsed_us <= seconds_to_us(monitor.position_not_ready_secs) {
            return None;
        }
        let first_seen_text = DateTime::<Utc>::from_timestamp_micros(first_seen)
            .map(|time| time.format("%Y-%m-%d %H:%M:%S UTC").to_string())
            .unwrap_or_else(|| format!("{first_seen} us since Unix epoch"));
        let unallocated = snapshot
            .rows
            .iter()
            .filter(|row| row.position_allocated == Some(false))
            .map(|row| format!("{}×{}", row.strategy_name, row.symbol))
            .collect::<BTreeSet<_>>();
        let details = if unallocated.is_empty() {
            String::new()
        } else {
            let rows = unallocated.iter().take(5).cloned().collect::<Vec<_>>();
            let more = if unallocated.len() > rows.len() {
                format!(" 等共 {} 行", unallocated.len())
            } else {
                String::new()
            };
            format!("；未就绪行: {}{more}", rows.join("、"))
        };
        Some(issue(
            "position",
            "not-ready",
            source,
            format!(
                "Exec pre-trade position_ready=false，仓位尚未准备好；首次出现: {first_seen_text}；持续 {} 秒{details}",
                elapsed_us / 1_000_000
            ),
        ))
    }
}

#[derive(Debug, Default)]
struct MarketFeedState {
    /// Latest local receive time per (venue, symbol).
    latest: BTreeMap<(String, String), i64>,
    last_any_by_venue: BTreeMap<String, i64>,
    okx_mark_us: Option<i64>,
}

#[derive(Clone, Default)]
pub struct MarketFeed {
    state: Arc<RwLock<MarketFeedState>>,
}

impl MarketFeed {
    pub fn spawn<I, S>(venues: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let feed = Self::default();
        let mut seen = HashSet::new();
        for venue in venues.into_iter().map(Into::into) {
            let venue = venue.trim().to_string();
            if venue.is_empty() || !seen.insert(venue.clone()) {
                continue;
            }
            if venue == "okex-futures" {
                let state = Arc::clone(&feed.state);
                thread::Builder::new()
                    .name("cta-monitor-okx-marks".into())
                    .spawn(move || market_subscription_loop("okex-futures".into(), state, true))
                    .expect("failed to spawn OKX mark subscriber");
            }
            let state = Arc::clone(&feed.state);
            thread::Builder::new()
                .name(format!(
                    "cta-monitor-market-{}",
                    sanitize_thread_name(&venue)
                ))
                .spawn(move || market_subscription_loop(venue, state, false))
                .expect("failed to spawn CTA monitor market subscriber");
        }
        feed
    }

    fn last_any(&self, venue: &str) -> Option<i64> {
        self.state
            .read()
            .ok()
            .and_then(|state| state.last_any_by_venue.get(venue).copied())
    }

    /// Latest local receive time across the watched symbols on one venue.
    fn latest_received(&self, venue: &str, symbols: &[String]) -> Option<i64> {
        self.state.read().ok().and_then(|state| {
            symbols
                .iter()
                .filter_map(|symbol| {
                    state
                        .latest
                        .get(&(venue.to_string(), symbol.clone()))
                        .copied()
                })
                .max()
        })
    }
}

fn market_subscription_loop(venue: String, state: Arc<RwLock<MarketFeedState>>, marks: bool) {
    loop {
        if let Err(error) = run_market_subscription(&venue, &state, marks) {
            warn!(venue = %venue, error = %error, "CTA monitor market subscriber stopped; retrying");
            thread::sleep(Duration::from_secs(1));
        }
    }
}

fn run_market_subscription(
    venue: &str,
    state: &Arc<RwLock<MarketFeedState>>,
    marks: bool,
) -> Result<()> {
    let node_name = if marks {
        "cta_monitor_okx_marks".into()
    } else {
        format!("cta_monitor_market_{}", sanitize_thread_name(venue))
    };
    let node = NodeBuilder::new()
        .name(&NodeName::new(&node_name)?)
        .create::<ipc::Service>()
        .with_context(|| format!("failed to create market monitor node {node_name}"))?;
    let service_name = if marks {
        format!("dat_pbs/{venue}/derivatives")
    } else {
        format!("spread_pbs/{venue}/ask_bid_spread")
    };
    let service = loop {
        match node
            .service_builder(&ServiceName::new(&service_name)?)
            .publish_subscribe::<[u8; MARKET_PAYLOAD_BYTES]>()
            .max_publishers(1)
            .max_subscribers(MARKET_MAX_SUBSCRIBERS)
            .history_size(if marks { 50 } else { MARKET_HISTORY_SIZE })
            .subscriber_max_buffer_size(MARKET_SUBSCRIBER_BUFFER)
            .open()
        {
            Ok(service) => break service,
            Err(error) => {
                warn!(
                    venue,
                    service_name,
                    error = ?error,
                    "waiting for market IPC service"
                );
                thread::sleep(Duration::from_secs(1));
            }
        }
    };
    let subscriber = service
        .subscriber_builder()
        .buffer_size(MARKET_SUBSCRIBER_BUFFER)
        .create()
        .with_context(|| format!("failed to subscribe to {service_name}"))?;
    info!(venue, service_name, "CTA monitor market feed subscribed");

    loop {
        match subscriber.receive() {
            Ok(Some(sample)) => {
                if marks {
                    if let Some(ts) = marks::timestamp_us(sample.payload(), unix_time_us())
                        && let Ok(mut guard) = state.write()
                    {
                        guard.okx_mark_us = Some(ts.max(guard.okx_mark_us.unwrap_or_default()));
                    }
                    continue;
                }
                let Some(quote) = parse_ask_bid_spread(sample.payload()) else {
                    continue;
                };
                let received_ts_us = unix_time_us();
                if let Ok(mut guard) = state.write() {
                    guard
                        .latest
                        .insert((venue.to_string(), quote.symbol), received_ts_us);
                    guard
                        .last_any_by_venue
                        .insert(venue.to_string(), received_ts_us);
                }
            }
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(error) => bail!("market BBO receive failed: {error}"),
        }
    }
}

/// Around a Paced target switch a parent can look overdue for a single poll.
/// Require the condition to persist before alerting; it is grouped per account,
/// so rotating strategies do not restart this clock.
const PACED_OVERDUE_CONFIRM_SECS: u64 = 30;

/// Optional second observation of an account incident or venue feed.
#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PollConfirmation {
    pub stale_orders: bool,
    pub binance_futures_bbo: bool,
}

impl PollConfirmation {
    fn apply(self, issues: &mut [MonitorIssue], poll_secs: u64) {
        // Apply after grouping. A rotating order ID must not keep restarting
        // the confirmation clock, or add another delay to a Paced recheck.
        for issue in issues {
            if !issue.informational
                && ((self.stale_orders && issue.key.starts_with("orders:stale:"))
                    || (self.binance_futures_bbo
                        && issue.key == "market:binance-futures:bbo:global"))
            {
                issue.initial_delay_secs = issue.initial_delay_secs.max(poll_secs);
            }
        }
    }
}

pub async fn run(
    config: AppConfig,
    position_check_disabled_sources: &BTreeSet<String>,
    confirmation: PollConfirmation,
    once: bool,
    dry_run: bool,
) -> Result<()> {
    if !config.monitor.enabled && !dry_run {
        info!("CTA monitor is disabled in configuration");
        return Ok(());
    }
    let enabled_sources = config
        .sources
        .iter()
        .filter(|source| source.enabled && source.monitor_enabled)
        .cloned()
        .collect::<Vec<_>>();
    for source in &enabled_sources {
        if position_check_disabled_sources.contains(&source.id) {
            info!(
                source_id = source.id,
                "CTA monitor Exec position check disabled"
            );
        }
    }
    let venues = enabled_sources
        .iter()
        .flat_map(|source| crate::exec_routing::markets(source).unwrap_or_else(|error| {
            warn!(source_id = source.id, error = %error, "market subscription account routing failed");
            vec![source.venue.clone()]
        }))
        .collect::<Vec<_>>();
    let root = config
        .kline
        .rocksdb_path
        .parent()
        .context("missing Manager storage parent")?
        .join("run/monitor-readers");
    let mut protected = vec![config.kline.rocksdb_path.as_path()];
    protected.extend(config.sources.iter().map(|s| s.rocksdb_path.as_path()));
    let readers = Arc::new(ReaderPool::monitor(&root, &protected)?);
    let market = MarketFeed::spawn(venues);
    let viz = VizSnapshotClient::new(config.order_config.request_timeout_secs)?;
    let redis = RedisRuntime::connect(config.redis.clone())?;
    redis.spawn_keepalive();
    // Give the BBO subscription one stale window to deliver before judging
    // freshness; the first poll would otherwise always report a market outage.
    let market_warmup = Duration::from_secs(config.monitor.market_stale_secs);
    tokio::select! {
        _ = tokio::time::sleep(market_warmup) => {}
        result = tokio::signal::ctrl_c() => {
            result.context("failed to wait for shutdown signal")?;
            return Ok(());
        }
    }
    let senders = (!dry_run)
        .then(|| DingTalkSenders::from_config(&config.monitor.dingtalk, &config.monitor.host_tag))
        .transpose()?;
    let fill_watches = enabled_sources
        .iter()
        .map(|s| {
            (
                s.id.clone(),
                Arc::new(std::sync::Mutex::new(FillWatch::default())),
            )
        })
        .collect();
    let mut tracker = AlertTracker::default();
    let mut not_ready = NotReadyTracker::default();
    let mut ledger_drift = ledger_drift::LedgerDriftTracker::default();
    let mut heartbeat = [
        (
            NoticeChannel::Market,
            HeartbeatSchedule::new(config.monitor.market_heartbeat_hours, shanghai_now_secs()),
        ),
        (
            NoticeChannel::Order,
            HeartbeatSchedule::new(config.monitor.order_heartbeat_hours, shanghai_now_secs()),
        ),
    ];
    let poll_interval = Duration::from_secs(config.monitor.poll_interval_secs);
    info!(
        stale_orders = confirmation.stale_orders,
        binance_futures_bbo = confirmation.binance_futures_bbo,
        poll_secs = config.monitor.poll_interval_secs,
        "CTA monitor next-poll confirmation"
    );
    let mut memory_sample = Instant::now();

    loop {
        let mut issues = check_once(
            &readers,
            &config,
            &enabled_sources,
            &fill_watches,
            &market,
            &viz,
            &redis,
            &mut not_ready,
            &mut ledger_drift,
            position_check_disabled_sources,
        )
        .await;
        if dry_run {
            print_dry_run(&issues);
        } else {
            confirmation.apply(&mut issues, config.monitor.poll_interval_secs);
            let pending =
                tracker.pending(&issues, Instant::now(), config.monitor.repeat_alert_secs);
            if let Some(senders) = &senders {
                for channel in [NoticeChannel::Market, NoticeChannel::Order] {
                    let channel_pending = pending
                        .iter()
                        .filter(|notice| notice.channel() == channel)
                        .cloned()
                        .collect::<Vec<_>>();
                    if channel_pending.is_empty() {
                        continue;
                    }
                    let sender = match channel {
                        NoticeChannel::Market => &senders.market,
                        NoticeChannel::Order => &senders.order,
                    };
                    match sender
                        .send_with_retry(
                            &channel_pending,
                            config.monitor.dingtalk.retry_attempts,
                            config.monitor.dingtalk.retry_backoff_ms,
                        )
                        .await
                    {
                        Ok(()) => {
                            tracker.mark_sent(&channel_pending, Instant::now());
                            for notice in &channel_pending {
                                // Keys and kinds provide a delivery audit without
                                // logging webhook credentials or arbitrary errors.
                                info!(channel=channel.as_str(),issue_key=%notice.key,
                                    notice_kind=if notice.recovery {"recovery"} else if notice.informational {"notification"} else {"fault"},
                                    "CTA monitor notice sent");
                            }
                        }
                        Err(error) => warn!(
                            channel = channel.as_str(),
                            error = %error,
                            "CTA monitor DingTalk send failed after retries"
                        ),
                    }
                }
                let shanghai_secs = shanghai_now_secs();
                let quiet = in_quiet_window(
                    shanghai_hour_of_day(shanghai_secs),
                    config.monitor.heartbeat_quiet_start_hour,
                    config.monitor.heartbeat_quiet_end_hour,
                );
                for (channel, schedule) in &mut heartbeat {
                    if !schedule.due(shanghai_secs, quiet) {
                        continue;
                    }
                    let sender = match channel {
                        NoticeChannel::Market => &senders.market,
                        NoticeChannel::Order => &senders.order,
                    };
                    let message = heartbeat_message(*channel, tracker.active_count(*channel));
                    match sender
                        .send_heartbeat(
                            &message,
                            config.monitor.dingtalk.retry_attempts,
                            config.monitor.dingtalk.retry_backoff_ms,
                        )
                        .await
                    {
                        Ok(()) => info!(channel = channel.as_str(), "CTA monitor heartbeat sent"),
                        Err(error) => warn!(
                            channel = channel.as_str(),
                            error = %error,
                            "CTA monitor DingTalk heartbeat failed after retries"
                        ),
                    }
                }
            }
        }

        if Instant::now() >= memory_sample {
            let readers = readers.clone();
            if let Err(error) = tokio::task::spawn_blocking(move || {
                readers.log_memory();
                // After a complete poll, return idle glibc pages from decoding
                // order reports and Viz snapshots. No reader is closed.
                #[cfg(all(target_os = "linux", target_env = "gnu"))]
                unsafe {
                    libc::malloc_trim(0);
                }
            })
            .await
            {
                warn!(%error, "failed to sample CTA monitor memory");
            }
            memory_sample = Instant::now() + Duration::from_secs(300);
        }
        if once {
            return Ok(());
        }
        tokio::select! {
            _ = tokio::time::sleep(poll_interval) => {}
            result = tokio::signal::ctrl_c() => {
                result.context("failed to wait for shutdown signal")?;
                info!("CTA monitor shutdown requested");
                return Ok(());
            }
        }
    }
}

async fn check_once(
    readers: &Arc<ReaderPool>,
    config: &AppConfig,
    sources: &[SourceConfig],
    fill_watches: &HashMap<String, Arc<std::sync::Mutex<FillWatch>>>,
    market: &MarketFeed,
    viz: &VizSnapshotClient,
    redis: &RedisRuntime,
    not_ready: &mut NotReadyTracker,
    ledger_drift: &mut ledger_drift::LedgerDriftTracker,
    position_check_disabled_sources: &BTreeSet<String>,
) -> Vec<MonitorIssue> {
    let now_us = unix_time_us();
    let mut issues = check_market(config, market, now_us);
    let (manager_ledger, ledger_issue) = ledger_drift::load_manager_ledger(&config.monitor, now_us);
    issues.extend(ledger_issue);
    let mut tasks = JoinSet::new();
    for source in sources {
        let check_position = !position_check_disabled_sources.contains(&source.id);
        let source = source.clone();
        let monitor = config.monitor.clone();
        let viz = viz.clone();
        let redis = redis.clone();
        let readers = readers.clone();
        let watch = fill_watches[&source.id].clone();
        tasks.spawn(async move {
            check_source(readers, source, monitor, viz, redis, check_position, watch).await
        });
    }
    while let Some(result) = tasks.join_next().await {
        match result {
            Ok(result) => {
                if let Some(not_ready_issue) = not_ready.observe(
                    &result.source,
                    &config.monitor,
                    result.snapshot.as_ref(),
                    result.checked_at_us,
                ) {
                    issues.push(not_ready_issue);
                }
                if config.monitor.manager_ledger_path.is_some() {
                    issues.extend(ledger_drift.observe(
                        &result.source,
                        &config.monitor,
                        result.snapshot.as_ref(),
                        manager_ledger.as_ref(),
                        result.checked_at_us,
                    ));
                }
                issues.extend(result.issues);
            }
            Err(error) => issues.push(MonitorIssue::new(
                "monitor",
                "worker",
                "manager",
                format!("source monitor task failed: {error}"),
            )),
        }
    }
    group_incidents(issues)
}

// Keep one repeat/recovery clock per account and cause, even if individual
// strategies or client order IDs rotate during an ongoing incident.
fn group_incidents(mut issues: Vec<MonitorIssue>) -> Vec<MonitorIssue> {
    issues.sort_by(|a, b| a.key.cmp(&b.key));
    let mut grouped = BTreeMap::<String, Vec<MonitorIssue>>::new();
    let mut result = vec![];
    for item in issues {
        if let Some(prefix) = [
            "position:paced-overdue:",
            "orders:stale:",
            "position:account:",
        ]
        .into_iter()
        .find(|prefix| item.key.starts_with(prefix))
        .filter(|prefix| {
            !item.informational
                && (item.initial_delay_secs == 0
                    || matches!(*prefix, "orders:stale:" | "position:paced-overdue:"))
        }) {
            grouped
                .entry(format!("{prefix}{}", item.source_id))
                .or_default()
                .push(item);
        } else {
            result.push(item);
        }
    }
    for (key, items) in grouped {
        // One definite fault must bypass any pending Paced recheck.
        let mut items = items;
        items.sort_by_key(|i| i.initial_delay_secs);
        let mut incident = items[0].clone();
        incident.key = key;
        if items.len() > 1 {
            let examples = items
                .iter()
                .take(3)
                .map(|v| v.message.as_str())
                .collect::<Vec<_>>()
                .join("；");
            incident.message = format!("同账户同类异常共 {} 项，{}", items.len(), examples);
        }
        result.push(incident);
    }
    result.sort_by(|a, b| a.key.cmp(&b.key));
    result
}

fn check_market(config: &AppConfig, market: &MarketFeed, now_us: i64) -> Vec<MonitorIssue> {
    // Same source filter as the MarketFeed subscriptions: a venue that is never subscribed
    // must not be reported as a stale feed.
    let venues = config
        .sources
        .iter()
        .filter(|source| source.enabled && source.monitor_enabled)
        .flat_map(|source| {
            crate::exec_routing::markets(source).unwrap_or_else(|_| vec![source.venue.clone()])
        })
        .filter(|venue| !venue.is_empty())
        .collect::<HashSet<_>>();
    let symbols = config
        .monitor
        .market_symbols
        .iter()
        .map(|symbol| normalize_symbol(symbol))
        .filter(|symbol| !symbol.is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let stale_us = seconds_to_us(config.monitor.market_stale_secs);
    let mut issues = Vec::new();
    for venue in venues {
        if venue == "okex-futures"
            && market
                .state
                .read()
                .ok()
                .and_then(|s| s.okx_mark_us)
                .is_none_or(|ts| now_us.saturating_sub(ts) > stale_us)
        {
            issues.push(MonitorIssue::new(
                "market",
                "okex-futures:mark",
                "global",
                format!(
                    "OKX 合约标记价已超过 {} 秒没有有效更新，检查 dps_ok_fu，持仓估值可能异常",
                    config.monitor.market_stale_secs
                ),
            ));
        }
        if symbols.is_empty() {
            let age = market
                .last_any(&venue)
                .map(|received| now_us.saturating_sub(received));
            if age.is_none_or(|age| age > stale_us) {
                issues.push(MonitorIssue::new(
                    "market",
                    &format!("{venue}:any"),
                    "global",
                    format!(
                        "行情 BBO 在 {venue} 已超过 {} 秒没有新消息",
                        config.monitor.market_stale_secs
                    ),
                ));
            }
            continue;
        }
        // Single liveness check across the watched symbols: any fresh BBO from
        // the watched set means the feed is healthy, regardless of which
        // symbol delivered it.
        let watched = symbols
            .iter()
            .filter(|symbol| {
                !venue.starts_with("binance-")
                    || crate::exec_routing::symbol_market(&venue, symbol)
                        .is_ok_and(|selected| selected == venue)
            })
            .cloned()
            .collect::<Vec<_>>();
        if watched.is_empty() {
            continue;
        }
        let latest = market.latest_received(&venue, &watched);
        if latest.is_none_or(|received| now_us.saturating_sub(received) > stale_us) {
            issues.push(MonitorIssue::new(
                "market",
                &format!("{venue}:bbo"),
                "global",
                format!(
                    "行情故障: {venue} 已超过 {} 秒没有新 BBO",
                    config.monitor.market_stale_secs
                ),
            ));
        }
    }
    issues
}

struct SourceCheckResult {
    source: SourceConfig,
    issues: Vec<MonitorIssue>,
    snapshot: Option<ExecStateSnapshot>,
    checked_at_us: i64,
}

// Limit transient order buffers and blocking worker arenas, independently of
// the async per-source Viz and Redis checks. Hold through worker cancellation.
static ORDER_SCANS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(6);

async fn check_source(
    readers: Arc<ReaderPool>,
    source: SourceConfig,
    monitor: MonitorConfig,
    viz: VizSnapshotClient,
    redis: RedisRuntime,
    check_execution_position: bool,
    watch: Arc<std::sync::Mutex<FillWatch>>,
) -> SourceCheckResult {
    let mut issues = Vec::new();
    let mut position_snapshot = None;
    let source_id = source.id.clone();
    let mut stale_limits = HashMap::new();
    let order_source = source.clone();
    let order_monitor = monitor.clone();
    let scan_pool = readers.clone();
    let scan_watch = watch.clone();
    let permit = ORDER_SCANS.acquire().await.expect("order scan semaphore");
    match tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let families = RECENT_COLUMN_FAMILIES
            .into_iter()
            .chain([NATIVE_FILL_REPAIRS_CF])
            .map(str::to_owned)
            .collect::<Vec<_>>();
        // Publish evidence only after the entire scan and its source identity
        // have been validated. A failed page or replacement cannot clear a gap.
        let mut watch = scan_watch.lock().unwrap_or_else(|e| e.into_inner());
        let mut next = watch.clone();
        let result = scan_pool.read(&order_source.rocksdb_path, &families, |db| {
            let records = latest_column_families(
                db,
                &RECENT_COLUMN_FAMILIES,
                order_monitor.recent_order_records,
            )?;
            if !records.contains_key("uniform_orders") {
                return Ok((
                    vec![issue(
                        "orders",
                        "uniform-orders-cf",
                        &order_source,
                        "订单 RocksDB 缺少 uniform_orders column family",
                    )],
                    HashMap::new(),
                ));
            }
            Ok(scan_orders(
                &order_source,
                &order_monitor,
                &records,
                unix_time_us(),
                Some(db),
                &mut next,
            ))
        })?;
        *watch = next;
        Ok::<_, anyhow::Error>(result)
    })
    .await
    {
        Ok(Ok((order_issues, candidates))) => {
            issues.extend(order_issues);
            stale_limits = candidates;
        }
        Ok(Err(error)) => {
            issues.push(issue(
                "orders",
                "rocksdb",
                &source,
                format!("订单 RocksDB 只读检查失败: {error:#}"),
            ));
        }
        Err(error) => {
            issues.push(issue(
                "orders",
                "rocksdb-worker",
                &source,
                format!("订单 RocksDB 检查任务失败: {error}"),
            ));
        }
    }

    // Missing CFs, a failed catch-up or a failed verification are not
    // evidence that a previously reported execution reached FIFO.
    if !issues
        .iter()
        .any(|issue| issue.key.starts_with("orders:unmatched-fill:"))
    {
        issues.extend(watch.lock().unwrap_or_else(|e| e.into_inner()).last.clone());
    }
    match redis.load_exec_leverage_guard(&source).await {
        Ok(Some(status)) => issues.extend(check_observed_leverage_guard(&source, &status)),
        Ok(None) => {} // Other Exec deployments have not enabled this worker.
        Err(error) => issues.push(issue(
            "leverage",
            "diagnostics",
            &source,
            format!("杠杆退避状态读取失败: {error:#}"),
        )),
    }

    match (check_execution_position, source.exec_viz_origin()) {
        // The position switch disables position alerts, not order checks.
        // A quiet NEW limit alone may need read-only plan evidence.
        (false, None) => {}
        (false, Some(_)) if stale_limits.is_empty() => {}
        (true, None) => issues.push(issue(
            "position",
            "endpoint",
            &source,
            "未配置 Exec Viz snapshot 地址，无法确认仓位执行状态",
        )),
        (_, Some(origin)) => {
            // Configured positions come from the Redis Exec ledgers; a
            // failed read must skip the account comparison, not compare
            // against an empty map.
            let configured = match redis.load_exec_target_snapshot(&source).await {
                Ok(snapshot) => Some(snapshot),
                Err(_) if !check_execution_position => None,
                Err(error) => {
                    issues.push(issue(
                        "position",
                        "redis-targets",
                        &source,
                        format!("Redis 配置仓位读取失败，无法核对账户仓位: {error:#}"),
                    ));
                    None
                }
            };
            match viz.load_exec_state(&source_id, origin).await {
                Ok(snapshot) => {
                    let now = unix_time_us();
                    if !stale_limits.is_empty()
                        && snapshot.position_ready
                        && snapshot.source_id == source.id
                        && position_snapshot_fresh(&snapshot, &monitor, now)
                        && let Some(targets) = &configured
                    {
                        let live = snapshot
                            .rows
                            .iter()
                            .filter(|row| row_matches_paced_plan(row, &snapshot, targets, &monitor))
                            .map(|row| ((row.strategy_name.as_str(), row.symbol.as_str()), row))
                            .collect::<HashMap<_, _>>();
                        issues.retain_mut(|issue| {
                            let Some((order, filled)) = stale_limits.get(&issue.key) else {
                                return true;
                            };
                            match paced_limit_status(order, *filled, &live, &monitor, now) {
                                PacedLimit::Working => false,
                                PacedLimit::Recheck => {
                                    // A single Viz sample can fall between cancel and replace.
                                    // Require one more poll, never another full stale window.
                                    issue.initial_delay_secs = monitor.poll_interval_secs;
                                    true
                                }
                                PacedLimit::Stale => true,
                            }
                        });
                    }
                    if check_execution_position {
                        issues.extend(check_position(
                            &source,
                            &monitor,
                            &snapshot,
                            configured.as_ref(),
                            now,
                        ));
                        position_snapshot = Some(snapshot);
                    }
                }
                Err(_) if !check_execution_position => {}
                Err(error) => issues.push(issue(
                    "position",
                    "snapshot",
                    &source,
                    format!("Exec Viz snapshot 读取失败: {error:#}"),
                )),
            }
        }
    }
    // A cancellation can land between the initial scan and the Viz read,
    // especially at a new target generation. Require positive terminal evidence.
    if issues.iter().any(|i| i.key.starts_with("orders:stale:")) {
        let path = source.rocksdb_path.clone();
        let limit = monitor.recent_order_records;
        let permit = ORDER_SCANS.acquire().await.expect("order scan semaphore");
        match tokio::task::spawn_blocking(move || {
            let _permit = permit;
            readers.read(&path, &RECENT_COLUMN_FAMILIES.map(str::to_owned), |db| {
                let rows = latest_column_families(db, &RECENT_COLUMN_FAMILIES, limit)?;
                Ok(terminal_confirmations(&rows))
            })
        })
        .await
        {
            Ok(Ok(confirmed)) => issues.retain(|i| {
                !i.key
                    .strip_prefix("orders:stale:")
                    .and_then(|s| s.split_once(':'))
                    .and_then(|(id, _)| id.parse::<i64>().ok())
                    .is_some_and(|id| confirmed.contains(&id))
            }),
            _ => {
                warn!(source_id = %source.id,"cannot recheck stale orders, retaining initial alerts")
            }
        }
    }
    SourceCheckResult {
        source,
        issues,
        snapshot: position_snapshot,
        checked_at_us: unix_time_us(),
    }
}

fn terminal_confirmations(rows: &BTreeMap<String, Vec<RawRocksRecord>>) -> HashSet<i64> {
    let mut ids = HashSet::new();
    for (name, records) in rows {
        for r in records {
            let id = match name.as_str() {
                "uniform_orders" => decode_uniform_order(&r.key, &r.value)
                    .ok()
                    .filter(|e| is_terminal_order_status(&e.status))
                    .map(|e| e.client_order_id),
                ORDER_UPDATES_CF | ORDER_UPDATES_UNMATCHED_CF => {
                    decode_order_update(&r.key, &r.value)
                        .ok()
                        .filter(|e| {
                            is_terminal_raw_status_code(e.status_code)
                                || is_terminal_order_status(&e.raw_status)
                        })
                        .map(|e| e.client_order_id)
                }
                TRADE_UPDATES_CF | TRADE_UPDATES_UNMATCHED_CF => {
                    decode_trade_update(&r.key, &r.value)
                        .ok()
                        .filter(|e| e.status_code.is_some_and(is_terminal_raw_status_code))
                        .map(|e| e.client_order_id)
                }
                _ => None,
            };
            ids.extend(id.filter(|id| *id != 0));
        }
    }
    ids
}

#[derive(Deserialize)]
struct LeverageGuardStatus {
    updated_at_us: i64,
    error: Option<String>,
    symbols: BTreeMap<String, LeverageSymbolStatus>,
}

#[derive(Deserialize)]
struct LeverageSymbolStatus {
    leverage: u8,
    max_notional: f64,
    required_notional: f64,
    error: Option<String>,
}

/// Redis and RocksDB observations may arrive seconds after a poll starts.
/// Evaluate each fetched status against its observation time, never poll start.
fn check_observed_leverage_guard(
    source: &SourceConfig,
    raw: &serde_json::Value,
) -> Vec<MonitorIssue> {
    check_leverage_guard(source, raw, unix_time_us())
}

fn check_leverage_guard(
    source: &SourceConfig,
    raw: &serde_json::Value,
    now_us: i64,
) -> Vec<MonitorIssue> {
    let status: LeverageGuardStatus = match serde_json::from_value(raw.clone()) {
        Ok(status) => status,
        Err(_) => {
            return vec![issue(
                "leverage",
                "invalid",
                source,
                "杠杆退避状态格式错误，无法确认自动保护",
            )];
        }
    };
    if status.updated_at_us <= 0 || status.updated_at_us > now_us.saturating_add(5_000_000) {
        return vec![issue(
            "leverage",
            "clock",
            source,
            format!(
                "杠杆退避状态时间戳异常（更新时间 {}，本次观测时间 {}），请检查时钟",
                status.updated_at_us, now_us
            ),
        )];
    }
    let age_us = now_us.saturating_sub(status.updated_at_us);
    if age_us > 180_000_000 {
        return vec![issue(
            "leverage",
            "stale",
            source,
            format!(
                "杠杆退避检查超过 180 秒未更新（本次观测距更新 {:.1} 秒），请检查 Exec 风控工作线程",
                age_us as f64 / 1_000_000.
            ),
        )];
    }
    let mut issues = Vec::new();
    if let Some(error) = status.error {
        issues.push(issue(
            "leverage",
            "worker",
            source,
            format!("杠杆自动退避检查失败: {error}"),
        ));
    }
    for (symbol, row) in status.symbols {
        if let Some(error) = row.error {
            issues.push(issue(
                "leverage",
                &format!("blocked:{symbol}"),
                source,
                format!(
                    "{symbol} 杠杆退避受阻（当前 {} 倍，目标风险金额 {:.2}，限额 {:.2}）: {error}",
                    row.leverage, row.required_notional, row.max_notional
                ),
            ));
        } else if (3..=4).contains(&row.leverage) {
            issues.push(issue("leverage", &format!("fallback:{symbol}"), source,
                format!("{symbol} 已使用 {} 倍退避档位（优先 5 倍，最低 3 倍），限额 {:.2}，目标风险金额 {:.2}；保持当前档位", row.leverage, row.max_notional, row.required_notional)).notification_only(row.leverage.to_string()));
        }
    }
    issues
}

fn has_terminal_native_repair(
    db: &rocksdb::DB,
    source: &SourceConfig,
    event: &UniformOrderEvent,
    record: &RawRocksRecord,
) -> Result<bool> {
    let Some(cf) = db.cf_handle(NATIVE_FILL_REPAIRS_CF) else {
        return Ok(false);
    };
    let tuple = serde_json::to_string(&(&source.id, &event.symbol, event.venue_code))?;
    let prefix = format!("fill:{},", tuple.trim_end_matches(']'));
    let record_hash = hex::encode(Sha256::digest(&record.value));
    for item in db.iterator_cf(
        cf,
        rocksdb::IteratorMode::From(prefix.as_bytes(), rocksdb::Direction::Forward),
    ) {
        let (key, value) = item?;
        if !key.starts_with(prefix.as_bytes()) {
            break;
        }
        let audit: serde_json::Value = serde_json::from_slice(&value)?;
        let facts = &audit["facts"];
        let order = &facts["exchange_order"];
        let client_order_id = facts["native_client_identity"]["value"]
            .as_i64()
            .or_else(|| order["clientOrderId"].as_str()?.parse().ok());
        if client_order_id == Some(event.client_order_id)
            && order["symbol"].as_str() == Some(&event.symbol)
            && order["status"]
                .as_str()
                .is_some_and(is_terminal_order_status)
            && order["updateTime"]
                .as_i64()
                .and_then(|time| time.checked_mul(1_000))
                .is_some_and(|time| time >= event.update_ts_us)
            && audit["rows"].as_array().is_some_and(|rows| {
                rows.iter().any(|row| {
                    row["cf"] == "uniform_orders"
                        && row["key"] == event.record_key
                        && row["value_sha256"] == record_hash
                })
            })
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
fn check_orders(
    source: &SourceConfig,
    monitor: &MonitorConfig,
    records: &BTreeMap<String, Vec<RawRocksRecord>>,
    now_us: i64,
    repair_db: Option<&rocksdb::DB>,
) -> Vec<MonitorIssue> {
    scan_orders(
        source,
        monitor,
        records,
        now_us,
        repair_db,
        &mut FillWatch::default(),
    )
    .0
}

// Only a complete, independently confirmed partial fill may reduce the
// quantity that the current Paced owners must still be working.
#[derive(Default)]
struct PartialProgress {
    new_count: usize,
    uniform: f64,
    reported: Option<(i64, f64)>,
    conflict: bool,
}

impl PartialProgress {
    fn report(&mut self, order_id: i64, cumulative: f64) {
        if order_id <= 0 || !cumulative.is_finite() || cumulative <= 0. {
            self.conflict = true;
            return;
        }
        let (id, amount) = self.reported.get_or_insert((order_id, cumulative));
        self.conflict |= *id != order_id;
        *amount = amount.max(cumulative);
    }

    fn verified(&self, event: &UniformOrderEvent) -> Option<f64> {
        let (_, cumulative) = self.reported?;
        (!self.conflict
            && self.new_count == 1
            && event.status == "PARTIALLY_FILLED"
            && event.amount_update > 0.
            && event.amount_update <= self.uniform
            && cumulative < event.amount_initial
            && self.uniform < event.amount_initial
            && (self.uniform - cumulative).abs() <= 1e-9 * cumulative)
            .then_some(cumulative)
    }
}

fn scan_orders(
    source: &SourceConfig,
    monitor: &MonitorConfig,
    records: &BTreeMap<String, Vec<RawRocksRecord>>,
    now_us: i64,
    repair_db: Option<&rocksdb::DB>,
    watch: &mut FillWatch,
) -> (Vec<MonitorIssue>, HashMap<String, (UniformOrderEvent, f64)>) {
    let mut stale_limits = HashMap::new();
    let mut issues = Vec::new();
    let mut latest_orders = HashMap::<i64, (UniformOrderEvent, &RawRocksRecord)>::new();
    let mut order_activity = HashMap::<i64, i64>::new();
    let mut partial = HashMap::<i64, PartialProgress>::new();
    let mut terminal_order_ids = HashSet::<i64>::new();
    let mut decode_failures = 0usize;
    for record in records.get("uniform_orders").into_iter().flatten() {
        match decode_uniform_order(&record.key, &record.value) {
            Ok(event) => {
                let activity = [event.event_ts_us, event.recv_ts_us, event.update_ts_us]
                    .into_iter()
                    .max()
                    .unwrap_or(event.event_ts_us);
                order_activity
                    .entry(event.client_order_id)
                    .and_modify(|value| *value = (*value).max(activity))
                    .or_insert(activity);
                if event.order_type == "LIMIT"
                    && matches!(event.status.as_str(), "NEW" | "PARTIALLY_FILLED")
                {
                    let progress = partial.entry(event.client_order_id).or_default();
                    if let Some((other, _)) = latest_orders.get(&event.client_order_id) {
                        progress.conflict |= other.symbol != event.symbol
                            || other.side_code != event.side_code
                            || other.venue_code != event.venue_code
                            || other.amount_initial != event.amount_initial;
                    }
                    if event.status == "NEW" {
                        progress.new_count += 1;
                        progress.conflict |= event.amount_update != 0.;
                    } else {
                        progress.uniform += event.amount_update;
                    }
                }
                latest_orders
                    .entry(event.client_order_id)
                    .and_modify(|(previous, previous_record)| {
                        if event.event_ts_us > previous.event_ts_us {
                            *previous = event.clone();
                            *previous_record = record;
                        }
                    })
                    .or_insert((event, record));
            }
            Err(_) => decode_failures += 1,
        }
    }
    for record in records.get(ORDER_UPDATES_CF).into_iter().flatten().chain(
        records
            .get(ORDER_UPDATES_UNMATCHED_CF)
            .into_iter()
            .flatten(),
    ) {
        match decode_order_update(&record.key, &record.value) {
            Ok(event) => {
                order_activity
                    .entry(event.client_order_id)
                    .and_modify(|value| *value = (*value).max(event.event_ts_us))
                    .or_insert(event.event_ts_us);
                if is_terminal_raw_status_code(event.status_code)
                    || is_terminal_order_status(&event.raw_status)
                {
                    terminal_order_ids.insert(event.client_order_id);
                }
            }
            Err(_) => decode_failures += 1,
        }
    }
    for (matched, record) in records
        .get(TRADE_UPDATES_CF)
        .into_iter()
        .flatten()
        .map(|r| (true, r))
        .chain(
            records
                .get(TRADE_UPDATES_UNMATCHED_CF)
                .into_iter()
                .flatten()
                .map(|r| (false, r)),
        )
    {
        match decode_trade_update(&record.key, &record.value) {
            Ok(event) => {
                order_activity
                    .entry(event.client_order_id)
                    .and_modify(|value| *value = (*value).max(event.event_ts_us))
                    .or_insert(event.event_ts_us);
                if let Some(progress) = partial.get_mut(&event.client_order_id)
                    && event.status_code == Some(1)
                    && let Some((order, _)) = latest_orders.get(&event.client_order_id)
                {
                    progress.conflict |= order.symbol != event.symbol
                        || order.side_code != event.side_code
                        || order.venue_code != event.venue_code;
                    if matched {
                        progress.report(event.order_id, event.cumulative_filled_quantity);
                    } else {
                        progress.conflict = true;
                    }
                }
                if event.status_code.is_some_and(is_terminal_raw_status_code) {
                    terminal_order_ids.insert(event.client_order_id);
                }
            }
            Err(_) => decode_failures += 1,
        }
    }
    if decode_failures > 0 {
        issues.push(issue(
            "orders",
            "decode",
            source,
            format!("订单事件最近窗口有 {decode_failures} 条无法解码记录"),
        ));
    }
    issues.extend(verify_unmatched_fills(
        source, monitor, records, now_us, repair_db, watch,
    ));

    for (event, record) in latest_orders.values() {
        if is_terminal_order_status(&event.status)
            || terminal_order_ids.contains(&event.client_order_id)
        {
            continue;
        }
        if event.status.starts_with("UNKNOWN(") {
            issues.push(issue(
                "orders",
                &format!("unknown-status:{}", event.client_order_id),
                source,
                format!(
                    "订单 {} {} 状态无法识别: {}",
                    event.client_order_id, event.symbol, event.status
                ),
            ));
        }
        let activity = order_activity
            .get(&event.client_order_id)
            .copied()
            .unwrap_or(event.event_ts_us);
        let age_us = now_us.saturating_sub(activity);
        if age_us > seconds_to_us(monitor.order_stale_secs) {
            // An offline repair records the status at fill time. The audit
            // separately preserves the exchange's final order status.
            if let Some(db) = repair_db
                && event.venue_code == 1
                && event.status == "PARTIALLY_FILLED"
                && event.local_ts_us == 0
                && event.amount_update > 0.0
            {
                match has_terminal_native_repair(db, source, event, record) {
                    Ok(true) => continue,
                    Ok(false) => {}
                    Err(error) => warn!(
                        source_id = source.id,
                        client_order_id = event.client_order_id,
                        %error,
                        "could not verify terminal status from native fill audit"
                    ),
                }
            }
            let stale = issue(
                "orders",
                &format!("stale:{}", event.client_order_id),
                source,
                format!(
                    "订单 {} {} 处于 {} 状态，最近活动已停止约 {} 秒",
                    event.client_order_id,
                    event.symbol,
                    event.status,
                    age_us / 1_000_000
                ),
            );
            if event.order_type == "LIMIT" {
                let filled = if event.status == "NEW"
                    && event.amount_update == 0.
                    && partial
                        .get(&event.client_order_id)
                        .is_some_and(|p| !p.conflict && p.uniform == 0. && p.reported.is_none())
                {
                    Some(0.)
                } else {
                    partial
                        .get(&event.client_order_id)
                        .and_then(|p| p.verified(event))
                };
                if let Some(filled) = filled {
                    stale_limits.insert(stale.key.clone(), (event.clone(), filled));
                }
            }
            issues.push(stale);
        }
    }

    (issues, stale_limits)
}

fn record_key_ts_us(key: &[u8]) -> Option<i64> {
    let digits = key.iter().take_while(|byte| byte.is_ascii_digit()).count();
    std::str::from_utf8(&key[..digits]).ok()?.parse().ok()
}

/// Exchange fills Exec could persist only to `trade_updates_unmatched` never
/// reach `uniform_orders`, so Manager's FIFO ledgers silently miss them. A fill
/// is covered when recent `uniform_orders` rows of the same client order id,
/// or an external forced-close row naming its exchange order id, already carry
/// at least its cumulative quantity as positive `amount_update` increments.
#[cfg(test)]
fn check_unmatched_fills(
    source: &SourceConfig,
    monitor: &MonitorConfig,
    records: &BTreeMap<String, Vec<RawRocksRecord>>,
    now_us: i64,
) -> Option<MonitorIssue> {
    verify_unmatched_fills(
        source,
        monitor,
        records,
        now_us,
        None,
        &mut FillWatch::default(),
    )
}

#[derive(Default)]
struct FillCoverage {
    by_client: HashMap<(i16, String, i16, i64), f64>,
    by_exchange: HashMap<(i16, String, i16, i64), f64>,
}

impl FillCoverage {
    fn add(&mut self, event: UniformOrderEvent) {
        if !event.amount_update.is_finite() || event.amount_update <= 0. {
            return;
        }
        let identity = |id| (event.venue_code, event.symbol.clone(), event.side_code, id);
        if event.client_order_id != 0 {
            *self
                .by_client
                .entry(identity(event.client_order_id))
                .or_default() += event.amount_update;
        }
        if let Some(id) = event
            .from_key_text
            .split(':')
            .find_map(|part| part.strip_prefix("order="))
            .and_then(|id| id.parse::<i64>().ok())
        {
            *self.by_exchange.entry(identity(id)).or_default() += event.amount_update;
        }
    }
    fn covers(&self, e: &crate::model::TradeUpdateEvent) -> bool {
        let covered = |map: &HashMap<_, f64>, id| {
            id != 0
                && map
                    .get(&(e.venue_code, e.symbol.clone(), e.side_code, id))
                    .is_some_and(|qty| {
                        *qty + e.cumulative_filled_quantity * 1e-9 >= e.cumulative_filled_quantity
                    })
        };
        covered(&self.by_client, e.client_order_id) || covered(&self.by_exchange, e.order_id)
    }
}

// Per-source, process-local evidence. A rolling read window can lose both
// sides of a known gap before a later repair arrives. Retain only confirmed
// shortfalls, bounded by the configured alert horizon.
#[derive(Clone, Default)]
struct FillWatch {
    pending: Vec<crate::model::TradeUpdateEvent>,
    last: Option<MonitorIssue>,
}

fn verify_unmatched_fills(
    source: &SourceConfig,
    monitor: &MonitorConfig,
    records: &BTreeMap<String, Vec<RawRocksRecord>>,
    now_us: i64,
    db: Option<&rocksdb::DB>,
    watch: &mut FillWatch,
) -> Option<MonitorIssue> {
    let uniform = records
        .get("uniform_orders")
        .map(Vec::as_slice)
        .unwrap_or_default();
    // A truncated newest-N window only proves coverage from its oldest key on.
    let covered_from_us = if uniform.len() >= monitor.recent_order_records {
        uniform
            .iter()
            .filter_map(|record| record_key_ts_us(&record.key))
            .min()
            .unwrap_or(i64::MAX)
    } else {
        i64::MIN
    };
    let mut coverage = FillCoverage::default();
    for record in uniform {
        if let Ok(e) = decode_uniform_order(&record.key, &record.value) {
            coverage.add(e);
        }
    }
    let window_start = now_us.saturating_sub(seconds_to_us(monitor.unmatched_fill_window_secs));
    let settled_before = now_us.saturating_sub(seconds_to_us(monitor.unmatched_fill_grace_secs));
    let mut uncovered = watch
        .pending
        .iter()
        .filter(|event| event.record_ts_us >= window_start && !coverage.covers(event))
        .cloned()
        .collect::<Vec<_>>();
    let known = uncovered
        .iter()
        .map(|event| event.record_key.clone())
        .collect::<HashSet<_>>();
    for record in records
        .get(TRADE_UPDATES_UNMATCHED_CF)
        .into_iter()
        .flatten()
    {
        let Ok(event) = decode_trade_update(&record.key, &record.value) else {
            continue; // Counted by the decode-failure issue.
        };
        if !(event.cumulative_filled_quantity > 0.0)
            || event.record_ts_us < window_start.max(covered_from_us)
            || event.record_ts_us > settled_before
        {
            continue;
        }
        if !known.contains(&event.record_key) && !coverage.covers(&event) {
            uncovered.push(event);
        }
    }
    // Unmatched reports can be newer than the corresponding matched fill.
    // Only on a suspected gap, page backwards below the physical key boundary
    // in this same frozen DB view. Never count a boundary record twice.
    if !uncovered.is_empty()
        && covered_from_us != i64::MIN
        && let Some(db) = db
        && let Some(cf) = db.cf_handle("uniform_orders")
    {
        let boundary = format!("{covered_from_us:020}");
        let mut opts = rocksdb::ReadOptions::default();
        opts.fill_cache(false);
        opts.set_iterate_upper_bound(boundary.as_bytes().to_vec());
        let oldest = window_start.saturating_sub(seconds_to_us(monitor.unmatched_fill_window_secs));
        opts.set_iterate_lower_bound(format!("{:020}", oldest.max(0)).into_bytes());
        for item in db
            .iterator_cf_opt(cf, opts, rocksdb::IteratorMode::End)
            .take(20_000)
        {
            let Ok((key, value)) = item else {
                return Some(issue(
                    "orders",
                    "fill-verification",
                    source,
                    "无法读取历史成交，未完成订单核验",
                ));
            };
            let Ok(event) = decode_uniform_order(&key, &value) else {
                continue;
            };
            if event.amount_update <= 0. {
                continue;
            }
            coverage.add(event);
        }
        uncovered.retain(|e| !coverage.covers(e));
    }
    watch.pending = uncovered;
    let uncovered = &watch.pending;
    watch.last = None;
    let latest = uncovered.iter().map(|event| event.record_ts_us).max()?;
    let orders = uncovered
        .iter()
        .map(|event| (event.client_order_id, event.order_id))
        .collect::<BTreeSet<_>>();
    let symbols = uncovered
        .iter()
        .map(|event| event.symbol.as_str())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let latest_text = DateTime::<Utc>::from_timestamp_micros(latest)
        .map(|time| time.format("%Y-%m-%d %H:%M:%S UTC").to_string())
        .unwrap_or_else(|| latest.to_string());
    watch.last = Some(issue(
        "orders",
        "unmatched-fill",
        source,
        format!(
            "最近 {} 秒有 {} 条成交只写入 {TRADE_UPDATES_UNMATCHED_CF}（{} 个订单，{}），在核验范围内未找到足额的 uniform_orders 成交，请核对 Manager 仓位；最新记录 {latest_text}",
            monitor.unmatched_fill_window_secs,
            uncovered.len(),
            orders.len(),
            summarize_symbols(&symbols),
        ),
    ));
    watch.last.clone()
}

fn position_snapshot_fresh(
    snapshot: &ExecStateSnapshot,
    monitor: &MonitorConfig,
    now_us: i64,
) -> bool {
    let age_ms = (now_us / 1_000).saturating_sub(snapshot.snapshot_ts_ms);
    snapshot.snapshot_ts_ms > 0 && age_ms <= monitor.position_stale_secs as i64 * 1_000
}

fn row_matches_paced_plan(
    row: &crate::viz_snapshot::ExecStateRowSnapshot,
    snapshot: &ExecStateSnapshot,
    configured: &ExecTargetSnapshot,
    monitor: &MonitorConfig,
) -> bool {
    row.paced_twap
        && !row.execution_complete
        && row.position_allocated != Some(false)
        && row.estimated_completion_ts_ms > 0
        && row.source_updated_at_ms > 0
        && row.source_updated_at_ms <= snapshot.snapshot_ts_ms
        && configured
            .strategies
            .get(&row.strategy_name)
            .is_some_and(|strategy| {
                strategy.family == "batch_exec"
                    && strategy.updated_at_us / 1000 == row.source_updated_at_ms
                    && strategy.targets.get(&row.symbol).is_some_and(|expected| {
                        row.target_qty.is_some_and(|target| {
                            (target - expected).abs()
                                <= monitor.position_tolerance
                                    * expected.abs().max(target.abs()).max(1.)
                        })
                    })
            })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PacedLimit {
    Working,
    Recheck,
    Stale,
}

// A resting NEW maker can be quiet for the whole Paced window. Never extend
// unverified fills, unknown statuses, old generations or an unconfirmed owner.
fn paced_limit_status(
    order: &UniformOrderEvent,
    filled: f64,
    live: &HashMap<(&str, &str), &crate::viz_snapshot::ExecStateRowSnapshot>,
    monitor: &MonitorConfig,
    now_us: i64,
) -> PacedLimit {
    let valid_progress = match order.status.as_str() {
        "NEW" => filled == 0. && order.amount_update == 0.,
        "PARTIALLY_FILLED" => {
            order.amount_update > 0.
                && filled >= order.amount_update
                && filled < order.amount_initial
        }
        _ => false,
    };
    if !valid_progress
        || order.order_type != "LIMIT"
        || !order.amount_initial.is_finite()
        || order.amount_initial <= 0.
    {
        return PacedLimit::Stale;
    }
    let symbol = crate::exec_routing::target_symbol(&order.symbol, order.venue_code);
    let created = if order.signal_ts_us > 0 {
        order.signal_ts_us
    } else {
        order.create_ts_us
    };
    let mut recheck = false;
    let mut quantity = |key: &str, generation: Option<i64>| -> Option<f64> {
        let name = key.strip_prefix("batch_exec:")?;
        let row = live.get(&(name, symbol.as_str()))?;
        let qty = row.live_order_qty?;
        let end = row.estimated_completion_ts_ms.saturating_mul(1000);
        if !qty.is_finite()
            || !matches!(order.side.as_str(), "BUY" | "SELL")
            || created / 1000 < row.source_updated_at_ms
            || created > end
            || generation.is_some_and(|g| g / 1000 < row.source_updated_at_ms || g > created)
            || now_us > end.saturating_add(seconds_to_us(monitor.execution_grace_secs))
        {
            return None;
        }
        if qty.abs() <= monitor.position_tolerance {
            recheck = true;
        } else if (order.side == "BUY") != qty.is_sign_positive() {
            return None;
        }
        Some(qty.abs())
    };
    let available = if let Some(json) = order.from_key_text.strip_prefix("paced_exec:") {
        // The uniform decoder already validated the frozen owner partition.
        let Ok(legs) = serde_json::from_str::<Vec<(String, i64, i64, i64)>>(json) else {
            return PacedLimit::Stale;
        };
        if legs.is_empty() {
            return PacedLimit::Stale;
        }
        legs.into_iter()
            .try_fold(0., |sum, (owner, generation, _, _)| {
                quantity(&owner, Some(generation)).map(|q| sum + q)
            })
    } else {
        quantity(&order.from_key_text, None)
    };
    match available {
        Some(q) if !recheck && q + monitor.position_tolerance >= order.amount_initial - filled => {
            PacedLimit::Working
        }
        Some(_) if order.status == "NEW" => PacedLimit::Recheck,
        _ => PacedLimit::Stale,
    }
}

fn check_position(
    source: &SourceConfig,
    monitor: &MonitorConfig,
    snapshot: &ExecStateSnapshot,
    configured: Option<&ExecTargetSnapshot>,
    now_us: i64,
) -> Vec<MonitorIssue> {
    let mut issues = Vec::new();
    let now_ms = now_us / 1_000;
    if !position_snapshot_fresh(snapshot, monitor, now_us) {
        issues.push(issue(
            "position",
            "stale",
            source,
            format!(
                "Exec pre-trade 仓位快照已超过 {} 秒没有更新",
                monitor.position_stale_secs
            ),
        ));
        return issues;
    }
    if snapshot.source_id != source.id {
        issues.push(issue(
            "position",
            "source-id",
            source,
            format!("Exec Viz snapshot source_id 不匹配: {}", snapshot.source_id),
        ));
    }
    let grace_ms = seconds_to_us(monitor.execution_grace_secs) / 1000;
    let mut paced_gaps = HashMap::<&str, f64>::new();
    let mut overdue = BTreeMap::<&str, Vec<String>>::new();
    let mut account_qty_by_symbol = HashMap::<&str, f64>::new();
    let mut live_order_abs_by_symbol = HashMap::<&str, f64>::new();
    let mut accepted_residual_by_symbol = HashMap::<&str, f64>::new();
    let mut scheduled_execution_until_by_symbol = HashMap::<&str, i64>::new();
    let mut symbol_last_update = HashMap::<&str, i64>::new();
    let mut usdt_value_by_symbol = HashMap::<&str, f64>::new();
    let mut valued_qty_by_symbol = HashMap::<&str, f64>::new();
    for row in &snapshot.rows {
        if let Some(account_qty) = row.account_position_qty {
            if let Some(previous) = account_qty_by_symbol.get(row.symbol.as_str())
                && (*previous - account_qty).abs() > monitor.position_tolerance
            {
                issues.push(issue(
                    "position",
                    &format!("account-qty:{}", row.symbol),
                    source,
                    format!("{} 的快照行包含不一致的 account_position_qty", row.symbol),
                ));
            } else {
                account_qty_by_symbol.insert(row.symbol.as_str(), account_qty);
            }
        }
        // Paced uses a fixed Exec deadline per active target (including symbol
        // overrides and taker-only closes). The last release may already have
        // consumed its slot even though the parent is still within its window.
        // Never let one parent's deadline or live orders defer another parent.
        let paced = snapshot.position_ready
            && snapshot.source_id == source.id
            && configured.is_some_and(|c| row_matches_paced_plan(row, snapshot, c, monitor));
        if paced && let (Some(target), Some(current)) = (row.target_qty, row.current_qty) {
            let gap = target - current;
            let tolerance = monitor.position_tolerance * target.abs().max(current.abs()).max(1.);
            let deadline = row.estimated_completion_ts_ms;
            let value = row
                .delta_usdt
                .map(f64::abs)
                .filter(|v| *v > 0.)
                .or_else(|| {
                    row.current_usdt
                        .filter(|v| *v != 0. && current != 0.)
                        .map(|v| (gap * v / current).abs())
                });
            let expired = now_ms > deadline.saturating_add(grace_ms);
            let actionable =
                gap.abs() > tolerance && value.is_none_or(|v| v > monitor.position_residual_usdt);
            if expired && actionable {
                overdue.entry(&row.strategy_name).or_default().push(format!(
                    "{} 目标 {target:.8} 当前 {current:.8} 超期 {} 秒，剩余 {} 批",
                    row.symbol,
                    (now_ms - deadline) / 1000,
                    row.remaining_batches
                ));
            }
            // Subtract only this signed gap, whether still scheduled or already
            // reported. Unrelated account discrepancies remain actionable.
            if !expired || actionable {
                *paced_gaps.entry(&row.symbol).or_default() += gap;
            }
        } else {
            *live_order_abs_by_symbol
                .entry(row.symbol.as_str())
                .or_default() += row.live_order_qty.unwrap_or(0.0).abs();
        }
        if row.execution_complete
            && matches!(
                row.completion_reason.as_str(),
                "exchange_minimum" | "target_tolerance"
            )
        {
            // pending_qty is executable work and is zero after completion.
            // Only the factual target/current gap can explain accepted dust.
            if let (Some(target), Some(current)) = (row.target_qty, row.current_qty) {
                *accepted_residual_by_symbol
                    .entry(row.symbol.as_str())
                    .or_insert(0.0) += target - current;
            }
        }
        if !row.paced_twap
            && !row.execution_complete
            && row.remaining_batches > 0
            && row.estimated_completion_ts_ms > 0
        {
            scheduled_execution_until_by_symbol
                .entry(row.symbol.as_str())
                .and_modify(|ts| *ts = (*ts).max(row.estimated_completion_ts_ms))
                .or_insert(row.estimated_completion_ts_ms);
        }
        // Rows with both qty and USDT value price the symbol's position gaps.
        if let (Some(qty), Some(usdt)) = (row.current_qty, row.current_usdt) {
            *usdt_value_by_symbol
                .entry(row.symbol.as_str())
                .or_insert(0.0) += usdt.abs();
            *valued_qty_by_symbol
                .entry(row.symbol.as_str())
                .or_insert(0.0) += qty.abs();
        }
        symbol_last_update
            .entry(row.symbol.as_str())
            .and_modify(|ts| *ts = (*ts).max(row.source_updated_at_ms))
            .or_insert(row.source_updated_at_ms);
    }

    // Configured positions (Redis BatchExec targets) vs the factual account
    // position (Exec Viz): alert only when the gap has no live order quantity
    // working on it and the symbol has been quiet past the execution grace
    // window. None means the Redis read failed and the check is skipped.
    for (strategy, details) in overdue {
        let count = details.len();
        let sample = details.into_iter().take(5).collect::<Vec<_>>().join("；");
        issues.push(issue("position", &format!("paced-overdue:{strategy}"), source,
            format!("Paced TWAP 策略 {strategy} 有 {count} 个币种超过各自截止时间及 {} 秒宽限期，{sample}", monitor.execution_grace_secs))
            .with_initial_delay(PACED_OVERDUE_CONFIRM_SECS));
    }
    if let Some(configured) = configured {
        if snapshot.position_ready {
            issues.extend(check_strategy_config_applied(
                source, monitor, snapshot, configured, now_us,
            ));
        }
        let configured_targets = &configured.aggregate_targets;
        let mut symbols = BTreeSet::new();
        symbols.extend(account_qty_by_symbol.keys().copied());
        symbols.extend(
            configured_targets
                .iter()
                .filter(|(_, qty)| qty.abs() > monitor.position_tolerance)
                .map(|(symbol, _)| symbol.as_str()),
        );
        for symbol in symbols {
            let configured_qty = configured_targets.get(symbol).copied().unwrap_or(0.0);
            let Some(account_qty) = account_qty_by_symbol.get(symbol).copied() else {
                issues.push(
                    issue(
                        "position",
                        &format!("account-missing:{symbol}"),
                        source,
                        format!(
                            "{symbol} Redis 已配置仓位 {configured_qty:.12}，但 Exec Viz 快照暂未提供账户仓位"
                        ),
                    )
                    .with_initial_delay(monitor.execution_grace_secs),
                );
                continue;
            };
            let scale = configured_qty.abs().max(account_qty.abs()).max(1.0);
            let tolerance = monitor.position_tolerance * scale;
            let gap = configured_qty - account_qty;
            if gap.abs() <= tolerance {
                continue;
            }
            let accepted_residual = accepted_residual_by_symbol
                .get(symbol)
                .copied()
                .unwrap_or(0.0);
            let unexplained_gap =
                gap - accepted_residual - paced_gaps.get(symbol).copied().unwrap_or_default();
            if unexplained_gap.abs() <= tolerance {
                continue;
            }
            // Evaluate dust after removing Exec-confirmed completion residuals.
            // Several sub-minimum strategy tails can add to a large account gap
            // while leaving only a small unexplained difference.
            let implied_price = valued_qty_by_symbol
                .get(symbol)
                .filter(|qty| **qty > f64::EPSILON)
                .map(|qty| usdt_value_by_symbol.get(symbol).copied().unwrap_or(0.0) / *qty);
            if implied_price.is_some_and(|price| {
                unexplained_gap.abs() * price <= monitor.position_residual_usdt
            }) {
                continue;
            }
            let live_order_qty = live_order_abs_by_symbol.get(symbol).copied().unwrap_or(0.0);
            if live_order_qty > tolerance {
                continue;
            }
            // BatchExec can have no exchange-live order between short batches.
            // Its explicit completion estimate keeps those normal gaps from being
            // mistaken for a stopped execution, but an overdue schedule still
            // falls through to the stuck-position alert.
            let scheduled_execution = snapshot.position_ready
                && scheduled_execution_until_by_symbol
                    .get(symbol)
                    .is_some_and(|deadline| now_ms <= deadline.saturating_add(grace_ms));
            if scheduled_execution {
                continue;
            }
            let settling = symbol_last_update
                .get(symbol)
                .is_some_and(|ts| *ts > 0 && now_ms.saturating_sub(*ts) <= grace_ms);
            if settling {
                continue;
            }
            issues.push(
                issue(
                    "position",
                    &format!("account:{symbol}"),
                    source,
                    format!(
                        "{symbol} 配置仓位 {configured_qty:.12} 与账户仓位 {account_qty:.12} 不一致且无挂单执行"
                    ),
                )
                .with_initial_delay(monitor.execution_grace_secs),
            );
        }
    }
    issues
}

fn check_strategy_config_applied(
    source: &SourceConfig,
    monitor: &MonitorConfig,
    snapshot: &ExecStateSnapshot,
    configured: &ExecTargetSnapshot,
    now_us: i64,
) -> Vec<MonitorIssue> {
    let rows = snapshot
        .rows
        .iter()
        .map(|row| ((row.strategy_name.as_str(), row.symbol.as_str()), row))
        .collect::<HashMap<_, _>>();
    let grace_us = seconds_to_us(monitor.execution_grace_secs);
    let mut issues = Vec::new();

    for (strategy_name, strategy) in &configured.strategies {
        if now_us.saturating_sub(strategy.updated_at_us) < grace_us {
            continue;
        }
        let expected_updated_at_ms = strategy.updated_at_us / 1_000;
        let mut missing = Vec::new();
        let mut stale = Vec::new();
        let mut mismatched = Vec::new();
        for (symbol, expected_qty) in &strategy.targets {
            let Some(row) = rows.get(&(strategy_name.as_str(), symbol.as_str())) else {
                // Exec omits idle zero-target rows from a ready post-publish snapshot.
                if *expected_qty != 0.0
                    || snapshot.source_id != source.id
                    || snapshot.snapshot_ts_ms < expected_updated_at_ms
                    || !snapshot.position_ready
                {
                    missing.push(symbol.as_str());
                }
                continue;
            };
            if row.source_updated_at_ms < expected_updated_at_ms {
                stale.push(symbol.as_str());
                continue;
            }
            let matches_target = row.target_qty.is_some_and(|actual_qty| {
                let scale = actual_qty.abs().max(expected_qty.abs()).max(1.0);
                (actual_qty - expected_qty).abs() <= monitor.position_tolerance * scale
            });
            if !matches_target {
                mismatched.push(symbol.as_str());
            }
        }
        if missing.is_empty() && stale.is_empty() && mismatched.is_empty() {
            continue;
        }

        let mut details = Vec::new();
        if !missing.is_empty() {
            details.push(format!("缺少行={}", summarize_symbols(&missing)));
        }
        if !stale.is_empty() {
            details.push(format!("版本滞后={}", summarize_symbols(&stale)));
        }
        if !mismatched.is_empty() {
            details.push(format!("目标值不一致={}", summarize_symbols(&mismatched)));
        }
        issues.push(issue(
            "position",
            &format!("config-not-applied:{strategy_name}"),
            source,
            format!(
                "Exec 未确认应用 {} 策略 {} 的最新 Redis 仓位发布（已超过 {} 秒）：{}",
                strategy.family,
                strategy_name,
                monitor.execution_grace_secs,
                details.join("；")
            ),
        ));
    }
    issues
}

fn summarize_symbols(symbols: &[&str]) -> String {
    const DISPLAY_LIMIT: usize = 5;
    let mut summary = symbols
        .iter()
        .take(DISPLAY_LIMIT)
        .copied()
        .collect::<Vec<_>>()
        .join(",");
    if symbols.len() > DISPLAY_LIMIT {
        summary.push_str(&format!(" 等{}个", symbols.len()));
    }
    summary
}

fn is_terminal_order_status(status: &str) -> bool {
    matches!(
        status,
        "FILLED" | "CANCELED" | "EXPIRED" | "EXPIRED_IN_MATCH"
    )
}

fn is_terminal_raw_status_code(status: i16) -> bool {
    matches!(status, 2..=5)
}

fn normalize_symbol(raw: &str) -> String {
    let symbol: String = raw
        .chars()
        .filter(|ch| *ch != '-' && *ch != '_')
        .flat_map(char::to_uppercase)
        .collect();
    if symbol.ends_with("USDPERP") {
        symbol[..symbol.len() - "PERP".len()].to_string()
    } else {
        symbol
    }
}

fn sanitize_thread_name(value: &str) -> String {
    value
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '_' })
        .collect()
}

fn seconds_to_us(seconds: u64) -> i64 {
    seconds.saturating_mul(1_000_000).min(i64::MAX as u64) as i64
}

fn unix_time_us() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_micros().min(i64::MAX as u128) as i64)
        .unwrap_or_default()
}

#[derive(Debug, Clone)]
struct PendingNotice {
    key: String,
    message: String,
    recovery: bool,
    informational: bool,
    notification_value: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NoticeChannel {
    Market,
    Order,
}

impl NoticeChannel {
    fn as_str(self) -> &'static str {
        match self {
            Self::Market => "market",
            Self::Order => "order",
        }
    }
}

fn channel_for_key(key: &str) -> NoticeChannel {
    if key.starts_with("market:") {
        NoticeChannel::Market
    } else {
        NoticeChannel::Order
    }
}

impl PendingNotice {
    fn channel(&self) -> NoticeChannel {
        channel_for_key(&self.key)
    }
}

/// Minimum gap between repeated alerts for the same unresolved issue.
const MIN_REPEAT_ALERT_SECS: u64 = 30;

#[derive(Debug, Default)]
struct AlertState {
    active: bool,
    informational: bool,
    notification_value: Option<String>,
    visible: bool,
    first_seen: Option<Instant>,
    last_sent: Option<Instant>,
    recovery_pending: bool,
    /// Message of the last alert sent, reused for the recovery notice.
    message: String,
}

#[derive(Debug, Default)]
struct AlertTracker {
    states: HashMap<String, AlertState>,
}

impl AlertTracker {
    fn pending(
        &mut self,
        issues: &[MonitorIssue],
        now: Instant,
        repeat_alert_secs: u64,
    ) -> Vec<PendingNotice> {
        let current_keys = issues
            .iter()
            .map(|issue| issue.key.as_str())
            .collect::<HashSet<_>>();
        let repeat = Duration::from_secs(repeat_alert_secs.max(MIN_REPEAT_ALERT_SECS));
        let mut pending = Vec::new();
        for issue in issues {
            let state = self.states.entry(issue.key.clone()).or_default();
            if !state.active {
                state.first_seen = Some(now);
            }
            state.active = true;
            state.informational = issue.informational;
            state.recovery_pending = false;
            state.visible = state.first_seen.is_none_or(|first_seen| {
                now.duration_since(first_seen) >= Duration::from_secs(issue.initial_delay_secs)
            });
            if !state.visible {
                continue;
            }
            let due = if issue.informational {
                state.last_sent.is_none() || state.notification_value != issue.notification_value
            } else if issue.category == "ledger" && issue.notification_value.is_some() {
                state.last_sent.is_none_or(|last_sent| {
                    !issue.awaiting_recheck
                        && state.notification_value != issue.notification_value
                        && now.duration_since(last_sent) >= repeat
                })
            } else {
                state.notification_value != issue.notification_value
                    || state
                        .last_sent
                        .is_none_or(|last_sent| now.duration_since(last_sent) >= repeat)
            };
            if due {
                pending.push(PendingNotice {
                    key: issue.key.clone(),
                    message: issue.message.clone(),
                    recovery: false,
                    informational: issue.informational,
                    notification_value: issue.notification_value.clone(),
                });
            }
        }
        for (key, state) in &mut self.states {
            if !state.active || current_keys.contains(key.as_str()) {
                continue;
            }
            if state.informational {
                // Missing/unreadable/stale evidence is not a confirmed change
                // of leverage. Preserve the last acknowledged state across it.
                state.active = false;
                state.visible = false;
                state.first_seen = None;
                state.recovery_pending = false;
                continue;
            }
            if state.last_sent.is_none() {
                *state = AlertState::default();
                continue;
            }
            if !state.recovery_pending {
                let detail = if state.message.is_empty() {
                    key.clone()
                } else {
                    state.message.clone()
                };
                pending.push(PendingNotice {
                    key: key.clone(),
                    message: format!("问题已恢复: {detail}"),
                    recovery: true,
                    informational: false,
                    notification_value: None,
                });
            }
        }
        pending
    }

    fn mark_sent(&mut self, notices: &[PendingNotice], now: Instant) {
        for notice in notices {
            let state = self.states.entry(notice.key.clone()).or_default();
            if notice.recovery {
                state.active = false;
                state.visible = false;
                state.first_seen = None;
                state.last_sent = None;
                state.recovery_pending = false;
                state.message.clear();
            } else {
                state.active = true;
                state.informational = notice.informational;
                state.notification_value = notice.notification_value.clone();
                state.last_sent = Some(now);
                state.recovery_pending = false;
                state.message = notice.message.clone();
            }
        }
    }

    /// Issues currently unresolved on one DingTalk channel.
    fn active_count(&self, channel: NoticeChannel) -> usize {
        self.states
            .iter()
            .filter(|(key, state)| {
                state.active
                    && state.visible
                    && !state.informational
                    && channel_for_key(key) == channel
            })
            .count()
    }
}

/// Fixed UTC+8 offset for Shanghai wall-clock time; China has no DST.
const SHANGHAI_OFFSET_SECS: i64 = 8 * 3_600;

/// Current Unix time shifted into the Shanghai zone.
fn shanghai_now_secs() -> i64 {
    shanghai_secs(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs().min(i64::MAX as u64) as i64)
            .unwrap_or_default(),
    )
}

fn shanghai_secs(unix_secs: i64) -> i64 {
    unix_secs + SHANGHAI_OFFSET_SECS
}

fn shanghai_hour_of_day(shanghai_secs: i64) -> u32 {
    (shanghai_secs.rem_euclid(86_400) / 3_600) as u32
}

/// Shanghai-hour quiet window [start, end); a wrapped range covers an
/// overnight window and equal bounds disable it.
fn in_quiet_window(hour: u32, start: u32, end: u32) -> bool {
    if start == end {
        return false;
    }
    if start < end {
        hour >= start && hour < end
    } else {
        hour >= start || hour < end
    }
}

fn heartbeat_slot(shanghai_secs: i64, interval_hours: u64) -> u64 {
    if interval_hours == 0 {
        return 0;
    }
    (shanghai_secs.div_euclid(3_600).max(0) as u64) / interval_hours
}

/// One channel's heartbeat cadence aligned to Shanghai wall-clock slots.
struct HeartbeatSchedule {
    interval_hours: u64,
    /// Slot index already handled. Initialized to the current slot so a
    /// (re)start never back-fills a beat mid-slot.
    last_slot: u64,
}

impl HeartbeatSchedule {
    fn new(interval_hours: u64, shanghai_secs: i64) -> Self {
        Self {
            interval_hours,
            last_slot: heartbeat_slot(shanghai_secs, interval_hours),
        }
    }

    /// True once when a new heartbeat slot opens. The slot is consumed even in
    /// the quiet window or after a failed send so heartbeats stay aligned and
    /// never retry-storm; the next beat lands on the next boundary.
    fn due(&mut self, shanghai_secs: i64, quiet: bool) -> bool {
        if self.interval_hours == 0 {
            return false;
        }
        let slot = heartbeat_slot(shanghai_secs, self.interval_hours);
        if slot == self.last_slot {
            return false;
        }
        self.last_slot = slot;
        !quiet
    }
}

fn heartbeat_message(channel: NoticeChannel, active_issues: usize) -> String {
    let label = match channel {
        NoticeChannel::Market => "行情监控",
        NoticeChannel::Order => "交易监控",
    };
    if active_issues == 0 {
        format!("{label}运行正常，无未恢复告警")
    } else {
        format!("{label}运行中，{active_issues} 条告警未恢复")
    }
}

struct DingTalkSenders {
    market: DingTalkSender,
    order: DingTalkSender,
}

impl DingTalkSenders {
    fn from_config(config: &DingTalkConfig, host_tag: &str) -> Result<Self> {
        Ok(Self {
            market: DingTalkSender::from_env(
                &config.market_webhook_url_env,
                config.market_secret_env.as_deref(),
                config.request_timeout_secs,
                config.at_mobiles.clone(),
                config.is_at_all,
                host_tag,
            )?,
            order: DingTalkSender::from_env(
                &config.order_webhook_url_env,
                config.order_secret_env.as_deref(),
                config.request_timeout_secs,
                config.at_mobiles.clone(),
                config.is_at_all,
                host_tag,
            )?,
        })
    }
}

struct DingTalkSender {
    client: Client,
    webhook_url: Url,
    secret: Option<String>,
    at_mobiles: Vec<String>,
    is_at_all: bool,
    host_tag: String,
}

impl DingTalkSender {
    fn from_env(
        webhook_env: &str,
        secret_env: Option<&str>,
        request_timeout_secs: u64,
        at_mobiles: Vec<String>,
        is_at_all: bool,
        host_tag: &str,
    ) -> Result<Self> {
        let webhook_env = webhook_env.trim();
        let webhook = env::var(webhook_env).with_context(|| {
            format!("DingTalk webhook environment variable {webhook_env} is not set")
        })?;
        let mut webhook_url = Url::parse(&webhook).context("DingTalk webhook URL is invalid")?;
        if webhook_url.scheme() != "https" {
            bail!("DingTalk webhook URL must use https");
        }
        let secret = secret_env
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(env::var)
            .transpose()
            .context("failed to read DingTalk signing secret")?;
        let client = Client::builder()
            .timeout(Duration::from_secs(request_timeout_secs.max(1)))
            .build()
            .context("failed to build DingTalk HTTP client")?;
        // Validate before the first send while retaining the original URL only in memory.
        webhook_url.set_fragment(None);
        Ok(Self {
            client,
            webhook_url,
            secret,
            at_mobiles,
            is_at_all,
            host_tag: host_tag.trim().to_string(),
        })
    }

    async fn send_with_retry(
        &self,
        notices: &[PendingNotice],
        retry_attempts: u32,
        retry_backoff_ms: u64,
    ) -> Result<()> {
        self.post_with_retry(
            self.notice_content(notices),
            retry_attempts,
            retry_backoff_ms,
        )
        .await
    }

    async fn send_heartbeat(
        &self,
        message: &str,
        retry_attempts: u32,
        retry_backoff_ms: u64,
    ) -> Result<()> {
        self.post_with_retry(
            self.heartbeat_content(message),
            retry_attempts,
            retry_backoff_ms,
        )
        .await
    }

    fn heartbeat_content(&self, message: &str) -> String {
        let mut content = self.header();
        content.push_str("[心跳] ");
        content.push_str(message);
        content.push('\n');
        content
    }

    fn header(&self) -> String {
        if self.host_tag.is_empty() {
            String::from("[crypto_cta_manager] CTA 运行监控\n")
        } else {
            format!("[{}][crypto_cta_manager] CTA 运行监控\n", self.host_tag)
        }
    }

    fn notice_content(&self, notices: &[PendingNotice]) -> String {
        let mut content = self.header();
        for notice in notices.iter().take(30) {
            let prefix = if notice.recovery {
                "[恢复]"
            } else if notice.informational {
                "[通知]"
            } else {
                "[告警]"
            };
            content.push_str(prefix);
            content.push(' ');
            content.push_str(&notice.message);
            content.push('\n');
        }
        if notices.len() > 30 {
            content.push_str(&format!("另有 {} 条消息未展开\n", notices.len() - 30));
        }
        if content.len() > 4_000 {
            let mut end = 3_980;
            while !content.is_char_boundary(end) {
                end -= 1;
            }
            content.truncate(end);
            content.push_str("...\n");
        }
        content
    }

    async fn post_with_retry(
        &self,
        content: String,
        retry_attempts: u32,
        retry_backoff_ms: u64,
    ) -> Result<()> {
        let attempts = retry_attempts.max(1);
        let mut last_error = None;
        for attempt in 0..attempts {
            match self.post(&content).await {
                Ok(()) => return Ok(()),
                Err(error) => {
                    last_error = Some(format!("{error:#}"));
                    if attempt + 1 < attempts {
                        let shift = attempt.min(5);
                        let backoff = retry_backoff_ms.saturating_mul(1_u64 << shift).min(30_000);
                        tokio::time::sleep(Duration::from_millis(backoff)).await;
                    }
                }
            }
        }
        bail!(
            "DingTalk webhook failed after {attempts} attempts: {}",
            last_error.unwrap_or_else(|| "unknown error".to_string())
        )
    }

    async fn post(&self, content: &str) -> Result<()> {
        let payload = DingTalkPayload {
            msg_type: "text",
            text: DingTalkText {
                content: content.to_string(),
            },
            at: DingTalkAt {
                at_mobiles: &self.at_mobiles,
                is_at_all: self.is_at_all,
            },
        };
        let url = signed_url(&self.webhook_url, self.secret.as_deref())?;
        let response = self
            .client
            .post(url)
            .json(&payload)
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("DingTalk webhook request failed")?;
        let status = response.status();
        let body = response
            .text()
            .await
            .context("failed to read DingTalk webhook response")?;
        if status != StatusCode::OK {
            bail!("DingTalk webhook returned {status}: {body}");
        }
        let result = serde_json::from_str::<DingTalkResponse>(&body)
            .context("DingTalk webhook returned invalid JSON")?;
        if result.errcode != 0 {
            bail!("DingTalk webhook rejected message: {}", result.errmsg);
        }
        Ok(())
    }
}

#[derive(Debug, Serialize)]
struct DingTalkPayload<'a> {
    #[serde(rename = "msgtype")]
    msg_type: &'static str,
    text: DingTalkText,
    at: DingTalkAt<'a>,
}

#[derive(Debug, Serialize)]
struct DingTalkText {
    content: String,
}

#[derive(Debug, Serialize)]
struct DingTalkAt<'a> {
    #[serde(rename = "atMobiles")]
    at_mobiles: &'a [String],
    #[serde(rename = "isAtAll")]
    is_at_all: bool,
}

#[derive(Debug, serde::Deserialize)]
struct DingTalkResponse {
    errcode: i64,
    #[serde(default)]
    errmsg: String,
}

fn signed_url(base: &Url, secret: Option<&str>) -> Result<Url> {
    let Some(secret) = secret else {
        return Ok(base.clone());
    };
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock is before Unix epoch")?
        .as_millis();
    let timestamp_text = timestamp.to_string();
    let string_to_sign = format!("{timestamp}\n{secret}");
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes())
        .context("failed to initialize DingTalk HMAC")?;
    mac.update(string_to_sign.as_bytes());
    let sign = base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes());
    let mut url = base.clone();
    url.query_pairs_mut()
        .append_pair("timestamp", &timestamp_text)
        .append_pair("sign", &sign);
    Ok(url)
}

fn print_dry_run(issues: &[MonitorIssue]) {
    if issues.is_empty() {
        println!("CTA monitor: OK");
        return;
    }
    let notifications = issues.iter().filter(|issue| issue.informational).count();
    println!(
        "CTA monitor: {} issue(s), {notifications} notification(s)",
        issues.len() - notifications
    );
    for issue in issues {
        let kind = if issue.informational {
            "通知"
        } else {
            "告警"
        };
        println!(
            "{} [{kind}] [{}] {}",
            issue.key, issue.category, issue.message
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::viz_snapshot::ExecStateRowSnapshot;

    #[test]
    fn signed_url_preserves_webhook_and_adds_signature_parameters() {
        let url = Url::parse("https://oapi.dingtalk.com/robot/send?access_token=redacted").unwrap();
        let signed = signed_url(&url, Some("secret")).unwrap();
        assert_eq!(signed.host_str(), Some("oapi.dingtalk.com"));
        assert!(signed.query().unwrap().contains("access_token=redacted"));
        assert!(signed.query().unwrap().contains("timestamp="));
        assert!(signed.query().unwrap().contains("sign="));
    }

    #[test]
    fn tracker_notifies_on_transition_repeats_and_recovery() {
        let issue = MonitorIssue::new("position", "stale", "trade01", "stale");
        let mut tracker = AlertTracker::default();
        let first = Instant::now();
        let notices = tracker.pending(std::slice::from_ref(&issue), first, 60);
        assert_eq!(notices.len(), 1);
        tracker.mark_sent(&notices, first);
        assert!(
            tracker
                .pending(std::slice::from_ref(&issue), first, 60)
                .is_empty()
        );
        let later = first + Duration::from_secs(61);
        assert_eq!(
            tracker
                .pending(std::slice::from_ref(&issue), later, 60)
                .len(),
            1
        );
        let recovery = tracker.pending(&[], later, 60);
        assert_eq!(recovery.len(), 1);
        assert!(recovery[0].recovery);
        tracker.mark_sent(&recovery, later);
        assert!(tracker.pending(&[], later, 60).is_empty());
    }

    #[test]
    fn market_symbols_are_normalized() {
        assert_eq!(normalize_symbol("btc-usdt"), "BTCUSDT");
        assert_eq!(normalize_symbol("eth_usdt"), "ETHUSDT");
        assert_eq!(normalize_symbol("BTCUSD_PERP"), "BTCUSD");
        assert_eq!(normalize_symbol("BTCUSDC"), "BTCUSDC");
    }

    #[test]
    fn signed_url_without_secret_is_unchanged() {
        let url = Url::parse("https://example.test/hook?access_token=x").unwrap();
        assert_eq!(signed_url(&url, None).unwrap(), url);
    }

    fn market_test_config(symbols: &[&str]) -> AppConfig {
        AppConfig {
            mode: Default::default(),
            accounts: Default::default(),
            database: crate::config::DatabaseConfig {
                url_env: "TEST_DATABASE_URL".to_string(),
                max_connections: 1,
            },
            dashboard: Default::default(),
            order_config: Default::default(),
            redis: Default::default(),
            kline: Default::default(),
            monitor: MonitorConfig {
                market_stale_secs: 5,
                market_symbols: symbols.iter().map(|s| s.to_string()).collect(),
                ..MonitorConfig::default()
            },
            treasury: Default::default(),
            funding: Default::default(),
            funding_rates: Default::default(),
            archive: Default::default(),
            sources: vec![test_source("binance-futures")],
        }
    }

    #[test]
    fn leverage_guard_reports_fallback_blocked_stale_and_isolated_accounts() {
        let source = test_source("binance-futures");
        let now = 1_794_715_950_000_000_i64;
        let mut raw = serde_json::json!({"updated_at_us": now, "error":null, "symbols": {
            "ONEUSDT":{"leverage":4,"max_notional":200000.,"required_notional":55200.,"error":null},
            "BTCUSDT":{"leverage":5,"max_notional":10000000.,"required_notional":85000.,"error":null}
        }});
        let issues = check_leverage_guard(&source, &raw, now);
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].source_id, source.id);
        assert!(issues[0].message.contains("4 倍"));
        assert!(issues[0].message.contains("ONEUSDT"));
        let mut tracker = AlertTracker::default();
        let start = Instant::now();
        let pending = tracker.pending(&issues, start, 60);
        assert_eq!(pending.len(), 1);
        // A failed send is not acknowledged, so it remains pending next poll.
        assert_eq!(
            tracker
                .pending(&issues, start + Duration::from_secs(1), 60)
                .len(),
            1
        );
        tracker.mark_sent(&pending, start);
        assert!(
            tracker
                .pending(&issues, start + Duration::from_secs(2), 60)
                .is_empty()
        );
        raw["symbols"]["ONEUSDT"]["leverage"] = serde_json::json!(3);
        raw["symbols"]["ONEUSDT"]["error"] = serde_json::json!("insufficient margin");
        assert!(
            check_leverage_guard(&source, &raw, now)[0]
                .message
                .contains("受阻")
        );
        assert!(
            check_leverage_guard(&source, &raw, now + 181_000_000)[0]
                .key
                .contains("stale")
        );
        raw["updated_at_us"] = serde_json::json!(now + 10_000_000);
        assert!(
            check_leverage_guard(&source, &raw, now)[0]
                .key
                .contains("clock")
        );
        assert!(
            check_leverage_guard(&source, &serde_json::json!({}), now)[0]
                .key
                .contains("invalid")
        );
    }

    #[test]
    fn leverage_fallback_notifies_once_without_fault_counts_or_recovery() {
        let source = test_source("binance-futures");
        let now_us = 1_794_715_950_000_000_i64;
        let mut raw = serde_json::json!({"updated_at_us":now_us,"error":null,"symbols":{
            "ONEUSDT":{"leverage":4,"max_notional":200000.,"required_notional":55200.,"error":null}
        }});
        let mut tracker = AlertTracker::default();
        let start = Instant::now();
        let issues = check_leverage_guard(&source, &raw, now_us);
        let notices = tracker.pending(&issues, start, 60);
        assert_eq!(notices.len(), 1);
        assert!(notices[0].informational);
        assert_eq!(notices[0].channel(), NoticeChannel::Order);
        assert_eq!(tracker.active_count(NoticeChannel::Order), 0);
        // Failed delivery is retried even far beyond the normal repeat interval.
        assert_eq!(
            tracker
                .pending(&issues, start + Duration::from_secs(120), 60)
                .len(),
            1
        );
        tracker.mark_sent(&notices, start);
        raw["symbols"]["ONEUSDT"]["required_notional"] = serde_json::json!(60000.);
        let issues = check_leverage_guard(&source, &raw, now_us);
        assert!(
            tracker
                .pending(&issues, start + Duration::from_secs(86400), 60)
                .is_empty()
        );
        assert_eq!(tracker.active_count(NoticeChannel::Order), 0);

        // A new successful level is a new notification, without a fake recovery for 4x.
        raw["symbols"]["ONEUSDT"]["leverage"] = serde_json::json!(3);
        let issues = check_leverage_guard(&source, &raw, now_us);
        let notices = tracker.pending(&issues, start + Duration::from_secs(86401), 60);
        assert_eq!(notices.len(), 1);
        assert!(notices[0].informational && !notices[0].recovery);
        assert!(notices[0].message.contains("3 倍"));
        tracker.mark_sent(&notices, start + Duration::from_secs(86401));
        assert!(
            tracker
                .pending(&[], start + Duration::from_secs(86402), 60)
                .is_empty()
        );
    }

    #[test]
    fn leverage_margin_failures_still_repeat_and_recover_after_notification() {
        let source = test_source("binance-futures");
        let now_us = 1_794_715_950_000_000_i64;
        let mut raw = serde_json::json!({"updated_at_us":now_us,"error":null,"symbols":{
            "ONEUSDT":{"leverage":3,"max_notional":500000.,"required_notional":600000.,"error":"insufficient available margin"}
        }});
        let start = Instant::now();
        let mut tracker = AlertTracker::default();
        let issues = check_leverage_guard(&source, &raw, now_us);
        let notices = tracker.pending(&issues, start, 60);
        assert_eq!(notices.len(), 1);
        assert!(!notices[0].informational);
        assert_eq!(tracker.active_count(NoticeChannel::Order), 1);
        tracker.mark_sent(&notices, start);
        assert_eq!(
            tracker
                .pending(&issues, start + Duration::from_secs(61), 60)
                .len(),
            1
        );
        raw["symbols"]["ONEUSDT"]["error"] = serde_json::Value::Null;
        let recovered = check_leverage_guard(&source, &raw, now_us);
        let notices = tracker.pending(&recovered, start + Duration::from_secs(62), 60);
        assert_eq!(notices.iter().filter(|n| n.recovery).count(), 1);
        assert_eq!(notices.iter().filter(|n| n.informational).count(), 1);
        tracker.mark_sent(&notices, start + Duration::from_secs(62));
        assert_eq!(tracker.active_count(NoticeChannel::Order), 0);
        assert!(
            tracker
                .pending(&recovered, start + Duration::from_secs(86400), 60)
                .is_empty()
        );
    }

    #[test]
    fn leverage_guard_default_five_is_quiet_and_worker_errors_are_visible() {
        let source = test_source("binance-futures");
        let raw = serde_json::json!({"updated_at_us":1000000,"error":null,"symbols":{
            "BTCUSDT":{"leverage":5,"max_notional":100000.,"required_notional":100.,"error":null}
        }});
        assert!(check_leverage_guard(&source, &raw, 1000000).is_empty());
        let mut failed = raw;
        failed["error"] = serde_json::json!("signature rejected");
        assert!(
            check_leverage_guard(&source, &failed, 1000000)[0]
                .message
                .contains("signature rejected")
        );
    }

    #[test]
    fn leverage_freshness_uses_received_observation_not_slow_poll_start() {
        let source = test_source("binance-futures");
        let observed = unix_time_us();
        let poll_started = observed - 10_000_000;
        let raw = serde_json::json!({"updated_at_us":observed-100_000,"error":null,"symbols":{
            "ONEUSDT":{"leverage":4,"max_notional":200000.,"required_notional":19593.51,"error":null}
        }});
        // The old caller supplied poll_started even after awaited disk/Redis I/O.
        let wrong = check_leverage_guard(&source, &raw, poll_started);
        assert!(wrong[0].key.contains("clock"));
        // A microsecond timestamp in the clock diagnostic may contain "180".
        assert!(wrong[0].message.contains("时间戳异常"));
        assert!(!wrong[0].message.contains("超过 180 秒"));
        let actual = check_observed_leverage_guard(&source, &raw);
        assert_eq!(actual.len(), 1);
        assert!(actual[0].informational);
        let mut stale = raw.clone();
        stale["updated_at_us"] = serde_json::json!(observed - 181_000_000);
        let actual = check_observed_leverage_guard(&source, &stale);
        assert!(actual[0].key.contains("stale"));
        assert!(actual[0].message.contains("181."));
    }

    #[test]
    fn leverage_stale_or_unreadable_recovery_does_not_repeat_confirmed_fallback() {
        let source = test_source("binance-futures");
        let now_us = 1_794_715_950_000_000_i64;
        let mut raw = serde_json::json!({"updated_at_us":now_us,"error":null,"symbols":{
            "ONEUSDT":{"leverage":4,"max_notional":200000.,"required_notional":19593.51,"error":null}
        }});
        let healthy = check_leverage_guard(&source, &raw, now_us);
        let mut tracker = AlertTracker::default();
        let start = Instant::now();
        let first = tracker.pending(&healthy, start, 60);
        assert_eq!(first.len(), 1);
        tracker.mark_sent(&first, start);
        let mut stale = raw.clone();
        stale["updated_at_us"] = serde_json::json!(now_us - 181_000_000);
        let faults = [
            check_leverage_guard(&source, &stale, now_us),
            check_leverage_guard(&source, &serde_json::json!({}), now_us),
            vec![issue(
                "leverage",
                "diagnostics",
                &source,
                "Redis read failed",
            )],
        ];
        for (i, fault) in faults.iter().cycle().take(12).enumerate() {
            let at = start + Duration::from_secs((i as u64 + 1) * 120);
            let sent = tracker.pending(fault, at, 60);
            assert_eq!(sent.len(), 1);
            assert!(!sent[0].informational);
            tracker.mark_sent(&sent, at);
            let repeat = tracker.pending(fault, at + Duration::from_secs(61), 60);
            assert_eq!(repeat.len(), 1);
            assert!(!repeat[0].informational);
            tracker.mark_sent(&repeat, at + Duration::from_secs(61));
            let recovered = tracker.pending(&healthy, at + Duration::from_secs(62), 60);
            assert_eq!(recovered.len(), 1);
            assert!(recovered[0].recovery && !recovered[0].informational);
            tracker.mark_sent(&recovered, at + Duration::from_secs(62));
            assert_eq!(tracker.active_count(NoticeChannel::Order), 0);
        }
        raw["symbols"]["ONEUSDT"]["required_notional"] = serde_json::json!(12345.67);
        assert!(
            tracker
                .pending(
                    &check_leverage_guard(&source, &raw, now_us),
                    start + Duration::from_secs(86400),
                    60
                )
                .is_empty()
        );
    }

    #[test]
    fn leverage_changed_levels_notify_again_and_failed_deliveries_survive_evidence_gaps() {
        let source = test_source("binance-futures");
        let now_us = 1_794_715_950_000_000_i64;
        let mut raw = serde_json::json!({"updated_at_us":now_us,"error":null,"symbols":{
            "ONEUSDT":{"leverage":4,"max_notional":200000.,"required_notional":19593.51,"error":null}
        }});
        let mut tracker = AlertTracker::default();
        let start = Instant::now();
        let healthy = check_leverage_guard(&source, &raw, now_us);
        let failed = tracker.pending(&healthy, start, 60);
        assert_eq!(failed.len(), 1);
        assert!(
            tracker
                .pending(&[], start + Duration::from_secs(1), 60)
                .is_empty()
        );
        let retry = tracker.pending(&healthy, start + Duration::from_secs(2), 60);
        assert_eq!(retry.len(), 1);
        tracker.mark_sent(&retry, start + Duration::from_secs(2));
        for (index, level) in [3, 4, 3].into_iter().enumerate() {
            raw["symbols"]["ONEUSDT"]["leverage"] = serde_json::json!(level);
            let current = check_leverage_guard(&source, &raw, now_us);
            let at = start + Duration::from_secs(3 + index as u64);
            let notices = tracker.pending(&current, at, 60);
            assert_eq!(notices.len(), 1);
            assert!(notices[0].informational && !notices[0].recovery);
            assert!(notices[0].message.contains(&format!("{level} 倍")));
            tracker.mark_sent(&notices, at);
            assert!(tracker.pending(&current, at, 60).is_empty());
        }
        let mut other = source.clone();
        other.id = "another-account".into();
        let independent = tracker.pending(
            &check_leverage_guard(&other, &raw, now_us),
            start + Duration::from_secs(10),
            60,
        );
        assert_eq!(independent.len(), 1);
        assert!(independent[0].key.contains("another-account"));
    }

    pub(super) fn test_source(venue: &str) -> SourceConfig {
        SourceConfig {
            id: "src".to_string(),
            account: "src".to_string(),
            alias: None,
            venue: venue.to_string(),
            kind: Default::default(),
            rocksdb_path: std::path::PathBuf::from("/tmp/nonexistent"),
            enabled: true,
            monitor_enabled: true,
            estimated_fee_rate: None,
            maker_fee_rate: None,
            taker_fee_rate: None,
            quote_fee_rates: Default::default(),
            gateway_prefix: None,
            exec_config_url: None,
            exec_viz_url: None,
            ipc_namespace: None,
            account_ipc_service: None,
            legacy_share_unit_usdt: None,
            env_path: None,
            target_proxy: None,
        }
    }

    fn order_record(now_us: i64, order_id: i64) -> RawRocksRecord {
        uniform_record(now_us - 300_000_000, order_id, 0.0, 1)
    }

    fn uniform_record(
        event_ts_us: i64,
        order_id: i64,
        amount_update: f64,
        status: u8,
    ) -> RawRocksRecord {
        let mut value = Vec::new();
        value.extend_from_slice(&event_ts_us.to_le_bytes());
        value.extend_from_slice(&7_u16.to_le_bytes());
        value.extend_from_slice(b"BTCUSDT");
        for field in [event_ts_us; 6].into_iter().chain([order_id]) {
            value.extend_from_slice(&field.to_le_bytes());
        }
        value.extend_from_slice(&[1, 1, 1]);
        for field in [100.0_f64, 0.0, 1.0, amount_update] {
            value.extend_from_slice(&field.to_le_bytes());
        }
        value.push(status); // 1 NEW, 2 PARTIALLY_FILLED
        value.extend_from_slice(&0_u32.to_le_bytes());
        RawRocksRecord {
            key: format!("{event_ts_us:020}").into_bytes(),
            value,
        }
    }

    fn order_update_record(now_us: i64, order_id: i64, status: u8) -> RawRocksRecord {
        let event_ts_us = now_us - 299_000_000;
        let mut value = Vec::new();
        value.extend_from_slice(&event_ts_us.to_le_bytes());
        value.extend_from_slice(&event_ts_us.to_le_bytes());
        value.extend_from_slice(&7_u32.to_le_bytes());
        value.extend_from_slice(b"BTCUSDT");
        value.extend_from_slice(&order_id.to_le_bytes());
        value.extend_from_slice(&order_id.to_le_bytes());
        value.extend_from_slice(&[0, 1, 1, 1]);
        for field in [100.0_f64, 1.0, 1.0] {
            value.extend_from_slice(&field.to_le_bytes());
        }
        value.push(status);
        let raw_status: &[u8] = if status == 2 { b"FILLED" } else { b"NEW" };
        value.extend_from_slice(&(raw_status.len() as u32).to_le_bytes());
        value.extend_from_slice(raw_status);
        value.push(0);
        value.extend_from_slice(&0_u32.to_le_bytes());
        value.push(1);
        RawRocksRecord {
            key: format!("{event_ts_us:020}").into_bytes(),
            value,
        }
    }

    #[test]
    fn terminal_order_update_clears_stale_uniform_new_order() {
        let now_us = 1_000_000_000;
        let order_id = 4771277421074710618;
        let source = test_source("binance-futures");
        let monitor = MonitorConfig::default();
        let mut records = BTreeMap::from([(
            "uniform_orders".to_string(),
            vec![order_record(now_us, order_id)],
        )]);
        assert!(
            check_orders(&source, &monitor, &records, now_us, None)
                .iter()
                .any(|issue| issue.key.contains("stale:"))
        );

        records.insert(
            ORDER_UPDATES_CF.to_string(),
            vec![order_update_record(now_us, order_id, 2)],
        );
        assert!(check_orders(&source, &monitor, &records, now_us, None).is_empty());
    }

    #[test]
    fn audited_terminal_repair_clears_only_the_matching_partial_fill() -> Result<()> {
        let now_us = 1_000_000_000_i64;
        let order_id = 4771277421074710618;
        let source = test_source("binance-futures");
        let monitor = MonitorConfig::default();
        let mut record = order_record(now_us, order_id);
        let order_fields = 8 + 2 + "BTCUSDT".len();
        let local_ts = order_fields + 4 * 8;
        record.value[local_ts..local_ts + 8].fill(0);
        let filled_qty = order_fields + 7 * 8 + 3 + 3 * 8;
        record.value[filled_qty..filled_qty + 8].copy_from_slice(&0.5_f64.to_le_bytes());
        record.value[filled_qty + 8] = 2; // PARTIALLY_FILLED
        let key = String::from_utf8(record.key.clone())?;
        let hash = hex::encode(Sha256::digest(&record.value));
        let records = BTreeMap::from([("uniform_orders".into(), vec![record])]);
        let temp = tempfile::tempdir()?;
        let mut options = rocksdb::Options::default();
        options.create_if_missing(true);
        options.create_missing_column_families(true);
        let db = rocksdb::DB::open_cf(&options, temp.path(), [NATIVE_FILL_REPAIRS_CF])?;
        let cf = db.cf_handle(NATIVE_FILL_REPAIRS_CF).unwrap();
        let audit_key = br#"fill:["src","BTCUSDT",1,"123","456"]"#;
        let mut audit = serde_json::json!({
            "facts": {"exchange_order": {
                "symbol": "BTCUSDT", "clientOrderId": order_id.to_string(),
                "status": "CANCELED", "updateTime": (now_us - 299_000_000) / 1_000,
            }},
            "rows": [{"cf": "uniform_orders", "key": key, "value_sha256": hash}],
        });
        db.put_cf(cf, audit_key, serde_json::to_vec(&audit)?)?;
        assert!(check_orders(&source, &monitor, &records, now_us, Some(&db)).is_empty());

        let mut other_source = source.clone();
        other_source.id = "other".into();
        assert_eq!(
            check_orders(&other_source, &monitor, &records, now_us, Some(&db)).len(),
            1
        );
        audit["facts"]["exchange_order"]["status"] = serde_json::json!("PARTIALLY_FILLED");
        db.put_cf(cf, audit_key, serde_json::to_vec(&audit)?)?;
        assert_eq!(
            check_orders(&source, &monitor, &records, now_us, Some(&db)).len(),
            1
        );
        audit["facts"]["exchange_order"]["status"] = serde_json::json!("CANCELED");
        audit["rows"][0]["value_sha256"] = serde_json::json!("different");
        db.put_cf(cf, audit_key, serde_json::to_vec(&audit)?)?;
        assert_eq!(
            check_orders(&source, &monitor, &records, now_us, Some(&db)).len(),
            1
        );
        Ok(())
    }

    fn unmatched_trade_record(
        event_ts_us: i64,
        client_order_id: i64,
        exchange_order_id: i64,
        cumulative_filled_quantity: f64,
    ) -> RawRocksRecord {
        let mut value = Vec::new();
        for field in [event_ts_us; 3] {
            value.extend_from_slice(&field.to_le_bytes());
        }
        value.extend_from_slice(&7_u32.to_le_bytes());
        value.extend_from_slice(b"BTCUSDT");
        value.extend_from_slice(&exchange_order_id.to_le_bytes());
        value.extend_from_slice(&client_order_id.to_le_bytes());
        value.push(1);
        value.extend_from_slice(&100.0_f64.to_le_bytes());
        value.extend_from_slice(&[0, 1]);
        value.extend_from_slice(&cumulative_filled_quantity.to_le_bytes());
        value.extend_from_slice(&[1, 2]); // status present, FILLED
        RawRocksRecord {
            key: format!("{event_ts_us:020}").into_bytes(),
            value,
        }
    }

    #[test]
    fn terminal_unmatched_trade_clears_stale_uniform_new_order() {
        let now_us = 1_000_000_000_i64;
        let order_id = 4771277421074710618_i64;
        let event_ts_us = now_us - 299_000_000;
        let mut records = BTreeMap::from([
            (
                "uniform_orders".to_string(),
                vec![order_record(now_us, order_id)],
            ),
            (
                TRADE_UPDATES_UNMATCHED_CF.to_string(),
                vec![unmatched_trade_record(event_ts_us, order_id, order_id, 1.0)],
            ),
        ]);
        let issues = check_orders(
            &test_source("binance-futures"),
            &MonitorConfig::default(),
            &records,
            now_us,
            None,
        );
        // The fill itself never reached uniform_orders: only that is reported.
        assert_eq!(
            issues
                .iter()
                .map(|issue| issue.key.as_str())
                .collect::<Vec<_>>(),
            ["orders:unmatched-fill:src"]
        );

        *records.get_mut(TRADE_UPDATES_UNMATCHED_CF).unwrap()[0]
            .value
            .last_mut()
            .unwrap() = 1; // PARTIALLY_FILLED
        assert!(
            check_orders(
                &test_source("binance-futures"),
                &MonitorConfig::default(),
                &records,
                now_us,
                None,
            )
            .iter()
            .any(|issue| issue.key.contains("stale:"))
        );
    }

    #[test]
    fn unmatched_fill_alerts_only_when_uniform_orders_lack_the_quantity() {
        let now = 10_000_000_000_i64;
        let monitor = MonitorConfig::default();
        let source = test_source("binance-futures");
        let at = |secs_ago: i64| now - secs_ago * 1_000_000;
        let check = |uniform: Vec<RawRocksRecord>, unmatched: Vec<RawRocksRecord>| {
            check_unmatched_fills(
                &source,
                &monitor,
                &BTreeMap::from([
                    ("uniform_orders".to_string(), uniform),
                    (TRADE_UPDATES_UNMATCHED_CF.to_string(), unmatched),
                ]),
                now,
            )
        };

        // Uniform fills of the same client order carry the full quantity.
        let covered = || {
            vec![
                uniform_record(at(130), 7, 0.4, 2),
                uniform_record(at(125), 7, 0.6, 2),
            ]
        };
        assert!(check(covered(), vec![unmatched_trade_record(at(120), 7, 70, 1.0)]).is_none());
        // Only part of the order's quantity was persisted.
        assert!(check(covered(), vec![unmatched_trade_record(at(120), 7, 70, 1.5)]).is_some());

        // External forced-close rows name the exchange order in from_key.
        let mut external = uniform_record(at(120), 0, 2.0, 2);
        let from_key = "exchange_forced_close:LIQUIDATION:order=81:trade=9";
        // The fixture ends with an empty length-prefixed from_key.
        external.value.truncate(external.value.len() - 4);
        external
            .value
            .extend_from_slice(&(from_key.len() as u32).to_le_bytes());
        external.value.extend_from_slice(from_key.as_bytes());
        assert_eq!(
            decode_uniform_order(&external.key, &external.value)
                .unwrap()
                .from_key_text,
            from_key
        );
        assert!(
            check(
                vec![external],
                vec![unmatched_trade_record(at(120), 0, 81, 2.0)]
            )
            .is_none()
        );

        // The incident: fills with no persisted order identity at all.
        let issue = check(
            vec![],
            vec![
                unmatched_trade_record(at(100), 11, 110, 0.3),
                unmatched_trade_record(at(90), 12, 120, 0.2),
                unmatched_trade_record(at(80), 12, 120, 0.0),
            ],
        )
        .unwrap();
        assert_eq!(issue.key, "orders:unmatched-fill:src");
        assert!(issue.message.contains("2 条成交"));
        assert!(issue.message.contains("2 个订单"));

        // Too young to judge, or already outside the alert window.
        assert!(check(vec![], vec![unmatched_trade_record(at(30), 11, 110, 0.3)]).is_none());
        assert!(
            check(
                vec![],
                vec![unmatched_trade_record(at(3_700), 11, 110, 0.3)]
            )
            .is_none()
        );
    }

    #[test]
    fn unmatched_report_just_inside_window_rechecks_older_fill_exactly_once() {
        let now = 10_000_000_000i64;
        let dir = tempfile::tempdir().unwrap();
        let mut opts = rocksdb::Options::default();
        opts.create_if_missing(true);
        opts.create_missing_column_families(true);
        let db = rocksdb::DB::open_cf(&opts, dir.path(), ["uniform_orders"]).unwrap();
        let cf = db.cf_handle("uniform_orders").unwrap();
        let at = now - 1_600_000_000;
        let older = uniform_record(at - 810_000, 7, 47., 2);
        let edge = uniform_record(at, 7, 1., 2);
        for r in [&older, &edge] {
            db.put_cf(cf, &r.key, &r.value).unwrap();
        }
        let source = test_source("binance-futures");
        let monitor = MonitorConfig {
            recent_order_records: 1,
            ..Default::default()
        };
        let check = |id, qty| {
            let mut records = latest_column_families(&db, &["uniform_orders"], 1).unwrap();
            records.insert(
                TRADE_UPDATES_UNMATCHED_CF.into(),
                vec![unmatched_trade_record(at + 544, id, 70, qty)],
            );
            verify_unmatched_fills(
                &source,
                &monitor,
                &records,
                now,
                Some(&db),
                &mut FillWatch::default(),
            )
        };
        assert!(check(7, 48.).is_none());
        assert!(check(7, 49.).is_some());
        assert!(check(8, 48.).is_some());
    }

    #[test]
    fn confirmed_gap_survives_rotation_until_positive_coverage_or_expiry() {
        let now = 10_000_000_000i64;
        let at = now - 120_000_000;
        let source = test_source("okex-futures");
        let monitor = MonitorConfig {
            recent_order_records: 1,
            ..Default::default()
        };
        let mut rows = BTreeMap::from([(
            TRADE_UPDATES_UNMATCHED_CF.to_owned(),
            vec![unmatched_trade_record(at, 7, 70, 2.)],
        )]);
        let mut watch = FillWatch::default();
        let check = |rows: &_, watch: &mut FillWatch, time| {
            verify_unmatched_fills(&source, &monitor, rows, time, None, watch)
        };
        assert!(check(&rows, &mut watch, now).is_some());
        assert!(check(&rows, &mut watch, now).is_some());
        assert_eq!(watch.pending.len(), 1);
        rows.clear();
        rows.insert("uniform_orders".into(), vec![uniform_record(now, 9, 2., 3)]);
        assert!(check(&rows, &mut watch, now).is_some());
        let mut expired = FillWatch {
            pending: watch.pending.clone(),
            last: watch.last.clone(),
        };
        assert!(
            check(
                &rows,
                &mut expired,
                now + seconds_to_us(monitor.unmatched_fill_window_secs)
            )
            .is_none()
        );
        assert!(expired.pending.is_empty() && expired.last.is_none());
        rows.insert("uniform_orders".into(), vec![uniform_record(now, 7, 1., 2)]);
        assert!(check(&rows, &mut watch, now).is_some());
        rows.insert("uniform_orders".into(), vec![uniform_record(now, 7, 2., 3)]);
        assert!(check(&rows, &mut watch, now).is_none());
        assert!(watch.pending.is_empty() && watch.last.is_none());
    }

    #[test]
    fn terminal_recheck_requires_the_same_order_and_a_final_status() {
        let at = 1_000_000_000;
        let rows = BTreeMap::from([
            (
                ORDER_UPDATES_UNMATCHED_CF.to_string(),
                vec![order_update_record(at, 42, 2)],
            ),
            (
                "uniform_orders".to_string(),
                vec![uniform_record(at, 43, 0., 1), uniform_record(at, 44, 1., 3)],
            ),
        ]);
        assert_eq!(terminal_confirmations(&rows), HashSet::from([42, 44]));
    }

    #[test]
    fn overdue_strategies_share_one_reminder_until_the_whole_incident_recovers() {
        let fault = |id: &str, name: &str| {
            MonitorIssue::new("position", &format!("paced-overdue:{name}"), id, name)
        };
        let issues = group_incidents(vec![
            fault("a", "one"),
            fault("a", "two"),
            fault("b", "three"),
            MonitorIssue::new("orders", "stale:123", "a", "order"),
        ]);
        assert_eq!(issues.len(), 3);
        let incident = issues
            .iter()
            .find(|i| i.key == "position:paced-overdue:a")
            .unwrap();
        assert!(incident.message.contains("one") && incident.message.contains("two"));
        let mut tracker = AlertTracker::default();
        let t = Instant::now();
        let first = tracker.pending(std::slice::from_ref(incident), t, 600);
        assert_eq!(first.len(), 1);
        tracker.mark_sent(&first, t);
        let next = group_incidents(vec![fault("a", "two")]);
        assert!(
            tracker
                .pending(&next, t + Duration::from_secs(599), 600)
                .is_empty()
        );
        let repeat = tracker.pending(&next, t + Duration::from_secs(600), 600);
        assert_eq!(repeat.len(), 1);
        tracker.mark_sent(&repeat, t + Duration::from_secs(600));
        let recovery = tracker.pending(&[], t + Duration::from_secs(601), 600);
        assert_eq!(recovery.len(), 1);
        assert!(recovery[0].recovery);
    }

    #[test]
    fn unmatched_fill_before_a_truncated_uniform_window_is_not_judged() {
        let now = 10_000_000_000_i64;
        let monitor = MonitorConfig {
            recent_order_records: 2,
            ..MonitorConfig::default()
        };
        let at = |secs_ago: i64| now - secs_ago * 1_000_000;
        let records = BTreeMap::from([
            (
                "uniform_orders".to_string(),
                vec![
                    uniform_record(at(200), 1, 1.0, 2),
                    uniform_record(at(300), 2, 1.0, 2),
                ],
            ),
            (
                TRADE_UPDATES_UNMATCHED_CF.to_string(),
                vec![unmatched_trade_record(at(400), 3, 30, 1.0)],
            ),
        ]);
        let source = test_source("binance-futures");
        assert!(check_unmatched_fills(&source, &monitor, &records, now).is_none());
        let wider = MonitorConfig {
            recent_order_records: 3,
            ..monitor
        };
        assert!(check_unmatched_fills(&source, &wider, &records, now).is_some());
    }

    #[test]
    fn nonterminal_order_update_keeps_stale_order_alert() {
        let now_us = 1_000_000_000;
        let order_id = 4771277421074710618;
        let source = test_source("binance-futures");
        let monitor = MonitorConfig::default();
        let records = BTreeMap::from([
            (
                "uniform_orders".to_string(),
                vec![order_record(now_us, order_id)],
            ),
            (
                ORDER_UPDATES_CF.to_string(),
                vec![order_update_record(now_us, order_id, 1)],
            ),
        ]);
        assert!(
            check_orders(&source, &monitor, &records, now_us, None)
                .iter()
                .any(|issue| issue.key.contains("stale:"))
        );
    }

    fn insert_quote(feed: &MarketFeed, venue: &str, symbol: &str, received_ts_us: i64) {
        feed.state
            .write()
            .unwrap()
            .latest
            .insert((venue.to_string(), symbol.to_string()), received_ts_us);
    }

    #[test]
    fn independent_market_sources_require_their_own_fresh_quote() {
        let mut config = market_test_config(&["BTCUSDT", "BTCUSDC", "BTCUSD"]);
        let mut coin = test_source("binance-coin-futures");
        coin.id = "coin_exec".into();
        config.sources.push(coin);
        let feed = MarketFeed::default();
        let now = unix_time_us();
        insert_quote(&feed, "binance-futures", "BTCUSDC", now);
        let issues = check_market(&config, &feed, now);
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].key, "market:binance-coin-futures:bbo:global");
        insert_quote(&feed, "binance-coin-futures", "BTCUSD", now);
        assert!(check_market(&config, &feed, now).is_empty());
        insert_quote(&feed, "binance-futures", "BTCUSDC", now - 6_000_000);
        assert_eq!(
            check_market(&config, &feed, now)[0].key,
            "market:binance-futures:bbo:global"
        );
    }

    #[test]
    fn okx_mark_liveness_is_independent_of_bbo() {
        let mut config = market_test_config(&["BTCUSDT"]);
        let mut okx = test_source("okex-futures");
        okx.id = "okex_exec".into();
        config.sources.push(okx);
        let feed = MarketFeed::default();
        let now = unix_time_us();
        for venue in ["binance-futures", "okex-futures", "okex-margin"] {
            insert_quote(&feed, venue, "BTCUSDT", now);
        }
        let issues = check_market(&config, &feed, now);
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].key, "market:okex-futures:mark:global");
        feed.state.write().unwrap().okx_mark_us = Some(now);
        assert!(check_market(&config, &feed, now).is_empty());
        feed.state.write().unwrap().okx_mark_us = Some(now - 6_000_000);
        assert_eq!(check_market(&config, &feed, now), issues);
    }

    #[test]
    fn only_pending_paced_quantity_gets_a_second_look() {
        let start = 1_800_000_000_000;
        let monitor = MonitorConfig::default();
        let raw = uniform_record(start * 1000 + 1_000_000, 1, 0., 1);
        let mut order = decode_uniform_order(&raw.key, &raw.value).unwrap();
        order.from_key_text = "batch_exec:slow".into();
        let status = |event: &UniformOrderEvent, qty, elapsed| {
            let mut row = position_row("slow", "BTCUSDT", 0., 5., 4., qty, Some(0.), start);
            row.estimated_completion_ts_ms = start + 3_600_000;
            let live = HashMap::from([(("slow", "BTCUSDT"), &row)]);
            paced_limit_status(event, 0., &live, &monitor, start * 1000 + elapsed)
        };
        let elapsed = 600_000_000i64;
        assert_eq!(status(&order, 0., elapsed), PacedLimit::Recheck);
        assert_eq!(status(&order, 0.5, elapsed), PacedLimit::Recheck);
        assert_eq!(status(&order, 1., elapsed), PacedLimit::Working);
        assert_eq!(status(&order, -1., elapsed), PacedLimit::Stale);
        assert_eq!(status(&order, 0., 4_000_000_000), PacedLimit::Stale);
        order.from_key_text = "batch_exec:unknown".into();
        assert_eq!(status(&order, 0., elapsed), PacedLimit::Stale);
    }

    #[test]
    fn next_poll_confirmation_is_opt_in_and_scoped() {
        let mut issues = vec![
            MonitorIssue::new("orders", "stale:123", "a", "order"),
            MonitorIssue::new("market", "binance-futures:bbo", "global", "feed"),
            MonitorIssue::new("market", "okex-futures:bbo", "global", "feed"),
            MonitorIssue::new("market", "okex-futures:mark", "global", "mark"),
            MonitorIssue::new("orders", "unmatched-fill", "a", "missing"),
            MonitorIssue::new("position", "paced-overdue", "a", "late"),
            MonitorIssue::new("ledger", "strategy-drift", "a", "drift"),
        ];
        let original = issues.clone();
        PollConfirmation::default().apply(&mut issues, 10);
        assert_eq!(issues, original);
        PollConfirmation {
            stale_orders: true,
            ..Default::default()
        }
        .apply(&mut issues, 10);
        assert_eq!(issues[0].initial_delay_secs, 10);
        assert_eq!(issues[1..], original[1..]);
        PollConfirmation {
            binance_futures_bbo: true,
            ..Default::default()
        }
        .apply(&mut issues, 10);
        assert_eq!(issues[1].initial_delay_secs, 10);
        assert_eq!(issues[2..], original[2..]);
    }

    #[test]
    fn next_poll_confirmation_filters_blips_and_preserves_repeat_and_recovery() {
        let poll = |id: u64| {
            let mut issues = group_incidents(vec![
                MonitorIssue::new("orders", &format!("stale:{id}"), "a", "order")
                    .with_initial_delay(10),
                MonitorIssue::new("orders", &format!("stale:{}", id + 1), "a", "other"),
                MonitorIssue::new("market", "binance-futures:bbo", "global", "feed"),
            ]);
            PollConfirmation {
                stale_orders: true,
                binance_futures_bbo: true,
            }
            .apply(&mut issues, 10);
            issues
        };
        let mut tracker = AlertTracker::default();
        let now = Instant::now();
        let at = |s| now + Duration::from_secs(s);
        assert!(tracker.pending(&poll(1), now, 600).is_empty());
        assert_eq!(tracker.active_count(NoticeChannel::Market), 0);
        assert_eq!(tracker.active_count(NoticeChannel::Order), 0);
        assert!(tracker.pending(&[], at(10), 600).is_empty());
        assert!(tracker.pending(&poll(3), at(20), 600).is_empty());
        let faults = tracker.pending(&poll(5), at(30), 600);
        assert_eq!(faults.len(), 2);
        assert!(faults.iter().all(|item| !item.recovery));
        tracker.mark_sent(&faults, at(30));
        assert!(tracker.pending(&poll(7), at(629), 600).is_empty());
        assert_eq!(tracker.pending(&poll(9), at(630), 600).len(), 2);
        let recovered = tracker.pending(&[], at(640), 600);
        assert_eq!(recovered.len(), 2);
        assert!(recovered.iter().all(|item| item.recovery));
        tracker.mark_sent(&recovered, at(640));
        assert!(tracker.pending(&poll(11), at(650), 600).is_empty());
    }

    #[test]
    fn paced_recheck_filters_one_poll_but_never_delays_another_fault() {
        let t = Instant::now();
        let fault = |id, delay| {
            MonitorIssue::new("orders", &format!("stale:{id}"), "source", "quiet limit")
                .with_initial_delay(delay)
        };
        let one = group_incidents(vec![fault(1, 10)]);
        let mut tracker = AlertTracker::default();
        assert!(tracker.pending(&one, t, 600).is_empty());
        assert!(
            tracker
                .pending(&[], t + Duration::from_secs(11), 600)
                .is_empty()
        );
        assert!(
            tracker
                .pending(&one, t + Duration::from_secs(22), 600)
                .is_empty()
        );
        let two = group_incidents(vec![fault(2, 10)]);
        assert_eq!(
            tracker
                .pending(&two, t + Duration::from_secs(33), 600)
                .len(),
            1
        );
        let mixed = group_incidents(vec![fault(1, 10), fault(2, 0)]);
        assert_eq!(mixed.len(), 1);
        assert_eq!(AlertTracker::default().pending(&mixed, t, 600).len(), 1);
    }

    fn working_paced_limit(
        order: &UniformOrderEvent,
        filled: f64,
        live: &HashMap<(&str, &str), &ExecStateRowSnapshot>,
        monitor: &MonitorConfig,
        now_us: i64,
    ) -> bool {
        paced_limit_status(order, filled, live, monitor, now_us) == PacedLimit::Working
    }

    #[test]
    fn partial_limit_needs_new_and_matching_cumulative_trade_before_extending() {
        let start = 1_800_000_000_000;
        let t = start * 1000 + 1_000_000;
        let now = t + 300_000_000;
        let monitor = MonitorConfig::default();
        let source = test_source("binance-futures");
        let scan = |include_new: bool, cf: &str, reported: f64| {
            let mut rows = vec![
                uniform_record(t + 2, 42, 0.25, 2),
                uniform_record(t + 1, 42, 0.25, 2),
            ];
            if include_new {
                rows.push(uniform_record(t, 42, 0., 1));
            }
            let mut trade = unmatched_trade_record(t + 2, 42, 123, reported);
            *trade.value.last_mut().unwrap() = 1;
            let records = BTreeMap::from([
                ("uniform_orders".to_owned(), rows),
                (cf.to_owned(), vec![trade]),
            ]);
            let (issues, limits) = scan_orders(
                &source,
                &monitor,
                &records,
                now,
                None,
                &mut FillWatch::default(),
            );
            assert!(issues.iter().any(|i| i.key.starts_with("orders:stale:")));
            limits.into_values().next()
        };
        assert!(scan(false, TRADE_UPDATES_CF, 0.5).is_none());
        assert!(scan(true, TRADE_UPDATES_UNMATCHED_CF, 0.5).is_none());
        assert!(scan(true, TRADE_UPDATES_CF, 0.25).is_none());
        assert!(scan(true, TRADE_UPDATES_CF, 0.75).is_none());
        let (mut event, filled) = scan(true, TRADE_UPDATES_CF, 0.5).unwrap();
        assert_eq!(filled, 0.5);
        event.from_key_text = "batch_exec:slow".into();
        for (live_qty, expected) in [(0.5, true), (0.49, false), (-0.5, false)] {
            let mut row = position_row("slow", "BTCUSDT", 0., 5., 4., live_qty, Some(0.), start);
            row.estimated_completion_ts_ms = start + 3_600_000;
            let live = HashMap::from([(("slow", "BTCUSDT"), &row)]);
            assert_eq!(
                working_paced_limit(&event, filled, &live, &monitor, now),
                expected
            );
            assert!(!working_paced_limit(
                &event,
                filled,
                &live,
                &monitor,
                now + 3_600_000_000
            ));
        }
    }

    #[test]
    fn quiet_limit_requires_matching_live_owner_within_deadline() {
        let start = 1_800_000_000_000;
        let now = (start + 600_000) * 1000;
        let monitor = MonitorConfig::default();
        let raw = uniform_record(start * 1000 + 1_000_000, 1, 0., 1);
        let mut event = decode_uniform_order(&raw.key, &raw.value).unwrap();
        event.from_key_text = "batch_exec:slow".into();
        let mut row = position_row("slow", "BTCUSDT", 0., 5., 4., 1., Some(0.), start);
        row.estimated_completion_ts_ms = start + 3_600_000;
        let live = HashMap::from([(("slow", "BTCUSDT"), &row)]);
        assert!(working_paced_limit(&event, 0., &live, &monitor, now));
        assert!(!working_paced_limit(
            &event,
            0.,
            &live,
            &monitor,
            now + 3_600_000_000
        ));
        event.side = "SELL".into();
        assert!(!working_paced_limit(&event, 0., &live, &monitor, now));
        event.side = "BUY".into();
        event.signal_ts_us = start * 1000 - 1000;
        assert!(!working_paced_limit(&event, 0., &live, &monitor, now));
        event.signal_ts_us = start * 1000 + 1000;
        event.status = "PARTIALLY_FILLED".into();
        assert!(!working_paced_limit(&event, 0., &live, &monitor, now));
        event.status = "NEW".into();
        event.amount_initial = 2.;
        assert!(!working_paced_limit(&event, 0., &live, &monitor, now));
        event.from_key_text = r#"paced_exec:[["batch_exec:slow",1800000000000000,1,0],["batch_exec:other",1800000000000000,1,0]]"#.into();
        assert!(!working_paced_limit(&event, 0., &live, &monitor, now));
        let mut other = row.clone();
        other.strategy_name = "other".into();
        let mut live = live;
        live.insert(("other", "BTCUSDT"), &other);
        assert!(working_paced_limit(&event, 0., &live, &monitor, now));
    }

    #[test]
    fn unmonitored_source_venue_is_not_checked_for_market_feed() {
        let mut config = market_test_config(&["BTCUSDT"]);
        let mut okx = test_source("okex-futures");
        okx.id = "okex_exec".into();
        okx.monitor_enabled = false;
        config.sources.push(okx);
        let feed = MarketFeed::default();
        let now = unix_time_us();
        insert_quote(&feed, "binance-futures", "BTCUSDT", now);
        assert!(check_market(&config, &feed, now).is_empty());
    }

    #[test]
    fn linear_exec_does_not_require_an_unconfigured_coin_feed() {
        let config = market_test_config(&["BTCUSDT", "BTCUSD"]);
        let feed = MarketFeed::default();
        let now = unix_time_us();
        insert_quote(&feed, "binance-futures", "BTCUSDT", now);
        assert!(check_market(&config, &feed, now).is_empty());
    }

    #[test]
    fn market_check_alerts_only_when_no_watched_symbol_is_fresh() {
        let venue = "binance-futures";
        let config = market_test_config(&["BTCUSDT", "ETHUSDT", "SOLUSDT", "XRPUSDT"]);
        let feed = MarketFeed::default();
        let now = unix_time_us();

        // No BBO received at all -> market failure issue.
        let issues = check_market(&config, &feed, now);
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].key, "market:binance-futures:bbo:global");

        // Fresh BBO on a symbol outside the watched set still alerts.
        insert_quote(&feed, venue, "DOGEUSDT", now);
        assert_eq!(check_market(&config, &feed, now).len(), 1);

        // One fresh watched symbol is enough to clear the failure.
        insert_quote(&feed, venue, "ETHUSDT", now);
        assert!(check_market(&config, &feed, now).is_empty());

        // The only watched quote goes stale -> alert again.
        insert_quote(&feed, venue, "ETHUSDT", now - 6_000_000);
        assert_eq!(check_market(&config, &feed, now).len(), 1);
    }

    #[test]
    fn repeat_alert_interval_has_thirty_second_floor() {
        let issue = MonitorIssue::new("market", "v:bbo", "global", "m");
        let mut tracker = AlertTracker::default();
        let start = Instant::now();
        let notices = tracker.pending(std::slice::from_ref(&issue), start, 1);
        tracker.mark_sent(&notices, start);
        assert!(
            tracker
                .pending(
                    std::slice::from_ref(&issue),
                    start + Duration::from_secs(5),
                    1
                )
                .is_empty()
        );
        assert_eq!(
            tracker
                .pending(
                    std::slice::from_ref(&issue),
                    start + Duration::from_secs(31),
                    1
                )
                .len(),
            1
        );
    }

    #[test]
    fn recovery_notice_reuses_alert_message() {
        let issue = MonitorIssue::new("market", "v:bbo", "global", "行情故障: test");
        let mut tracker = AlertTracker::default();
        let start = Instant::now();
        let notices = tracker.pending(std::slice::from_ref(&issue), start, 30);
        tracker.mark_sent(&notices, start);
        let recovery = tracker.pending(&[], start + Duration::from_secs(1), 30);
        assert_eq!(recovery.len(), 1);
        assert_eq!(recovery[0].message, "问题已恢复: 行情故障: test");
    }

    #[test]
    fn delayed_issue_disappears_without_alert_or_recovery() {
        let issue = MonitorIssue::new("position", "account-missing:GUSDT", "trade06", "missing")
            .with_initial_delay(30);
        let mut tracker = AlertTracker::default();
        let start = Instant::now();

        assert!(
            tracker
                .pending(std::slice::from_ref(&issue), start, 30)
                .is_empty()
        );
        assert_eq!(tracker.active_count(NoticeChannel::Order), 0);
        assert!(
            tracker
                .pending(&[], start + Duration::from_secs(10), 30)
                .is_empty()
        );
        assert_eq!(tracker.active_count(NoticeChannel::Order), 0);
    }

    #[test]
    fn delayed_issue_alerts_after_grace_and_then_recovers() {
        let issue = MonitorIssue::new("position", "account-missing:GUSDT", "trade06", "missing")
            .with_initial_delay(30);
        let mut tracker = AlertTracker::default();
        let start = Instant::now();

        assert!(
            tracker
                .pending(std::slice::from_ref(&issue), start, 30)
                .is_empty()
        );
        assert!(
            tracker
                .pending(
                    std::slice::from_ref(&issue),
                    start + Duration::from_secs(29),
                    30,
                )
                .is_empty()
        );
        let notices = tracker.pending(
            std::slice::from_ref(&issue),
            start + Duration::from_secs(30),
            30,
        );
        assert_eq!(notices.len(), 1);
        tracker.mark_sent(&notices, start + Duration::from_secs(30));
        assert_eq!(tracker.active_count(NoticeChannel::Order), 1);

        let recovery = tracker.pending(&[], start + Duration::from_secs(31), 30);
        assert_eq!(recovery.len(), 1);
        assert!(recovery[0].recovery);
    }

    fn position_row(
        strategy: &str,
        symbol: &str,
        current: f64,
        target: f64,
        pending: f64,
        live: f64,
        account: Option<f64>,
        updated_ms: i64,
    ) -> ExecStateRowSnapshot {
        ExecStateRowSnapshot {
            strategy_name: strategy.to_string(),
            symbol: symbol.to_string(),
            position_allocated: None,
            source_updated_at_ms: updated_ms,
            current_qty: Some(current),
            current_usdt: None,
            target_qty: Some(target),
            pending_qty: Some(pending),
            live_order_qty: Some(live),
            paced_twap: false,
            delta_usdt: None,
            remaining_batches: 0,
            estimated_completion_ts_ms: 0,
            execution_complete: false,
            completion_reason: String::new(),
            account_position_qty: account,
        }
    }

    fn target_snapshot(aggregate_targets: BTreeMap<String, f64>) -> ExecTargetSnapshot {
        ExecTargetSnapshot {
            aggregate_targets,
            strategies: BTreeMap::new(),
        }
    }

    #[test]
    fn position_check_alerts_only_when_configured_gap_is_stuck() {
        let source = test_source("binance-futures");
        let monitor = MonitorConfig::default();
        let now_us = unix_time_us();
        let now_ms = now_us / 1_000;
        let old_ms = now_ms - (monitor.execution_grace_secs as i64 + 10) * 1_000;
        // Configured position comes from the Redis Exec targets.
        let configured = target_snapshot(BTreeMap::from([("BTCUSDT".to_string(), 0.3)]));
        let snapshot = |account: f64| ExecStateSnapshot {
            source_id: source.id.clone(),
            snapshot_ts_ms: now_ms,
            position_ready: true,
            rows: vec![
                position_row(
                    "cta_a",
                    "BTCUSDT",
                    0.5,
                    0.5,
                    0.0,
                    0.0,
                    Some(account),
                    old_ms,
                ),
                position_row(
                    "cta_b",
                    "BTCUSDT",
                    -0.2,
                    -0.2,
                    0.0,
                    0.0,
                    Some(account),
                    old_ms,
                ),
            ],
        };

        // Configured 0.3 == account 0.3 -> consistent.
        let issues = check_position(&source, &monitor, &snapshot(0.3), Some(&configured), now_us);
        assert!(issues.iter().all(|issue| !issue.key.contains("account:")));

        // Configured 0.3 vs account 0.4, quiet and no live qty -> mismatch.
        // The alert waits out the execution grace window before notifying so a
        // just-published Redis target propagating to the snapshot stays silent.
        let issues = check_position(&source, &monitor, &snapshot(0.4), Some(&configured), now_us);
        let gap_issue = issues
            .iter()
            .find(|issue| issue.key.contains("account:BTCUSDT"))
            .expect("stuck gap should be reported");
        assert_eq!(gap_issue.initial_delay_secs, monitor.execution_grace_secs);

        // Live order qty covering the gap means it is still executing.
        let mut executing = snapshot(0.2);
        executing.rows[0].current_qty = Some(0.4);
        executing.rows[0].live_order_qty = Some(0.1);
        let issues = check_position(&source, &monitor, &executing, Some(&configured), now_us);
        assert!(issues.iter().all(|issue| !issue.key.contains("account:")));

        // Batch execution legitimately has short intervals with no live order.
        // A remaining batch schedule suppresses the account mismatch until its
        // estimated completion time plus the normal execution grace expires.
        let mut scheduled = snapshot(0.2);
        scheduled.rows[0].current_qty = Some(0.4);
        scheduled.rows[0].pending_qty = Some(0.1);
        scheduled.rows[0].remaining_batches = 5;
        scheduled.rows[0].estimated_completion_ts_ms = now_ms + 60_000;
        let issues = check_position(&source, &monitor, &scheduled, Some(&configured), now_us);
        assert!(issues.iter().all(|issue| !issue.key.contains("account:")));

        scheduled.rows[0].estimated_completion_ts_ms =
            now_ms - monitor.execution_grace_secs as i64 * 1_000 - 1;
        let issues = check_position(&source, &monitor, &scheduled, Some(&configured), now_us);
        assert!(
            issues
                .iter()
                .any(|issue| issue.key.contains("account:BTCUSDT"))
        );

        // Pending work is only a desired residual; without an exchange-live
        // order it must not suppress a stuck-position alert.
        let mut pending_only = snapshot(0.2);
        pending_only.rows[0].pending_qty = Some(0.1);
        let issues = check_position(&source, &monitor, &pending_only, Some(&configured), now_us);
        assert!(
            issues
                .iter()
                .any(|issue| issue.key.contains("account:BTCUSDT"))
        );

        // Exec may intentionally finish with a non-actionable residual. It is
        // safe to suppress only when those signed residuals exactly explain
        // the account-level gap.
        let mut completed_residual = ExecStateSnapshot {
            source_id: source.id.clone(),
            snapshot_ts_ms: now_ms,
            position_ready: true,
            rows: vec![position_row(
                "cta_a",
                "BTCUSDT",
                0.2,
                0.3,
                0.1,
                0.0,
                Some(0.2),
                old_ms,
            )],
        };
        completed_residual.rows[0].execution_complete = true;
        completed_residual.rows[0].completion_reason = "exchange_minimum".to_string();
        completed_residual.rows[0].pending_qty = Some(0.0);
        let issues = check_position(
            &source,
            &monitor,
            &completed_residual,
            Some(&configured),
            now_us,
        );
        assert!(issues.iter().all(|issue| !issue.key.contains("account:")));

        // A completed strategy cannot hide an unrelated account discrepancy.
        completed_residual.rows[0].account_position_qty = Some(0.15);
        let issues = check_position(
            &source,
            &monitor,
            &completed_residual,
            Some(&configured),
            now_us,
        );
        assert!(
            issues
                .iter()
                .any(|issue| issue.key.contains("account:BTCUSDT"))
        );
        completed_residual.rows[0].account_position_qty = Some(0.2);

        completed_residual.rows[0].completion_reason = "symbol_not_tradable".to_string();
        let issues = check_position(
            &source,
            &monitor,
            &completed_residual,
            Some(&configured),
            now_us,
        );
        assert!(
            issues
                .iter()
                .any(|issue| issue.key.contains("account:BTCUSDT"))
        );

        // A strategy row updated inside the grace window is still settling.
        let mut settling = snapshot(0.4);
        settling.rows[0].source_updated_at_ms = now_ms;
        let issues = check_position(&source, &monitor, &settling, Some(&configured), now_us);
        assert!(issues.iter().all(|issue| !issue.key.contains("account:")));

        // A failed Redis read skips the comparison instead of alerting on an
        // empty configured map.
        let issues = check_position(&source, &monitor, &snapshot(0.4), None, now_us);
        assert!(issues.iter().all(|issue| !issue.key.contains("account:")));

        // A configured symbol absent from the Viz snapshot is unknown rather
        // than a factual zero, and receives an initial grace period.
        let missing = target_snapshot(BTreeMap::from([("SOLUSDT".to_string(), 5.0)]));
        let issues = check_position(&source, &monitor, &snapshot(0.3), Some(&missing), now_us);
        let issue = issues
            .iter()
            .find(|issue| issue.key.contains("account-missing:SOLUSDT"))
            .expect("missing account row should be reported separately");
        assert_eq!(issue.initial_delay_secs, monitor.execution_grace_secs);
        assert!(!issue.message.contains("账户仓位 0.000000000000"));

        // An explicit zero from Viz remains factual and alerts as a mismatch.
        let zero_issues =
            check_position(&source, &monitor, &snapshot(0.0), Some(&configured), now_us);
        assert!(
            zero_issues
                .iter()
                .any(|issue| issue.key.contains("account:BTCUSDT"))
        );
        assert!(
            zero_issues
                .iter()
                .all(|issue| !issue.key.contains("account-missing:BTCUSDT"))
        );
    }

    #[test]
    fn paced_deadlines_are_independent_even_when_net_flat_or_other_orders_are_live() {
        let source = test_source("binance-futures");
        let monitor = MonitorConfig {
            execution_grace_secs: 120,
            ..Default::default()
        };
        let start = 1_800_000_000_000;
        let mut configured = target_snapshot(BTreeMap::from([("BTCUSDT".to_string(), 0.)]));
        let mut snapshot = ExecStateSnapshot {
            source_id: source.id.clone(),
            snapshot_ts_ms: start + 420_000,
            position_ready: true,
            rows: vec![],
        };
        for (name, qty, minutes) in [("short_window", 1., 5), ("hour", -1., 60)] {
            configured.strategies.insert(
                name.to_string(),
                crate::redis_runtime::ExecStrategyTargetState {
                    family: "batch_exec".into(),
                    updated_at_us: start * 1000 + 999,
                    targets: BTreeMap::from([("BTCUSDT".to_string(), qty)]),
                },
            );
            let mut row = position_row(name, "BTCUSDT", 0., qty, qty, 0., Some(0.), start);
            row.paced_twap = true;
            row.delta_usdt = Some(qty * 1000.);
            row.estimated_completion_ts_ms = start + minutes * 60_000;
            row.remaining_batches = 3;
            snapshot.rows.push(row);
        }
        let check = |s: &ExecStateSnapshot| {
            check_position(
                &source,
                &monitor,
                s,
                Some(&configured),
                s.snapshot_ts_ms * 1000,
            )
        };
        assert!(check(&snapshot).is_empty());
        snapshot.snapshot_ts_ms += 1;
        snapshot.rows[1].live_order_qty = Some(-0.3);
        let issues = check(&snapshot);
        assert_eq!(issues.len(), 1);
        assert!(issues[0].key.contains("paced-overdue:short_window"));
        assert_eq!(issues[0].initial_delay_secs, PACED_OVERDUE_CONFIRM_SECS);
        // A one-poll overdue stays silent; a persistent one alerts, even when
        // the overdue strategy changes between polls.
        let late = |name: &str| {
            group_incidents(vec![
                issue(
                    "position",
                    &format!("paced-overdue:{name}"),
                    &source,
                    "late",
                )
                .with_initial_delay(PACED_OVERDUE_CONFIRM_SECS),
            ])
        };
        let t = Instant::now();
        let at = |secs| t + Duration::from_secs(secs);
        let mut tracker = AlertTracker::default();
        assert!(tracker.pending(&late("a"), at(0), 600).is_empty());
        assert!(tracker.pending(&[], at(11), 600).is_empty());
        assert!(tracker.pending(&late("a"), at(20), 600).is_empty());
        assert!(tracker.pending(&late("b"), at(40), 600).is_empty());
        assert_eq!(tracker.pending(&late("b"), at(50), 600).len(), 1);
        snapshot.rows[1].live_order_qty = Some(0.);
        snapshot.rows[1].remaining_batches = 0;
        snapshot.rows[0].execution_complete = true;
        snapshot.rows[0].current_qty = Some(1.);
        for row in &mut snapshot.rows {
            row.account_position_qty = Some(1.);
        }
        assert!(check(&snapshot).is_empty());
        // An unrelated discrepancy survives subtraction of the working order.
        for row in &mut snapshot.rows {
            row.account_position_qty = Some(1.5);
        }
        assert!(
            check(&snapshot)
                .iter()
                .any(|i| i.key.contains("account:BTCUSDT"))
        );
        for row in &mut snapshot.rows {
            row.account_position_qty = Some(1.);
        }
        snapshot.snapshot_ts_ms = start + 3_720_001;
        let issues = check(&snapshot);
        assert_eq!(issues.len(), 1);
        assert!(issues[0].key.contains("paced-overdue:hour"));
        snapshot.rows[1].estimated_completion_ts_ms = 0;
        assert!(
            check(&snapshot)
                .iter()
                .any(|i| i.key.contains("account:BTCUSDT"))
        );
        snapshot.rows[1].estimated_completion_ts_ms = start + 3_600_000;
        snapshot.rows[1].source_updated_at_ms -= 1;
        assert!(
            check(&snapshot)
                .iter()
                .any(|i| i.key.contains("config-not-applied:hour"))
        );
        assert!(
            !check(&snapshot)
                .iter()
                .any(|i| i.key.contains("paced-overdue"))
        );
        snapshot.rows[1].source_updated_at_ms = start;
        snapshot.position_ready = false;
        assert!(
            !check(&snapshot)
                .iter()
                .any(|i| i.key.contains("paced-overdue"))
        );
        snapshot.position_ready = true;
        snapshot.rows[1].delta_usdt = Some(-10.);
        snapshot.rows[1].current_qty = Some(-0.99);
        snapshot.rows[1].current_usdt = Some(-990.);
        for row in &mut snapshot.rows {
            row.account_position_qty = Some(0.01);
        }
        assert!(check(&snapshot).is_empty());
    }

    #[test]
    fn position_check_detects_unapplied_strategy_when_account_net_is_unchanged() {
        let source = test_source("binance-futures");
        let monitor = MonitorConfig::default();
        let now_us = unix_time_us();
        let now_ms = now_us / 1_000;
        let published_us = now_us - seconds_to_us(monitor.execution_grace_secs + 10);
        let published_ms = published_us / 1_000;
        let configured = ExecTargetSnapshot {
            aggregate_targets: BTreeMap::from([("BTCUSDT".to_string(), 0.3)]),
            strategies: BTreeMap::from([
                (
                    "cta_a".to_string(),
                    crate::redis_runtime::ExecStrategyTargetState {
                        family: "batch_exec".to_string(),
                        updated_at_us: published_us,
                        targets: BTreeMap::from([("BTCUSDT".to_string(), 0.6)]),
                    },
                ),
                (
                    "cta_b".to_string(),
                    crate::redis_runtime::ExecStrategyTargetState {
                        family: "batch_exec".to_string(),
                        updated_at_us: published_us,
                        targets: BTreeMap::from([("BTCUSDT".to_string(), -0.3)]),
                    },
                ),
            ]),
        };
        let mut snapshot = ExecStateSnapshot {
            source_id: source.id.clone(),
            snapshot_ts_ms: now_ms,
            position_ready: true,
            rows: vec![
                position_row(
                    "cta_a",
                    "BTCUSDT",
                    0.5,
                    0.5,
                    0.0,
                    0.0,
                    Some(0.3),
                    published_ms - 1,
                ),
                position_row(
                    "cta_b",
                    "BTCUSDT",
                    -0.2,
                    -0.2,
                    0.0,
                    0.0,
                    Some(0.3),
                    published_ms - 1,
                ),
            ],
        };

        let issues = check_position(&source, &monitor, &snapshot, Some(&configured), now_us);
        assert!(
            issues
                .iter()
                .any(|issue| issue.key.contains("config-not-applied:cta_a"))
        );
        assert!(
            issues
                .iter()
                .any(|issue| issue.key.contains("config-not-applied:cta_b"))
        );
        assert!(issues.iter().all(|issue| !issue.key.contains("account:")));

        snapshot.rows[0].source_updated_at_ms = published_ms;
        snapshot.rows[0].target_qty = Some(0.6);
        snapshot.rows[1].source_updated_at_ms = published_ms;
        snapshot.rows[1].target_qty = Some(-0.3);
        let issues = check_position(&source, &monitor, &snapshot, Some(&configured), now_us);
        assert!(
            issues
                .iter()
                .all(|issue| !issue.key.contains("config-not-applied:"))
        );

        snapshot.rows.pop();
        let issues = check_position(&source, &monitor, &snapshot, Some(&configured), now_us);
        let missing = issues
            .iter()
            .find(|issue| issue.key.contains("config-not-applied:cta_b"))
            .expect("missing strategy row should report an unapplied config");
        assert!(missing.message.contains("缺少行=BTCUSDT"));
    }

    #[test]
    fn missing_zero_target_uses_ready_snapshot_after_publish() {
        let source = test_source("binance-futures");
        let mut monitor = MonitorConfig::default();
        monitor.execution_grace_secs = 5;
        let now_us = unix_time_us();
        let now_ms = now_us / 1_000;
        let published_us = now_us - seconds_to_us(monitor.execution_grace_secs + 10);
        let configured = ExecTargetSnapshot {
            aggregate_targets: BTreeMap::new(),
            strategies: BTreeMap::from([(
                "cta_zero".to_string(),
                crate::redis_runtime::ExecStrategyTargetState {
                    family: "batch_exec".to_string(),
                    updated_at_us: published_us,
                    targets: BTreeMap::from([("BTCUSDT".to_string(), 0.0)]),
                },
            )]),
        };
        let mut snapshot = ExecStateSnapshot {
            source_id: source.id.clone(),
            snapshot_ts_ms: now_ms,
            position_ready: true,
            rows: vec![position_row(
                "other_strategy",
                "BTCUSDT",
                0.1,
                1.0,
                0.9,
                0.0,
                Some(0.1),
                now_ms,
            )],
        };
        let unapplied = |snapshot: &ExecStateSnapshot, configured: &ExecTargetSnapshot| {
            check_strategy_config_applied(&source, &monitor, snapshot, configured, now_us)
                .iter()
                .any(|issue| issue.key.contains("config-not-applied:cta_zero"))
        };

        assert!(!unapplied(&snapshot, &configured));
        snapshot.rows.clear();
        assert!(!unapplied(&snapshot, &configured));
        snapshot.snapshot_ts_ms = published_us / 1_000;
        assert!(!unapplied(&snapshot, &configured));

        snapshot.source_id = "other_source".to_string();
        assert!(unapplied(&snapshot, &configured));
        snapshot.source_id = source.id.clone();
        snapshot.position_ready = false;
        assert!(unapplied(&snapshot, &configured));
        snapshot.position_ready = true;
        snapshot.snapshot_ts_ms = published_us / 1_000 - 1;
        assert!(unapplied(&snapshot, &configured));

        snapshot.snapshot_ts_ms = now_ms;
        let mut nonzero = configured.clone();
        nonzero
            .strategies
            .get_mut("cta_zero")
            .unwrap()
            .targets
            .insert("BTCUSDT".to_string(), 1.0);
        assert!(unapplied(&snapshot, &nonzero));
    }

    #[test]
    fn not_ready_requires_continuous_fresh_snapshots_per_source() {
        let source = test_source("binance-futures");
        let mut other = source.clone();
        other.id = "other_source".to_string();
        let monitor = MonitorConfig::default();
        let start_us = 1_700_000_000_000_000;
        let mut snapshot = ExecStateSnapshot {
            source_id: source.id.clone(),
            snapshot_ts_ms: start_us / 1_000,
            position_ready: false,
            rows: (0..7)
                .map(|index| {
                    let mut row = position_row(
                        &format!("cta_{index}"),
                        "BTCUSDT",
                        0.0,
                        0.0,
                        0.0,
                        0.0,
                        Some(0.0),
                        start_us / 1_000,
                    );
                    row.position_allocated = Some(false);
                    row
                })
                .collect(),
        };
        let mut allocated = position_row(
            "cta_ready",
            "ETHUSDT",
            0.0,
            0.0,
            0.0,
            0.0,
            Some(0.0),
            start_us / 1_000,
        );
        allocated.position_allocated = Some(true);
        snapshot.rows.push(allocated);
        let mut tracker = NotReadyTracker::default();
        assert!(
            tracker
                .observe(&source, &monitor, Some(&snapshot), start_us)
                .is_none()
        );
        let mut other_snapshot = snapshot.clone();
        other_snapshot.source_id = other.id.clone();
        let other_start = start_us + 10_000_000;
        other_snapshot.snapshot_ts_ms = other_start / 1_000;
        assert!(
            tracker
                .observe(&other, &monitor, Some(&other_snapshot), other_start)
                .is_none()
        );
        let at_threshold = start_us + seconds_to_us(monitor.position_not_ready_secs);
        snapshot.snapshot_ts_ms = at_threshold / 1_000;
        assert!(
            tracker
                .observe(&source, &monitor, Some(&snapshot), at_threshold)
                .is_none()
        );
        let after_threshold = at_threshold + 1_000_000;
        snapshot.snapshot_ts_ms = after_threshold / 1_000;
        let alert = tracker
            .observe(&source, &monitor, Some(&snapshot), after_threshold)
            .expect("continuous not-ready should alert");
        assert_eq!(alert.key, format!("position:not-ready:{}", source.id));
        assert!(alert.message.contains("2023-11-14 22:13:20 UTC"));
        assert!(alert.message.contains("持续 61 秒"));
        assert!(alert.message.contains("cta_0×BTCUSDT"));
        assert!(alert.message.contains("cta_4×BTCUSDT"));
        assert!(!alert.message.contains("cta_5×BTCUSDT"));
        assert!(!alert.message.contains("cta_ready×ETHUSDT"));
        assert!(alert.message.contains("等共 7 行"));
        other_snapshot.snapshot_ts_ms = after_threshold / 1_000;
        assert!(
            tracker
                .observe(&other, &monitor, Some(&other_snapshot), after_threshold)
                .is_none()
        );

        snapshot.position_ready = true;
        assert!(
            tracker
                .observe(&source, &monitor, Some(&snapshot), after_threshold)
                .is_none()
        );
        snapshot.position_ready = false;
        assert!(
            tracker
                .observe(
                    &source,
                    &monitor,
                    Some(&snapshot),
                    after_threshold + 1_000_000
                )
                .is_none()
        );
        assert!(
            tracker
                .observe(&source, &monitor, None, after_threshold + 2_000_000)
                .is_none()
        );
        snapshot.snapshot_ts_ms = (after_threshold + 3_000_000) / 1_000;
        assert!(
            tracker
                .observe(
                    &source,
                    &monitor,
                    Some(&snapshot),
                    after_threshold + 3_000_000
                )
                .is_none()
        );
        let stale_at = after_threshold + 3_000_000 + seconds_to_us(monitor.position_stale_secs + 1);
        assert!(
            tracker
                .observe(&source, &monitor, Some(&snapshot), stale_at)
                .is_none()
        );
        snapshot.snapshot_ts_ms = (stale_at + 1_000_000) / 1_000;
        assert!(
            tracker
                .observe(&source, &monitor, Some(&snapshot), stale_at + 1_000_000)
                .is_none()
        );
    }

    #[test]
    fn stale_snapshot_only_reports_stale_position_issue() {
        let source = test_source("binance-futures");
        let monitor = MonitorConfig::default();
        let now_us = unix_time_us();
        let old_ms = now_us / 1_000 - (monitor.position_stale_secs as i64 + 1) * 1_000;
        let snapshot = ExecStateSnapshot {
            source_id: source.id.clone(),
            snapshot_ts_ms: old_ms,
            position_ready: false,
            rows: vec![position_row(
                "cta_a",
                "BTCUSDT",
                0.4,
                0.4,
                0.0,
                0.0,
                Some(0.4),
                old_ms,
            )],
        };
        let configured = target_snapshot(BTreeMap::from([("BTCUSDT".to_string(), 0.3)]));
        let issues = check_position(&source, &monitor, &snapshot, Some(&configured), now_us);
        assert_eq!(issues.len(), 1);
        assert!(issues[0].key.contains("stale"));
        assert!(!issues[0].message.contains("无挂单"));
    }

    #[test]
    fn position_check_suppresses_dust_residuals() {
        let source = test_source("binance-futures");
        let monitor = MonitorConfig::default();
        let now_us = unix_time_us();
        let now_ms = now_us / 1_000;
        let old_ms = now_ms - (monitor.execution_grace_secs as i64 + 10) * 1_000;
        let snapshot = |rows: Vec<ExecStateRowSnapshot>| ExecStateSnapshot {
            source_id: source.id.clone(),
            snapshot_ts_ms: now_ms,
            position_ready: true,
            rows,
        };

        // Configured-vs-account gap valued below the residual threshold -> quiet.
        let configured = target_snapshot(BTreeMap::from([("DOGEUSDT".to_string(), 150.0)]));
        let mut mismatch = snapshot(vec![position_row(
            "cta_a",
            "DOGEUSDT",
            100.0,
            100.0,
            0.0,
            0.0,
            Some(100.0),
            old_ms,
        )]);
        mismatch.rows[0].current_usdt = Some(10.0); // gap 50 qty x 0.1 = 5 USDT
        let issues = check_position(&source, &monitor, &mismatch, Some(&configured), now_us);
        assert!(issues.iter().all(|issue| !issue.key.contains("account:")));

        // Same gap priced far above the residual threshold -> alert.
        mismatch.rows[0].current_usdt = Some(100_000.0); // gap 50 qty x 1000 = 50k USDT
        let issues = check_position(&source, &monitor, &mismatch, Some(&configured), now_us);
        assert!(
            issues
                .iter()
                .any(|issue| issue.key.contains("account:DOGEUSDT"))
        );

        // No USDT value to price the gap -> conservative, still alerts.
        mismatch.rows[0].current_usdt = None;
        let issues = check_position(&source, &monitor, &mismatch, Some(&configured), now_us);
        assert!(
            issues
                .iter()
                .any(|issue| issue.key.contains("account:DOGEUSDT"))
        );
    }

    #[test]
    fn position_check_prices_only_the_gap_left_after_accepted_strategy_residuals() {
        let source = test_source("binance-futures");
        let mut monitor = MonitorConfig::default();
        let now_us = unix_time_us();
        let old_ms = now_us / 1_000 - (monitor.execution_grace_secs as i64 + 10) * 1_000;
        // el01 trade07, 2026-11-15: several individually unexecutable tails
        // total about 224 USDT, plus a separate approximately 9 USDT gap.
        let samples = [
            (0.3663306083713464, 0.366191377070428, ""),
            (-1.0006212559161034, -1.0014192524844143, "exchange_minimum"),
            (-0.9041937044985076, -0.9049533498359664, "exchange_minimum"),
            (1.0924198251159454, 1.0924198251159454, "target_reached"),
            (-1.251933076099866, -1.2529039002874165, "exchange_minimum"),
            (-1.6787135383224716, -1.6796429417053604, "exchange_minimum"),
            (2.0947111413494808, 2.0947111413494808, "target_reached"),
        ];
        let rows = samples
            .iter()
            .enumerate()
            .map(|(index, &(current, target, reason))| {
                let mut row = position_row(
                    &format!("cta_{index}"),
                    "BTCUSDT",
                    current,
                    target,
                    0.0,
                    0.0,
                    Some(-1.282),
                    old_ms,
                );
                row.current_usdt = Some(current * 64_703.55);
                row.execution_complete = !reason.is_empty();
                row.completion_reason = reason.to_string();
                row
            })
            .collect();
        let mut snapshot = ExecStateSnapshot {
            source_id: source.id.clone(),
            snapshot_ts_ms: now_us / 1_000,
            position_ready: true,
            rows,
        };
        let configured = target_snapshot(BTreeMap::from([(
            "BTCUSDT".to_string(),
            samples.iter().map(|(_, target, _)| target).sum(),
        )]));
        let account_issue = |snapshot: &ExecStateSnapshot, monitor: &MonitorConfig| {
            check_position(&source, monitor, snapshot, Some(&configured), now_us)
                .into_iter()
                .any(|issue| issue.key.contains("account:BTCUSDT"))
        };
        assert!(!account_issue(&snapshot, &monitor));

        // A different small-residual policy still applies after the deduction.
        monitor.position_residual_usdt = 5.0;
        assert!(account_issue(&snapshot, &monitor));
        monitor.position_residual_usdt = 50.0;

        // Do not mask an independent, material account discrepancy.
        for row in &mut snapshot.rows {
            row.account_position_qty = Some(-1.284);
        }
        assert!(account_issue(&snapshot, &monitor));
        for row in &mut snapshot.rows {
            row.account_position_qty = Some(-1.282);
        }

        // An unknown mark cannot turn an unexplained quantity into known dust.
        for row in &mut snapshot.rows {
            row.current_usdt = None;
        }
        assert!(account_issue(&snapshot, &monitor));
        for row in &mut snapshot.rows {
            row.current_usdt = row.current_qty.map(|qty| qty * 64_703.55);
            row.completion_reason = "symbol_not_tradable".to_string();
        }
        assert!(account_issue(&snapshot, &monitor));
    }

    #[test]
    fn market_notices_and_order_notices_use_separate_channels() {
        let market = PendingNotice {
            key: "market:binance-futures:any:global".to_string(),
            message: "market".to_string(),
            recovery: false,
            informational: false,
            notification_value: None,
        };
        let order = PendingNotice {
            key: "orders:stale:trade01".to_string(),
            message: "order".to_string(),
            recovery: false,
            informational: false,
            notification_value: None,
        };
        assert_eq!(market.channel(), NoticeChannel::Market);
        assert_eq!(order.channel(), NoticeChannel::Order);
    }

    #[test]
    fn dingtalk_payload_is_text_with_at_fields() {
        let payload = DingTalkPayload {
            msg_type: "text",
            text: DingTalkText {
                content: "alert".to_string(),
            },
            at: DingTalkAt {
                at_mobiles: &["13800000000".to_string()],
                is_at_all: false,
            },
        };
        let value = serde_json::to_value(payload).unwrap();
        assert_eq!(value["msgtype"], serde_json::json!("text"));
        assert_eq!(value["at"]["isAtAll"], serde_json::json!(false));
    }

    #[test]
    fn shanghai_time_uses_fixed_utc8() {
        // The Unix epoch was 08:00 in Shanghai; 16:00 UTC is midnight there.
        assert_eq!(shanghai_hour_of_day(shanghai_secs(0)), 8);
        assert_eq!(shanghai_hour_of_day(shanghai_secs(16 * 3_600)), 0);
        assert_eq!(shanghai_hour_of_day(shanghai_secs(86_400 + 3_600)), 9);
    }

    #[test]
    fn quiet_window_covers_hours_and_wraps_overnight() {
        assert!(in_quiet_window(0, 0, 6));
        assert!(in_quiet_window(5, 0, 6));
        assert!(!in_quiet_window(6, 0, 6));
        assert!(!in_quiet_window(23, 0, 6));
        // A wrapped window such as 22:00-06:00 spans midnight.
        assert!(in_quiet_window(23, 22, 6));
        assert!(in_quiet_window(3, 22, 6));
        assert!(!in_quiet_window(12, 22, 6));
        // Equal bounds disable the window entirely.
        assert!((0..24).all(|hour| !in_quiet_window(hour, 6, 6)));
    }

    #[test]
    fn heartbeat_fires_once_per_slot_and_consumes_quiet_slots() {
        let day = 86_400 * 20_000;
        // 3h cadence, started mid-slot: no beat until the next boundary.
        let mut schedule = HeartbeatSchedule::new(3, day + 9 * 3_600 + 30 * 60);
        assert!(!schedule.due(day + 10 * 3_600, false));
        assert!(!schedule.due(day + 11 * 3_600 + 59 * 60, false));
        // The 12:00 boundary fires exactly once.
        assert!(schedule.due(day + 12 * 3_600, false));
        assert!(!schedule.due(day + 12 * 3_600 + 1, false));

        // A boundary inside the quiet window is consumed silently; the first
        // boundary after dawn still fires on schedule.
        let mut schedule = HeartbeatSchedule::new(3, day + 21 * 3_600);
        assert!(!schedule.due(day + 24 * 3_600, true)); // 00:00, quiet
        assert!(!schedule.due(day + 27 * 3_600, true)); // 03:00, quiet
        assert!(schedule.due(day + 30 * 3_600, false)); // 06:00, fires

        // Zero interval disables the heartbeat.
        let mut off = HeartbeatSchedule::new(0, day);
        assert!(!off.due(day + 5 * 86_400, false));
    }

    #[test]
    fn heartbeat_message_reports_channel_status() {
        assert_eq!(
            heartbeat_message(NoticeChannel::Market, 0),
            "行情监控运行正常，无未恢复告警"
        );
        assert_eq!(
            heartbeat_message(NoticeChannel::Order, 2),
            "交易监控运行中，2 条告警未恢复"
        );
    }

    #[test]
    fn source_issues_carry_the_account_alias() {
        let mut source = test_source("binance-futures");
        source.id = "binance_exec_trade03".to_string();
        source.account = "trade03".to_string();
        // The alias is the operator-facing label.
        source.alias = Some("p1prcp1".to_string());
        let entry = issue("position", "account:BTCUSDT", &source, "m");
        assert_eq!(entry.key, "position:account:BTCUSDT:binance_exec_trade03");
        assert_eq!(entry.message, "[p1prcp1] m");
        // A missing or blank alias falls back to account, then to source id.
        source.alias = Some(" ".to_string());
        let entry = issue("position", "scope", &source, "m");
        assert_eq!(entry.message, "[trade03] m");
        source.alias = None;
        source.account = " ".to_string();
        let entry = issue("position", "scope", &source, "m");
        assert_eq!(entry.message, "[binance_exec_trade03] m");
    }

    #[test]
    fn heartbeat_content_uses_heartbeat_prefix_and_host_tag() {
        let sender = DingTalkSender {
            client: Client::new(),
            webhook_url: Url::parse("https://example.test/hook").unwrap(),
            secret: None,
            at_mobiles: Vec::new(),
            is_at_all: false,
            host_tag: "el01".to_string(),
        };
        let content = sender.heartbeat_content("行情监控运行正常，无未恢复告警");
        assert_eq!(
            content,
            "[el01][crypto_cta_manager] CTA 运行监控\n[心跳] 行情监控运行正常，无未恢复告警\n"
        );
    }

    #[test]
    fn successful_leverage_fallback_uses_notification_prefix() {
        let sender = DingTalkSender {
            client: Client::new(),
            webhook_url: Url::parse("https://example.test/hook").unwrap(),
            secret: None,
            at_mobiles: Vec::new(),
            is_at_all: false,
            host_tag: "el01".to_string(),
        };
        let notice = PendingNotice {
            key: "leverage:fallback:ONEUSDT:trade07".to_string(),
            message: "ONEUSDT 已使用 4 倍退避档位".to_string(),
            recovery: false,
            informational: true,
            notification_value: Some("4".to_string()),
        };
        let content = sender.notice_content(&[notice]);
        assert!(content.contains("[通知] ONEUSDT 已使用 4 倍退避档位"));
        assert!(!content.contains("[告警]") && !content.contains("[恢复]"));
    }

    #[test]
    fn long_unicode_notice_is_truncated_on_a_character_boundary() {
        let sender = DingTalkSender {
            client: Client::new(),
            webhook_url: Url::parse("https://example.test/hook").unwrap(),
            secret: None,
            at_mobiles: Vec::new(),
            is_at_all: false,
            host_tag: "el01".to_string(),
        };
        for padding in 0..4 {
            let notice = PendingNotice {
                key: "test".to_string(),
                recovery: false,
                informational: false,
                notification_value: None,
                message: format!("{}{}", "a".repeat(padding), "订单状态未知".repeat(400)),
            };
            let content = sender.notice_content(&[notice]);
            assert!(content.len() <= 4_000);
            assert!(content.ends_with("...\n"));
            assert!(content.starts_with("[el01]"));
        }
    }
}
