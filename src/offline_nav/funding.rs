//! Estimated funding with the online rule: the position just before the scheduled
//! hour, times the published rate and the mark price at that settlement.
use super::serve::{Point, Timeline};
use crate::funding_rates::{FundingEstimateRecord, FundingRate, supported_symbol};
use crate::nav::{NavTimelineCache, NavTimelineReport};
use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

/// Column of the cumulative funding in a [`Point`].
const FUNDING: usize = 6;

/// One symbol's settlements, written by `offline_fetch_marks.py`.
#[derive(Deserialize)]
struct RateFile {
    from_ms: i64,
    /// Every settlement up to here is included.
    through_ms: i64,
    rows: Vec<(i64, f64, Option<f64>)>,
}

struct Known {
    from_ms: i64,
    through_ms: i64,
    rows: Arc<Vec<FundingRate>>,
}

/// Rate files, read again only after they were replaced.
pub struct Rates {
    root: PathBuf,
    known: Mutex<HashMap<String, (SystemTime, Arc<Known>)>>,
}

impl Rates {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            known: Mutex::default(),
        }
    }

    /// Changes whenever a file is added or replaced.
    pub fn version(&self) -> Option<SystemTime> {
        std::fs::metadata(&self.root).ok()?.modified().ok()
    }

    fn get(&self, symbol: &str) -> Result<Option<Arc<Known>>> {
        let path = self.root.join(format!("{symbol}.json"));
        let version = match std::fs::metadata(&path) {
            Ok(file) => file.modified()?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let lock = || self.known.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((held, known)) = lock().get(symbol)
            && *held == version
        {
            return Ok(Some(known.clone()));
        }
        let file: RateFile = serde_json::from_slice(&std::fs::read(&path)?)
            .with_context(|| format!("invalid {}", path.display()))?;
        let rows = file
            .rows
            .into_iter()
            .map(|(ts_ms, rate, mark_price)| FundingRate {
                venue_code: 1,
                symbol: symbol.into(),
                ts_us: ts_ms * 1000,
                rate,
                mark_price,
                rate_type: "Regular".into(),
            })
            .collect();
        let known = Arc::new(Known {
            from_ms: file.from_ms,
            through_ms: file.through_ms,
            rows: Arc::new(rows),
        });
        lock().insert(symbol.into(), (version, known.clone()));
        Ok(Some(known))
    }
}

/// Add estimated funding to every series. Symbols whose settlements are not all
/// known are listed; what is known of them is still counted, never guessed.
/// `closed` symbols are flat after the given time, so later rates are irrelevant.
pub fn add(
    timeline: &mut Timeline,
    cache: &NavTimelineCache,
    report: &NavTimelineReport,
    known: &Rates,
    closed: &BTreeMap<String, i64>,
) -> Result<()> {
    let mut missing = BTreeSet::new();
    let mut rates = BTreeMap::new();
    for symbol in &report.selected_symbols {
        if !supported_symbol(symbol) {
            missing.insert(symbol.clone());
            continue;
        }
        let Some(file) = known.get(symbol)? else {
            missing.insert(symbol.clone());
            continue;
        };
        let end_us = closed
            .get(symbol)
            .map_or(report.end_ts_us, |last| report.end_ts_us.min(*last));
        if file.from_ms > file.through_ms || file.through_ms < end_us / 1000 {
            missing.insert(symbol.clone());
        }
        rates.insert(symbol.clone(), file.rows.clone());
    }
    let measured = cache.estimate_funding_parallel(report, true, &rates)?;
    missing.extend(measured.skipped_by_symbol.into_keys());
    let records = &measured.records;
    let start = report.start_ts_us;
    let total: fn(&FundingEstimateRecord) -> f64 = |r| r.income_quote;
    timeline.funding = accumulate(&mut timeline.points, start, records.iter(), total);
    let mut by_symbol = BTreeMap::<&str, Vec<&FundingEstimateRecord>>::new();
    for record in records {
        by_symbol.entry(&record.symbol).or_default().push(record);
    }
    for row in &mut timeline.symbols {
        let own = by_symbol.remove(row.name.as_str()).unwrap_or_default();
        row.funding = accumulate(&mut row.points, start, own.into_iter(), total);
    }
    for row in &mut timeline.strategies {
        let name = row.name.clone();
        row.funding = accumulate(&mut row.points, start, records.iter(), |r| {
            r.strategies.get(&name).copied().unwrap_or(0.0)
        });
    }
    timeline.funding_missing = missing;
    Ok(())
}

/// Records and points are both in time order; the first point is the zero line.
fn accumulate<'a>(
    points: &mut [Point],
    start_us: i64,
    records: impl Iterator<Item = &'a FundingEstimateRecord>,
    amount: impl Fn(&FundingEstimateRecord) -> f64,
) -> f64 {
    let mut records = records.peekable();
    let mut income = 0.0;
    for point in points {
        while records
            .peek()
            .is_some_and(|r| (r.ts_us / 1000) as f64 <= point[0])
        {
            income += amount(records.next().unwrap());
        }
        point[FUNDING] = if point[0] as i64 == start_us / 1000 {
            0.0
        } else {
            income
        };
    }
    income + records.map(amount).sum::<f64>()
}
