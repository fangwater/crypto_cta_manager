//! Historical strategy valuation: the Manager attribution anchor plus Exec's
//! strategy fill shares and internal-cross legs in `cn_uniform_orders` after it,
//! valued crypto-style (price × lots × multiplier, commission per record).
use super::*;
use crate::native_futures::{
    config::Source,
    market_data, netting,
    records::{self, ORDERS, Uniform},
    reference_data,
};
use rocksdb::DB;
use serde_json::Value;
use sqlx::PgPool;

type PositionKey = (String, Market);

struct Scope {
    anchor: netting::Anchor,
    multiplier: f64,
}

#[derive(Deserialize)]
struct Extension {
    anchor: netting::Anchor,
    /// Legacy scope registrations; new extensions only add members.
    #[serde(default)]
    contracts: BTreeMap<String, netting::Contract>,
}

struct Move {
    at: i64,
    market: Market,
    strategy: String,
    /// Signed lots for `strategy`.
    lots: i64,
    price: f64,
    /// The exchange-fill share; `None` for an internal-cross leg (no fee).
    fill: Option<Fill>,
}

impl Move {
    /// Moves `lots` (signed, within this move) to `name`, each part with its
    /// share of the commission.
    fn split(mut self, lots: i64, name: &str) -> impl Iterator<Item = Move> {
        let share = |fill: &Option<Fill>, part: i64| {
            fill.clone().map(|mut fill| {
                let ratio = part.unsigned_abs() as f64 / fill.lots as f64;
                fill.lots = part.abs();
                fill.commission_cny = fill.commission_cny.map(|fee| fee * ratio);
                fill
            })
        };
        let taken = (lots != 0).then(|| Move {
            at: self.at,
            market: self.market.clone(),
            strategy: name.to_owned(),
            lots,
            price: self.price,
            fill: share(&self.fill, lots),
        });
        let rest = self.lots - lots;
        if lots != 0 {
            self.fill = share(&self.fill, rest);
            self.lots = rest;
        }
        taken.into_iter().chain((rest != 0).then_some(self))
    }
}

/// Finds strategy lots closed by hand in Exec's records. Exec writes such a
/// close to [`netting::UNALLOCATED`] and leaves the strategies their lots until
/// their own signal closes them, which then settles against it.
struct ManualCloses {
    /// Orders Exec placed; any other order came from another terminal.
    own: BTreeSet<i64>,
    /// Named strategies' net lots per contract.
    held: BTreeMap<Market, i64>,
    /// Lots closed by hand and not yet closed by a strategy, signed.
    open: BTreeMap<Market, i64>,
}

impl ManualCloses {
    fn new(positions: &BTreeMap<PositionKey, netting::Position>) -> Self {
        let mut held = BTreeMap::<Market, i64>::new();
        for ((name, market), position) in positions {
            if name != netting::UNALLOCATED {
                *held.entry(market.clone()).or_default() += position.quantity();
            }
        }
        Self {
            own: BTreeSet::new(),
            held,
            open: BTreeMap::new(),
        }
    }

    fn order(&mut self, order: &records::Order) {
        if order.from_key == "exec" || order.from_key.starts_with("exec:") {
            self.own.insert(order.client_order_id);
        }
    }

    /// Signed lots of this record that belong to manual closes.
    fn split(&mut self, market: &Market, fill: &records::StrategyFill) -> i64 {
        let lots = fill.signed_lots();
        let held = self.held.entry(market.clone()).or_default();
        if fill.strategy != netting::UNALLOCATED {
            *held += lots;
            return 0;
        }
        let open = self.open.entry(market.clone()).or_default();
        // A close by hand takes what the strategies still hold in the account;
        // later opposite records settle it.
        let by_hand = !fill.internal_cross
            && fill.offset.is_some_and(|offset| offset != Offset::Open)
            && !self.own.contains(&fill.client_order_id);
        let limit = if by_hand && lots.signum() == -held.signum() {
            (*held + *open).abs()
        } else if lots.signum() == -open.signum() {
            open.abs()
        } else {
            0
        };
        let part = lots.signum() * lots.abs().min(limit);
        *open += part;
        part
    }
}

pub(crate) struct Replay {
    anchor: netting::Anchor,
    /// Contracts with a recorded multiplier and attribution cut. Every other
    /// contract Exec attributes is replayed from the anchor and valued with its
    /// market-data multiplier.
    markets: BTreeMap<Market, Scope>,
    /// First attributed record after the anchor for each contract, including
    /// unselected contracts used by the browser's symbol picker.
    traded: BTreeMap<Market, i64>,
    positions: BTreeMap<PositionKey, netting::Position>,
    moves: Vec<Move>,
    members: BTreeSet<String>,
}

pub(crate) struct StrategyReport {
    pub report: Report,
    pub strategies: Vec<StrategySummary>,
    /// Lots closed by hand that the strategies still held at the window start.
    pub manual_closed: BTreeMap<Market, i64>,
    /// Whether inventory no strategy explains was open at the window start.
    pub unallocated_inventory: bool,
}

pub(crate) struct StrategySummary {
    pub name: String,
    pub market_count: usize,
    pub fees: Fees,
    pub summary: Point,
    pub points: Vec<Point>,
}

fn market_key(name: &str) -> Result<Market> {
    super::super::validate_market(name)?;
    let (venue, symbol) = name.split_once(':').context("native market scope")?;
    Ok((venue.into(), symbol.into()))
}

impl Replay {
    /// Only the anchor and scope receipts carry replay state; target batches
    /// and roster events never move positions, so their (plan-sized) receipts
    /// stay in the database and only their revisions prove the history complete.
    pub(crate) async fn load(pool: &PgPool, portfolio: netting::Portfolio) -> Result<Self> {
        ensure!(
            portfolio.baseline_revision >= 0 && portfolio.revision >= portfolio.baseline_revision,
            "invalid native attribution revision range"
        );
        let rows: Vec<(i64, String, Option<Value>)> = sqlx::query_as(
            "SELECT revision,kind,
                    CASE WHEN kind IN ('initialize','scope_extension') THEN receipt END
             FROM cta_native_netting_events
             WHERE source_id=$1 AND revision BETWEEN $2 AND $3 ORDER BY revision",
        )
        .bind(&portfolio.source_id)
        .bind(portfolio.baseline_revision)
        .bind(portfolio.revision)
        .fetch_all(pool)
        .await?;
        Self::from_receipts(portfolio, rows)
    }

    fn from_receipts(
        portfolio: netting::Portfolio,
        rows: Vec<(i64, String, Option<Value>)>,
    ) -> Result<Self> {
        ensure!(
            rows.len() as i64 == portfolio.revision - portfolio.baseline_revision + 1,
            "native attribution history is missing revisions"
        );
        let mut rows = rows.into_iter();
        let (initial_revision, kind, value) =
            rows.next().context("missing attribution anchor receipt")?;
        let initial: netting::Portfolio =
            serde_json::from_value(value.context("missing attribution anchor receipt")?)?;
        ensure!(
            initial_revision == portfolio.baseline_revision
                && kind == "initialize"
                && initial.revision == initial_revision
                && initial.baseline_revision == initial_revision
                && initial.source_id == portfolio.source_id
                && initial.anchor == portfolio.anchor,
            "native attribution initialization receipt conflicts with portfolio"
        );
        let mut replay = Self {
            anchor: initial.anchor,
            markets: BTreeMap::new(),
            traded: BTreeMap::new(),
            positions: BTreeMap::new(),
            moves: vec![],
            // Retired members keep their anchor rows and historical records.
            members: portfolio
                .targets
                .into_keys()
                .chain(portfolio.retired)
                .chain([netting::UNALLOCATED, netting::MANUAL_CLOSE].map(str::to_owned))
                .collect(),
        };
        replay.add_scope(&replay.anchor.clone(), initial.contracts)?;
        for (name, positions) in initial.positions {
            ensure!(
                replay.members.contains(&name),
                "unknown initial attribution strategy"
            );
            for (symbol, position) in positions {
                let key = market_key(&symbol)?;
                ensure!(
                    replay.markets.contains_key(&key),
                    "unknown initial attribution contract"
                );
                if !position.fifo.is_empty() || position.realized_cny != 0.0 {
                    replay.positions.insert((name.clone(), key), position);
                }
            }
        }
        for (offset, (revision, kind, value)) in rows.enumerate() {
            ensure!(
                revision == initial_revision + offset as i64 + 1
                    && value.as_ref().is_none_or(|value| {
                        value["revision"].as_i64() == Some(revision)
                            && value["source_id"].as_str() == Some(&replay.anchor.source_id)
                    }),
                "native attribution revision/source mismatch"
            );
            match kind.as_str() {
                "scope_extension" => {
                    let value = value.context("missing scope extension receipt")?;
                    let Extension { anchor, contracts } = serde_json::from_value(value)?;
                    replay.add_scope(&anchor, contracts)?;
                }
                // Targets and roster changes never move positions; Exec records do.
                "target_batch" | "strategy_stop" | "strategy_resume" | "strategy_retire" => {}
                _ => anyhow::bail!("unknown native attribution event kind"),
            }
        }

        Ok(replay)
    }

    fn add_scope(
        &mut self,
        anchor: &netting::Anchor,
        contracts: BTreeMap<String, netting::Contract>,
    ) -> Result<()> {
        anchor.validate()?;
        ensure!(
            anchor.source_id == self.anchor.source_id
                && anchor.store_id == self.anchor.store_id
                && anchor.snapshot_us >= self.anchor.snapshot_us
                && anchor.orders_key >= self.anchor.orders_key,
            "attribution scope source/generation mismatch"
        );
        for (market, contract) in contracts {
            ensure!(
                contract.multiplier.is_finite()
                    && contract.multiplier > 0.0
                    && self
                        .markets
                        .insert(
                            market_key(&market)?,
                            Scope {
                                anchor: anchor.clone(),
                                multiplier: contract.multiplier,
                            }
                        )
                        .is_none(),
                "invalid or repeated attribution contract"
            );
        }
        Ok(())
    }

    /// Reads Exec's strategy records after each contract's anchor cut.
    pub(in crate::native_futures) fn read_records(
        &mut self,
        source: &Source,
        db: &DB,
        start: i64,
        end: i64,
        symbols: &[String],
    ) -> Result<()> {
        self.anchor.verify(source, db)?;
        let mut checked = BTreeSet::from([self.anchor.orders_key]);
        for (key, scope) in &self.markets {
            if scope.anchor.snapshot_us <= end
                && wanted(key, symbols)
                && checked.insert(scope.anchor.orders_key)
            {
                scope.anchor.verify(source, db)?;
            }
        }
        let mut moves = Vec::new();
        let mut traded = BTreeMap::new();
        let mut closes = ManualCloses::new(&self.positions);
        let global = self.anchor.orders_key;
        records::scan(db, ORDERS, self.anchor.orders_key, |key, value| {
            let at = records::key_us(key)?;
            if at > end {
                return Ok(false);
            }
            let fill = match records::decode_uniform(key, value)? {
                Uniform::Fill(fill) => fill,
                Uniform::Order(order) => {
                    closes.order(&order);
                    return Ok(true);
                }
            };
            let market = market_key(&fill.market())?;
            let cut = self
                .markets
                .get(&market)
                .map_or(global, |scope| scope.anchor.orders_key);
            if at <= cut {
                return Ok(true);
            }
            traded.entry(market.clone()).or_insert(at);
            if !wanted(&market, symbols) {
                return Ok(true);
            }
            ensure!(
                self.members.contains(&fill.strategy),
                "Exec attribution names an unregistered strategy {}",
                fill.strategy
            );
            let lots = fill.signed_lots();
            let share = (!fill.internal_cross)
                .then(|| -> Result<Fill> {
                    Ok(Fill {
                        key_us: at,
                        source_id: source.id.clone(),
                        venue: fill.venue.clone(),
                        symbol: fill.symbol.clone(),
                        trading_day: fill.trading_day.clone(),
                        trade_id: fill.trade_id.clone().context("strategy fill trade id")?,
                        side: fill.side,
                        offset: fill.offset.context("strategy fill offset")?,
                        lots: fill.lots,
                        price: fill.price,
                        received_us: at,
                        commission_cny: fill.commission_cny,
                        provisional_commission_cny: None,
                        archived_fee_rate: None,
                    })
                })
                .transpose()?;
            let by_hand = closes.split(&market, &fill);
            let mv = Move {
                at,
                market,
                strategy: fill.strategy,
                lots,
                price: fill.price,
                fill: share,
            };
            moves.extend(mv.split(by_hand, netting::MANUAL_CLOSE));
            Ok(true)
        })?;
        ensure!(start >= self.anchor.snapshot_us, "所选起点早于策略归因快照");
        self.traded = traded;
        self.prepare_window(moves, start, end, symbols)
    }

    /// A paper account's Manager-simulated moves stand in for Exec's records.
    pub(crate) fn use_paper_moves(
        &mut self,
        paper: Vec<crate::native_futures::paper::Move>,
        start: i64,
        end: i64,
        symbols: &[String],
    ) -> Result<()> {
        ensure!(
            self.anchor.store_id == crate::native_futures::paper::store_id(&self.anchor.source_id),
            "paper moves require a paper attribution anchor"
        );
        ensure!(start >= self.anchor.snapshot_us, "所选起点早于策略归因快照");
        let mut traded = BTreeMap::new();
        let mut moves = Vec::with_capacity(paper.len());
        for mv in paper.into_iter().filter(|mv| mv.at <= end) {
            ensure!(
                mv.at > self.anchor.snapshot_us && self.members.contains(&mv.strategy),
                "paper move outside the registered roster"
            );
            traded.entry(mv.market.clone()).or_insert(mv.at);
            if wanted(&mv.market, symbols) {
                moves.push(Move {
                    at: mv.at,
                    market: mv.market,
                    strategy: mv.strategy,
                    lots: mv.lots,
                    price: mv.price,
                    fill: Some(mv.fill),
                });
            }
        }
        self.traded = traded;
        self.prepare_window(moves, start, end, symbols)
    }

    /// Carry FIFO costs into the window independently for every strategy.
    /// Closed contracts stay in the picker via `traded` and `markets`, but do
    /// not require quotes after expiry. A move exactly at start is in-window.
    fn prepare_window(
        &mut self,
        mut moves: Vec<Move>,
        start: i64,
        end: i64,
        symbols: &[String],
    ) -> Result<()> {
        let selected = select_markets(&self.available(end), symbols)?;
        self.positions.retain(|(_, key), _| selected.contains(key));
        let first = moves.partition_point(|mv| mv.at < start);
        for mv in moves.drain(..first) {
            self.positions
                .entry((mv.strategy, mv.market))
                .or_default()
                .apply_lots(mv.lots, mv.price, None)?;
        }
        self.positions
            .retain(|_, position| !position.fifo.is_empty());
        self.moves = moves;
        Ok(())
    }

    pub(crate) fn fee_shares(&mut self) -> impl Iterator<Item = &mut Fill> {
        self.moves.iter_mut().filter_map(|m| m.fill.as_mut())
    }

    fn available(&self, end: i64) -> BTreeSet<Market> {
        self.markets
            .iter()
            .filter(|(_, scope)| scope.anchor.snapshot_us <= end)
            .map(|(key, _)| key.clone())
            .chain(self.positions.keys().map(|(_, key)| key.clone()))
            .chain(
                self.traded
                    .iter()
                    .filter(|(_, at)| **at <= end)
                    .map(|(key, _)| key.clone()),
            )
            .collect()
    }

    pub(crate) async fn price_window(
        &mut self,
        market: Option<&market_data::Feed>,
        start: i64,
        end: i64,
    ) -> Result<(BTreeMap<Market, MarketPrices>, i64)> {
        let active: BTreeSet<_> = self
            .positions
            .keys()
            .map(|(_, market)| market.clone())
            .chain(self.moves.iter().map(|mv| mv.market.clone()))
            .collect();
        let prices = service::prices(market, &active, start, end).await?;
        for (key, price) in &prices {
            ensure!(
                self.markets
                    .get(key)
                    .is_none_or(|scope| scope.multiplier == price.multiplier),
                "策略归因乘数与合约行情冲突"
            );
        }
        let end = self.restrict_to_prices(&prices, end);
        Ok((prices, end))
    }

    fn restrict_to_prices(&mut self, prices: &BTreeMap<Market, MarketPrices>, end: i64) -> i64 {
        let covered = service::covered_end(prices, end);
        self.moves
            .truncate(self.moves.partition_point(|mv| mv.at <= covered));
        covered
    }

    pub(crate) async fn timeline(
        self,
        prices: BTreeMap<Market, MarketPrices>,
        reference: Option<&reference_data::Feed>,
        query: service::Query<'_>,
    ) -> Result<StrategyReport> {
        let available = self.available(query.end_us);
        let selected = select_markets(&available, query.symbols)?;
        let mut rates = BTreeMap::new();
        if let Some(feed) = reference {
            // Every traded contract: the rate model is shown beside actual fees.
            let traded: BTreeSet<_> = self
                .moves
                .iter()
                .filter(|mv| mv.at >= query.start_us && mv.fill.is_some())
                .map(|mv| mv.market.clone())
                .collect();
            let rows = futures_util::future::join_all(traded.iter().map(|(venue, symbol)| {
                feed.history(
                    &self.anchor.source_id,
                    venue,
                    symbol,
                    query.start_us,
                    query.end_us,
                )
            }))
            .await;
            for (market, row) in traded.into_iter().zip(rows) {
                match row {
                    Ok(rows) => {
                        rates.insert(market, rows);
                    }
                    Err(error) => {
                        tracing::warn!(source_id=%self.anchor.source_id,error=?error,"strategy NAV fee observations unavailable")
                    }
                }
            }
        }
        let service::Query {
            start_us,
            end_us,
            through_us,
            max_points,
            curves,
            interval_us,
            ..
        } = query;
        tokio::task::spawn_blocking(move || {
            self.build(
                &prices,
                &rates,
                &available,
                &selected,
                (
                    start_us,
                    end_us,
                    through_us,
                    max_points,
                    curves,
                    interval_us,
                ),
            )
        })
        .await?
    }
}

#[derive(Default)]
struct Frame {
    portfolio: Amounts,
    markets: BTreeMap<Market, Amounts>,
    strategies: BTreeMap<String, Amounts>,
    quantities: BTreeMap<Market, (i64, i64)>,
}

fn frame(
    positions: &BTreeMap<PositionKey, netting::Position>,
    prices: &BTreeMap<Market, MarketPrices>,
    at: i64,
) -> Result<Frame> {
    let mut result = Frame::default();
    let mut marks = BTreeMap::new();
    for ((strategy, market), position) in positions {
        let mut values = Amounts {
            realized: position.realized_cny,
            ..Default::default()
        };
        let quantity = position.quantity();
        if quantity != 0 {
            let feed = prices.get(market).context("缺少策略持仓合约行情")?;
            let mark = match marks.entry(market) {
                std::collections::btree_map::Entry::Occupied(slot) => *slot.get(),
                std::collections::btree_map::Entry::Vacant(slot) => {
                    *slot.insert(feed.mark(at).with_context(|| {
                        format!("strategy NAV minute for {} at {at}", market_name(market))
                    })?)
                }
            };
            values.floating = position.valued(mark, feed.multiplier)?.floating_cny;
            let lots = result.quantities.entry(market.clone()).or_default();
            if quantity > 0 {
                values.long_value = quantity as f64 * mark * feed.multiplier;
                lots.0 = lots
                    .0
                    .checked_add(quantity)
                    .context("attribution long lots overflow")?;
            } else {
                values.short_value = -(quantity as f64) * mark * feed.multiplier;
                lots.1 = lots
                    .1
                    .checked_sub(quantity)
                    .context("attribution short lots overflow")?;
            }
        }
        result.portfolio += values;
        *result.markets.entry(market.clone()).or_default() += values;
        *result.strategies.entry(strategy.clone()).or_default() += values;
    }
    Ok(result)
}

#[derive(Default)]
struct WindowFees {
    portfolio: Fees,
    markets: BTreeMap<Market, Fees>,
    strategies: BTreeMap<String, Fees>,
    /// Only the sectors with a curve.
    sectors: BTreeMap<&'static str, Fees>,
}

fn apply(
    positions: &mut BTreeMap<PositionKey, netting::Position>,
    mv: &Move,
    multiplier: f64,
    rates: Option<&Vec<AccountRates>>,
    window: &mut WindowFees,
) -> Result<()> {
    let position = positions
        .entry((mv.strategy.clone(), mv.market.clone()))
        .or_default();
    // Crosses carry no fee.
    let Some(fill) = mv.fill.as_ref() else {
        return position.apply(mv.lots, mv.price, multiplier, Some(0.0));
    };
    let estimated = fill.estimated_fee(multiplier, rates.map(Vec::as_slice))?;
    let rate = fill.rate_fee(multiplier, rates.map(Vec::as_slice))?;
    let volume = fill.price * multiplier * fill.lots as f64;
    window
        .portfolio
        .add(volume, fill.commission_cny, estimated, rate)?;
    window.markets.entry(mv.market.clone()).or_default().add(
        volume,
        fill.commission_cny,
        estimated,
        rate,
    )?;
    window
        .strategies
        .entry(mv.strategy.clone())
        .or_default()
        .add(volume, fill.commission_cny, estimated, rate)?;
    for name in super::sectors::of(&mv.market.1) {
        if let Some(sector) = window.sectors.get_mut(name) {
            sector.add(volume, fill.commission_cny, estimated, rate)?;
        }
    }
    position.apply(
        mv.lots,
        mv.price,
        multiplier,
        fill.commission_cny.or(estimated),
    )
}

struct WindowCurves {
    portfolio: Sampler,
    markets: BTreeMap<Market, Sampler>,
    strategies: BTreeMap<String, Sampler>,
    /// Sector curves and each selected contract's sectors.
    sectors: BTreeMap<&'static str, Sampler>,
    sector_keys: BTreeMap<Market, Vec<&'static str>>,
}

impl WindowCurves {
    fn add(
        &mut self,
        at: i64,
        frame: &Frame,
        baseline: &Frame,
        fees: &WindowFees,
        max: usize,
    ) -> Result<()> {
        self.portfolio.add(
            point(at, frame.portfolio, baseline.portfolio, &fees.portfolio)?,
            max,
        );
        let no_fees = Fees::default();
        for (key, curve) in &mut self.markets {
            curve.add(
                point(
                    at,
                    frame.markets.get(key).copied().unwrap_or_default(),
                    baseline.markets.get(key).copied().unwrap_or_default(),
                    fees.markets.get(key).unwrap_or(&no_fees),
                )?,
                max,
            );
        }
        for (name, curve) in &mut self.strategies {
            curve.add(
                point(
                    at,
                    frame.strategies.get(name).copied().unwrap_or_default(),
                    baseline.strategies.get(name).copied().unwrap_or_default(),
                    fees.strategies.get(name).unwrap_or(&no_fees),
                )?,
                max,
            );
        }
        // Sectors sum their contracts at this valuation, before sampling.
        let keys = &self.sector_keys;
        let sum = |markets: &BTreeMap<Market, Amounts>, name: &str| {
            keys.iter()
                .filter(|(_, names)| names.contains(&name))
                .filter_map(|(key, _)| markets.get(key))
                .fold(Amounts::default(), |mut total, value| {
                    total += *value;
                    total
                })
        };
        for (name, curve) in &mut self.sectors {
            curve.add(
                point(
                    at,
                    sum(&frame.markets, name),
                    sum(&baseline.markets, name),
                    fees.sectors.get(name).unwrap_or(&no_fees),
                )?,
                max,
            );
        }
        Ok(())
    }
}

/// A requested symbol selects a contract by full `VENUE:contract` or contract code.
fn wanted(market: &Market, symbols: &[String]) -> bool {
    symbols.is_empty()
        || symbols.iter().any(|name| {
            name.eq_ignore_ascii_case(&market_name(market)) || name.eq_ignore_ascii_case(&market.1)
        })
}

impl Replay {
    /// The recorded multiplier, else the contract's market-data multiplier.
    fn multiplier(&self, market: &Market, prices: &BTreeMap<Market, MarketPrices>) -> Result<f64> {
        self.markets
            .get(market)
            .map(|scope| scope.multiplier)
            .or_else(|| prices.get(market).map(|price| price.multiplier))
            .with_context(|| format!("合约 {} 缺少乘数", market_name(market)))
    }

    fn build(
        mut self,
        prices: &BTreeMap<Market, MarketPrices>,
        rates: &BTreeMap<Market, Vec<AccountRates>>,
        available: &BTreeSet<Market>,
        selected: &BTreeSet<Market>,
        (start, end, through, max_points, curves, interval_us): (
            i64,
            i64,
            i64,
            usize,
            super::Curves,
            Option<i64>,
        ),
    ) -> Result<StrategyReport> {
        ensure!(
            self.anchor.snapshot_us <= start && start <= end && end <= through,
            "strategy NAV window not covered"
        );
        let baseline = frame(&self.positions, prices, start)?;
        let opening = |name: &str| -> BTreeMap<Market, i64> {
            self.positions
                .iter()
                .filter(|((owner, _), position)| owner == name && position.quantity() != 0)
                .map(|((_, market), position)| (market.clone(), position.quantity()))
                .collect()
        };
        let manual_closed = opening(netting::MANUAL_CLOSE);
        let unallocated_inventory = !opening(netting::UNALLOCATED).is_empty();
        let mut activity: BTreeMap<String, BTreeSet<Market>> = BTreeMap::new();
        for ((name, market), position) in &self.positions {
            if position.quantity() != 0 {
                activity
                    .entry(name.clone())
                    .or_default()
                    .insert(market.clone());
            }
        }
        for mv in &self.moves {
            activity
                .entry(mv.strategy.clone())
                .or_default()
                .insert(mv.market.clone());
        }

        let ticks = evaluation_times(start, end, self.moves.iter().map(|mv| mv.at));
        let active_cells = activity
            .values()
            .map(BTreeSet::len)
            .sum::<usize>()
            .max(self.positions.len());
        ensure!(
            ticks.len() <= 600_000 && ticks.len().saturating_mul(active_cells) <= 12_000_000,
            "native strategy NAV replay budget exceeded"
        );
        let tick_count = ticks
            .iter()
            .filter(|&&at| sample_tick(at, end, interval_us))
            .count()
            + usize::from(start < end);
        let sampler = || Sampler::new(tick_count, max_points);
        let sector_keys: BTreeMap<Market, Vec<&'static str>> = selected
            .iter()
            .filter(|_| curves == super::Curves::Sectors)
            .map(|key| (key.clone(), super::sectors::of(&key.1)))
            .collect();
        let sector_names: BTreeSet<&'static str> =
            sector_keys.values().flatten().copied().collect();
        let mut fees = WindowFees {
            sectors: sector_names
                .iter()
                .map(|name| (*name, Fees::default()))
                .collect(),
            ..WindowFees::default()
        };
        let mut curves = WindowCurves {
            portfolio: sampler(),
            sectors: sector_names.iter().map(|name| (*name, sampler())).collect(),
            sector_keys,
            markets: selected
                .iter()
                .filter(|_| curves == super::Curves::Markets)
                .map(|key| (key.clone(), sampler()))
                .collect(),
            strategies: activity
                .keys()
                .map(|name| (name.clone(), sampler()))
                .collect(),
        };
        if start < end {
            curves.add(start, &baseline, &baseline, &fees, max_points)?;
        }
        let mut next = 0;
        let mut terminal = None;
        for tick in ticks {
            while let Some(mv) = self.moves.get(next).filter(|mv| mv.at <= tick) {
                let multiplier = self.multiplier(&mv.market, prices)?;
                apply(
                    &mut self.positions,
                    mv,
                    multiplier,
                    rates.get(&mv.market),
                    &mut fees,
                )?;
                next += 1;
            }
            let frame = frame(&self.positions, prices, tick)?;
            if sample_tick(tick, end, interval_us) {
                curves.add(tick, &frame, &baseline, &fees, max_points)?;
            }
            terminal = Some(frame);
        }
        let terminal = terminal.context("missing final strategy valuation")?;
        let final_summary = point(end, terminal.portfolio, baseline.portfolio, &fees.portfolio)?;
        let mut market_summaries = Vec::with_capacity(selected.len());
        for key in selected {
            let values = terminal.markets.get(key).copied().unwrap_or_default();
            let (long_lots, short_lots) = terminal.quantities.get(key).copied().unwrap_or_default();
            let (initial_long, initial_short) =
                baseline.quantities.get(key).copied().unwrap_or_default();
            let fees = fees.markets.remove(key).unwrap_or_default();
            let summary = point(
                end,
                values,
                baseline.markets.get(key).copied().unwrap_or_default(),
                &fees,
            )?;
            market_summaries.push(MarketSummary {
                venue: key.0.clone(),
                symbol: key.1.clone(),
                long_lots,
                short_lots,
                realized_cny: summary.realized_cny,
                floating_cny: summary.floating_cny,
                nav_before_fees_cny: summary.nav_before_fees_cny,
                initial_net_lots: initial_long - initial_short,
                long_value_cny: values.long_value,
                short_value_cny: values.short_value,
                fees,
                summary,
                points: curves
                    .markets
                    .remove(key)
                    .map(|s| s.points)
                    .unwrap_or_default(),
            });
        }
        let strategies = curves
            .strategies
            .into_iter()
            .map(|(name, curve)| {
                let fees = fees.strategies.remove(&name).unwrap_or_default();
                let summary = point(
                    end,
                    terminal.strategies.get(&name).copied().unwrap_or_default(),
                    baseline.strategies.get(&name).copied().unwrap_or_default(),
                    &fees,
                )?;
                Ok(StrategySummary {
                    market_count: activity[&name].len(),
                    name,
                    fees,
                    summary,
                    points: curve.points,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let sectors = super::sectors::names()
            .filter_map(|name| {
                let points = curves.sectors.remove(name)?.points;
                Some(super::SectorCurve { name, points })
            })
            .collect();
        let reason = (fees.portfolio.missing_count != 0)
            .then(|| "部分归因成交缺少可验证的 CNY 手续费依据".into());
        let points = curves.portfolio.points;
        Ok(StrategyReport {
            report: Report {
                source_id: self.anchor.source_id,
                ready: true,
                reason,
                currency: "CNY",
                valuation: "native_strategy_attribution_completed_minute_close",
                settlement: None,
                snapshot_us: Some(self.anchor.snapshot_us),
                start_us: start,
                end_us: end,
                source_through_us: Some(through),
                fees: fees.portfolio,
                summary: Some(final_summary),
                markets: market_summaries,
                sectors,
                sampled: points.len() < tick_count,
                points,
                available_symbols: available.iter().map(market_name).collect(),
                selected_symbols: selected.iter().map(market_name).collect(),
                trading_segments_us: super::trading_segments(prices, start, end),
            },
            strategies,
            manual_closed,
            unallocated_inventory,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_futures::records::fixture;

    const BASE: i64 = 1_794_000_000_000_000;
    const M: &str = "SHFE:cu2612";
    const DAY: &str = "20261117";

    fn order(reference: &str) -> fixture::Order {
        fixture::Order::new(
            M,
            DAY,
            "ctp:1:2",
            reference,
            Side::Buy,
            Offset::Open,
            1,
            101.0,
        )
    }

    fn fill(trade: &str) -> fixture::Fill {
        fixture::Fill {
            trade_id: trade.into(),
            lots: 1,
            price: 101.0,
            commission: Some(2.0),
            order_id: 7,
        }
    }

    fn fixture(temp: &std::path::Path, before: impl FnOnce(&DB)) -> (DB, Source, Replay) {
        let db = fixture::open(temp);
        before(&db);
        let source = Source {
            id: "account".into(),
            account: "test".into(),
            adapter: "ctp".into(),
            rocksdb_path: temp.into(),
            enabled: true,
            sync: None,
            paper: None,
        };
        let request = netting::Initialize {
            strategy_groups: BTreeMap::from([(
                "g".into(),
                BTreeSet::from(["alpha".into(), "beta".into()]),
            )]),
            contracts: BTreeMap::from([(M.into(), netting::Contract { multiplier: 10.0 })]),
            positions: BTreeMap::new(),
            note: "flat synthetic anchor".into(),
        };
        let (mut anchor, ledger) =
            netting::Anchor::capture(&source, &db, request.note.clone()).unwrap();
        anchor.snapshot_us = BASE;
        let portfolio =
            netting::Portfolio::initialize("account", &request, &ledger, anchor).unwrap();
        let receipt = serde_json::to_value(&portfolio).unwrap();
        let replay =
            Replay::from_receipts(portfolio, vec![(0, "initialize".into(), Some(receipt))])
                .unwrap();
        (db, source, replay)
    }

    #[test]
    fn crosses_and_fill_shares_after_the_cut_replay_with_their_own_commission() {
        let temp = tempfile::tempdir().unwrap();
        let (db, source, mut replay) = fixture(temp.path(), |db| {
            // Before the anchor cut: already in the anchor allocation.
            fixture::put_order(
                db,
                BASE - 5,
                &order("1").share(
                    &fill("t0"),
                    netting::UNALLOCATED,
                    1,
                    Some(2.0),
                    fixture::FILLED,
                    BASE - 5,
                ),
            );
        });
        let quote = BASE + 9;
        for (leg, (side, name)) in [(Side::Buy, "alpha"), (Side::Sell, "beta")]
            .into_iter()
            .enumerate()
        {
            fixture::put_order(
                &db,
                BASE + 10 + leg as i64,
                &fixture::cross_leg(M, DAY, quote, 0, side, name, 1, 100.0, BASE + 10),
            );
        }
        let two = fixture::Fill {
            lots: 2,
            ..fill("t1")
        };
        let mut placed = order("2");
        placed.lots = 2;
        fixture::put_order(
            &db,
            BASE + 19,
            &placed.lifecycle(fixture::NEW, "exec", BASE + 19, BASE + 19),
        );
        fixture::put_trade(
            &db,
            BASE + 20,
            &placed.trade(&two, 2, Some(fixture::FILLED), BASE + 20),
        );
        fixture::put_order(
            &db,
            BASE + 21,
            &placed.share(&two, "alpha", 1, Some(1.5), fixture::FILLED, BASE + 21),
        );
        fixture::put_order(
            &db,
            BASE + 22,
            &placed.share(
                &two,
                netting::UNALLOCATED,
                1,
                Some(1.5),
                fixture::FILLED,
                BASE + 22,
            ),
        );
        replay
            .read_records(&source, &db, BASE, BASE + 100, &[])
            .unwrap();
        let moves: Vec<_> = replay
            .moves
            .iter()
            .map(|mv| {
                (
                    mv.at,
                    mv.strategy.as_str(),
                    mv.lots,
                    mv.price,
                    mv.fill.as_ref().map(|f| f.commission_cny),
                )
            })
            .collect();
        assert_eq!(
            moves,
            vec![
                (BASE + 10, "alpha", 1, 100.0, None),
                (BASE + 11, "beta", -1, 100.0, None),
                (BASE + 21, "alpha", 1, 101.0, Some(Some(1.5))),
                (BASE + 22, netting::UNALLOCATED, 1, 101.0, Some(Some(1.5))),
            ]
        );
    }

    /// Strategy, signed lots, price and commission of every replayed move.
    fn rows(replay: &Replay) -> Vec<(&str, i64, f64, Option<f64>)> {
        replay
            .moves
            .iter()
            .map(|mv| {
                let fee = mv.fill.as_ref().and_then(|f| f.commission_cny);
                (mv.strategy.as_str(), mv.lots, mv.price, fee)
            })
            .collect()
    }

    fn placed(reference: &str, side: Side, offset: Offset, lots: i64) -> fixture::Order {
        fixture::Order::new(M, DAY, "ctp:1:2", reference, side, offset, lots, 101.0)
    }

    #[test]
    fn a_close_by_hand_is_split_out_and_settles_when_the_strategy_closes() {
        use netting::{MANUAL_CLOSE, UNALLOCATED};
        let temp = tempfile::tempdir().unwrap();
        let (db, source, mut replay) = fixture(temp.path(), |_| {});
        let share = |at, order: &fixture::Order, id: &str, lots, price, name: &str, part| {
            let fill = fixture::Fill {
                lots,
                price,
                ..fill(id)
            };
            let fee = Some(part as f64);
            fixture::put_order(
                &db,
                BASE + at,
                &order.share(&fill, name, part, fee, fixture::FILLED, BASE + at),
            );
        };
        let exec = |at, order: &fixture::Order| {
            let record = order.lifecycle(fixture::NEW, "exec:b", BASE + at, BASE + at);
            fixture::put_order(&db, BASE + at, &record);
        };
        let buy = placed("1", Side::Buy, Offset::Open, 2);
        exec(10, &buy);
        share(11, &buy, "t1", 2, 100.0, "alpha", 2);
        // Another terminal sells 3: 2 close alpha's lots, 1 closes nothing of ours.
        let hand = placed("9", Side::Sell, Offset::Close, 3);
        let observed = hand.lifecycle(fixture::NEW, "observed", BASE + 12, BASE + 12);
        fixture::put_order(&db, BASE + 12, &observed);
        share(13, &hand, "t2", 3, 110.0, UNALLOCATED, 3);
        // Exec buys the excess back, then alpha's signal closes one lot.
        let back = placed("2", Side::Buy, Offset::Close, 1);
        exec(14, &back);
        share(15, &back, "t3", 1, 109.0, UNALLOCATED, 1);
        for (leg, (side, name)) in [(Side::Buy, UNALLOCATED), (Side::Sell, "alpha")]
            .into_iter()
            .enumerate()
        {
            let at = BASE + 16 + leg as i64;
            let leg = fixture::cross_leg(M, DAY, at, 0, side, name, 1, 105.0, at);
            fixture::put_order(&db, at, &leg);
        }
        replay
            .read_records(&source, &db, BASE, BASE + 100, &[])
            .unwrap();
        assert_eq!(
            rows(&replay),
            [
                ("alpha", 2, 100.0, Some(2.0)),
                (MANUAL_CLOSE, -2, 110.0, Some(2.0)),
                (UNALLOCATED, -1, 110.0, Some(1.0)),
                (MANUAL_CLOSE, 1, 109.0, Some(1.0)),
                (MANUAL_CLOSE, 1, 105.0, None),
                ("alpha", -1, 105.0, None),
            ]
        );
    }

    #[test]
    fn manual_opens_and_exec_orders_stay_unallocated() {
        use netting::UNALLOCATED;
        let temp = tempfile::tempdir().unwrap();
        let (db, source, mut replay) = fixture(temp.path(), |_| {});
        let held = placed("1", Side::Buy, Offset::Open, 1);
        let open = placed("8", Side::Sell, Offset::Open, 1);
        let own = placed("2", Side::Sell, Offset::Close, 1);
        let life = own.lifecycle(fixture::NEW, "exec:b", BASE + 12, BASE + 12);
        fixture::put_order(&db, BASE + 12, &life);
        for (at, order, id, name) in [
            (10, &held, "t1", "alpha"),
            (11, &open, "t2", UNALLOCATED),
            (13, &own, "t3", UNALLOCATED),
        ] {
            let record = order.share(&fill(id), name, 1, None, fixture::FILLED, BASE + at);
            fixture::put_order(&db, BASE + at, &record);
        }
        replay
            .read_records(&source, &db, BASE, BASE + 100, &[])
            .unwrap();
        let names: Vec<_> = rows(&replay).into_iter().map(|row| row.0).collect();
        assert_eq!(names, ["alpha", UNALLOCATED, UNALLOCATED]);
    }

    #[test]
    fn stop_and_retire_events_replay_and_retired_strategies_keep_their_fills() {
        let temp = tempfile::tempdir().unwrap();
        let (db, source, initial) = fixture(temp.path(), |_| {});
        let portfolio = {
            let request = netting::Initialize {
                strategy_groups: BTreeMap::from([(
                    "g".into(),
                    BTreeSet::from(["alpha".into(), "beta".into()]),
                )]),
                contracts: BTreeMap::from([(M.into(), netting::Contract { multiplier: 10.0 })]),
                positions: BTreeMap::new(),
                note: "flat synthetic anchor".into(),
            };
            let mut anchor = initial.anchor.clone();
            anchor.note = request.note.clone();
            netting::Portfolio::initialize("account", &request, &BTreeMap::new(), anchor).unwrap()
        };
        let change = |state: &netting::Portfolio, id: &str| netting::MemberChange {
            event_id: id.into(),
            expected_revision: state.revision,
            strategy_group: "g".into(),
            members: BTreeSet::from(["beta".into()]),
            note: "retire beta".into(),
        };
        let (stopped, stop) = portfolio
            .stop(&change(&portfolio, "halt"), BASE + 5)
            .unwrap();
        let (cut, _) = netting::Anchor::capture(&source, &db, "retire beta".into()).unwrap();
        let (retired, retire) = stopped
            .retire(&change(&stopped, "drop"), &cut, BASE + 6)
            .unwrap();
        // As loaded: only the anchor carries its receipt; roster events are
        // revisions only, and an unloaded receipt still proves continuity.
        assert_eq!(stop.revision, 1);
        assert_eq!(retire.revision, 2);
        let receipts = vec![
            (
                0,
                "initialize".into(),
                Some(serde_json::to_value(&portfolio).unwrap()),
            ),
            (1, "strategy_stop".into(), None),
            (2, "strategy_retire".into(), None),
        ];
        let mut replay = Replay::from_receipts(retired.clone(), receipts.clone()).unwrap();
        assert!(replay.members.contains("beta"));
        // Exec crosses beta out to alpha after the cut; the leg stays beta's.
        for (leg, (side, name)) in [(Side::Buy, "alpha"), (Side::Sell, "beta")]
            .into_iter()
            .enumerate()
        {
            fixture::put_order(
                &db,
                BASE + 10 + leg as i64,
                &fixture::cross_leg(M, DAY, BASE + 9, 0, side, name, 1, 100.0, BASE + 10),
            );
        }
        replay
            .read_records(&source, &db, BASE, BASE + 100, &[])
            .unwrap();
        let moves: Vec<_> = replay
            .moves
            .iter()
            .map(|mv| (mv.strategy.as_str(), mv.lots))
            .collect();
        assert_eq!(moves, vec![("alpha", 1), ("beta", -1)]);
        // A missing revision or an unloaded scope receipt is never skipped.
        let mut gap = receipts.clone();
        gap.remove(1);
        assert!(Replay::from_receipts(retired.clone(), gap).is_err());
        let mut scope = receipts.clone();
        scope[1] = (1, "scope_extension".into(), None);
        assert!(Replay::from_receipts(retired.clone(), scope).is_err());
        // Without the retired set, beta's anchor row and fills are unregistered.
        let mut forgotten = retired;
        forgotten.retired.clear();
        assert!(Replay::from_receipts(forgotten, receipts).is_err());
    }

    #[test]
    fn strategy_valuation_keeps_only_moves_and_contracts_through_the_price_cut() {
        let temp = tempfile::tempdir().unwrap();
        let (db, source, mut replay) = fixture(temp.path(), |_| {});
        let cut = BASE + MINUTE_US;
        let requested = cut + MINUTE_US;
        let late_market = "SHFE:ao2702";
        for (at, market, name) in [(cut, M, "alpha"), (cut + 1, late_market, "beta")] {
            let order = fixture::Order::new(
                market,
                DAY,
                "ctp:1:2",
                name,
                Side::Buy,
                Offset::Open,
                1,
                101.,
            );
            fixture::put_order(
                &db,
                at,
                &order.share(&fill(name), name, 1, Some(2.), fixture::FILLED, at),
            );
        }
        replay
            .read_records(&source, &db, BASE, requested, &[])
            .unwrap();
        assert_eq!(replay.available(requested).len(), 2);
        let key = market_key(M).unwrap();
        let prices = BTreeMap::from([(
            key.clone(),
            MarketPrices {
                multiplier: 10.,
                closes: BTreeMap::from([(cut, 101.)]),
                covered_through_us: Some(cut),
                ..Default::default()
            },
        )]);
        let end = replay.restrict_to_prices(&prices, requested);
        assert_eq!(end, cut);
        assert_eq!(replay.fee_shares().count(), 1);
        let available = replay.available(end);
        assert_eq!(available, BTreeSet::from([key]));
        let result = replay
            .build(
                &prices,
                &BTreeMap::new(),
                &available,
                &available,
                (BASE, end, requested, 80, super::Curves::Markets, None),
            )
            .unwrap();
        assert_eq!(result.report.end_us, cut);
        assert_eq!(result.report.source_through_us, Some(requested));
        assert_eq!(result.report.points.last().unwrap().timestamp_us, cut);
        assert_eq!(result.report.fees.actual_count, 1);
        assert_eq!(result.report.markets[0].long_lots, 1);
        assert_eq!(result.strategies.len(), 1);
        assert_eq!(result.strategies[0].name, "alpha");
        assert_eq!(result.strategies[0].summary.nav_after_fees_cny, Some(-2.));
    }

    /// Paper accounts: Manager-simulated moves replace Exec records and
    /// carry the configured fee rate for their offset.
    #[test]
    fn paper_moves_value_strategies_with_their_configured_fees() {
        use crate::native_futures::paper;
        let request = netting::Initialize {
            strategy_groups: BTreeMap::from([(
                "g".into(),
                BTreeSet::from(["alpha".into(), "beta".into()]),
            )]),
            contracts: BTreeMap::new(),
            positions: BTreeMap::new(),
            note: "paper ledger".into(),
        };
        let mut anchor = paper::anchor("paper01", request.note.clone()).unwrap();
        anchor.snapshot_us = BASE;
        let portfolio = netting::Portfolio::initialize(
            "paper01",
            &request,
            &netting::ExecLedger::new(),
            anchor,
        )
        .unwrap();
        let receipt = serde_json::to_value(&portfolio).unwrap();
        let mut replay =
            Replay::from_receipts(portfolio, vec![(0, "initialize".into(), Some(receipt))])
                .unwrap();
        let key = market_key(M).unwrap();
        let rebar = market_key("SHFE:rb2705").unwrap();
        let fill = |market: &Market, side, lots: i64, at| Fill {
            key_us: at,
            source_id: "paper01".into(),
            venue: market.0.clone(),
            symbol: market.1.clone(),
            trading_day: DAY.into(),
            trade_id: format!("paper:{at}"),
            side,
            offset: Offset::Open,
            lots,
            price: 100.,
            received_us: at,
            commission_cny: None,
            provisional_commission_cny: None,
            archived_fee_rate: Some(reference::Fee {
                per_lot: 2.,
                notional_rate: 0.,
            }),
        };
        let at = BASE + MINUTE_US;
        let moves = vec![
            paper::Move {
                at,
                market: key.clone(),
                strategy: "alpha".into(),
                lots: 2,
                price: 100.,
                fill: fill(&key, Side::Buy, 2, at),
            },
            paper::Move {
                at,
                market: key.clone(),
                strategy: "beta".into(),
                lots: -1,
                price: 100.,
                fill: fill(&key, Side::Sell, 1, at),
            },
            paper::Move {
                at,
                market: rebar.clone(),
                strategy: "alpha".into(),
                lots: -1,
                price: 100.,
                fill: fill(&rebar, Side::Sell, 1, at),
            },
        ];
        let end = at + MINUTE_US;
        replay
            .use_paper_moves(moves.clone(), BASE, end, &[])
            .unwrap();
        let prices = BTreeMap::from([
            (
                key.clone(),
                MarketPrices {
                    multiplier: 10.,
                    closes: BTreeMap::from([(at, 100.), (end, 103.)]),
                    ..Default::default()
                },
            ),
            (
                rebar.clone(),
                MarketPrices {
                    multiplier: 10.,
                    closes: BTreeMap::from([(at, 100.), (end, 98.)]),
                    ..Default::default()
                },
            ),
        ]);
        let available = replay.available(end);
        let result = replay
            .build(
                &prices,
                &BTreeMap::new(),
                &available,
                &available,
                (BASE, end, end, 80, super::Curves::Sectors, None),
            )
            .unwrap();
        let strategy = |name: &str| {
            result
                .strategies
                .iter()
                .find(|row| row.name == name)
                .unwrap()
                .summary
                .clone()
        };
        // alpha: copper +2 lots × 3 × 10 − 2 lots × 2 fee, rebar short 1 × 2 × 10 − 2;
        // beta: copper −1 × 3 × 10 − 2.
        assert_eq!(strategy("alpha").nav_after_fees_cny, Some(74.));
        assert_eq!(strategy("beta").nav_after_fees_cny, Some(-32.));
        assert_eq!(
            result.report.summary.as_ref().unwrap().nav_after_fees_cny,
            Some(42.)
        );
        assert_eq!(result.report.fees.estimated_count, 3);
        // Sector curves sum their contracts, fees included; 全商品 sums the commodities.
        let sectors: Vec<_> = result
            .report
            .sectors
            .iter()
            .map(|curve| (curve.name, curve.points.last().unwrap().nav_after_fees_cny))
            .collect();
        assert_eq!(
            sectors,
            [
                ("黑色", Some(18.)),
                ("有色", Some(24.)),
                ("全商品", Some(42.))
            ]
        );
        assert!(
            result
                .report
                .markets
                .iter()
                .all(|market| market.points.is_empty())
        );

        // An Exec-anchored ledger never accepts simulated moves.
        let temp = tempfile::tempdir().unwrap();
        let (_db, _source, mut exec) = fixture(temp.path(), |_| {});
        assert!(exec.use_paper_moves(moves, BASE, end, &[]).is_err());
    }

    #[test]
    fn contracts_never_registered_replay_from_the_anchor() {
        let temp = tempfile::tempdir().unwrap();
        let (db, source, mut replay) = fixture(temp.path(), |_| {});
        let rolled = "SHFE:ao2702";
        for (leg, (side, name)) in [(Side::Buy, "alpha"), (Side::Sell, "beta")]
            .into_iter()
            .enumerate()
        {
            fixture::put_order(
                &db,
                BASE + 10 + leg as i64,
                &fixture::cross_leg(rolled, DAY, BASE + 9, 0, side, name, 1, 100.0, BASE + 10),
            );
        }
        replay
            .read_records(&source, &db, BASE, BASE + 100, &[])
            .unwrap();
        let key = market_key(rolled).unwrap();
        assert_eq!(
            replay.available(BASE + 100),
            BTreeSet::from([market_key(M).unwrap(), key.clone()])
        );
        assert_eq!(replay.moves.len(), 2);
        // Valued with its market-data multiplier; none recorded means no value.
        assert!(replay.multiplier(&key, &BTreeMap::new()).is_err());
        assert_eq!(
            replay
                .multiplier(&market_key(M).unwrap(), &BTreeMap::new())
                .unwrap(),
            10.0
        );
        // A symbol request selects the unregistered contract alone.
        replay
            .read_records(&source, &db, BASE, BASE + 100, &["ao2702".into()])
            .unwrap();
        assert!(replay.moves.iter().all(|mv| mv.market == key));
        assert_eq!(replay.moves.len(), 2);
    }

    #[tokio::test]
    async fn closed_unregistered_contract_needs_no_minutes_or_multiplier_after_expiry() {
        let temp = tempfile::tempdir().unwrap();
        let (db, source, mut replay) = fixture(temp.path(), |_| {});
        let expired = "CFFEX:IC2612";
        for (t, side, offset) in [
            (1, Side::Buy, Offset::Open),
            (2, Side::Sell, Offset::CloseToday),
        ] {
            let at = BASE + t;
            let order = fixture::Order::new(
                expired,
                DAY,
                "ctp:1:2",
                &t.to_string(),
                side,
                offset,
                1,
                101.,
            );
            fixture::put_order(
                &db,
                at,
                &order.share(
                    &fill(&t.to_string()),
                    "alpha",
                    1,
                    Some(2.),
                    fixture::FILLED,
                    at,
                ),
            );
        }
        let start = BASE + 3;
        let end = start + MINUTE_US;
        let symbols = [expired.to_string()];
        replay
            .read_records(&source, &db, start, end, &symbols)
            .unwrap();
        let (prices, covered) = replay.price_window(None, start, end).await.unwrap();
        assert_eq!(covered, end);
        assert!(prices.is_empty());
        assert_eq!(replay.fee_shares().count(), 0);
        let result = replay
            .timeline(
                prices,
                None,
                service::Query {
                    start_us: start,
                    end_us: end,
                    through_us: end,
                    max_points: 50,
                    symbols: &symbols,
                    curves: Curves::Markets,
                    interval_us: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(result.report.selected_symbols, symbols);
        let points = &result.report.markets[0].points;
        assert_eq!(
            points.iter().map(|p| p.timestamp_us).collect::<Vec<_>>(),
            [start, BASE + MINUTE_US, end]
        );
        assert!(points.iter().all(|p| p.nav_after_fees_cny == Some(0.0)));
        assert_eq!(result.report.summary.unwrap().nav_after_fees_cny, Some(0.0));
    }

    #[tokio::test]
    async fn opposite_strategies_still_require_marks_and_start_move_keeps_its_fifo_cost() {
        let temp = tempfile::tempdir().unwrap();
        let (db, source, mut replay) = fixture(temp.path(), |_| {});
        let start = BASE + MINUTE_US;
        for (at, side, name, price) in [
            (BASE + 10, Side::Buy, "alpha", 100.),
            (BASE + 11, Side::Sell, "beta", 100.),
            (start, Side::Sell, "alpha", 108.),
        ] {
            fixture::put_order(
                &db,
                at,
                &fixture::cross_leg(M, DAY, at - 1, 0, side, name, 1, price, at),
            );
        }
        replay
            .read_records(&source, &db, start - 1, start - 1, &[])
            .unwrap();
        assert!(
            replay
                .price_window(None, start - 1, start - 1)
                .await
                .is_err()
        );
        assert_eq!(replay.positions.len(), 2);
        // Use a fresh replay of the same cross, with the close exactly at the start.
        let end = start + MINUTE_US;
        replay.positions.clear();
        replay.read_records(&source, &db, start, end, &[]).unwrap();
        assert_eq!(replay.moves.len(), 1);
        let key = market_key(M).unwrap();
        let prices = BTreeMap::from([(
            key.clone(),
            MarketPrices {
                multiplier: 10.,
                closes: BTreeMap::from([(start, 105.), (end, 106.)]),
                ..Default::default()
            },
        )]);
        let selected = BTreeSet::from([key]);
        let result = replay
            .build(
                &prices,
                &BTreeMap::new(),
                &selected,
                &selected,
                (start, end, end, 80, Curves::None, None),
            )
            .unwrap();
        let s = result.report.summary.unwrap();
        assert_eq!((s.realized_cny, s.floating_cny), (80., -60.));
        assert_eq!(s.nav_after_fees_cny, Some(20.));
    }

    #[test]
    fn unknown_strategy_or_foreign_store_is_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let (db, source, mut replay) = fixture(temp.path(), |_| {});
        fixture::put_order(
            &db,
            BASE + 10,
            &fixture::cross_leg(M, DAY, BASE, 0, Side::Buy, "gamma", 1, 100.0, BASE + 10),
        );
        assert!(
            replay
                .read_records(&source, &db, BASE, BASE + 100, &[])
                .is_err()
        );

        let other = tempfile::tempdir().unwrap();
        let (_, _, mut foreign) = fixture(other.path(), |_| {});
        assert!(
            foreign
                .read_records(&source, &db, BASE, BASE + 100, &[])
                .is_err()
        );
    }
}
