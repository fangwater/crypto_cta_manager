//! Fills older than the account's opening snapshot, from Binance's official
//! trade-history export. Kept apart from synced generations: the online part of
//! a curve is never recomputed from exported trades.
use super::*;
use crate::nav::NavTotals;
use std::collections::BTreeSet;

const HEADER: &str = "\u{feff}\"Uid\",\"Time(UTC)\",\"Symbol\",\"Side\",\"Position Side\",\"Price\",\"Quantity\",\"Amount\",\"Fee\",\"Realized Profit\",\"Buyer\",\"Maker\",\"Trade Id\",\"Order Id\"";
const SECOND_US: i64 = 1_000_000;

struct Trade {
    second_us: i64,
    id: u64,
    symbol: String,
    buy: bool,
    maker: bool,
    price: f64,
    quantity: f64,
}

/// What the import found, for review before trusting the extended curve.
#[derive(Debug, Serialize)]
pub struct Review {
    pub fills: u64,
    pub ignored_after_snapshot: u64,
    pub start_us: i64,
    pub cut_us: i64,
    /// Position held at `start_us`: snapshot quantity minus the exported fills.
    pub opening: BTreeMap<String, f64>,
    /// Fees Binance charged, by fee asset; the page shows the configured rates.
    pub charged_fees: BTreeMap<String, f64>,
}

pub fn dir(data: &Path, source_id: &str) -> Result<PathBuf> {
    Ok(data.join("history").join(safe_id(source_id)?))
}

fn parse(line: &str) -> Result<(String, Trade, f64, String)> {
    let fields: Vec<_> = line
        .strip_prefix('"')
        .and_then(|line| line.strip_suffix('"'))
        .context("unquoted row")?
        .split("\",\"")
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
    };
    ensure!(position == "BOTH", "hedge-mode trades are not supported");
    ensure!(
        side == if trade.buy { "BUY" } else { "SELL" },
        "side conflict"
    );
    ensure!(
        !symbol.is_empty()
            && symbol
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()),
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
    let (fee, asset) = fee.split_once(' ').context("fee has no asset")?;
    Ok((uid.into(), trade, fee.parse()?, asset.into()))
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

/// Replace the account's history with `[start_us, opening snapshot)` of a CSV.
/// `opening_price` supplies the price at `start_us` for positions already held.
pub fn import(
    data: &Path,
    source_id: &str,
    start_us: i64,
    input: impl Read,
    opening_price: impl Fn(&str, i64) -> Result<Option<f64>>,
) -> Result<Review> {
    let generation = current(data, source_id)?.context("sync the account first")?;
    let mut meta = read_account(&generation)?.meta;
    let cut_us = meta
        .snapshot_ts_us
        .context("account has no opening snapshot")?;
    ensure!(start_us < cut_us, "history must start before the snapshot");
    let mut lines = BufReader::new(input).lines();
    ensure!(
        lines.next().context("file is empty")??.trim_end() == HEADER,
        "unexpected CSV header"
    );
    let (mut uids, mut ids, mut trades) = (BTreeSet::new(), BTreeSet::new(), Vec::new());
    let mut review = Review {
        fills: 0,
        ignored_after_snapshot: 0,
        start_us,
        cut_us,
        opening: BTreeMap::new(),
        charged_fees: BTreeMap::new(),
    };
    for (index, line) in lines.enumerate() {
        let (uid, trade, fee, asset) =
            parse(line?.trim_end()).with_context(|| format!("CSV row {}", index + 2))?;
        uids.insert(uid);
        ensure!(uids.len() == 1, "file holds more than one account");
        ensure!(
            ids.insert((trade.symbol.clone(), trade.id)),
            "duplicate trade id in row {}",
            index + 2
        );
        ensure!(trade.second_us >= start_us, "trade precedes the start");
        // Times have one-second precision, so this second could be either side.
        ensure!(
            trade.second_us != cut_us.div_euclid(SECOND_US) * SECOND_US,
            "a trade shares the snapshot's second"
        );
        if trade.second_us > cut_us {
            review.ignored_after_snapshot += 1;
            continue;
        }
        *review.charged_fees.entry(asset).or_default() += fee;
        trades.push(trade);
    }
    ensure!(!trades.is_empty(), "no trades before the snapshot");
    trades.sort_by(|a, b| (a.second_us, &a.symbol, a.id).cmp(&(b.second_us, &b.symbol, b.id)));

    let mut held: BTreeMap<String, f64> = BTreeMap::new();
    let mut traded: BTreeMap<String, f64> = BTreeMap::new();
    for p in &meta.opening {
        ensure!(p.venue_code == 1, "only USD-M positions are supported");
        *held.entry(p.symbol.clone()).or_default() += p.quantity;
    }
    for t in &trades {
        *held.entry(t.symbol.clone()).or_default() -= if t.buy { t.quantity } else { -t.quantity };
        *traded.entry(t.symbol.clone()).or_default() += t.quantity;
    }
    meta.opening.clear();
    for (symbol, quantity) in held {
        // Summing decimal lots leaves float dust, far below any real position.
        let quantity = (quantity * 1e8).round() / 1e8;
        if quantity.abs() <= 1e-12 * traded.get(&symbol).copied().unwrap_or_default()
            || quantity == 0.0
        {
            continue;
        }
        let price = opening_price(&symbol, start_us)?
            .with_context(|| format!("{symbol} was held at the start but has no price"))?;
        review.opening.insert(symbol.clone(), quantity);
        meta.opening.push(Opening {
            symbol,
            venue_code: 1,
            quantity,
            reference_price: Some(price),
        });
    }
    meta.db_identity = "binance-trade-export".into();
    meta.uniform_revision = 0;
    meta.snapshot_ts_us = Some(start_us);
    meta.allocations.clear();

    let root = data.join("history");
    fs::create_dir_all(&root)?;
    let staging = tempfile::Builder::new()
        .prefix(".import-")
        .tempdir_in(&root)?;
    let mut writer = Replica::create(staging.path(), 0)?;
    let (mut second, mut offset) = (0, 0);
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
    }
    let mut totals = writer.finish()?;
    for p in &meta.opening {
        totals.symbols.insert(p.symbol.clone(), start_us);
    }
    review.fills = totals.fills;
    write_account(staging.path(), &Account { meta, totals })?;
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
