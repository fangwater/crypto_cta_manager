//! Fills older than the account's opening snapshot, from Binance's official
//! trade-history export. Kept apart from synced generations: the online part of
//! a curve is never recomputed from exported trades.
use super::*;
use crate::nav::NavTotals;
use std::collections::BTreeSet;

/// Marks an account record as made from an official export.
pub const IDENTITY: &str = "binance-trade-export";
const HEADER: &str = "\u{feff}Uid,Time(UTC),Symbol,Side,Position Side,Price,Quantity,Amount,Fee,Realized Profit,Buyer,Maker,Trade Id,Order Id";
const SECOND_US: i64 = 1_000_000;

pub(super) struct Trade {
    pub second_us: i64,
    id: u64,
    pub symbol: String,
    pub buy: bool,
    pub maker: bool,
    pub price: f64,
    pub quantity: f64,
    fee: f64,
    fee_asset: String,
}

/// What the import found, for review before trusting the extended curve.
#[derive(Debug, Serialize)]
pub struct Review {
    pub fills: u64,
    pub ignored_after_snapshot: u64,
    /// Trades in the very second of the cut that the synced account lacks.
    pub kept_in_shared_second: u64,
    pub start_us: i64,
    pub cut_us: i64,
    /// Position held at `start_us`: snapshot quantity minus the exported fills.
    pub opening: BTreeMap<String, f64>,
    /// Fees Binance charged, by fee asset.
    pub charged_fees: BTreeMap<String, f64>,
}

pub fn dir(data: &Path, source_id: &str) -> Result<PathBuf> {
    Ok(data.join("history").join(safe_id(source_id)?))
}

fn parse(line: &str) -> Result<(String, Trade)> {
    // No value holds a comma or a quote, and some exports leave the quotes out.
    let fields: Vec<_> = line
        .split(',')
        .map(|field| {
            field
                .strip_prefix('"')
                .and_then(|field| field.strip_suffix('"'))
                .unwrap_or(field)
        })
        .collect();
    let [
        uid,
        time,
        symbol,
        side,
        position,
        price,
        quantity,
        amount,
        fee,
        _,
        buyer,
        maker,
        id,
        _,
    ] = fields[..]
    else {
        bail!("unexpected column count")
    };
    let flag = |text: &str| match text {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => bail!("unexpected flag {text:?}"),
    };
    let (fee, fee_asset) = fee.split_once(' ').context("fee has no asset")?;
    let trade = Trade {
        second_us: chrono::NaiveDateTime::parse_from_str(time, "%Y-%m-%d %H:%M:%S")?
            .and_utc()
            .timestamp_micros(),
        id: id.parse()?,
        symbol: symbol.into(),
        buy: flag(buyer)?,
        maker: flag(maker)?,
        price: price.parse()?,
        quantity: quantity.parse()?,
        fee: fee.parse()?,
        fee_asset: fee_asset.into(),
    };
    ensure!(position == "BOTH", "hedge-mode trades are not supported");
    ensure!(
        side == if trade.buy { "BUY" } else { "SELL" },
        "side conflict"
    );
    ensure!(
        !symbol.is_empty()
            // Some contracts have Chinese names, never separators or dots.
            && symbol
                .chars()
                .all(|c| c.is_alphanumeric() && !c.is_ascii_lowercase()),
        "unexpected symbol"
    );
    ensure!(
        trade.price.is_finite()
            && trade.price > 0.0
            && trade.quantity.is_finite()
            && trade.quantity > 0.0,
        "invalid price or quantity"
    );
    let amount: f64 = amount.parse()?;
    ensure!(
        (trade.price * trade.quantity - amount).abs() <= 1e-6 * amount.max(1.0),
        "amount is not price times quantity"
    );
    // Otherwise the fee would need a price before it could be added up.
    ensure!(
        trade.fee.is_finite() && ["USDT", "USDC", "BUSD"].contains(&fee_asset),
        "fee is not in a quote currency"
    );
    Ok((uid.into(), trade))
}

/// Every trade of one account's export files, checked and without duplicates.
pub(super) fn visit_trades(
    inputs: Vec<impl Read>,
    mut visit: impl FnMut(Trade) -> Result<()>,
) -> Result<()> {
    let (mut uids, mut ids) = (BTreeSet::new(), BTreeSet::new());
    for input in inputs {
        let mut lines = BufReader::new(input).lines();
        ensure!(
            lines
                .next()
                .context("file is empty")??
                .trim_end()
                .replace('"', "")
                == HEADER,
            "unexpected CSV header"
        );
        for (index, line) in lines.enumerate() {
            let (uid, trade) =
                parse(line?.trim_end()).with_context(|| format!("CSV row {}", index + 2))?;
            uids.insert(uid);
            ensure!(uids.len() == 1, "file holds more than one account");
            ensure!(
                ids.insert((trade.symbol.clone(), trade.id)),
                "duplicate trade id in row {}",
                index + 2
            );
            visit(trade)?;
        }
    }
    Ok(())
}

/// Uniform row with an empty strategy: the exchange does not know the strategy.
fn payload(trade: &Trade, ts: i64) -> Vec<u8> {
    let mut row = ts.to_le_bytes().to_vec();
    row.extend((trade.symbol.len() as u16).to_le_bytes());
    row.extend(trade.symbol.as_bytes());
    for _ in 0..7 {
        row.extend(ts.to_le_bytes());
    }
    row.extend([1, 1, if trade.buy { 1 } else { 2 }]);
    for value in [trade.price, 0.0, trade.quantity, trade.quantity] {
        row.extend(value.to_le_bytes());
    }
    row.push(3);
    row.extend(0_u32.to_le_bytes());
    row.extend(0_u16.to_le_bytes());
    row.extend([0; 83]);
    row.push(if trade.maker { 1 } else { 2 });
    row
}

/// Synced fills just after the cut: symbol, buy, price and quantity.
fn fills_after(generation: &Path, cut_us: i64) -> Result<Vec<(String, bool, f64, f64)>> {
    let families = ["default", UNIFORM_ORDERS_CF];
    let store = generation.join("persist_manager");
    let db = DB::open_cf_for_read_only(&Options::default(), store, families, false)?;
    let cf = db.cf_handle(UNIFORM_ORDERS_CF).context("no fills")?;
    let mut fills = Vec::new();
    for row in db.iterator_cf(cf, rocksdb::IteratorMode::Start) {
        let (key, value) = row?;
        let event = decode_uniform_order(&key, &value)?;
        if event.update_ts_us > cut_us && event.update_ts_us <= cut_us + 2 * SECOND_US {
            let buy = event.side_code == 1;
            fills.push((event.symbol, buy, event.price, event.amount_update));
        }
    }
    Ok(fills)
}

/// Replace the account's history with `[start_us, cut)` of consecutive CSVs.
/// `opening_price` supplies the price at `start_us` for positions already held.
pub fn import(
    data: &Path,
    source_id: &str,
    start_us: i64,
    inputs: Vec<impl Read>,
    opening_price: impl Fn(&str, i64) -> Result<Option<f64>>,
) -> Result<Review> {
    let generation = current(data, source_id)?.context("sync the account first")?;
    let account = read_account(&generation)?;
    let (cut_us, held_at_cut) = account.cut()?.context("account has no fills yet")?;
    let mut meta = account.meta;
    ensure!(start_us < cut_us, "history must start before the snapshot");
    let cut_second = cut_us.div_euclid(SECOND_US) * SECOND_US;
    let mut shared = Vec::new();
    let mut trades = Vec::new();
    let mut review = Review {
        fills: 0,
        ignored_after_snapshot: 0,
        kept_in_shared_second: 0,
        start_us,
        cut_us,
        opening: BTreeMap::new(),
        charged_fees: BTreeMap::new(),
    };
    visit_trades(inputs, |trade| {
        ensure!(trade.second_us >= start_us, "trade precedes the start");
        if trade.second_us == cut_second {
            shared.push(trade);
        } else if trade.second_us > cut_us {
            review.ignored_after_snapshot += 1;
        } else {
            trades.push(trade);
        }
        Ok(())
    })?;
    // Times have one-second precision, so this second could be either side: what
    // the synced account has after the cut is there already, the rest is older.
    if !shared.is_empty() {
        let mut synced = fills_after(&generation, cut_us)?;
        for trade in shared {
            let same = synced.iter().position(|(symbol, buy, price, quantity)| {
                *symbol == trade.symbol
                    && *buy == trade.buy
                    && (price - trade.price).abs() <= 1e-9 * trade.price
                    && (quantity - trade.quantity).abs() <= 1e-9 * trade.quantity
            });
            if let Some(index) = same {
                synced.swap_remove(index);
                review.ignored_after_snapshot += 1;
            } else {
                review.kept_in_shared_second += 1;
                trades.push(trade);
            }
        }
    }
    ensure!(!trades.is_empty(), "no trades before the snapshot");
    trades.sort_by(|a, b| (a.second_us, &a.symbol, a.id).cmp(&(b.second_us, &b.symbol, b.id)));

    let mut closed: BTreeMap<String, i64> = trades.iter().map(|t| (t.symbol.clone(), 0)).collect();
    let mut held: BTreeMap<String, f64> = BTreeMap::new();
    let mut traded: BTreeMap<String, f64> = BTreeMap::new();
    for p in &held_at_cut {
        ensure!(p.venue_code == 1, "only USD-M positions are supported");
        *held.entry(p.symbol.clone()).or_default() += p.quantity;
        closed.remove(&p.symbol);
    }
    for t in &trades {
        *held.entry(t.symbol.clone()).or_default() -= if t.buy { t.quantity } else { -t.quantity };
        *traded.entry(t.symbol.clone()).or_default() += t.quantity;
    }
    meta.opening.clear();
    let mut unpriced = Vec::new();
    for (symbol, quantity) in held {
        // Summing decimal lots leaves float dust, far below any real position.
        let quantity = (quantity * 1e8).round() / 1e8;
        if quantity.abs() <= 1e-12 * traded.get(&symbol).copied().unwrap_or_default()
            || quantity == 0.0
        {
            continue;
        }
        let Some(price) = opening_price(&symbol, start_us)? else {
            unpriced.push(symbol);
            continue;
        };
        review.opening.insert(symbol.clone(), quantity);
        meta.opening.push(Opening {
            symbol,
            venue_code: 1,
            quantity,
            reference_price: Some(price),
        });
    }
    ensure!(
        unpriced.is_empty(),
        "held at the start but without a price: {}",
        unpriced.join(" ")
    );
    meta.db_identity = IDENTITY.into();
    meta.uniform_revision = 0;
    meta.snapshot_ts_us = Some(start_us);
    meta.strategy_opening = None;
    meta.allocations.clear();
    meta.seal()?;

    let root = data.join("history");
    fs::create_dir_all(&root)?;
    let staging = tempfile::Builder::new()
        .prefix(".import-")
        .tempdir_in(&root)?;
    let mut writer = Replica::create(staging.path(), 0)?;
    let (mut second, mut offset) = (0, 0);
    let mut charged = BTreeMap::<String, Vec<(i64, f64)>>::new();
    for trade in &trades {
        offset = if trade.second_us == second {
            offset + 1
        } else {
            0
        };
        ensure!(offset < SECOND_US, "too many trades in one second");
        second = trade.second_us;
        let ts = second + offset;
        writer.add(format!("{ts:020}").as_bytes(), &payload(trade, ts))?;
        let asset = trade.fee_asset.clone();
        *review.charged_fees.entry(asset).or_default() += trade.fee;
        let own = charged.entry(trade.symbol.clone()).or_default();
        own.push((ts, trade.fee));
        if let Some(last) = closed.get_mut(&trade.symbol) {
            *last = (*last).max(ts);
        }
    }
    fees::write(staging.path(), &charged)?;
    let mut totals = writer.finish()?;
    for p in &meta.opening {
        totals.symbols.insert(p.symbol.clone(), start_us);
    }
    review.fills = totals.fills;
    write_account(
        staging.path(),
        &Account {
            meta,
            totals,
            closed,
            fees: None,
        },
    )?;
    // Verify that the page can load it before replacing the previous history.
    load(staging.path())?;
    let target = dir(data, source_id)?;
    let old = root.join(format!(".old-{source_id}"));
    if target.exists() {
        fs::rename(&target, &old)?;
    }
    fs::rename(staging.keep(), &target)?;
    if old.exists() {
        fs::remove_dir_all(&old)?;
    }
    Ok(review)
}

pub fn add_totals(a: &NavTotals, b: &NavTotals) -> NavTotals {
    NavTotals {
        fill_count: a.fill_count + b.fill_count,
        volume_quote: a.volume_quote + b.volume_quote,
        maker_fill_count: a.maker_fill_count + b.maker_fill_count,
        maker_volume_quote: a.maker_volume_quote + b.maker_volume_quote,
        taker_fill_count: a.taker_fill_count + b.taker_fill_count,
        taker_volume_quote: a.taker_volume_quote + b.taker_volume_quote,
        unknown_liquidity_fill_count: a.unknown_liquidity_fill_count
            + b.unknown_liquidity_fill_count,
        unknown_liquidity_volume_quote: a.unknown_liquidity_volume_quote
            + b.unknown_liquidity_volume_quote,
        realized_pnl_before_fee_quote: a.realized_pnl_before_fee_quote
            + b.realized_pnl_before_fee_quote,
        estimated_trading_fee_quote: a.estimated_trading_fee_quote + b.estimated_trading_fee_quote,
        realized_pnl_after_fee_quote: a.realized_pnl_after_fee_quote
            + b.realized_pnl_after_fee_quote,
        floating_pnl_quote: a.floating_pnl_quote + b.floating_pnl_quote,
        nav_change_before_fee_quote: a.nav_change_before_fee_quote + b.nav_change_before_fee_quote,
        nav_change_after_fee_quote: a.nav_change_after_fee_quote + b.nav_change_after_fee_quote,
    }
}
