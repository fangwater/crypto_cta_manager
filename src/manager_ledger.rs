//! Manager's current FIFO ledger quantities, handed from `cta_web` to the
//! independent `cta_monitor` through one small local JSON file.
//!
//! `cta_web` already owns the reconstructed account and strategy FIFO ledgers
//! (PostgreSQL anchors, allocation corrections and uniform fills). Rebuilding
//! them inside the monitor would duplicate that replay, while an HTTP endpoint
//! would need a new authentication path behind the public reverse proxy. The
//! file is written atomically after every successful dashboard refresh and is
//! only ever read by the monitor.
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ManagerLedgerSnapshot {
    pub schema_version: u32,
    pub generated_at_us: i64,
    /// Wall-clock time before the Exec RocksDB fill history was scanned for
    /// this generation. Fills persisted before it are included.
    pub history_through_us: i64,
    pub sources: BTreeMap<String, ManagerSourceLedger>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ManagerSourceLedger {
    /// Account FIFO net base quantity by Exec target symbol.
    pub accounts: BTreeMap<String, LedgerQuantity>,
    /// Named strategy FIFO net base quantities by strategy, then symbol.
    /// `None` when the source has an account opening inventory without a
    /// strategy anchor, so strategy ledgers are not comparable with Exec.
    pub strategies: Option<BTreeMap<String, BTreeMap<String, f64>>>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct LedgerQuantity {
    pub qty: f64,
    /// Latest Manager mark (latest fill or anchor reference), used only to
    /// size a difference when Exec does not provide a USDT value.
    pub mark: Option<f64>,
}

impl ManagerLedgerSnapshot {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
        let snapshot: Self =
            serde_json::from_slice(&raw).with_context(|| format!("parse {}", path.display()))?;
        anyhow::ensure!(
            snapshot.schema_version == SCHEMA_VERSION,
            "unsupported Manager ledger schema {} in {}",
            snapshot.schema_version,
            path.display()
        );
        Ok(snapshot)
    }

    /// Replace the file atomically so a reader never sees a partial document.
    pub fn write_atomic(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create {}", parent.display()))?;
        }
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(".tmp");
        let tmp = std::path::PathBuf::from(tmp);
        let mut file =
            std::fs::File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
        file.write_all(&serde_json::to_vec(self)?)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)
            .with_context(|| format!("rename {} to {}", tmp.display(), path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_round_trips_and_rejects_other_schemas() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("run/manager-ledger.json");
        let snapshot = ManagerLedgerSnapshot {
            schema_version: SCHEMA_VERSION,
            generated_at_us: 2,
            history_through_us: 1,
            sources: BTreeMap::from([(
                "s".into(),
                ManagerSourceLedger {
                    accounts: BTreeMap::from([(
                        "BTCUSDT".into(),
                        LedgerQuantity {
                            qty: -0.5,
                            mark: Some(90_000.0),
                        },
                    )]),
                    strategies: Some(BTreeMap::from([(
                        "trade04".into(),
                        BTreeMap::from([("BTCUSDT".into(), -0.5)]),
                    )])),
                },
            )]),
        };
        snapshot.write_atomic(&path)?;
        assert_eq!(ManagerLedgerSnapshot::load(&path)?, snapshot);
        assert!(!dir.path().join("run/manager-ledger.json.tmp").exists());

        ManagerLedgerSnapshot {
            schema_version: 99,
            ..snapshot
        }
        .write_atomic(&path)?;
        assert!(ManagerLedgerSnapshot::load(&path).is_err());
        Ok(())
    }
}
