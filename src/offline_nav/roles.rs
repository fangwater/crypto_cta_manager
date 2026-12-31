//! Maker/Taker of synced fills that were stored without it, taken from the same
//! trades in Binance's export. The synced fills themselves stay untouched.
use super::*;
use crate::model::FillLiquidity;
use std::collections::HashMap;

const SECOND_US: i64 = 1_000_000;
/// Export times are whole seconds; a report may arrive a little later.
const LATE_US: i64 = 3 * SECOND_US;

#[derive(Serialize, Deserialize)]
struct Stored {
    /// The Exec database whose record keys these are.
    db_identity: String,
    /// Record key and whether it was a maker, in key order.
    roles: Vec<(i64, bool)>,
}

/// Shown after matching. Fills that carry a role prove how reliable it is.
#[derive(Debug, Default, PartialEq, Serialize)]
pub struct Review {
    pub unmarked: u64,
    pub unmarked_quote: f64,
    pub found: u64,
    pub found_quote: f64,
    pub marked: u64,
    pub marked_found: u64,
    pub marked_agree: u64,
    pub trades_left: u64,
    pub first_unmarked_us: Option<i64>,
    pub last_unmarked_us: Option<i64>,
}

pub(super) fn path(data: &Path, source_id: &str) -> Result<PathBuf> {
    Ok(data
        .join("roles")
        .join(format!("{}.bin", safe_id(source_id)?)))
}

/// Roles by record key; empty when none were prepared for this database.
pub(super) fn read(path: &Path, meta: &Meta) -> Result<BTreeMap<i64, bool>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error.into()),
    };
    let stored: Stored =
        rmp_serde::from_slice(&bytes).with_context(|| format!("invalid {}", path.display()))?;
    if stored.db_identity != meta.db_identity {
        tracing::warn!(
            source_id = meta.source_id,
            "fill roles are of another database"
        );
        return Ok(BTreeMap::new());
    }
    Ok(stored.roles.into_iter().collect())
}

/// Symbol, buy, and price and quantity in units of 1e-8.
type Same = (String, bool, i64, i64);

fn same(symbol: &str, buy: bool, price: f64, quantity: f64) -> Same {
    let units = |value: f64| (value * 1e8).round() as i64;
    (symbol.into(), buy, units(price), units(quantity))
}

/// Pair every synced fill with one exported trade and store the missing roles.
pub fn import(data: &Path, source_id: &str, inputs: Vec<impl Read>) -> Result<Review> {
    let generation = current(data, source_id)?.context("sync the account first")?;
    let account = read_account(&generation)?;
    let from = account.totals.first_fill_us.context("account is empty")? - LATE_US;
    let mut trades = HashMap::<Same, Vec<(i64, bool)>>::new();
    history::visit_trades(inputs, |trade| {
        if trade.second_us >= from {
            let key = same(&trade.symbol, trade.buy, trade.price, trade.quantity);
            trades
                .entry(key)
                .or_default()
                .push((trade.second_us, trade.maker));
        }
        Ok(())
    })?;
    let store = DB::open_cf_for_read_only(
        &Options::default(),
        generation.join("persist_manager"),
        ["default", UNIFORM_ORDERS_CF],
        false,
    )?;
    let cf = store.cf_handle(UNIFORM_ORDERS_CF).context("no fills")?;
    let mut fills = HashMap::<Same, Vec<(i64, i64, Option<bool>)>>::new();
    for row in store.iterator_cf(cf, rocksdb::IteratorMode::Start) {
        let (key, value) = row?;
        let event = decode_uniform_order(&key, &value)?;
        if event.order_type_code == crate::model::INTERNAL_CROSS_ORDER_TYPE_CODE {
            continue;
        }
        let role = match event.fill_liquidity {
            Some(FillLiquidity::Maker) => Some(true),
            Some(FillLiquidity::Taker) => Some(false),
            Some(FillLiquidity::Unknown) | None => None,
        };
        let buy = event.side_code == 1;
        fills
            .entry(same(&event.symbol, buy, event.price, event.amount_update))
            .or_default()
            .push((event.update_ts_us, event.event_ts_us, role));
    }
    let mut review = Review::default();
    let mut roles = Vec::new();
    for (key, mut fills) in fills {
        let quote = key.2 as f64 * key.3 as f64 / 1e16;
        let mut trades = trades.remove(&key).unwrap_or_default();
        fills.sort_unstable();
        trades.sort_unstable();
        let mut trades = trades.into_iter().peekable();
        for (ts, record, role) in fills {
            // Too old for this fill, and so for every later one.
            while trades.next_if(|t| t.0 < ts - LATE_US).is_some() {
                review.trades_left += 1;
            }
            let found = trades.next_if(|t| t.0 <= ts + SECOND_US).map(|t| t.1);
            if let Some(role) = role {
                review.marked += 1;
                review.marked_found += u64::from(found.is_some());
                review.marked_agree += u64::from(found == Some(role));
                continue;
            }
            review.unmarked += 1;
            review.unmarked_quote += quote;
            let first = review.first_unmarked_us.get_or_insert(ts);
            *first = ts.min(*first);
            review.last_unmarked_us = review.last_unmarked_us.max(Some(ts));
            if let Some(maker) = found {
                review.found += 1;
                review.found_quote += quote;
                roles.push((record, maker));
            }
        }
        review.trades_left += trades.count() as u64;
    }
    review.trades_left += trades.values().map(|rows| rows.len() as u64).sum::<u64>();
    roles.sort_unstable();
    let path = path(data, source_id)?;
    let root = path.parent().context("no directory")?;
    fs::create_dir_all(root)?;
    let mut file = tempfile::NamedTempFile::new_in(root)?;
    file.write_all(&rmp_serde::to_vec(&Stored {
        db_identity: account.meta.db_identity,
        roles,
    })?)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(review)
}
