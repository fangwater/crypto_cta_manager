use anyhow::{Context, Result, ensure};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) struct CpuSample {
    ticks: BTreeMap<u32, (u64, u64)>,
}
impl CpuSample {
    pub(crate) fn read() -> Result<Self> {
        let status = std::fs::read_to_string("/proc/self/status")?;
        let allowed = status
            .lines()
            .find_map(|l| l.strip_prefix("Cpus_allowed_list:"))
            .context("missing actual CPU affinity")?
            .trim();
        let mut ids = BTreeSet::new();
        for part in allowed.split(',') {
            let ends = part
                .split('-')
                .map(str::parse::<u32>)
                .collect::<std::result::Result<Vec<_>, _>>()?;
            match ends.as_slice() {
                [n] => {
                    ids.insert(*n);
                }
                [a, b] => {
                    ensure!(b >= a && b - a < 100_000, "invalid affinity range");
                    ids.extend(*a..=*b);
                }
                _ => anyhow::bail!("invalid affinity list"),
            }
        }
        let mut ticks = BTreeMap::new();
        for line in std::fs::read_to_string("/proc/stat")?.lines() {
            let mut words = line.split_whitespace();
            let Some(label) = words.next() else { continue };
            let Some(id) = label
                .strip_prefix("cpu")
                .and_then(|n| n.parse::<u32>().ok())
            else {
                continue;
            };
            if !ids.contains(&id) {
                continue;
            }
            let v = words
                .take(8)
                .map(str::parse::<u64>)
                .collect::<std::result::Result<Vec<_>, _>>()?;
            ensure!(v.len() >= 4, "incomplete CPU counters");
            ticks.insert(id, (v.iter().sum(), v[3]));
        }
        ensure!(ticks.len() == ids.len(), "incomplete CPU-affinity sample");
        Ok(Self { ticks })
    }
    pub(crate) fn busy_percent(&self, old: &Self) -> Option<f64> {
        let mut max: f64 = 0.;
        for (id, (total, idle)) in &self.ticks {
            let (ot, oi) = old.ticks.get(id)?;
            let d = total.checked_sub(*ot)?;
            if d == 0 {
                return None;
            };
            let di = idle.checked_sub(*oi)?;
            max = max.max(100. * (d.saturating_sub(di)) as f64 / d as f64);
        }
        Some(max)
    }
}
pub(crate) fn io_pressure() -> Result<f64> {
    let s = std::fs::read_to_string("/proc/pressure/io")?;
    let v = s
        .lines()
        .find(|l| l.starts_with("some "))
        .and_then(|l| l.split_whitespace().find_map(|v| v.strip_prefix("avg10=")))
        .context("I/O pressure unavailable")?
        .parse::<f64>()?;
    ensure!(
        v.is_finite() && (0.0..=100.0).contains(&v),
        "invalid I/O pressure"
    );
    Ok(v)
}
