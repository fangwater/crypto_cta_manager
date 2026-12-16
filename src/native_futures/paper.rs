//! Paper accounts: no Exec, execution store or broker stands behind them.
//! Manager executes every strategy's target changes independently at the
//! theoretical TWAP or VWAP of its strategy group's window and prices the
//! resulting moves with the account's configured open/close fee rates. The
//! moves replace Exec's `cn_uniform_orders` records in the strategy NAV replay.
use super::{
    market_data,
    nav::{Fill, Market, MarketPrices, Offset, Side},
    netting, reference,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

const MINUTE_US: i64 = 60_000_000;
/// Execution prices are read in provider-sized chunks from the anchor on.
const PRICE_CHUNK_US: i64 = 30 * 86_400 * 1_000_000;
/// A paper account replays its whole target history on every query.
const MAX_HISTORY_US: i64 = 400 * 86_400 * 1_000_000;

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Model {
    Twap,
    Vwap,
}

/// Window of trading minutes, starting at the first full minute after a target
/// is accepted and skipping non-session time.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Execution {
    pub model: Model,
    pub minutes: usize,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OffsetFees {
    pub open: reference::Fee,
    pub close_today: reference::Fee,
    pub close_yesterday: reference::Fee,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Execution of strategy groups without their own entry.
    pub execution: Execution,
    /// Per netting strategy group.
    #[serde(default)]
    pub groups: BTreeMap<String, Execution>,
    /// Account fee rates; `per_lot` CNY plus `notional_rate` of the notional.
    pub fees: OffsetFees,
    /// Overrides by product: the contract's leading letters, lower case.
    #[serde(default)]
    pub product_fees: BTreeMap<String, OffsetFees>,
}

impl Execution {
    fn validate(&self) -> Result<()> {
        ensure!(
            (1..=60).contains(&self.minutes),
            "paper execution window must be 1..60 trading minutes"
        );
        Ok(())
    }
}

impl OffsetFees {
    fn validate(&self) -> Result<()> {
        for fee in [&self.open, &self.close_today, &self.close_yesterday] {
            ensure!(
                fee.per_lot.is_finite() && fee.notional_rate.is_finite(),
                "paper fee rates must be finite"
            );
        }
        Ok(())
    }

    fn for_offset(&self, offset: Offset) -> &reference::Fee {
        match offset {
            Offset::Open => &self.open,
            Offset::CloseToday => &self.close_today,
            Offset::Close | Offset::CloseYesterday => &self.close_yesterday,
        }
    }
}

impl Settings {
    pub fn validate(&self) -> Result<()> {
        self.execution.validate()?;
        for (group, execution) in &self.groups {
            netting::valid_id(group)?;
            execution.validate()?;
        }
        self.fees.validate()?;
        for (product, fees) in &self.product_fees {
            ensure!(
                !product.is_empty() && product.bytes().all(|b| b.is_ascii_lowercase()),
                "paper product fee keys must be lower-case contract letters"
            );
            fees.validate()?;
        }
        Ok(())
    }

    fn execution(&self, group: Option<&str>) -> Execution {
        group
            .and_then(|group| self.groups.get(group))
            .copied()
            .unwrap_or(self.execution)
    }

    fn fees(&self, symbol: &str) -> &OffsetFees {
        let product: String = symbol
            .chars()
            .take_while(char::is_ascii_alphabetic)
            .map(|c| c.to_ascii_lowercase())
            .collect();
        self.product_fees.get(&product).unwrap_or(&self.fees)
    }
}

/// The netting anchor of a paper account: there is no store to cut.
pub(crate) fn anchor(source_id: &str, note: String) -> Result<netting::Anchor> {
    let anchor = netting::Anchor {
        source_id: source_id.into(),
        snapshot_us: super::now_us(),
        orders_key: 0,
        store_id: store_id(source_id),
        note,
    };
    anchor.validate()?;
    Ok(anchor)
}

pub(crate) fn store_id(source_id: &str) -> String {
    format!("paper:{source_id}")
}

/// One strategy's simulated execution: signed lots at the window price and
/// the fee-bearing fill share for its offset.
#[derive(Debug, Clone)]
pub(crate) struct Move {
    pub at: i64,
    pub market: Market,
    pub strategy: String,
    pub lots: i64,
    pub price: f64,
    pub fill: Fill,
}

/// A complete roster plan: every strategy's targets after one event. A
/// strategy or contract the plan omits targets zero lots.
#[derive(Debug, Clone)]
pub(crate) struct Event {
    pub accepted_us: i64,
    pub trading_day: Option<u32>,
    pub strategies: netting::Strategies,
    /// Members retired by this event, with the group they left.
    pub retired: Option<(String, BTreeSet<String>)>,
}

pub(crate) async fn load_events(
    pool: &PgPool,
    source_id: &str,
    revision: i64,
    through_us: i64,
) -> Result<Vec<Event>> {
    let rows: Vec<(i64, Value, Option<String>, Option<Value>)> = sqlx::query_as(
        "SELECT received_at_us, receipt->'execution_plan'->'strategies',
                COALESCE(request->>'trading_day',receipt->>'trading_day'),
                CASE WHEN kind='strategy_retire' THEN
                    jsonb_build_object('group',receipt->'strategy_group','members',receipt->'members')
                END
         FROM cta_native_netting_events
         WHERE source_id=$1 AND kind IN ('target_batch','strategy_stop','strategy_resume','strategy_retire')
           AND revision <= $2 AND received_at_us <= $3
         ORDER BY received_at_us,revision",
    )
    .bind(source_id)
    .bind(revision)
    .bind(through_us)
    .fetch_all(pool)
    .await?;
    rows.into_iter()
        .map(|(accepted_us, strategies, day, retired)| {
            #[derive(Deserialize)]
            struct Retired {
                group: String,
                members: BTreeSet<String>,
            }
            let trading_day = day
                .as_deref()
                .map(|day| {
                    reference::valid_day(day)?;
                    Ok::<u32, anyhow::Error>(day.parse()?)
                })
                .transpose()?;
            Ok(Event {
                accepted_us,
                trading_day,
                strategies: serde_json::from_value(strategies)
                    .context("paper target receipt lacks its execution plan")?,
                retired: retired
                    .map(serde_json::from_value::<Retired>)
                    .transpose()?
                    .map(|r| (r.group, r.members)),
            })
        })
        .collect()
}

/// Members of each strategy group, current and retired.
pub(crate) fn strategy_groups(
    portfolio: &netting::Portfolio,
    events: &[Event],
) -> BTreeMap<String, String> {
    let mut groups: BTreeMap<String, String> = portfolio
        .strategy_groups
        .iter()
        .flat_map(|(group, g)| g.members.iter().map(move |m| (m.clone(), group.clone())))
        .collect();
    for (group, members) in events.iter().filter_map(|e| e.retired.as_ref()) {
        for member in members {
            groups
                .entry(member.clone())
                .or_insert_with(|| group.clone());
        }
    }
    groups
}

/// Every contract any strategy ever targets, for price retrieval.
pub(crate) fn markets(events: &[Event]) -> Result<BTreeSet<Market>> {
    events
        .iter()
        .flat_map(|e| e.strategies.values().flat_map(|row| row.keys()))
        .map(|name| market_key(name))
        .collect()
}

fn market_key(name: &str) -> Result<Market> {
    super::validate_market(name)?;
    let (venue, symbol) = name.split_once(':').context("paper target market")?;
    Ok((venue.into(), symbol.into()))
}

/// Minute prices with execution references from `start` to `end`, read in
/// chunks the provider accepts.
pub(crate) async fn prices(
    feed: Option<&market_data::Feed>,
    markets: &BTreeSet<Market>,
    start: i64,
    end: i64,
) -> Result<BTreeMap<Market, MarketPrices>> {
    if markets.is_empty() {
        return Ok(BTreeMap::new());
    }
    ensure!(
        markets.len() <= 64,
        "paper account market count exceeds budget"
    );
    ensure!(
        end >= start && end - start <= MAX_HISTORY_US,
        "paper account history exceeds the 400-day replay limit; initialize a new paper ledger"
    );
    let feed = feed.context("paper accounts require the market-replay minute feed")?;
    let fetched =
        futures_util::future::try_join_all(markets.iter().map(|(venue, symbol)| async move {
            let mut merged = MarketPrices::default();
            let mut from = start;
            loop {
                let to = end.min(from + PRICE_CHUNK_US);
                let chunk = feed.nav_prices(venue, symbol, from, to, true).await?;
                merged.multiplier = chunk.multiplier;
                merged.sessions = chunk.sessions;
                merged.closes.extend(chunk.closes);
                merged.references.extend(chunk.references);
                merged.covered_through_us = chunk.covered_through_us;
                if to >= end {
                    break;
                }
                from = to;
            }
            Ok::<_, anyhow::Error>(merged)
        }))
        .await?;
    Ok(markets.iter().cloned().zip(fetched).collect())
}

struct Intent {
    strategy: String,
    market: Market,
    accepted_us: i64,
    trading_day: Option<u32>,
    target_lots: i64,
}

struct Scheduled<'a> {
    intent: &'a Intent,
    execution: Execution,
    minute_ends: Vec<i64>,
}

#[derive(Default)]
struct Holding {
    /// Open lots by native trading day, oldest first; all share one sign.
    lots: VecDeque<(u32, i64)>,
}

impl Holding {
    fn net(&self) -> i64 {
        self.lots.iter().map(|(_, lots)| lots).sum()
    }
}

/// Simulates every strategy independently. Windows that end after `end_us`
/// are pending and leave the position unchanged.
pub(crate) fn simulate(
    source_id: &str,
    settings: &Settings,
    groups: &BTreeMap<String, String>,
    events: &[Event],
    prices: &BTreeMap<Market, MarketPrices>,
    end_us: i64,
) -> Result<Vec<Move>> {
    let intents = intents(events)?;
    // The latest target for the same strategy, contract and window end wins.
    let mut schedule = BTreeMap::new();
    for intent in &intents {
        let execution = settings.execution(groups.get(&intent.strategy).map(String::as_str));
        let market = prices
            .get(&intent.market)
            .with_context(|| format!("缺少 {} 的分钟行情", name(&intent.market)))?;
        let Some(minute_ends) = window(intent.accepted_us, execution.minutes, market, end_us)?
        else {
            continue;
        };
        let end = *minute_ends.last().context("empty paper window")?;
        schedule.insert(
            (end, intent.strategy.clone(), intent.market.clone()),
            Scheduled {
                intent,
                execution,
                minute_ends,
            },
        );
    }
    let mut holdings: BTreeMap<(String, Market), Holding> = BTreeMap::new();
    let mut moves = Vec::new();
    let mut sequence = 0u64;
    for ((at, strategy, market), scheduled) in schedule {
        let holding = holdings
            .entry((strategy.clone(), market.clone()))
            .or_default();
        let net = holding.net();
        let delta = scheduled
            .intent
            .target_lots
            .checked_sub(net)
            .context("paper target lots overflow")?;
        if delta == 0 {
            continue;
        }
        let quotes = &prices[&market];
        let (price, day) = window_price(
            scheduled.execution.model,
            &scheduled.minute_ends,
            quotes,
            scheduled.intent.trading_day,
        )
        .with_context(|| format!("{strategy} {}", name(&market)))?;
        let side = if delta > 0 { Side::Buy } else { Side::Sell };
        let sign = delta.signum();
        let mut legs = Vec::new();
        // Close against the opposite holding first, oldest trading day first.
        let mut remaining = delta.abs();
        if net != 0 && net.signum() != sign {
            let (mut today, mut yesterday) = (0, 0);
            while remaining > 0 {
                let Some((lot_day, lots)) = holding.lots.front_mut() else {
                    break;
                };
                let qty = remaining.min(lots.abs());
                if *lot_day == day {
                    today += qty;
                } else {
                    yesterday += qty;
                }
                *lots += qty * sign;
                remaining -= qty;
                if *lots == 0 {
                    holding.lots.pop_front();
                }
            }
            legs.push((Offset::CloseYesterday, yesterday));
            legs.push((Offset::CloseToday, today));
        }
        if remaining > 0 {
            holding.lots.push_back((day, remaining * sign));
            legs.push((Offset::Open, remaining));
        }
        let fees = settings.fees(&market.1);
        for (offset, qty) in legs.into_iter().filter(|(_, qty)| *qty > 0) {
            sequence += 1;
            moves.push(Move {
                at,
                market: market.clone(),
                strategy: strategy.clone(),
                lots: qty * sign,
                price,
                fill: Fill {
                    key_us: at,
                    source_id: source_id.into(),
                    venue: market.0.clone(),
                    symbol: market.1.clone(),
                    trading_day: day.to_string(),
                    trade_id: format!("paper:{sequence}"),
                    side,
                    offset,
                    lots: qty,
                    price,
                    received_us: at,
                    commission_cny: None,
                    provisional_commission_cny: None,
                    archived_fee_rate: Some(fees.for_offset(offset).clone()),
                },
            });
        }
    }
    moves.sort_by_key(|m| m.at);
    Ok(moves)
}

fn intents(events: &[Event]) -> Result<Vec<Intent>> {
    let mut targets: BTreeMap<(String, Market), i64> = BTreeMap::new();
    let mut intents = Vec::new();
    for event in events {
        let mut next = BTreeMap::new();
        for (strategy, row) in &event.strategies {
            for (name, &lots) in row {
                next.insert((strategy.clone(), market_key(name)?), lots);
            }
        }
        let keys: BTreeSet<_> = targets.keys().chain(next.keys()).cloned().collect();
        for key in keys {
            let target = next.get(&key).copied().unwrap_or(0);
            let previous = targets.entry(key.clone()).or_default();
            if *previous != target {
                *previous = target;
                intents.push(Intent {
                    strategy: key.0,
                    market: key.1,
                    accepted_us: event.accepted_us,
                    trading_day: event.trading_day,
                    target_lots: target,
                });
            }
        }
    }
    Ok(intents)
}

/// Minute ends of the execution window, or `None` while it is incomplete.
fn window(
    accepted_us: i64,
    minutes: usize,
    prices: &MarketPrices,
    end_us: i64,
) -> Result<Option<Vec<i64>>> {
    ensure!(!prices.sessions.is_empty(), "缺少模拟执行交易时段");
    let mut open = accepted_us
        .checked_add(MINUTE_US - 1)
        .context("paper target time overflow")?
        .div_euclid(MINUTE_US)
        * MINUTE_US;
    let mut ends = Vec::with_capacity(minutes);
    for _ in 0..minutes {
        let second = shanghai_second(open);
        if !active(&prices.sessions, second) {
            let wait = prices
                .sessions
                .iter()
                .map(|&(session_open, _)| (session_open + 86_400 - second) % 86_400)
                .min()
                .context("缺少模拟执行交易时段")?;
            open += i64::from(wait.div_ceil(60)) * MINUTE_US;
        }
        let close = open + MINUTE_US;
        if close > end_us {
            return Ok(None);
        }
        ends.push(close);
        open = close;
    }
    Ok(Some(ends))
}

/// Theoretical window price and the native trading day of the window's last
/// minute. One minute uses the provider's minute TWAP/VWAP. Longer windows:
/// TWAP is the equal-weight mean of traded minutes' VWAPs, VWAP the window's
/// turnover over its lots. A window without any volume has no price.
fn window_price(
    model: Model,
    minute_ends: &[i64],
    prices: &MarketPrices,
    target_day: Option<u32>,
) -> Result<(f64, u32)> {
    let mut day = 0;
    let (mut traded, mut sum, mut lots, mut turnover) = (0u32, 0.0, 0.0, 0.0);
    for end in minute_ends {
        let minute = prices.references.get(end).with_context(|| {
            let open = chrono::DateTime::from_timestamp_micros(end - MINUTE_US)
                .and_then(|t| t.checked_add_signed(chrono::Duration::hours(8)))
                .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
                .unwrap_or_default();
            format!("缺少北京时间 {open} 的合约分钟行情")
        })?;
        // A standing target may execute in a later trading day, never an earlier one.
        ensure!(
            target_day.is_none_or(|target| minute.trading_day >= target),
            "模拟执行窗口早于目标交易日"
        );
        day = minute.trading_day;
        if minute_ends.len() == 1 {
            let price = match model {
                Model::Twap => minute.twap.context("缺少合约分钟 TWAP")?,
                Model::Vwap => minute.vwap.context("缺少合约分钟 VWAP")?,
            };
            ensure!(price.is_finite() && price > 0.0, "模拟窗口缺少有效成交价格");
            return Ok((price, day));
        }
        if minute.volume_lots == 0.0 {
            continue;
        }
        traded += 1;
        sum += minute.vwap.context("缺少合约分钟 VWAP")?;
        lots += minute.volume_lots;
        turnover += minute.turnover_cny;
    }
    let price = match model {
        Model::Twap => sum / f64::from(traded),
        Model::Vwap => turnover / lots / prices.multiplier,
    };
    ensure!(price.is_finite() && price > 0.0, "模拟窗口内没有成交");
    Ok((price, day))
}

fn name((venue, symbol): &Market) -> String {
    format!("{venue}:{symbol}")
}

fn shanghai_second(timestamp: i64) -> u32 {
    (timestamp / 1_000_000 + 8 * 3600).rem_euclid(86_400) as u32
}

fn active(sessions: &[(u32, u32)], second: u32) -> bool {
    sessions.iter().any(|&(start, end)| {
        if start < end {
            (start..end).contains(&second)
        } else {
            second >= start || second < end
        }
    })
}

#[cfg(test)]
mod tests;
