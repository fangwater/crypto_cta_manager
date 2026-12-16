use super::*;
use crate::{
    account_overview::{OverviewAlertSettings, OverviewRow},
    native_futures::funds::{self, BrokerFunds, DailyEquity},
    native_futures::settlement::{self, ArchivedIncome},
    postgres,
};
use axum::extract::Query;
use chrono::NaiveDate;
use serde::Deserialize;
use std::{collections::BTreeSet, time::Duration};

const REFRESH_SECS: u64 = 15;
const NAV_RETRY_US: i64 = 60_000_000;
const NAV_RECHECK_US: i64 = 5 * NAV_RETRY_US;

/// Coverage of the Exec logs; both are append-only, so a later cut only adds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NavCut {
    at_us: i64,
    historical: bool,
}

impl NavCut {
    fn observed(snapshot: &reader::Snapshot) -> Option<Self> {
        if snapshot
            .replication
            .as_ref()
            .is_some_and(|state| state.last_error.is_some())
        {
            return None;
        }
        Some(Self {
            at_us: snapshot.through_us?,
            historical: snapshot.replication_stale
                || snapshot
                    .replication
                    .as_ref()
                    .is_some_and(|replica| !reader::replica_caught_up(replica)),
        })
    }

    fn accepts(self, previous: Self) -> bool {
        self.historical == previous.historical && self.at_us >= previous.at_us
    }

    fn can_reuse(self, previous: Self) -> bool {
        self.accepts(previous)
            && (self.at_us == previous.at_us
                || (!self.historical && self.at_us / 60_000_000 == previous.at_us / 60_000_000))
    }
}

#[derive(Clone)]
struct CachedNav {
    cut: NavCut,
    anchor_fingerprint: String,
    report: Option<Arc<nav::Report>>,
    retry_at_us: Option<i64>,
}

impl CachedNav {
    fn reusable(&self, cut: NavCut, fingerprint: &str, now: i64) -> bool {
        cut.can_reuse(self.cut)
            && self.anchor_fingerprint == fingerprint
            && self.retry_at_us.is_none_or(|retry| now < retry)
    }
}

/// Account inventory replayed from the latest NAV anchor and the trade log.
#[derive(Clone, Debug, PartialEq)]
struct Holdings {
    cut: NavCut,
    anchor_us: i64,
    rows: BTreeMap<nav::Market, (i64, i64)>,
    valuation: Option<PositionValue>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct PositionValue {
    at_us: i64,
    long: f64,
    short: f64,
}

#[derive(Clone, Default)]
pub(super) struct Sample {
    pub(super) snapshot: Option<Arc<reader::Snapshot>>,
    attempted_at_us: Option<i64>,
    collection: Option<&'static str>,
    collection_reason: Option<&'static str>,
    failed: bool,
    holdings: Option<Holdings>,
    nav_cut: Option<NavCut>,
    nav: Option<CachedNav>,
    /// Latest validated broker funds relay; kept when a later query fails.
    funds: Option<funds::Observation>,
    /// First broker observation witnessed for the current trading day.
    funds_day_start: Option<(String, i64)>,
    /// Trading day and query time of the last persisted daily observation.
    funds_saved: Option<(String, i64)>,
}
impl Sample {
    pub(super) fn collection(&self) -> &'static str {
        self.collection.unwrap_or("loading")
    }

    fn position(&self) -> Option<PositionDisplay<'_>> {
        let holdings = self.holdings.as_ref()?;
        let reason = if self.collection() != "live" {
            self.collection_reason.or(Some("当前未能核验持仓"))
        } else if holdings.cut.historical || self.nav_cut != Some(holdings.cut) {
            Some("持仓为最近一次已同步执行记录的回放结果")
        } else {
            None
        };
        Some(PositionDisplay { holdings, reason })
    }

    // Use actual broker trading-day observations on both sides of the mark,
    // including across night sessions, before attaching it to a dated equity row.
    fn daily_value(&self, funds: &BrokerFunds) -> Option<PositionValue> {
        let value = self.holdings.as_ref()?.valuation?;
        let (day, start) = self.funds_day_start.as_ref()?;
        (day == &funds.trading_day && (*start..=funds.observed_us).contains(&value.at_us))
            .then_some(value)
    }

    fn position_reason(&self, position: Option<PositionDisplay<'_>>) -> Option<&'static str> {
        match position {
            Some(position) => position.reason,
            None => Some(
                self.collection_reason
                    .unwrap_or("尚无原生净值起始快照，无法由执行记录回放持仓"),
            ),
        }
    }
}

#[derive(Clone, Copy)]
struct PositionDisplay<'a> {
    holdings: &'a Holdings,
    reason: Option<&'static str>,
}

impl PositionDisplay<'_> {
    fn status(self) -> &'static str {
        if self.reason.is_some() {
            "historical"
        } else {
            "live"
        }
    }
    fn count(self) -> usize {
        self.holdings.rows.len()
    }
}

pub struct Observations(BTreeMap<String, watch::Sender<Sample>>);

impl Observations {
    pub(in super::super) fn new(config: &Config) -> Self {
        Self(
            config
                .sources
                .iter()
                .filter(|s| s.enabled)
                .map(|s| (s.id.clone(), watch::channel(Sample::default()).0))
                .collect(),
        )
    }

    pub(super) fn sample(&self, id: &str) -> Sample {
        self.0[id].borrow().clone()
    }
}

pub(in super::super) fn start_observing(service: &Service) {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .expect("native funds HTTP client");
    for (id, updates) in &service.overview.0 {
        if super::super::netting::is_paper(service, id) {
            // No execution store, broker funds or holdings replay to observe.
            updates.send_replace(Sample {
                collection: Some("live"),
                collection_reason: Some("模拟账户：净值由 Manager 按策略组理论 TWAP/VWAP 模拟"),
                ..Default::default()
            });
            continue;
        }
        let service = service.clone();
        let id = id.clone();
        let updates = updates.clone();
        let client = client.clone();
        let mut shutdown = service.plan_shutdown.subscribe();
        tokio::spawn(async move {
            loop {
                let result = read_snapshot(&service, &id).await;
                let attempted_at_us = crate::native_futures::now_us();
                let mut sample = observation(updates.borrow().clone(), result, attempted_at_us);
                updates.send_replace(sample.clone());
                let budget = Duration::from_secs(REFRESH_SECS);
                let (holdings, nav, broker) = tokio::join!(
                    tokio::time::timeout(budget, holdings(&service, &id, &sample)),
                    refresh_cumulative_nav(&service, &id, &sample, budget),
                    broker_funds(&service, &client, &id)
                );
                if let Ok(Some(holdings)) = holdings {
                    sample.holdings = Some(holdings);
                }
                sample.nav = nav;
                if let Some(broker) = broker {
                    if let Some(account) = &broker.account
                        && sample
                            .funds_day_start
                            .as_ref()
                            .is_none_or(|(day, _)| day != &account.trading_day)
                    {
                        let saved = saved_equity(&service, &id).await;
                        let start = saved
                            .last()
                            .filter(|row| row.funds.trading_day == account.trading_day)
                            .map_or(account.observed_us, |row| {
                                row.positions_at_us
                                    .unwrap_or(row.funds.observed_us)
                                    .min(row.funds.observed_us)
                                    .min(account.observed_us)
                            });
                        sample.funds_day_start = Some((account.trading_day.clone(), start));
                    }
                    sample.funds = Some(broker);
                }
                save_funds(&service, &id, &mut sample).await;
                updates.send_replace(sample);
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(REFRESH_SECS)) => {},
                    _ = shutdown.changed() => break,
                }
            }
        });
    }
}

/// Broker funds exist only for replica sources whose exporter relays them.
async fn broker_funds(
    s: &Service,
    client: &reqwest::Client,
    id: &str,
) -> Option<funds::Observation> {
    let source = s
        .config
        .sources
        .iter()
        .find(|source| source.id == id && source.sync.is_some())?;
    match crate::native_futures::sync::account_funds(client, source).await {
        Ok(observation) => observation,
        Err(error) => {
            tracing::warn!(source_id=%id,error=?error,"native broker funds unavailable");
            None
        }
    }
}

const SAVE_EVERY_US: i64 = 60_000_000;

/// Persists the latest observation of each trading day: at most once a minute
/// while live, and immediately once the counter stops answering so the final
/// observation of the day is kept.
async fn save_funds(s: &Service, id: &str, sample: &mut Sample) {
    let now = crate::native_futures::now_us();
    let Some(observation) = sample.funds.as_ref() else {
        return;
    };
    let Some(account) = observation.account.as_ref() else {
        return;
    };
    let due = match &sample.funds_saved {
        None => true,
        Some((day, at)) => {
            account.observed_us > *at
                && (*day != account.trading_day
                    || account.observed_us - at >= SAVE_EVERY_US
                    || observation.historical_reason(now).is_some())
        }
    };
    if !due {
        return;
    }
    let valuation = sample.daily_value(account);
    let row = DailyEquity {
        source_id: id.into(),
        funds: account.clone(),
        long_notional: valuation.map(|v| v.long),
        short_notional: valuation.map(|v| v.short),
        positions_at_us: valuation.map(|v| v.at_us),
    };
    match funds::store::upsert(&s.pool, &row).await {
        Ok(()) => sample.funds_saved = Some((account.trading_day.clone(), account.observed_us)),
        Err(error) => tracing::warn!(source_id=%id,error=?error,"native daily equity not saved"),
    }
}

fn observation(previous: Sample, result: Result<reader::Snapshot, ApiError>, now: i64) -> Sample {
    let mut sample = Sample {
        attempted_at_us: Some(now),
        ..previous
    };
    let snapshot = match result {
        Ok(snapshot) => snapshot,
        Err(error) => {
            sample.failed = error.0 != StatusCode::SERVICE_UNAVAILABLE;
            let (status, reason) = if sample.failed {
                ("unavailable", "执行记录读取失败")
            } else {
                ("loading", "副本正在初始化或提交同步")
            };
            sample.collection = Some(status);
            sample.collection_reason = Some(reason);
            sample.nav_cut = None;
            sample.nav = None;
            return sample;
        }
    };
    sample.failed = snapshot
        .replication
        .as_ref()
        .is_some_and(|s| s.last_error.is_some());
    let (status, reason) = collection(&snapshot);
    sample.collection = Some(status);
    sample.collection_reason = reason;
    sample.nav_cut = NavCut::observed(&snapshot);
    sample.nav = sample
        .nav
        .filter(|entry| sample.nav_cut.is_some_and(|cut| cut.can_reuse(entry.cut)));
    sample.snapshot = Some(Arc::new(snapshot));
    sample
}

fn collection(snapshot: &reader::Snapshot) -> (&'static str, Option<&'static str>) {
    if let Some(replica) = &snapshot.replication {
        if replica.last_error.is_some() {
            return ("stale", Some("远端副本同步失败"));
        }
        if snapshot.replication_stale {
            return ("stale", Some("远端副本同步逾期"));
        }
        if !reader::replica_caught_up(replica) {
            return ("loading", Some("执行记录正在同步"));
        }
    }
    ("live", None)
}

/// Replays the latest anchor's inventory with the factual fills after it.
async fn holdings(s: &Service, id: &str, sample: &Sample) -> Option<Holdings> {
    let cut = sample.nav_cut?;
    let anchor = nav::store::load(&s.pool, id, cut.at_us).await.ok()??;
    if let Some(previous) = sample.holdings.as_ref().filter(|h| {
        h.cut == cut
            && h.anchor_us == anchor.snapshot_us
            && h.valuation.is_some_and(|v| v.at_us == cut.at_us)
    }) {
        return Some(previous.clone());
    }
    let read = anchor.clone();
    let histories = s.histories.clone();
    let (fills, rows) = with_nav_source(s, id, move |source, db, through| {
        anyhow::ensure!(through >= cut.at_us, "执行记录覆盖已变更");
        let mut fills = nav::source::fills(source, db, &read, cut.at_us)?;
        if let Some(history) = histories.get(&read.source_id).filter(|h| h.matches(&read)) {
            history.replay(&read, &mut fills, read.snapshot_us, cut.at_us)?;
        }
        let rows = nav::inventory(&read, &fills, cut.at_us)?;
        Ok((fills, rows))
    })
    .await
    .ok()?
    .ok()?;
    let valuation = value_holdings(s, &anchor, &fills, &rows, cut.at_us)
        .await
        .ok();
    Some(Holdings {
        cut,
        anchor_us: anchor.snapshot_us,
        rows,
        valuation,
    })
}

// A close after the price watermark can bring a previously held contract back
// into the valuation. Load its marks and replay again if its watermark is earlier.
async fn value_holdings(
    s: &Service,
    anchor: &nav::Anchor,
    fills: &[nav::Fill],
    current: &BTreeMap<nav::Market, (i64, i64)>,
    mut at_us: i64,
) -> anyhow::Result<PositionValue> {
    let mut prices = BTreeMap::new();
    let mut rows = std::borrow::Cow::Borrowed(current);
    loop {
        let missing = rows
            .keys()
            .filter(|m| !prices.contains_key(*m))
            .cloned()
            .collect();
        prices
            .extend(nav::service::prices(s.market_data.as_deref(), &missing, at_us, at_us).await?);
        let covered = nav::service::covered_end(&prices, at_us);
        if covered == at_us {
            let (mut long, mut short) = (0., 0.);
            for (market, &(buy, sell)) in rows.iter() {
                let p = &prices[market];
                let value = p.mark(at_us)? * p.multiplier;
                long += buy as f64 * value;
                short += sell as f64 * value;
            }
            let (long, short) = finite_notionals(long, short).context("持仓估值超出范围")?;
            return Ok(PositionValue { at_us, long, short });
        }
        anyhow::ensure!(covered >= anchor.snapshot_us, "行情尚未覆盖持仓快照");
        at_us = covered;
        rows = std::borrow::Cow::Owned(nav::inventory(anchor, fills, at_us)?);
    }
}

fn finite_notionals(long: f64, short: f64) -> Option<(f64, f64)> {
    (long.is_finite() && short.is_finite()).then_some((long, short))
}

async fn nav_fingerprint(s: &Service, id: &str, anchor: &nav::Anchor) -> anyhow::Result<String> {
    let mut value = crate::native_futures::netting::fingerprint(anchor)?;
    if s.config.settlement_writers_hash.contains_key(id) {
        let row: (i64, Option<i64>) = sqlx::query_as(
            "SELECT count(*), max(queried_us) FROM cn_futures_settlements WHERE source_id=$1",
        )
        .bind(id)
        .fetch_one(&s.pool)
        .await?;
        value.push_str(&format!("/{}-{}", row.0, row.1.unwrap_or_default()));
    }
    Ok(value)
}

async fn refresh_cumulative_nav(
    s: &Service,
    id: &str,
    sample: &Sample,
    budget: Duration,
) -> Option<CachedNav> {
    let cut = sample.nav_cut?;
    let anchor = nav::store::first(&s.pool, id).await.ok()??;
    let anchor_fingerprint = nav_fingerprint(s, id, &anchor).await.ok()?;
    let now = crate::native_futures::now_us();
    if let Some(entry) = sample
        .nav
        .as_ref()
        .filter(|entry| entry.reusable(cut, &anchor_fingerprint, now))
    {
        return Some(entry.clone());
    }
    let report = tokio::time::timeout(budget, cumulative_nav(s, id, &anchor, cut))
        .await
        .ok()
        .flatten();
    let delay = match report.as_ref() {
        None => Some(NAV_RETRY_US),
        Some(r) if r.fees.missing_count > 0 => Some(NAV_RETRY_US),
        Some(r) if r.end_us / 1000 < cut.at_us / 1000 || r.fees.estimated_count > 0 => {
            Some(NAV_RECHECK_US)
        }
        Some(_) => None,
    };
    let retry = delay.map(|delay| crate::native_futures::now_us() + delay);
    Some(CachedNav {
        cut,
        anchor_fingerprint,
        report: report.map(Arc::new),
        retry_at_us: retry,
    })
}

async fn cumulative_nav(
    s: &Service,
    id: &str,
    anchor: &nav::Anchor,
    cut: NavCut,
) -> Option<nav::Report> {
    let start = s.account_start(anchor);
    let start_ms = start / 1000 + i64::from(start % 1000 != 0);
    let end_ms = cut.at_us / 1000;
    if end_ms <= start_ms || (end_ms - start_ms) * 1000 > nav::MAX_WINDOW_US {
        return None;
    }
    let request = |end_ms| {
        nav_report(
            s,
            id,
            NavQuery {
                start_ms,
                end_ms,
                max_points: Some(2),
            },
        )
    };
    let mut report = request(end_ms).await.ok()?;
    // Retain the last covered monitor interval when the final partial
    // interval lacks finalized marks or complete fees.
    let step_ms = timeline::MONITOR_STEP_US / 1000;
    let closed_ms = end_ms.div_euclid(step_ms) * step_ms;
    if cut.historical
        && closed_ms > start_ms
        && closed_ms < end_ms
        && (!report.ready || report.fees.missing_count > 0)
        && let Ok(closed) = request(closed_ms).await
        && closed.ready
        && (!report.ready || closed.fees.missing_count == 0)
    {
        report = closed;
    }
    if !report.ready || report.snapshot_us != Some(start) {
        return None;
    }
    // The async valuation may overlap a replica commit or source replacement.
    // Publish totals only for the same coverage state that requested them.
    let after = read_snapshot(s, id).await.ok()?;
    NavCut::observed(&after)
        .is_some_and(|latest| latest.accepts(cut))
        .then_some(report)
}

pub(super) async fn health(
    State(s): State<Service>,
    Extension(access): Extension<Arc<SourceAccess>>,
) -> ApiResult {
    let samples: Vec<_> = visible(&s, &access)
        .map(|src| s.overview.sample(&src.id))
        .collect();
    let healthy = samples.iter().all(|sample| sample.collection() == "live");
    let loading = samples
        .iter()
        .all(|sample| sample.collection() == "loading");
    body(json!({
        "status": if healthy { "ok" } else if loading { "loading" } else { "degraded" },
        "source_count": samples.len(), "generated_at_us": crate::native_futures::now_us(),
        "last_attempt_at_us": samples.iter().filter_map(|sample| sample.attempted_at_us).max(),
        "refresh_interval_secs": REFRESH_SECS,
        "last_refresh_error": samples.iter().any(|sample| sample.failed).then_some("部分账户执行记录暂不可读"),
    }))
}

#[derive(Deserialize)]
pub(super) struct OverviewQuery {
    date: Option<String>,
}

fn anchor_notionals(anchor: &nav::Anchor) -> Option<(f64, f64)> {
    let (mut long, mut short) = (0.0, 0.0);
    for position in &anchor.positions {
        let value = position.today.checked_add(position.yesterday)? as f64
            * position.reference_price
            * position.contract_multiplier;
        match position.side {
            nav::Side::Buy => long += value,
            nav::Side::Sell => short += value,
        }
    }
    finite_notionals(long, short)
}

/// The funds shown for "now": the live relay, else the latest saved day.
#[derive(Clone)]
struct CurrentFunds {
    funds: BrokerFunds,
    reason: Option<&'static str>,
}
impl CurrentFunds {
    fn status(&self) -> &'static str {
        if self.reason.is_some() {
            "historical"
        } else {
            "live"
        }
    }
}

fn current_funds(sample: &Sample, saved: &[DailyEquity], now_us: i64) -> Option<CurrentFunds> {
    if let Some(observation) = &sample.funds
        && let Some(account) = &observation.account
        && saved
            .last()
            .is_none_or(|row| account.observed_us >= row.funds.observed_us)
    {
        return Some(CurrentFunds {
            funds: account.clone(),
            reason: observation.historical_reason(now_us),
        });
    }
    saved.last().map(|row| CurrentFunds {
        funds: row.funds.clone(),
        reason: Some("未取得柜台实时资金，显示最近一次保存的观察"),
    })
}

/// Saved trading days with the current observation replacing its own day.
fn with_current(mut rows: Vec<DailyEquity>, current: Option<DailyEquity>) -> Vec<DailyEquity> {
    let Some(current) = current else {
        return rows;
    };
    match rows.last_mut() {
        Some(last) if last.funds.trading_day == current.funds.trading_day => {
            if current.funds.observed_us >= last.funds.observed_us {
                let mut current = current;
                if last.positions_at_us > current.positions_at_us {
                    current.long_notional = last.long_notional;
                    current.short_notional = last.short_notional;
                    current.positions_at_us = last.positions_at_us;
                }
                *last = current;
            }
        }
        Some(last) if last.funds.trading_day > current.funds.trading_day => {}
        _ => rows.push(current),
    }
    rows
}

fn apply_funds(row: &mut OverviewRow, funds: &BrokerFunds, drawdown: Option<f64>) {
    row.date_ms = Some(funds.observed_us / 1000);
    row.yesterday_equity = Some(funds.pre_balance);
    row.equity = Some(funds.balance);
    row.today_profit = Some(funds.profit());
    row.profit_percent = funds.profit_percent();
    row.margin = Some(funds.curr_margin);
    row.margin_kind = Some("initial".into());
    row.margin_percent = funds.margin_percent();
    row.long_leverage = funds.leverage(row.long_position);
    row.short_leverage = funds.leverage(row.short_position);
    row.max_drawdown_15d_percent = drawdown;
}

fn dashed(trading_day: &str) -> Option<String> {
    funds::day(trading_day).map(|day| day.to_string())
}

/// Saved daily equity, or none until the explicit schema maintenance ran.
async fn saved_equity(s: &Service, id: &str) -> Vec<DailyEquity> {
    funds::store::list(&s.pool, id)
        .await
        .inspect_err(
            |error| tracing::warn!(source_id=%id,error=?error,"native daily equity unavailable"),
        )
        .unwrap_or_default()
}

#[derive(Serialize)]
struct NativeOverviewRow {
    #[serde(flatten)]
    row: OverviewRow,
    quote_currency: &'static str,
    collection_status_reason: Option<&'static str>,
    position_status: Option<&'static str>,
    position_as_of_ms: Option<i64>,
    position_historical_reason: Option<&'static str>,
    funds_status: Option<&'static str>,
    funds_as_of_ms: Option<i64>,
    funds_historical_reason: Option<&'static str>,
    funds_trading_day: Option<String>,
    settlement_archive: Option<ArchivedIncome>,
    settlement_interest_cny: Option<f64>,
    settlement_fee_rebate_cny: Option<f64>,
}

/// Dates are native trading days: a night session belongs to the next day,
/// and yesterday's equity is the broker's settled previous-day equity.
pub(super) async fn overview(
    State(s): State<Service>,
    Extension(access): Extension<Arc<SourceAccess>>,
    Query(query): Query<OverviewQuery>,
) -> ApiResult {
    let selected_day = query
        .date
        .as_deref()
        .filter(|date| !date.is_empty())
        .map(|date| NaiveDate::parse_from_str(date, "%Y-%m-%d"))
        .transpose()
        .map_err(|_| bad("日期须为 YYYY-MM-DD"))?
        .map(|day| day.format("%Y%m%d").to_string());
    let aliases = postgres::load_source_aliases(&s.pool).await?;
    let now_us = crate::native_futures::now_us();
    let now_ms = now_us / 1000;
    let mut accounts = Vec::new();
    let mut dates = BTreeSet::new();
    for source in visible(&s, &access) {
        let sample = s.overview.sample(&source.id);
        let position = sample.position();
        let anchors = s.account_anchors(&source.id).await?;
        let saved = saved_equity(&s, &source.id).await;
        let settled = if s.config.settlement_writers_hash.contains_key(&source.id) {
            crate::native_futures::settlement::daily_summaries(&s.pool, &source.id).await?
        } else {
            Vec::new()
        };
        dates.extend(settled.iter().filter_map(|r| dashed(&r.trading_day)));
        let current = current_funds(&sample, &saved, now_us);
        let live_value = position.and_then(|obs| obs.holdings.valuation);
        let days = with_current(
            saved,
            current.as_ref().map(|current| {
                let valuation = sample.daily_value(&current.funds);
                DailyEquity {
                    source_id: source.id.clone(),
                    funds: current.funds.clone(),
                    long_notional: valuation.map(|v| v.long),
                    short_notional: valuation.map(|v| v.short),
                    positions_at_us: valuation.map(|v| v.at_us),
                }
            }),
        );
        dates.extend(anchors.iter().filter_map(|a| dashed(&a.trading_day)));
        dates.extend(days.iter().filter_map(|d| dashed(&d.funds.trading_day)));
        let mut row = OverviewRow {
            source_id: source.id.clone(),
            account: aliases.get(&source.id).unwrap_or(&source.account).clone(),
            venue: source.adapter.clone(),
            account_kind: "cta".into(),
            queried_at_ms: sample.attempted_at_us.map_or(now_ms, |at| at / 1000),
            history_start_ms: anchors.last().map(|anchor| anchor.snapshot_us / 1000),
            ..Default::default()
        };
        let mut native = NativeOverviewRow {
            row: OverviewRow::default(),
            quote_currency: "CNY",
            collection_status_reason: None,
            position_status: None,
            position_as_of_ms: None,
            position_historical_reason: None,
            funds_status: None,
            funds_as_of_ms: None,
            funds_historical_reason: None,
            funds_trading_day: None,
            settlement_archive: settlement::archived_income(&settled, selected_day.as_deref()),
            settlement_interest_cny: None,
            settlement_fee_rebate_cny: None,
        };
        if let Some(day) = &selected_day {
            row.queried_at_ms = now_ms;
            let through = days.partition_point(|d| d.funds.trading_day <= *day);
            let daily = days[..through]
                .last()
                .filter(|d| d.funds.trading_day == *day);
            let anchor = anchors.iter().find(|a| a.trading_day == *day);
            let statement_for_day = settled.iter().find(|r| r.trading_day == *day);
            let (notionals, at) = match (daily, anchor, statement_for_day) {
                (Some(d), _, _) if d.positions_at_us.is_some() => {
                    (d.long_notional.zip(d.short_notional), d.positions_at_us)
                }
                (_, Some(anchor), _) => (anchor_notionals(anchor), Some(anchor.snapshot_us)),
                (_, _, Some(receipt)) => {
                    let at = receipt.posting_us()?;
                    let report = nav_report(
                        &s,
                        &source.id,
                        NavQuery {
                            start_ms: at / 1000,
                            end_ms: at / 1000,
                            max_points: Some(2),
                        },
                    )
                    .await
                    .ok()
                    .filter(|r| r.ready && r.end_us == at);
                    let amounts = report.and_then(|r| {
                        finite_notionals(
                            r.markets.iter().map(|m| m.long_value_cny).sum(),
                            r.markets.iter().map(|m| m.short_value_cny).sum(),
                        )
                    });
                    (amounts, amounts.map(|_| at))
                }
                _ => (None, None),
            };
            if let Some((long, short)) = notionals {
                row.long_position = Some(long);
                row.short_position = Some(short);
                row.net_position = Some(long - short);
            }
            row.date_ms = at.map(|at| at / 1000);
            if let Some(d) = daily {
                apply_funds(&mut row, &d.funds, funds::drawdown(&days[..through]));
                native.funds_status = Some("historical");
                native.funds_as_of_ms = Some(d.funds.observed_us / 1000);
                native.funds_historical_reason = Some("所选交易日最后一次柜台资金观察");
                native.funds_trading_day = Some(d.funds.trading_day.clone());
            }
            let found = daily.is_some() || at.is_some();
            row.collection_status = Some(if found { "historical" } else { "unavailable" }.into());
            native.position_status = at.map(|_| "historical");
            native.position_as_of_ms = at.map(|at| at / 1000);
            native.position_historical_reason = Some(if at.is_some() {
                "所选交易日的持仓观测"
            } else {
                "所选交易日没有可验证的持仓"
            });
        } else {
            let stored = days.last().and_then(|d| {
                Some(PositionValue {
                    at_us: d.positions_at_us?,
                    long: d.long_notional?,
                    short: d.short_notional?,
                })
            });
            let value = live_value.into_iter().chain(stored).max_by_key(|v| v.at_us);
            if let Some(v) = value {
                row.long_position = Some(v.long);
                row.short_position = Some(v.short);
                row.net_position = Some(v.long - v.short);
            }
            row.date_ms = value.map(|v| v.at_us / 1000);
            if let Some(current) = &current {
                apply_funds(&mut row, &current.funds, funds::drawdown(&days));
                native.funds_status = Some(current.status());
                native.funds_as_of_ms = Some(current.funds.observed_us / 1000);
                native.funds_historical_reason = current.reason;
                native.funds_trading_day = Some(current.funds.trading_day.clone());
            }
            row.collection_status = Some(sample.collection().into());
            native.collection_status_reason = sample.collection_reason;
            native.position_as_of_ms = value.map(|v| v.at_us / 1000);
            native.position_historical_reason = match (value, position) {
                (Some(v), Some(p)) if p.holdings.cut.at_us == v.at_us => p.reason,
                (Some(_), _) => Some("最近一次持仓与已完成分钟行情的共同估值时刻"),
                (None, _) => Some(
                    sample
                        .position_reason(position)
                        .unwrap_or("缺少持仓估值行情"),
                ),
            };
            native.position_status = value.map(|_| {
                if native.position_historical_reason.is_some() {
                    "historical"
                } else {
                    "live"
                }
            });
        }
        let statement = match &selected_day {
            Some(day) => settled.iter().find(|r| r.trading_day == *day),
            None => settled.last().filter(|r| {
                current
                    .as_ref()
                    .is_none_or(|c| r.trading_day >= c.funds.trading_day)
            }),
        };
        if let Some(r) = statement {
            use crate::native_futures::settlement::{cny, drawdown};
            let through = settled.partition_point(|d| d.trading_day <= r.trading_day);
            let as_of = r.posting_us()? / 1000;
            row.date_ms = Some(as_of);
            row.yesterday_equity = Some(cny(r.amounts.opening));
            row.equity = Some(cny(r.amounts.equity));
            row.today_profit = r.profit();
            row.profit_percent = row
                .today_profit
                .filter(|_| r.amounts.opening > 0)
                .map(|v| v / cny(r.amounts.opening) * 100.);
            row.margin = Some(cny(r.amounts.margin));
            row.margin_kind = Some("initial".into());
            row.margin_percent = (r.amounts.equity > 0)
                .then(|| r.amounts.margin as f64 / r.amounts.equity as f64 * 100.);
            row.long_leverage = row
                .long_position
                .filter(|_| r.amounts.equity > 0)
                .map(|v| v / cny(r.amounts.equity));
            row.short_leverage = row
                .short_position
                .filter(|_| r.amounts.equity > 0)
                .map(|v| v / cny(r.amounts.equity));
            row.max_drawdown_15d_percent = drawdown(&settled[..through], None);
            row.collection_status = Some("historical".into());
            native.funds_as_of_ms = Some(as_of);
            native.funds_status = Some("historical");
            native.funds_trading_day = Some(r.trading_day.clone());
            native.funds_historical_reason = Some("柜台日终结算单");
            native.settlement_interest_cny = Some(cny(
                r.net_transfer(crate::native_futures::settlement::Kind::Interest)
            ));
            native.settlement_fee_rebate_cny = Some(cny(
                r.net_transfer(crate::native_futures::settlement::Kind::FeeRebate)
            ));
        } else if selected_day.is_none()
            && !settled.is_empty()
            && let Some(current) = &current
        {
            let through = settled.partition_point(|r| r.trading_day < current.funds.trading_day);
            row.max_drawdown_15d_percent = crate::native_futures::settlement::drawdown(
                &settled[..through],
                Some(&current.funds),
            );
        }
        native.row = row;
        accounts.push(native);
    }
    let loading = !accounts.is_empty()
        && accounts
            .iter()
            .all(|row| row.row.collection_status.as_deref() == Some("loading"));
    body(json!({
        "loading": loading,
        "accounts": accounts,
        "dates": dates.into_iter().rev().collect::<Vec<_>>(),
        "generated_at_ms": now_ms,
        "alerts": OverviewAlertSettings::default(),
        "external_status": [],
    }))
}

pub(super) async fn dashboard(
    State(s): State<Service>,
    Extension(access): Extension<Arc<SourceAccess>>,
    Extension(user): Extension<AuthUser>,
) -> ApiResult {
    let aliases = postgres::load_source_aliases(&s.pool).await?;
    let scope = catalog::Scope::load(&s, &access, &user).await?;
    let now = crate::native_futures::now_us();
    let mut accounts = Vec::new();
    let mut reports = Vec::new();
    for source in visible(&s, &access) {
        let id = &source.id;
        let sample = s.overview.sample(id);
        let observed = sample.snapshot.as_deref();
        let account = aliases.get(id).unwrap_or(&source.account);
        let anchor = nav::store::first(&s.pool, id).await?;
        let history = anchor.as_ref().and_then(|a| s.account_history(a));
        let opening = history.map(|h| &h.opening).or(anchor.as_ref());
        let first_anchor_us = opening.map(|a| a.snapshot_us);
        let can_configure = access.configure.contains(id);
        let position = sample.position();
        let current_position_count = position
            .filter(|obs| obs.reason.is_none())
            .map(PositionDisplay::count);
        let recent_position_count = position
            .filter(|obs| obs.reason.is_some())
            .map(PositionDisplay::count);
        let position_reason = sample.position_reason(position);
        let settlement_archive = if s.config.settlement_writers_hash.contains_key(id) {
            settlement::archived_income(&settlement::daily_summaries(&s.pool, id).await?, None)
        } else {
            None
        };
        let saved = saved_equity(&s, id).await;
        let funds = current_funds(&sample, &saved, now);
        let portfolio = crate::native_futures::netting::store::load(&s.pool, id).await?;
        let paper = source.is_paper();
        // A paper account's NAV starts at its strategy ledger.
        let first_anchor_us = first_anchor_us.or_else(|| {
            portfolio
                .as_ref()
                .filter(|_| paper)
                .map(|p| p.anchor.snapshot_us)
        });
        let strategy_anchor = portfolio
            .filter(|p| p.targets.keys().all(|name| scope.can_view(name)))
            .map(|p| p.anchor.snapshot_us);
        let anchor_fingerprint = match &anchor {
            Some(a) => Some(nav_fingerprint(&s, id, a).await?),
            None => None,
        };
        let cached = sample.nav.as_ref().filter(|entry| {
            sample.nav_cut.is_some_and(|cut| cut.can_reuse(entry.cut))
                && Some(entry.anchor_fingerprint.as_str()) == anchor_fingerprint.as_deref()
        });
        let report = cached.and_then(|entry| entry.report.as_deref());
        let summary = report.and_then(|r| r.summary.as_ref());
        let nav_as_of = summary.map(|point| point.timestamp_us);
        let nav_is_historical = cached.zip(nav_as_of).is_some_and(|(entry, as_of)| {
            entry.cut.historical || as_of / 1000 < entry.cut.at_us / 1000
        });
        let fees = report.map(|r| &r.fees);
        let last_fill = observed
            .and_then(|snapshot| snapshot.fills.first())
            .map(|fill| fill.received_us);
        let first_fill = history
            .and_then(|h| h.fills.first())
            .map(|f| f.received_us)
            .or_else(|| {
                observed
                    .filter(|snapshot| snapshot.fills.len() == snapshot.total_fills)
                    .and_then(|snapshot| snapshot.fills.last())
                    .map(|fill| fill.received_us)
            });
        // Account configure grants govern aliases and access lists. The
        // domestic allocator uses its own native execution plan interface.
        accounts.push(json!({
            "source_id": id, "account": account, "venue": source.adapter, "enabled": true,
            "kind": if paper { "paper" } else { "exec" },
            "gateway_prefix": null, "configurable": false, "target_proxy_enabled": false,
            "execution_monitor_url": s.config.execution_monitor_urls.get(id),
            "access_level": if can_configure { "configure" } else { "view" },
            "can_edit_alias": can_configure, "display_alias": aliases.get(id),
            "open_position_symbol_count": current_position_count,
            "settlement_archive": settlement_archive,
            "recent_position_symbol_count": recent_position_count,
            "position_status": position.map(PositionDisplay::status),
            "position_observed_ts_us": position.map(|obs| obs.holdings.cut.at_us),
            "position_historical_reason": position_reason,
            "account_pnl_start_ts_us": first_anchor_us,
            "strategy_pnl_start_ts_us": strategy_anchor,
            "account_pnl_only": strategy_anchor.is_none(),
            "live_equity_quote": funds.as_ref().map(|f| f.funds.balance),
            "live_equity_status": funds.as_ref().map_or("unavailable", |f| {
                if f.reason.is_some() { "stale" } else { "ok" }
            }),
            "account_funds": funds.as_ref().map(|f| json!({
                "source": if source.adapter == "yida" { "yida_extended_account" } else { "ctp_trading_account" },
                "status": f.status(), "historical_reason": f.reason,
                "observed_us": f.funds.observed_us, "trading_day": f.funds.trading_day,
                "currency": f.funds.currency, "available": f.funds.available,
                "previous_balance": f.funds.pre_balance,
                "trading_day_commission_cny": f.funds.commission,
            })),
            "quote_currency": "CNY", "collection_status": sample.collection(),
            "collection_status_reason": sample.collection_reason,
            "execution_observed_ts_us": observed.and_then(|snapshot| snapshot.last_record_us),
        }));
        reports.push(json!({
            "source_id": id, "account": account, "configured_venue": source.adapter,
            "estimated_fee_rate": null, "maker_fee_rate": null, "taker_fee_rate": null, "quote_fee_rates": {},
            "initial_position_snapshot_ts_us": first_anchor_us,
            "initial_position_count": opening.map(|anchor| anchor.positions.len()),
            "order_event_count": observed.map(|snapshot| snapshot.total_orders),
            "fill_count": observed.map(|snapshot| snapshot.total_fills + history.filter(|h| !h.restored_to_execution_store).map_or(0, |h| h.fills.len())),
            "volume_quote": fees.map(|f| f.volume_cny),
            "unknown_liquidity_fill_count": fees.map(|f| f.fill_count),
            "unknown_liquidity_volume_quote": fees.map(|f| f.volume_cny),
            "first_fill_ts_us": first_fill, "last_fill_ts_us": last_fill,
            "realized_pnl_before_fee_quote": summary.map(|point| point.realized_cny),
            "realized_pnl_after_fee_quote": summary.and_then(|point| {
                point.fees_cny.map(|fees| point.realized_cny - fees)
            }),
            "floating_pnl_quote": summary.map(|point| point.floating_cny),
            "estimated_trading_fee_quote": summary.and_then(|point| point.fees_cny),
            "nav_change_before_fee_quote": summary.map(|point| point.nav_before_fees_cny),
            "nav_change_after_fee_quote": summary.and_then(|point| point.nav_after_fees_cny),
            "nav_as_of_ts_us": nav_as_of, "nav_is_historical": nav_is_historical,
            "symbols": [],
        }));
    }
    body(json!({
        "generated_at_us": now, "generation_duration_ms": (crate::native_futures::now_us() - now) / 1000,
        "refresh_interval_secs": REFRESH_SECS, "accounts": accounts,
        "report": { "valuation": "native_lot_fifo_completed_minute_close", "source_count": reports.len(), "aggregate": { "symbols": [] }, "sources": reports },
    }))
}

#[cfg(test)]
mod tests;
