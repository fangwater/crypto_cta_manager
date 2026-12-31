//! Web server over imported accounts. Everything except the static page needs a
//! login; the only writes are this system's own users and settings.
use super::settings::{self, AccountSettings};
use super::{Account, accounts_dir, current, fees, funding, history, labels, load, session};
use crate::nav::{NavTimelineCache, NavTimelinePoint, NavTimelineRequest, NavTotals};
use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    extract::{Extension, Path as UrlPath, Query, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

const DAY_US: i64 = 86_400_000_000;
const MINUTE_US: i64 = 60_000_000;
const RELOAD_SECS: u64 = 60;

/// Closed one-minute candle closes, one file per symbol and UTC day, and the
/// funding rates next to them.
pub struct Marks {
    root: PathBuf,
    rates: funding::Rates,
    days: Mutex<HashMap<(String, i64), Option<Arc<Vec<f64>>>>>,
}

impl Marks {
    pub fn new(root: PathBuf) -> Self {
        Self {
            rates: funding::Rates::new(root.with_file_name("funding")),
            root,
            days: Mutex::default(),
        }
    }

    /// Exclusive end of the last UTC day downloaded for every required symbol.
    pub fn end_us(&self, source_id: &str) -> Result<Option<i64>> {
        let path = self.root.join("coverage").join(source_id);
        match fs::read_to_string(&path) {
            Ok(text) => Ok(Some(
                text.trim()
                    .parse()
                    .with_context(|| format!("invalid {}", path.display()))?,
            )),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Reads one series after another; the shared lock is taken once per day file.
    pub fn reader(&self) -> impl FnMut(&str, i16, i64) -> Result<Option<f64>> + '_ {
        let mut held: Option<(String, i64, Option<Arc<Vec<f64>>>)> = None;
        move |symbol, venue, open_us| {
            ensure!(venue == 1, "no offline prices for venue {venue}");
            let day = open_us.div_euclid(DAY_US);
            if !held
                .as_ref()
                .is_some_and(|(name, held_day, _)| *held_day == day && name == symbol)
            {
                held = Some((symbol.to_string(), day, self.day(symbol, day)?));
            }
            let closes = held.as_ref().and_then(|(_, _, closes)| closes.as_ref());
            let minute = (open_us.rem_euclid(DAY_US) / MINUTE_US) as usize;
            Ok(closes
                .map(|closes| closes[minute])
                .filter(|close| close.is_finite()))
        }
    }

    fn day(&self, symbol: &str, day: i64) -> Result<Option<Arc<Vec<f64>>>> {
        ensure!(
            !symbol.is_empty() && !symbol.contains(['/', '.']),
            "unsafe symbol"
        );
        let key = (symbol.to_string(), day);
        let lock = || self.days.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(closes) = lock().get(&key) {
            return Ok(closes.clone());
        }
        let closes = self.read_day(symbol, day)?.map(Arc::new);
        lock().insert(key, closes.clone());
        Ok(closes)
    }

    fn read_day(&self, symbol: &str, day: i64) -> Result<Option<Vec<f64>>> {
        let path = self.root.join(symbol).join(format!("{day}.f64"));
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        ensure!(bytes.len() == 1440 * 8, "invalid {}", path.display());
        Ok(Some(
            bytes
                .chunks_exact(8)
                .map(|b| f64::from_le_bytes(b.try_into().unwrap()))
                .collect(),
        ))
    }

    fn forget_missing(&self) {
        let mut days = self.days.lock().unwrap_or_else(|e| e.into_inner());
        days.retain(|_, closes| closes.is_some());
    }
}

struct Loaded {
    generation: PathBuf,
    account: Account,
    cache: NavTimelineCache,
    /// Exported trades before the opening snapshot.
    history: Option<(Account, NavTimelineCache)>,
    files_version: [Option<std::time::SystemTime>; 3],
}

impl Loaded {
    /// Earliest moment with data.
    fn first_ms(&self) -> Option<i64> {
        let own = &self.account;
        self.history
            .as_ref()
            .and_then(|(history, _)| history.meta.snapshot_ts_us)
            .or(own.meta.anchor().ok().flatten().map(|(ts, _)| ts))
            .or(own.totals.first_fill_us)
            .map(|us| us.div_euclid(1000))
    }
}

/// Changes whenever the account's history, fee schedule or roles are replaced.
fn files_version(data: &Path, id: &str) -> Result<[Option<std::time::SystemTime>; 3]> {
    let modified = |path: PathBuf| match fs::metadata(path) {
        Ok(file) => Ok(Some(file.modified()?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(anyhow::Error::from(error)),
    };
    Ok([
        modified(history::dir(data, id)?.join("account.json"))?,
        modified(fees::schedule_path(data, id)?)?,
        modified(super::roles::path(data, id)?)?,
    ])
}

/// A history is usable only up to the snapshot it was cut at.
fn load_history(
    data: &Path,
    id: &str,
    account: &Account,
) -> Result<Option<(Account, NavTimelineCache)>> {
    if files_version(data, id)?[0].is_none() {
        return Ok(None);
    }
    let (history, cache) = load(&history::dir(data, id)?)?;
    ensure!(
        history.totals.last_fill_us < account.cut()?.map(|(ts, _)| ts),
        "history overlaps the account's opening snapshot"
    );
    Ok(Some((history, cache)))
}

/// Accounts loaded at the same time.
const LOADERS: usize = 8;

/// Everything a finished curve depends on, then its range.
type Shown = (
    String,
    PathBuf,
    [Option<std::time::SystemTime>; 3],
    Option<std::time::SystemTime>,
    Option<i64>,
    i64,
);

/// Compressed responses kept; about six ranges of every account.
const SHOWN: usize = 512;

struct Offline {
    data: PathBuf,
    marks: Marks,
    sessions: session::Sessions,
    accounts: RwLock<BTreeMap<String, Arc<Loaded>>>,
    shown: crate::analysis::QueryCache<Shown, Vec<u8>>,
    labels: Option<sqlx::PgPool>,
}

impl Offline {
    fn new(data: &Path, labels: Option<sqlx::PgPool>) -> Self {
        Self {
            data: data.to_path_buf(),
            marks: Marks::new(data.join("marks")),
            sessions: Default::default(),
            accounts: RwLock::default(),
            shown: crate::analysis::QueryCache::new(SHOWN),
            labels,
        }
    }

    /// The gzipped JSON of one curve; equal requests are calculated once.
    fn curve(&self, loaded: &Loaded, start_us: Option<i64>, end_us: i64) -> Result<Arc<Vec<u8>>> {
        let key = (
            loaded.account.meta.source_id.clone(),
            loaded.generation.clone(),
            loaded.files_version,
            self.marks.rates.version(),
            start_us,
            end_us,
        );
        self.shown.get_or_compute(key, || {
            let history = loaded.history.as_ref();
            let history = history.map(|(account, cache)| (account, cache));
            let own = (&loaded.account, &loaded.cache);
            joined(own, history, &self.marks, start_us, end_us)
                .and_then(compact)
                // The cache keeps only the text of an error.
                .map_err(|error| anyhow::anyhow!("{error:#}"))
        })
    }

    /// Prepare the page's own ranges, so that opening an account is immediate.
    fn warm(&self) -> Result<()> {
        let loaded: Vec<_> = self.accounts.read().unwrap().values().cloned().collect();
        let settings = settings::load(&self.data)?;
        for days in [Some(30), None, Some(1), Some(7), Some(60), Some(90)] {
            for item in &loaded {
                let id = &item.account.meta.source_id;
                let Some(end) = end_us(&self.marks, &item.account)? else {
                    continue;
                };
                let configured = settings.accounts.get(id).and_then(|own| own.start_ms);
                let start = days.map(|days: i64| end - days * DAY_US);
                let start = start.max(configured.map(|ms| ms * 1000));
                if start.is_some_and(|start| start >= end) {
                    continue;
                }
                if let Err(error) = self.curve(item, start, end) {
                    tracing::warn!(source_id = id, ?days, ?error, "curve not prepared");
                }
            }
        }
        Ok(())
    }

    /// Load new generations; a broken one keeps the last good account.
    fn reload(&self) -> Result<()> {
        self.marks.forget_missing();
        let root = accounts_dir(&self.data);
        if !root.is_dir() {
            return Ok(());
        }
        let ids = fs::read_dir(root)?
            .filter_map(|entry| entry.map(|e| e.file_name().into_string().ok()).transpose())
            .collect::<std::io::Result<Vec<_>>>()?;
        // Plain threads: a store lock is held while loading, which a shared
        // compute pool must never wait on.
        let queue = Mutex::new(ids.into_iter());
        std::thread::scope(|scope| {
            for _ in 0..LOADERS {
                scope.spawn(|| {
                    loop {
                        let next = queue.lock().unwrap().next();
                        let Some(id) = next else { break };
                        if let Err(error) = self.reload_account(&id) {
                            tracing::error!(source_id = id, ?error, "account load failed");
                        }
                    }
                });
            }
        });
        Ok(())
    }

    fn reload_account(&self, id: &str) -> Result<()> {
        let Some(generation) = current(&self.data, id)? else {
            return Ok(());
        };
        let known = self.accounts.read().unwrap().get(id).cloned();
        let version = files_version(&self.data, id)?;
        if known.is_some_and(|loaded| {
            loaded.generation == generation && loaded.files_version == version
        }) {
            return Ok(());
        }
        let roles = super::roles::path(&self.data, id)?;
        let (mut account, cache) = super::load_with_roles(&generation, Some(&roles))?;
        account.fees = fees::scheduled(&self.data, &account.meta, &cache)?.map(Arc::new);
        let history = load_history(&self.data, id, &account)?;
        tracing::info!(
            source_id = id,
            fills = account.totals.fills,
            "account loaded"
        );
        let loaded = Arc::new(Loaded {
            generation,
            account,
            cache,
            history,
            files_version: version,
        });
        self.accounts.write().unwrap().insert(id.into(), loaded);
        Ok(())
    }
}

#[derive(Serialize)]
struct AccountRow {
    source_id: String,
    account: String,
    venue: String,
    exported_at_ms: i64,
    /// Where NAV starts: the configured hour, or the earliest data.
    start_ms: Option<i64>,
    data_start_ms: Option<i64>,
    sync_hours: u32,
    sync: Option<settings::SyncStatus>,
    next_sync_ms: Option<i64>,
    /// Before this, trades come from Binance's export and have no strategy.
    history_end_ms: Option<i64>,
    last_fill_ms: Option<i64>,
    /// Curves end here: the last minute with both fills and prices.
    end_ms: Option<i64>,
    fills: u64,
    /// Synced fills are charged by the rates of their time.
    fee_schedule: bool,
}

fn end_us(marks: &Marks, account: &Account) -> Result<Option<i64>> {
    Ok(marks
        .end_us(&account.meta.source_id)?
        .map(|end| end.min(account.meta.exported_at_us.div_euclid(MINUTE_US) * MINUTE_US)))
}

async fn accounts(State(state): State<Arc<Offline>>) -> Result<Json<Vec<AccountRow>>, Failure> {
    let loaded: Vec<_> = state.accounts.read().unwrap().values().cloned().collect();
    let settings = settings::load(&state.data)?;
    let mut rows = Vec::new();
    for item in loaded {
        let Account { meta, totals, .. } = &item.account;
        let end = end_us(&state.marks, &item.account)?;
        let history = item.history.as_ref().map(|(history, _)| history);
        let own = settings
            .accounts
            .get(&meta.source_id)
            .cloned()
            .unwrap_or_default();
        let sync = settings::sync_status(&state.data, &meta.source_id)?;
        let data_start_ms = item.first_ms();
        rows.push(AccountRow {
            source_id: meta.source_id.clone(),
            account: meta.account.clone(),
            venue: meta.venue.clone(),
            exported_at_ms: meta.exported_at_us / 1000,
            history_end_ms: match history {
                Some(_) => item.account.cut()?.map(|(ts, _)| ts / 1000),
                None => None,
            },
            start_ms: own.start_ms.or(data_start_ms),
            data_start_ms,
            sync_hours: own.hours(),
            sync,
            next_sync_ms: settings::next_sync_ms(&own, sync),
            last_fill_ms: totals.last_fill_us.map(|v| v / 1000),
            end_ms: end.map(|v| v / 1000),
            fills: totals.fills + history.map_or(0, |history| history.totals.fills),
            fee_schedule: item.account.fees.is_some(),
        });
    }
    Ok(Json(rows))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TimelineQuery {
    source_id: String,
    start_ms: Option<i64>,
    end_ms: Option<i64>,
}

/// `[ts_ms, before fee, after fee, realized, floating, fee, funding]`; NAV columns
/// exclude funding.
pub(super) type Point = [f64; 7];

#[derive(Serialize)]
pub(super) struct Series {
    pub name: String,
    summary: NavTotals,
    /// Estimated funding received (negative: paid), not part of `summary`.
    pub funding: f64,
    pub points: Vec<Point>,
}

#[derive(Serialize)]
pub struct Timeline {
    valuation: &'static str,
    start_ms: i64,
    end_ms: i64,
    summary: NavTotals,
    pub(super) funding: f64,
    /// Symbols with settlements whose rate is not known yet.
    pub(super) funding_missing: BTreeSet<String>,
    pub(super) points: Vec<Point>,
    pub(super) strategies: Vec<Series>,
    pub(super) symbols: Vec<Series>,
}

fn points(points: &[NavTimelinePoint]) -> Vec<Point> {
    points
        .iter()
        .map(|p| {
            [
                (p.ts_us / 1000) as f64,
                p.totals.nav_change_before_fee_quote,
                p.totals.nav_change_after_fee_quote,
                p.totals.realized_pnl_before_fee_quote,
                p.totals.floating_pnl_quote,
                p.totals.estimated_trading_fee_quote,
                0.0,
            ]
        })
        .collect()
}

pub fn timeline(
    cache: &NavTimelineCache,
    marks: &Marks,
    account: &Account,
    start_us: Option<i64>,
    end_us: i64,
    hourly: bool,
) -> Result<Timeline> {
    let request = NavTimelineRequest {
        start_ts_us: start_us,
        end_ts_us: end_us,
        selected_source_ids: vec![account.meta.source_id.clone()],
        selected_symbols: Vec::new(),
        max_points: 3_000,
        tick_interval_us: hourly.then_some(60 * MINUTE_US),
    };
    // Binance has no candles while a contract is suspended or on its delisting
    // day. Old exported trades span such halts, so the last close stands in.
    let carried = if account.meta.db_identity == history::IDENTITY {
        2 * 1440
    } else {
        0
    };
    let mut report = cache.rebuild_from_minute_reader_parallel(request, true, || {
        let mut read = marks.reader();
        move |symbol: &str, venue, open_us: i64| {
            // Long flat contracts only have the rounding residue of summed lots,
            // about 1e-12, left to value; a delisted one has no later price.
            let last = account.closed.get(symbol).copied().unwrap_or(i64::MAX);
            let open_us = open_us.min(last - last.rem_euclid(MINUTE_US));
            for minute in 0..=carried {
                if let Some(price) = read(symbol, venue, open_us - minute * MINUTE_US)? {
                    return Ok(Some(price));
                }
            }
            Ok(None)
        }
    })?;
    if let Some(fees) = &account.fees {
        fees.apply(&mut report);
    }
    let mut symbol_totals: BTreeMap<_, _> = report
        .symbols
        .iter()
        .map(|row| (row.symbol.as_str(), row.totals))
        .collect();
    let mut line = Timeline {
        funding: 0.0,
        funding_missing: BTreeSet::new(),
        valuation: report.valuation,
        start_ms: report.start_ts_us / 1000,
        end_ms: report.end_ts_us / 1000,
        summary: report.summary,
        points: points(&report.points),
        strategies: report
            .strategy_points
            .iter()
            .map(|row| Series {
                name: row.strategy.clone(),
                summary: row.summary,
                funding: 0.0,
                points: points(&row.points),
            })
            .collect(),
        symbols: report
            .symbol_points
            .iter()
            .map(|row| Series {
                name: row.symbol.clone(),
                summary: symbol_totals
                    .remove(row.symbol.as_str())
                    .unwrap_or_default(),
                funding: 0.0,
                points: points(&row.points),
            })
            .collect(),
    };
    funding::add(&mut line, cache, &report, &marks.rates, &account.closed)?;
    Ok(line)
}

/// Same density as the online page: 15 minutes up to a week, then hourly.
fn hourly(start_us: Option<i64>, end_us: i64) -> bool {
    start_us.is_none_or(|start| end_us - start > 7 * DAY_US)
}

/// `[start, end]` across the opening snapshot: the exported trades up to it, then
/// the synced account exactly as calculated alone, valued from the same minute.
pub fn joined(
    account: (&Account, &NavTimelineCache),
    history: Option<(&Account, &NavTimelineCache)>,
    marks: &Marks,
    start_us: Option<i64>,
    end_us: i64,
) -> Result<Timeline> {
    let dense = hourly(start_us, end_us);
    let cut = account.0.cut()?.map(|(ts, _)| ts);
    let (Some((old, old_cache)), Some(cut)) = (history, cut) else {
        return timeline(account.1, marks, account.0, start_us, end_us, dense);
    };
    if start_us.is_some_and(|start| start > cut) {
        return timeline(account.1, marks, account.0, start_us, end_us, dense);
    }
    // One microsecond in, so opening positions are valued at the minute close.
    let first = old.meta.snapshot_ts_us.context("history has no start")? + 1;
    let start = start_us.map_or(first, |start| start.max(first));
    ensure!(start < end_us, "no data in this range");
    let (before, after) = crate::analysis::run(|| {
        rayon::join(
            || timeline(old_cache, marks, old, Some(start), end_us.min(cut), dense),
            || {
                (end_us > cut + 1)
                    .then(|| timeline(account.1, marks, account.0, Some(cut + 1), end_us, dense))
                    .transpose()
            },
        )
    });
    let mut before = before?;
    // No trade here has a strategy. Splitting held positions from the trades that
    // closed them would show two large offsetting amounts that never existed.
    before.strategies = vec![Series {
        name: "__unattributed__".into(),
        summary: before.summary,
        funding: before.funding,
        points: before.points.clone(),
    }];
    Ok(match after? {
        Some(after) => join(before, after),
        None => before,
    })
}

fn join_points(mut before: Vec<Point>, after: Vec<Point>) -> Vec<Point> {
    let base = before.last().copied().unwrap_or_default();
    // The second part starts at zero at the join; the first already ends there.
    before.extend(after.into_iter().skip(1).map(|mut point| {
        for (value, base) in point.iter_mut().zip(base).skip(1) {
            *value += base;
        }
        point
    }));
    before
}

fn join_series(
    before: Vec<Series>,
    after: Vec<Series>,
    (start, cut, end): (f64, f64, f64),
) -> Vec<Series> {
    let mut after: BTreeMap<_, _> = after
        .into_iter()
        .map(|row| (row.name.clone(), row))
        .collect();
    let flat =
        |from: f64, to: f64| vec![[from, 0., 0., 0., 0., 0., 0.], [to, 0., 0., 0., 0., 0., 0.]];
    let mut rows: Vec<_> = before
        .into_iter()
        .map(|row| match after.remove(&row.name) {
            Some(next) => Series {
                name: row.name,
                summary: history::add_totals(&row.summary, &next.summary),
                funding: row.funding + next.funding,
                points: join_points(row.points, next.points),
            },
            None => Series {
                points: join_points(row.points, flat(cut, end)),
                ..row
            },
        })
        .collect();
    rows.extend(after.into_values().map(|row| Series {
        points: join_points(flat(start, cut), row.points),
        ..row
    }));
    rows
}

fn join(before: Timeline, after: Timeline) -> Timeline {
    let span = (
        before.start_ms as f64,
        before.end_ms as f64,
        after.end_ms as f64,
    );
    Timeline {
        valuation: after.valuation,
        start_ms: before.start_ms,
        end_ms: after.end_ms,
        summary: history::add_totals(&before.summary, &after.summary),
        funding: before.funding + after.funding,
        funding_missing: &before.funding_missing | &after.funding_missing,
        points: join_points(before.points, after.points),
        strategies: join_series(before.strategies, after.strategies, span),
        symbols: join_series(before.symbols, after.symbols, span),
    }
}

/// Values to 1/10000 of the quote currency: half the size, same picture.
fn compact(mut line: Timeline) -> Result<Vec<u8>> {
    let series = line.strategies.iter_mut().chain(&mut line.symbols);
    for points in std::iter::once(&mut line.points).chain(series.map(|row| &mut row.points)) {
        for value in points.iter_mut().flat_map(|point| &mut point[1..]) {
            *value = (*value * 1e4).round() / 1e4;
        }
    }
    let mut out = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    serde_json::to_writer(std::io::BufWriter::new(&mut out), &line)?;
    Ok(out.finish()?)
}

async fn timeline_api(
    State(state): State<Arc<Offline>>,
    headers: HeaderMap,
    Query(query): Query<TimelineQuery>,
) -> Result<Response, Failure> {
    let loaded = state
        .accounts
        .read()
        .unwrap()
        .get(&query.source_id)
        .cloned();
    let Some(loaded) = loaded else {
        return Ok((StatusCode::NOT_FOUND, "账户不存在").into_response());
    };
    let available = end_us(&state.marks, &loaded.account)?.context("行情尚未下载")?;
    let end = query
        .end_ms
        .map_or(available, |ms| ms.saturating_mul(1000).min(available));
    // The configured start is the zero point; nothing before it is shown.
    let configured = settings::load(&state.data)?
        .accounts
        .get(&query.source_id)
        .and_then(|own| own.start_ms);
    let start = query
        .start_ms
        .max(configured)
        .map(|ms| ms.saturating_mul(1000));
    if start.is_some_and(|start| start >= end) {
        return Ok((StatusCode::BAD_REQUEST, "开始时间必须早于数据截至时间").into_response());
    }
    let result = tokio::task::spawn_blocking(move || state.curve(&loaded, start, end))
        .await
        .context("timeline task failed")??;
    let gzip = headers
        .get(header::ACCEPT_ENCODING)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("gzip"));
    let json = (header::CONTENT_TYPE, "application/json");
    if gzip {
        let encoding = (header::CONTENT_ENCODING, "gzip");
        return Ok(([json, encoding], result.to_vec()).into_response());
    }
    let mut plain = Vec::new();
    std::io::Read::read_to_end(
        &mut flate2::read::GzDecoder::new(result.as_slice()),
        &mut plain,
    )?;
    Ok(([json], plain).into_response())
}

/// Labels live in their own database, which may be absent or down.
fn label_store(state: &Offline) -> Result<&sqlx::PgPool, Response> {
    state
        .labels
        .as_ref()
        .ok_or_else(|| rejected(StatusCode::SERVICE_UNAVAILABLE, "未配置标签数据库"))
}

fn checked(state: &Offline, draft: labels::Draft) -> Result<labels::Draft, Response> {
    let known = state
        .accounts
        .read()
        .unwrap()
        .contains_key(&draft.source_id);
    if !known {
        return Err(rejected(StatusCode::NOT_FOUND, "账户不存在"));
    }
    draft
        .checked()
        .map_err(|error| rejected(StatusCode::BAD_REQUEST, error.to_string()))
}

fn label_failed(error: anyhow::Error) -> Response {
    tracing::error!(?error, "label database failed");
    rejected(StatusCode::SERVICE_UNAVAILABLE, "标签数据库暂时不可用")
}

fn label_saved(result: Result<bool>) -> Response {
    match result {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => rejected(StatusCode::NOT_FOUND, "标签不存在"),
        Err(error) => label_failed(error),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LabelQuery {
    source_id: String,
}

async fn list_labels(
    State(state): State<Arc<Offline>>,
    Query(query): Query<LabelQuery>,
) -> Result<Response, Response> {
    let rows = labels::list(label_store(&state)?, &query.source_id).await;
    Ok(Json(rows.map_err(label_failed)?).into_response())
}

async fn add_label(
    State(state): State<Arc<Offline>>,
    Extension(user): Extension<User>,
    Json(draft): Json<labels::Draft>,
) -> Result<Response, Response> {
    let store = label_store(&state)?;
    let draft = checked(&state, draft)?;
    let id = labels::add(store, &draft, &user.name)
        .await
        .map_err(label_failed)?;
    Ok(Json(serde_json::json!({ "id": id })).into_response())
}

async fn change_label(
    State(state): State<Arc<Offline>>,
    UrlPath(id): UrlPath<i64>,
    Json(draft): Json<labels::Draft>,
) -> Result<Response, Response> {
    let store = label_store(&state)?;
    let draft = checked(&state, draft)?;
    Ok(label_saved(labels::change(store, id, &draft).await))
}

async fn remove_label(
    State(state): State<Arc<Offline>>,
    UrlPath(id): UrlPath<i64>,
) -> Result<Response, Response> {
    Ok(label_saved(labels::remove(label_store(&state)?, id).await))
}

struct Failure(anyhow::Error);

impl<E: Into<anyhow::Error>> From<E> for Failure {
    fn from(error: E) -> Self {
        Self(error.into())
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        tracing::error!(error = ?self.0, "request failed");
        (StatusCode::INTERNAL_SERVER_ERROR, format!("{:#}", self.0)).into_response()
    }
}

fn rejected(status: StatusCode, message: impl Into<String>) -> Response {
    (status, message.into()).into_response()
}

/// The signed-in user, and the token that proved it.
#[derive(Clone)]
struct User {
    name: String,
    token: String,
}

async fn require_login(
    State(state): State<Arc<Offline>>,
    mut request: Request,
    next: Next,
) -> Result<Response, Failure> {
    let token = session::token(request.headers())
        .unwrap_or_default()
        .to_string();
    let Some(name) = state.sessions.user(&state.data, &token)? else {
        return Ok(rejected(StatusCode::UNAUTHORIZED, "请先登录"));
    };
    request.extensions_mut().insert(User { name, token });
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    Ok(response)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Credentials {
    username: String,
    password: String,
}

async fn login(
    State(state): State<Arc<Offline>>,
    Json(request): Json<Credentials>,
) -> Result<Response, Failure> {
    let name = request.username.trim();
    let token = state
        .sessions
        .login(&state.data, name, request.password)
        .await?;
    Ok(match token {
        Some(token) => (
            [(header::SET_COOKIE, session::cookie(&token))],
            Json(serde_json::json!({ "username": name })),
        )
            .into_response(),
        None => rejected(StatusCode::UNAUTHORIZED, "账号或密码错误"),
    })
}

async fn logout(State(state): State<Arc<Offline>>, headers: HeaderMap) -> Response {
    if let Some(token) = session::token(&headers) {
        state.sessions.logout(token);
    }
    (
        [(header::SET_COOKIE, session::cookie(""))],
        StatusCode::NO_CONTENT,
    )
        .into_response()
}

async fn current_user(Extension(user): Extension<User>) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "username": user.name }))
}

async fn users(State(state): State<Arc<Offline>>) -> Result<Json<Vec<String>>, Failure> {
    Ok(Json(
        settings::load(&state.data)?.users.into_keys().collect(),
    ))
}

fn saved(result: Result<()>) -> Response {
    match result {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => rejected(StatusCode::BAD_REQUEST, format!("{error:#}")),
    }
}

async fn add_user(State(state): State<Arc<Offline>>, Json(request): Json<Credentials>) -> Response {
    saved(settings::update(&state.data, |settings| {
        anyhow::ensure!(
            !settings.users.contains_key(request.username.trim()),
            "账号已存在"
        );
        settings.set_password(&request.username, &request.password)
    }))
}

async fn change_password(
    State(state): State<Arc<Offline>>,
    Extension(user): Extension<User>,
    Json(request): Json<Credentials>,
) -> Response {
    let result = settings::update(&state.data, |settings| {
        anyhow::ensure!(settings.users.contains_key(&request.username), "账号不存在");
        settings.set_password(&request.username, &request.password)?;
        Ok(settings.users[&request.username].clone())
    });
    saved(result.map(|hash| {
        if request.username == user.name {
            state.sessions.refresh(&user.token, hash);
        }
    }))
}

async fn remove_user(
    State(state): State<Arc<Offline>>,
    Extension(user): Extension<User>,
    UrlPath(name): UrlPath<String>,
) -> Response {
    if name == user.name {
        return rejected(StatusCode::BAD_REQUEST, "不能删除当前登录的账号");
    }
    saved(settings::update(&state.data, |settings| {
        settings.remove_user(&name)
    }))
}

async fn save_account(
    State(state): State<Arc<Offline>>,
    UrlPath(id): UrlPath<String>,
    Json(request): Json<AccountSettings>,
) -> Result<Response, Failure> {
    let loaded = state.accounts.read().unwrap().get(&id).cloned();
    let Some(loaded) = loaded else {
        return Ok(rejected(StatusCode::NOT_FOUND, "账户不存在"));
    };
    let range = (
        loaded.first_ms(),
        end_us(&state.marks, &loaded.account)?.map(|us| us / 1000),
    );
    Ok(saved(settings::update(&state.data, |settings| {
        settings.set_account(&id, request, range)
    })))
}

fn router(state: Arc<Offline>) -> Router {
    Router::new()
        .route("/api/accounts", get(accounts))
        .route("/api/accounts/{id}/settings", put(save_account))
        .route("/api/timeline", get(timeline_api))
        .route("/api/labels", get(list_labels).post(add_label))
        .route("/api/labels/{id}", put(change_label).delete(remove_label))
        .route("/api/session", get(current_user))
        .route("/api/users", get(users).post(add_user).put(change_password))
        .route("/api/users/{name}", delete(remove_user))
        .route_layer(middleware::from_fn_with_state(state.clone(), require_login))
        .route("/api/login", post(login))
        .route("/api/logout", post(logout))
        .with_state(state)
}

#[cfg(test)]
pub fn test_router(data: &Path, labels: Option<sqlx::PgPool>) -> Result<Router> {
    let state = Arc::new(Offline::new(data, labels));
    state.reload()?;
    Ok(router(state))
}

pub async fn run(data: &Path, web: &Path, bind: SocketAddr, labels: Option<&Path>) -> Result<()> {
    if settings::load(data)?.users.is_empty() {
        tracing::warn!("no users yet; add one with the set-password command");
    }
    ensure!(
        web.join("index.html").is_file(),
        "web root has no index.html"
    );
    // First, so that a taken port ends the process before loading keeps it alive.
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("cannot listen on {bind}"))?;
    // This machine only serves these pages, so one query may use many cores.
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    crate::analysis::initialize(cores.min(64))?;
    let state = Arc::new(Offline::new(data, labels.map(labels::connect)));
    let background = state.clone();
    tokio::task::spawn_blocking(move || {
        loop {
            if let Err(error) = background.reload() {
                tracing::error!(?error, "account reload failed");
            }
            if let Err(error) = background.warm() {
                tracing::error!(?error, "curves not prepared");
            }
            std::thread::sleep(std::time::Duration::from_secs(RELOAD_SECS));
        }
    });
    let app = router(state)
        .fallback_service(tower_http::services::ServeDir::new(web))
        .layer(tower_http::compression::CompressionLayer::new().gzip(true));
    tracing::info!(%bind, "offline NAV started");
    axum::serve(listener, app).await?;
    Ok(())
}
